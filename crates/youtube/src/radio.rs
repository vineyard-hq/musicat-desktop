//! A track's station, in the order YouTube ranks it and as far as YouTube goes on serving it.
//! `ytmusic::track_radio` asks for the first panel alone, and the continuation that keeps a
//! station running past it is only in the raw answer, so the request is made here. The radios
//! of a playlist, an album or an artist come through the same panel.

use anyhow::{Context as _, Result};
use music::Track;
use serde_json::{Value, json};
use ytmusic::nav::Nav as _;
use ytmusic::{Client, YtMusic, parse};

use crate::wire;

/// The `params` YouTube Music sends to ask for a playlist's radio rather than the playlist.
const RADIO_PARAMS: &str = "wAEB";

/// The station YouTube Music opens when a track is played on its own: the seed first, then what
/// YouTube's automix picks after it. With `from` it is the next stretch instead, which arrives
/// under a different renderer key. The seed goes with the continuation either way, since on its
/// own the token answers with most of the panel before it again.
pub(crate) async fn station(
    api: &YtMusic,
    video_id: &str,
    from: Option<&str>,
) -> Result<(Vec<Track>, Option<String>)> {
    let body = json!({
        "videoId": video_id,
        "playlistId": format!("RDAMVM{video_id}"),
        "enablePersistentPlaylistPanel": true,
        "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
    });
    next(api, body, from).await
}

/// The radio YouTube Music starts from a whole collection, paged like `station`. `seed` is the
/// radio's playlist id: `RDAMPL` before a playlist's or an album's own id, or the `RDEM…` id an
/// artist page offers.
pub(crate) async fn collection(
    api: &YtMusic,
    seed: &str,
    from: Option<&str>,
) -> Result<(Vec<Track>, Option<String>)> {
    let body = json!({
        "playlistId": seed,
        "params": RADIO_PARAMS,
        "enablePersistentPlaylistPanel": true,
        "isAudioOnly": true,
        "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
    });
    next(api, body, from).await
}

/// The song as its own watch panel lists it, which names each of its artists and its album
/// where the player answers with one author and no album. `None` when the panel leaves it out.
pub(crate) async fn listed(api: &YtMusic, video_id: &str) -> Result<Option<Track>> {
    let body = json!({
        "videoId": video_id,
        "enablePersistentPlaylistPanel": true,
        "isAudioOnly": true,
    });
    let (tracks, _) = next(api, body, None).await?;
    Ok(entry(tracks, video_id))
}

/// The entry of a watch panel for the song `video_id` itself, among whatever plays after it.
fn entry(tracks: Vec<Track>, video_id: &str) -> Option<Track> {
    tracks
        .into_iter()
        .find(|track| track.provider_id() == Some(video_id))
}

/// The radio id behind an artist page's Start radio button.
pub(crate) async fn artist_seed(api: &YtMusic, channel_id: &str) -> Result<String> {
    let response = api
        .execute("browse", Client::Music, json!({ "browseId": channel_id }))
        .await?;
    parse::find_renderers(&response, "watchPlaylistEndpoint")
        .into_iter()
        .filter_map(|endpoint| endpoint.str_at(&["playlistId"]))
        .find(|id| id.starts_with("RDEM"))
        .map(str::to_string)
        .context("artist page offers no radio")
}

/// Asks `next` with `body`, at its start or at the continuation `from`.
async fn next(
    api: &YtMusic,
    mut body: Value,
    from: Option<&str>,
) -> Result<(Vec<Track>, Option<String>)> {
    let key = match from {
        Some(_) => "playlistPanelContinuation",
        None => "playlistPanelRenderer",
    };
    if let Some(from) = from {
        body["continuation"] = json!(from);
    }
    let response = api.execute("next", Client::Music, body).await?;
    Ok(panel(&response, key))
}

/// The tracks of the first panel under `key`, and the continuation that follows them. A panel
/// with no radio continuation is the end of the station.
fn panel(response: &Value, key: &str) -> (Vec<Track>, Option<String>) {
    let Some(panel) = parse::find_renderers(response, key).into_iter().next() else {
        return (Vec::new(), None);
    };
    let tracks = panel
        .items(&["contents"])
        .iter()
        .filter_map(|item| {
            let source = parse::panel_track(item)?;
            let kind = wire::panel_item_content_kind(item, source.video_id.as_deref());
            Some(wire::track_with_kind(source, kind))
        })
        .collect();
    let next = panel
        .items(&["continuations"])
        .iter()
        .find_map(|item| item.str_at(&["nextRadioContinuationData", "continuation"]))
        .map(str::to_string);
    (tracks, next)
}

#[cfg(test)]
mod tests {
    use music::{ContentKind, TrackId};

    use super::*;

    fn panel_entry(video_id: &str, title: &str, video_type: Option<&str>) -> Value {
        let mut watch_endpoint = json!({ "videoId": video_id });
        if let Some(video_type) = video_type {
            watch_endpoint["watchEndpointMusicSupportedConfigs"] = json!({
                "watchEndpointMusicConfig": {
                    "musicVideoType": video_type,
                }
            });
        }
        json!({
            "playlistPanelVideoRenderer": {
                "videoId": video_id,
                "title": { "runs": [{ "text": title }] },
                "longBylineText": { "runs": [
                    { "text": "Artist", "navigationEndpoint": { "browseEndpoint": { "browseId": "UC1" } } },
                    { "text": " • " },
                    { "text": "Album", "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_1" } } }
                ] },
                "navigationEndpoint": { "watchEndpoint": watch_endpoint },
            }
        })
    }

    #[test]
    fn panel_preserves_raw_music_video_type_and_marks_missing_unknown() {
        let wrapped_ugc = json!({
            "playlistPanelVideoWrapperRenderer": {
                "primaryRenderer": panel_entry("ugc1", "Fan Cover", Some("MUSIC_VIDEO_TYPE_UGC"))

            }
        });
        let response = json!({
            "contents": {
                "playlistPanelRenderer": {
                    "contents": [
                        panel_entry("atv1", "Studio Song", Some("MUSIC_VIDEO_TYPE_ATV")),
                        panel_entry("omv1", "Official Video", Some("MUSIC_VIDEO_TYPE_OMV")),
                        wrapped_ugc,
                        panel_entry("live1", "Live Session", Some("MUSIC_VIDEO_TYPE_LIVE")),
                        panel_entry("up1", "My Upload", Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK")),
                        panel_entry("pod1", "Episode 1", Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE")),
                        panel_entry("miss1", "No Type", None),
                        panel_entry("other1", "Future Type", Some("MUSIC_VIDEO_TYPE_FUTURE")),
                    ],
                    "continuations": [
                        { "nextRadioContinuationData": { "continuation": "tok_next" } }
                    ]
                }
            }
        });

        let (tracks, next) = panel(&response, "playlistPanelRenderer");
        assert_eq!(next.as_deref(), Some("tok_next"));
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
                (Some("live1"), ContentKind::Video),
                (Some("up1"), ContentKind::Upload),
                (Some("pod1"), ContentKind::Podcast),
                (Some("miss1"), ContentKind::Unknown),
                (Some("other1"), ContentKind::Unknown),
            ]
        );
    }

    /// A song's own entry is found among what its watch panel plays after it, with its album,
    /// and a panel that leaves the song out names nothing rather than another song.
    #[test]
    fn the_watch_panel_lists_the_song_itself_with_its_album() {
        let response = json!({
            "contents": {
                "playlistPanelRenderer": {
                    "contents": [
                        panel_entry("seed1", "The Song", Some("MUSIC_VIDEO_TYPE_ATV")),
                        panel_entry("next1", "Another Song", Some("MUSIC_VIDEO_TYPE_ATV")),
                    ],
                }
            }
        });
        let (tracks, _) = panel(&response, "playlistPanelRenderer");

        let listed = entry(tracks.clone(), "seed1").expect("the song is listed");
        assert_eq!(listed.name, "The Song");
        assert_eq!(&*listed.album, "Album");
        assert_eq!(listed.album_id, Some(music::ItemId::provider("MPREb_1")));
        assert_eq!(listed.artist_refs.len(), 1);
        assert_eq!(listed.artist_refs[0].name, "Artist");
        assert_eq!(entry(tracks, "gone1"), None);
    }

    #[test]
    fn continuation_panel_preserves_raw_music_video_type() {
        let response = json!({
            "continuationContents": {
                "playlistPanelContinuation": {
                    "contents": [
                        panel_entry("vid1", "Generic Video", Some("MUSIC_VIDEO_TYPE_VIDEO")),
                        panel_entry("atv2", "Continued Song", Some("MUSIC_VIDEO_TYPE_ATV")),
                    ]
                }
            }
        });

        let (tracks, next) = panel(&response, "playlistPanelContinuation");
        assert_eq!(next, None);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].content_kind, ContentKind::Video);
        assert_eq!(tracks[1].content_kind, ContentKind::Song);
    }
}
