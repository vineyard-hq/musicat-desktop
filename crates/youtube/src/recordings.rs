//! The searches that find one recording in YouTube Music, for matching songs brought in from
//! another service. Each row keeps the kind YouTube Music itself gives it, so an official video
//! stays apart from a fan's upload, which the app's own search folds together.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use music::features::{RecordingHit, RecordingSearch, UploadKind};
use music::{Album, ContentKind, MusicApi as _, Track};
use serde_json::{Value, json};
use ytmusic::nav::Nav as _;
use ytmusic::{Client, parse};

use crate::client::YouTubeClient;
use crate::wire;

/// How many video ids one queue request asks about.
const QUEUE_IDS: usize = 50;

/// The recording searches of one YouTube session, signed in or not. Searches go out signed out,
/// as every search of this provider does, and an album is read the way the app reads it.
pub(crate) struct Recordings {
    client: Arc<YouTubeClient>,
}

/// Which filtered search a row came from, which says what a row without a kind is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    Songs,
    Videos,
}

impl Recordings {
    pub(crate) fn new(client: Arc<YouTubeClient>) -> Self {
        Self { client }
    }

    async fn search(&self, query: &str, listing: Listing) -> Result<Vec<RecordingHit>> {
        let params = match listing {
            Listing::Songs => ytmusic::search::SONGS,
            Listing::Videos => ytmusic::search::VIDEOS,
        };
        let response = self
            .client
            .api()
            .execute_with(
                "search",
                Client::Music,
                json!({ "query": query, "params": params }),
                false,
            )
            .await?;
        Ok(hits(&response, listing))
    }

    /// The tracks one queue request lists for `ids`.
    async fn queue(&self, ids: &[&str]) -> Result<Vec<Track>> {
        let response = self
            .client
            .api()
            .execute_with(
                "music/get_queue",
                Client::Music,
                json!({ "videoIds": ids }),
                false,
            )
            .await?;
        Ok(queued(&response, ids))
    }
}

#[async_trait]
impl RecordingSearch for Recordings {
    async fn songs(&self, query: &str) -> Result<Vec<RecordingHit>> {
        self.search(query, Listing::Songs).await
    }

    async fn videos(&self, query: &str) -> Result<Vec<RecordingHit>> {
        self.search(query, Listing::Videos).await
    }

    async fn albums(&self, query: &str) -> Result<Vec<Album>> {
        self.client.search_albums(query).await
    }

    /// The album's rows as YouTube Music lists them, read in one request. Rows are not swapped
    /// for playable songs, since a swap searches once more for every video row, past the
    /// matcher's request budget. Each row keeps its own title and its own kind.
    async fn album_tracks(&self, album_id: &str) -> Result<Vec<RecordingHit>> {
        let response = self
            .client
            .api()
            .execute_with(
                "browse",
                Client::Music,
                json!({ "browseId": album_id }),
                false,
            )
            .await?;
        Ok(album_rows(&response))
    }

    async fn tracks(&self, ids: &[&str]) -> Result<Vec<Track>> {
        let mut tracks = Vec::new();
        for chunk in ids.chunks(QUEUE_IDS) {
            match self.queue(chunk).await {
                Ok(listed) => tracks.extend(listed),
                // a lone id YouTube no longer knows is left out, as it is from a batch
                Err(error) if chunk.len() == 1 && unknown(&error) => {}
                // one id YouTube no longer knows refuses the whole batch, so each is asked alone
                Err(error) if unknown(&error) => {
                    for id in chunk {
                        match self.queue(std::slice::from_ref(id)).await {
                            Ok(listed) => tracks.extend(listed),
                            Err(error) if unknown(&error) => {}
                            Err(error) => return Err(error),
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(tracks)
    }
}

/// Every song or video row of a filtered search, with its kind. The listener's uploads and
/// podcast episodes are not recordings anyone matches, so they are left out.
fn hits(response: &Value, listing: Listing) -> Vec<RecordingHit> {
    parse::find_renderers(response, "musicShelfRenderer")
        .into_iter()
        .flat_map(|shelf| shelf.items(&["contents"]))
        .filter_map(|item| {
            let source = parse::list_item_track(item)?;
            let video_type = video_type(item, source.video_id.as_deref()?);
            let kind = upload_kind(video_type, listing)?;
            let track = wire::track_with_kind(source, wire::content_kind(video_type));
            Some(RecordingHit { track, kind })
        })
        .collect()
}

/// The `musicVideoType` a search row gives for `video_id`: from its title, else its play
/// button, else the row itself, as the app's own search reads it.
fn video_type<'a>(item: &'a Value, video_id: &str) -> Option<&'a str> {
    let row = item
        .at(&["musicResponsiveListItemRenderer"])
        .unwrap_or(item);
    let title = row
        .items(&["flexColumns"])
        .iter()
        .find_map(|column| column.at(&["musicResponsiveListItemFlexColumnRenderer"]))
        .and_then(|column| {
            column.at(&["text", "runs", "0", "navigationEndpoint", "watchEndpoint"])
        });
    let button = row.at(&[
        "overlay",
        "musicItemThumbnailOverlayRenderer",
        "content",
        "musicPlayButtonRenderer",
        "playNavigationEndpoint",
        "watchEndpoint",
    ]);
    let own = row.at(&["navigationEndpoint", "watchEndpoint"]);
    [title, button, own]
        .into_iter()
        .flatten()
        .find_map(|endpoint| wire::watch_endpoint_type(endpoint, Some(video_id)))
}

/// What kind of upload a row is, from YouTube Music's `musicVideoType`. A song search lists
/// songs alone, so a row there without a type is a song, and a video without one is trusted
/// least. `None` for a row that is no recording: a listener's upload or a podcast episode.
fn upload_kind(video_type: Option<&str>, listing: Listing) -> Option<UploadKind> {
    Some(match video_type {
        Some("MUSIC_VIDEO_TYPE_ATV") => UploadKind::OfficialAudio,
        Some("MUSIC_VIDEO_TYPE_OMV") => UploadKind::OfficialVideo,
        Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK" | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => {
            return None;
        }
        Some(_) => UploadKind::FanUpload,
        None => match listing {
            Listing::Songs => UploadKind::OfficialAudio,
            Listing::Videos => UploadKind::FanUpload,
        },
    })
}

/// Every row of an album page, with its kind, each credited to the album's artists when the
/// row names none, as the album page leaves them out.
fn album_rows(response: &Value) -> Vec<RecordingHit> {
    let header = parse::find_renderer(response, "musicResponsiveHeaderRenderer")
        .or_else(|| parse::find_renderer(response, "musicDetailHeaderRenderer"));
    let artists = header.map_or_else(Vec::new, |header| {
        let mut artists = parse::artist_runs(header.runs(&["straplineTextOne"]));
        artists.extend(parse::artist_runs(header.runs(&["subtitle"])));
        artists
    });
    parse::find_renderers(response, "musicShelfRenderer")
        .into_iter()
        .chain(parse::find_renderers(
            response,
            "musicPlaylistShelfRenderer",
        ))
        .flat_map(|shelf| shelf.items(&["contents"]))
        .filter_map(|item| {
            let mut source = parse::list_item_track(item)?;
            let video_type = video_type(item, source.video_id.as_deref()?);
            let kind = album_row_kind(video_type)?;
            if source.artists.is_empty() {
                source.artists = artists.clone();
            }
            let content = match kind {
                UploadKind::OfficialAudio => ContentKind::Song,
                _ => ContentKind::Video,
            };
            Some(RecordingHit {
                track: wire::track_with_kind(source, content),
                kind,
            })
        })
        .collect()
}

/// What kind of upload an album row is. Only a row YouTube Music marks as official audio is a
/// song: a row whose kind is anything else, or not given, is an album's own video, which the
/// matcher never takes on its own. `None` for a row that is no recording.
fn album_row_kind(video_type: Option<&str>) -> Option<UploadKind> {
    match video_type {
        Some("MUSIC_VIDEO_TYPE_ATV") => Some(UploadKind::OfficialAudio),
        Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK" | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => None,
        _ => Some(UploadKind::OfficialVideo),
    }
}

/// Whether a queue request failed because YouTube knows one of its ids no longer, which it
/// answers with a 404 for the whole request.
fn unknown(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("(404 Not Found)")
}

/// The tracks a queue answer lists for `asked`, each saying whether it plays. A row YouTube
/// marks unplayable is kept with `playable` off, and an id it did not list is left out.
fn queued(response: &Value, asked: &[&str]) -> Vec<Track> {
    response
        .items(&["queueDatas"])
        .iter()
        .filter_map(|data| {
            let content = data.at(&["content"])?;
            let renderer = content.at(&["playlistPanelVideoRenderer"]).or_else(|| {
                content.at(&[
                    "playlistPanelVideoWrapperRenderer",
                    "primaryRenderer",
                    "playlistPanelVideoRenderer",
                ])
            })?;
            let mut source = parse::panel_track(content)?;
            if !asked.contains(&source.video_id.as_deref()?) {
                return None;
            }
            source.available = renderer.at(&["unplayableText"]).is_none();
            let kind = wire::panel_item_content_kind(content, source.video_id.as_deref());
            Some(wire::track_with_kind(source, kind))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_kinds_follow_the_services_own_video_types() {
        let kind = |video_type, listing| upload_kind(Some(video_type), listing);
        for listing in [Listing::Songs, Listing::Videos] {
            assert_eq!(
                kind("MUSIC_VIDEO_TYPE_ATV", listing),
                Some(UploadKind::OfficialAudio)
            );
            assert_eq!(
                kind("MUSIC_VIDEO_TYPE_OMV", listing),
                Some(UploadKind::OfficialVideo)
            );
            for fan in [
                "MUSIC_VIDEO_TYPE_UGC",
                "MUSIC_VIDEO_TYPE_VIDEO",
                "MUSIC_VIDEO_TYPE_LIVE",
                "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC",
                "MUSIC_VIDEO_TYPE_SOMETHING_NEW",
            ] {
                assert_eq!(kind(fan, listing), Some(UploadKind::FanUpload), "{fan}");
            }
            assert_eq!(
                kind("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK", listing),
                None
            );
            assert_eq!(kind("MUSIC_VIDEO_TYPE_PODCAST_EPISODE", listing), None);
        }
        assert_eq!(
            upload_kind(None, Listing::Songs),
            Some(UploadKind::OfficialAudio)
        );
        assert_eq!(
            upload_kind(None, Listing::Videos),
            Some(UploadKind::FanUpload)
        );
    }

    #[test]
    fn an_album_row_is_a_song_only_when_youtube_music_says_it_is_official_audio() {
        assert_eq!(
            album_row_kind(Some("MUSIC_VIDEO_TYPE_ATV")),
            Some(UploadKind::OfficialAudio)
        );
        for video in [
            Some("MUSIC_VIDEO_TYPE_OMV"),
            Some("MUSIC_VIDEO_TYPE_UGC"),
            None,
        ] {
            assert_eq!(
                album_row_kind(video),
                Some(UploadKind::OfficialVideo),
                "{video:?}"
            );
        }
        assert_eq!(
            album_row_kind(Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE")),
            None
        );
    }

    #[test]
    fn album_rows_keep_their_titles_and_take_the_albums_artists() {
        let row = |id: &str, title: &str, video_type: Option<&str>| {
            let mut endpoint = json!({ "videoId": id });
            if let Some(video_type) = video_type {
                endpoint["watchEndpointMusicSupportedConfigs"] =
                    json!({ "watchEndpointMusicConfig": { "musicVideoType": video_type } });
            }
            json!({ "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": id },
                "flexColumns": [
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                        "text": title,
                        "navigationEndpoint": { "watchEndpoint": endpoint }
                    }] } } }
                ]
            } })
        };
        let response = json!({
            "header": { "musicResponsiveHeaderRenderer": {
                "title": { "runs": [{ "text": "Album" }] },
                "straplineTextOne": { "runs": [{
                    "text": "Artist",
                    "navigationEndpoint": { "browseEndpoint": { "browseId": "UC1" } }
                }] }
            } },
            "musicShelfRenderer": { "contents": [
                row("atv", "Song", Some("MUSIC_VIDEO_TYPE_ATV")),
                row("omv", "Single (feat. Guest)", Some("MUSIC_VIDEO_TYPE_OMV")),
                row("bare", "Untyped", None),
            ] }
        });
        let rows = album_rows(&response);
        let kinds: Vec<UploadKind> = rows.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            [
                UploadKind::OfficialAudio,
                UploadKind::OfficialVideo,
                UploadKind::OfficialVideo
            ]
        );
        assert_eq!(rows[1].track.name, "Single (feat. Guest)");
        assert_eq!(rows[1].track.content_kind, ContentKind::Video);
        assert_eq!(rows[0].track.content_kind, ContentKind::Song);
        assert_eq!(rows[0].track.artists.to_string(), "Artist");
    }

    #[test]
    fn search_rows_keep_an_official_video_apart_from_a_fan_upload_and_their_availability() {
        let row = |id: &str, video_type: &str, greyed: bool| {
            let mut renderer = json!({
                "playlistItemData": { "videoId": id },
                "flexColumns": [
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                        "text": id,
                        "navigationEndpoint": { "watchEndpoint": {
                            "videoId": id,
                            "watchEndpointMusicSupportedConfigs": {
                                "watchEndpointMusicConfig": { "musicVideoType": video_type }
                            }
                        } }
                    }] } } },
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{
                        "text": "Artist",
                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UC1" } }
                    }] } } }
                ]
            });
            if greyed {
                renderer["musicItemRendererDisplayPolicy"] =
                    json!("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT");
            }
            json!({ "musicResponsiveListItemRenderer": renderer })
        };
        let response = json!({ "musicShelfRenderer": { "contents": [
            row("omv", "MUSIC_VIDEO_TYPE_OMV", false),
            row("ugc", "MUSIC_VIDEO_TYPE_UGC", true),
            row("pod", "MUSIC_VIDEO_TYPE_PODCAST_EPISODE", false),
        ] } });
        let hits = hits(&response, Listing::Videos);
        assert_eq!(hits.len(), 2, "the podcast episode is left out");
        assert_eq!(
            hits[0].track.id,
            Some(music::TrackId::Provider("omv".into()))
        );
        assert_eq!(hits[0].kind, UploadKind::OfficialVideo);
        assert!(hits[0].track.playable);
        assert_eq!(hits[1].kind, UploadKind::FanUpload);
        assert!(!hits[1].track.playable);
    }
}
