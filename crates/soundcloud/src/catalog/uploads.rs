//! The search that finds one recording among SoundCloud's public uploads, for matching songs
//! brought in from another service. It keeps the account an upload went up under apart from the
//! artist its uploader credited, and the ISRC the uploader set.

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::features::{UploadHit, UploadSearch};
use music::{Track, TrackId};

use super::{
    SEARCH_TRACK_LIMIT, STUB_CHUNK_SIZE, Transport, WireTrack, fetch, fetch_collection,
    parse_numeric_id, remember_track,
};
use crate::Client;

#[async_trait]
impl UploadSearch for Client {
    fn service(&self) -> &'static str {
        music::SOUNDCLOUD
    }

    /// Only uploads that play now are listed, as in the app's own search: SoundCloud gives a
    /// row without a stream too little to be told apart from a preview.
    async fn uploads(&self, query: &str) -> Result<Vec<UploadHit>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        self.prepare().await?;
        let page = fetch_collection(
            self,
            "/search/tracks",
            &[("q", query), ("limit", SEARCH_TRACK_LIMIT)],
        )
        .await
        .context("cannot search SoundCloud uploads")?;
        Ok(page
            .collection
            .into_iter()
            .filter_map(|item| serde_json::from_value::<WireTrack>(item).ok())
            .filter_map(|wire| {
                let hit = hit(&wire)?;
                remember_track(self, &wire);
                Some(hit)
            })
            .collect())
    }

    async fn uploads_by_id(&self, ids: &[&str]) -> Result<Vec<Track>> {
        let ids = ids
            .iter()
            .map(|id| parse_numeric_id(id, "track"))
            .collect::<Result<Vec<u64>>>()?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.prepare().await?;
        let mut tracks = Vec::new();
        for chunk in ids.chunks(STUB_CHUNK_SIZE) {
            let listed = chunk
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let rows: Vec<WireTrack> = fetch(self, "/tracks", &[("ids", listed.as_str())])
                .await
                .context("cannot look up SoundCloud uploads")?;
            tracks.extend(
                rows.iter()
                    .filter(|wire| wire.numeric_id().is_some_and(|id| chunk.contains(&id)))
                    .filter_map(availability),
            );
        }
        Ok(tracks)
    }
}

/// A playable upload with its uploader and credited artist kept apart. `None` for a row that
/// does not play.
fn hit(wire: &WireTrack) -> Option<UploadHit> {
    let track = wire.to_track()?;
    let credited = wire
        .publisher_metadata
        .as_ref()
        .and_then(|meta| meta.artist.as_deref())
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
        .map(str::to_owned);
    Some(UploadHit {
        track,
        uploader: wire.user.as_ref().and_then(|user| user.display_name()),
        credited,
    })
}

/// An upload looked up by id, playable or not. One that no longer plays keeps only its id and
/// title, with `playable` off.
fn availability(wire: &WireTrack) -> Option<Track> {
    if let Some(track) = wire.to_track() {
        return Some(track);
    }
    let id = wire.numeric_id()?;
    Some(Track {
        id: Some(TrackId::outside(music::SOUNDCLOUD, id.to_string())),
        name: wire.title.clone().unwrap_or_default(),
        playable: false,
        ..Track::default()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn upload(id: u64, playable: bool) -> WireTrack {
        serde_json::from_value(json!({
            "kind": "track",
            "id": id,
            "title": "Some Artist - Some Song",
            "duration": 200_000,
            "full_duration": 200_000,
            "sharing": "public",
            "public": true,
            "streamable": playable,
            "policy": "ALLOW",
            "state": "finished",
            "user": { "id": 7, "username": "a fan" },
            "publisher_metadata": { "artist": "  Some Artist ", "isrc": "USABC1234567" },
            "media": { "transcodings": [{
                "url": format!("https://api-v2.soundcloud.com/media/soundcloud:tracks:{id}/a/stream/hls"),
                "preset": "aac_160k",
                "snipped": false,
                "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
            }] }
        }))
        .unwrap()
    }

    #[test]
    fn a_hit_keeps_the_uploader_apart_from_the_credited_artist() {
        let hit = hit(&upload(42, true)).unwrap();
        assert_eq!(hit.uploader.as_deref(), Some("a fan"));
        assert_eq!(hit.credited.as_deref(), Some("Some Artist"));
        assert_eq!(hit.track.name, "Some Artist - Some Song");
        assert_eq!(hit.track.meta.isrc.as_deref(), Some("USABC1234567"));
    }

    #[test]
    fn an_upload_that_no_longer_plays_is_listed_as_unplayable() {
        let track = availability(&upload(43, false)).unwrap();
        assert_eq!(
            track.id,
            Some(TrackId::outside(music::SOUNDCLOUD, "43".to_owned()))
        );
        assert!(!track.playable);
    }
}
