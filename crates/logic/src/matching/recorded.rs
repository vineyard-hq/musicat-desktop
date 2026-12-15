//! A catalog's answers kept as metadata only, one per request, so a benchmark can record them
//! once against the live catalog and replay them offline: every strategy then sees the same
//! candidates, and the replay needs no network. Nothing here holds audio, artwork, cookies,
//! tokens or client ids.

use std::time::Duration;

use music::import::{Credit, Explicit, Isrc, RecordingId, Role, SourceKind, SourceRecording};
use music::{Album, ArtistRef, ItemId, SOUNDCLOUD, Track, TrackId};
use serde::{Deserialize, Serialize};

use super::catalog::{Candidate, Endpoint, Request, Upload};

/// YouTube Music's `musicVideoType` of a catalog song, as opposed to any kind of video.
const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";
/// YouTube Music's `musicVideoType` of a music video the artist's label published.
const OFFICIAL_VIDEO: &str = "MUSIC_VIDEO_TYPE_OMV";
/// The kind the recorder gives a row of an album's track list that is still a video once the
/// production read path has swapped every video it could for the song it matches.
pub const ALBUM_VIDEO: &str = "video";

/// One request and the full first page the catalog answered it with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recorded {
    pub endpoint: Endpoint,
    /// The query as sent: the search text, or an album's own id for its track list.
    pub query: String,
    /// The songs, videos or uploads, in the catalog's order. Empty for an album search.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub songs: Vec<Song>,
    /// The albums of an album search, in the catalog's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub albums: Vec<Release>,
}

/// A song, video or upload as the catalog listed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Song {
    /// The catalog's own id: a YouTube video id, or a SoundCloud track id.
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,
    /// The length in whole milliseconds, 0 when unknown.
    #[serde(default)]
    pub ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
    /// YouTube Music's `musicVideoType` as listed, such as `MUSIC_VIDEO_TYPE_OMV`, when it gave
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Whether the catalog said the row cannot be played here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unplayable: bool,
}

/// An album an album search found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Release {
    /// The catalog's own id of the album, which its track list is asked by.
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
}

/// One source recording of a benchmark dataset: what a source said about it, why it is hard and
/// which categories it stands for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The entry's own name, which its label refers to.
    pub key: String,
    pub categories: Vec<String>,
    pub note: String,
    pub shape: Shape,
    /// The public catalog's id of the track the metadata was taken from.
    pub deezer: u64,
    pub source: Described,
    /// The key of an earlier entry this one repeats in the same list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeats: Option<String>,
}

/// How much of a recording a source row gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    /// A row as a streaming service gives it, with its ids and codes.
    Full,
    /// A row as a file export gives it, without the service's id.
    Csv,
}

/// The fields of a source recording as the source gave them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Described {
    pub title: String,
    pub artists: Vec<Credited>,
    pub album: Option<String>,
    /// The length in whole seconds.
    pub duration: Option<u64>,
    pub year: Option<i32>,
    pub isrc: Option<String>,
    pub explicit: Explicit,
}

/// One artist credit as the source gave it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Credited {
    pub name: String,
    pub role: Role,
}

impl Entry {
    /// The entry as a source recording at `position` in its list. A row of a streaming service
    /// keeps the public catalog's id, so an exact repeat shares it; a file row has none.
    pub fn recording(&self, position: u32) -> SourceRecording {
        let described = &self.source;
        let mut source = SourceRecording::new(position, &described.title);
        if self.shape == Shape::Full {
            source.id = Some(RecordingId::new(
                SourceKind::Deezer,
                self.deezer.to_string(),
            ));
        }
        source.artists = described
            .artists
            .iter()
            .map(|credit| match credit.role {
                Role::Primary => Credit::primary(&credit.name),
                Role::Featured => Credit::featured(&credit.name),
            })
            .collect();
        source.album = described.album.clone().filter(|album| !album.is_empty());
        source.duration = described.duration.map(Duration::from_secs);
        source.year = described.year;
        source.isrc = described.isrc.as_deref().and_then(Isrc::new);
        source.explicit = described.explicit;
        source
    }
}

impl Recorded {
    /// The request this answers, as the matcher would make it.
    pub fn request(&self) -> Request {
        match self.endpoint {
            Endpoint::Songs => Request::Songs(self.query.clone()),
            Endpoint::Videos => Request::Videos(self.query.clone()),
            Endpoint::Albums => Request::Albums(self.query.clone()),
            Endpoint::AlbumTracks => Request::AlbumTracks(ItemId::provider(&self.query)),
            Endpoint::SoundCloud => Request::SoundCloud(self.query.clone()),
            Endpoint::Tracks => Request::Tracks(Vec::new()),
        }
    }

    /// The answer as candidates. `official` says whether the catalog tells an official video
    /// from a fan upload; without that, every video is the fan upload the matcher trusts least.
    pub fn candidates(&self, official: bool) -> Vec<Candidate> {
        self.songs
            .iter()
            .map(|song| song.candidate(self.endpoint, official))
            .collect()
    }

    /// The answer of an album search as albums.
    pub fn releases(&self) -> Vec<Album> {
        self.albums.iter().map(Release::album).collect()
    }
}

impl Song {
    /// The candidate this song is when `endpoint` listed it. A songs search or an album's track
    /// list gives songs unless the listing says otherwise; a video search gives videos. A video
    /// an album lists as one of its tracks is an official video, which is never confident.
    pub fn candidate(&self, endpoint: Endpoint, official: bool) -> Candidate {
        let upload = match (endpoint, self.kind.as_deref()) {
            (Endpoint::SoundCloud, _) => Upload::SoundCloud,
            (Endpoint::AlbumTracks, Some(ALBUM_VIDEO)) => Upload::OfficialVideo,
            (_, Some(SONG)) => Upload::Song,
            (_, Some(OFFICIAL_VIDEO)) if official => Upload::OfficialVideo,
            (Endpoint::Songs | Endpoint::AlbumTracks, None) => Upload::Song,
            _ => Upload::FanVideo,
        };
        let id = match endpoint {
            Endpoint::SoundCloud => TrackId::outside(SOUNDCLOUD, &self.id),
            _ => TrackId::Provider(self.id.clone()),
        };
        let mut track = Track {
            id: Some(id),
            name: self.title.clone(),
            playable: !self.unplayable,
            artists: self.artists.join(", ").into(),
            artist_refs: self
                .artists
                .iter()
                .map(|name| ArtistRef {
                    name: name.clone(),
                    ..ArtistRef::default()
                })
                .collect::<Vec<_>>()
                .into(),
            album: self.album.as_str().into(),
            duration: Duration::from_millis(self.ms),
            explicit: self.explicit,
            ..Track::default()
        };
        if let Some(isrc) = &self.isrc {
            track.meta.edit(|meta| meta.isrc = Some(isrc.clone()));
        }
        Candidate::new(track, upload)
    }
}

impl Release {
    fn album(&self) -> Album {
        Album {
            id: ItemId::provider(&self.id),
            name: self.title.clone(),
            artists: self.artists.join(", "),
            year: self.year.unwrap_or_default(),
            ..Album::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(kind: Option<&str>) -> Song {
        Song {
            id: "v".to_owned(),
            title: "Song".to_owned(),
            artists: vec!["Artist".to_owned()],
            album: String::new(),
            ms: 200_000,
            explicit: false,
            kind: kind.map(str::to_owned),
            isrc: None,
            unplayable: false,
        }
    }

    #[test]
    fn only_a_listed_official_video_counts_as_one() {
        let upload = |endpoint, kind, official| song(kind).candidate(endpoint, official).upload;
        assert_eq!(upload(Endpoint::Songs, None, true), Upload::Song);
        assert_eq!(upload(Endpoint::Videos, None, true), Upload::FanVideo);
        assert_eq!(
            upload(Endpoint::Videos, Some(OFFICIAL_VIDEO), true),
            Upload::OfficialVideo
        );
        // a catalog that cannot tell them apart trusts no video
        assert_eq!(
            upload(Endpoint::Videos, Some(OFFICIAL_VIDEO), false),
            Upload::FanVideo
        );
        assert_eq!(
            upload(Endpoint::Songs, Some("MUSIC_VIDEO_TYPE_UGC"), true),
            Upload::FanVideo
        );
        assert_eq!(upload(Endpoint::Videos, Some(SONG), false), Upload::Song);
        // an album row still a video after the swap is never taken for the album's song
        assert_eq!(
            upload(Endpoint::AlbumTracks, Some(ALBUM_VIDEO), false),
            Upload::OfficialVideo
        );
    }
}
