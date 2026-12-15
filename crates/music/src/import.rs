//! Playlists brought in from another service or a file: what the source said about each
//! recording, kept untouched for review and recovery, and how much of the list was read.
//!
//! A recording here cannot be played. It is what the matcher looks for in a playable catalog,
//! unless the source is one Musicat already plays, when `native` names the playable song.

pub mod enrich;
mod isrc;
mod key;
pub mod links;
pub mod plan;
mod source;

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{SOUNDCLOUD, TrackId, YOUTUBE};

pub use isrc::Isrc;
pub use key::SourceKey;
pub use source::{Details, FileOnly, Preview, Readers, Recognised, RetrieveError, Source};

/// Where an imported list comes from: a service, or a kind of file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SourceKind {
    #[serde(rename = "youtube-music")]
    YouTubeMusic,
    #[serde(rename = "youtube")]
    YouTube,
    #[serde(rename = "soundcloud")]
    SoundCloud,
    #[serde(rename = "spotify")]
    Spotify,
    #[serde(rename = "apple-music")]
    AppleMusic,
    #[serde(rename = "deezer")]
    Deezer,
    #[serde(rename = "tidal")]
    Tidal,
    /// A CSV or tab-separated export of some service or tool.
    #[serde(rename = "csv")]
    Csv,
    /// An M3U or M3U8 playlist file.
    #[serde(rename = "m3u")]
    M3u,
}

/// An import write that saw Stop before sending anything more, so what it was asked to change
/// stays as it was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped;

impl Stopped {
    /// Whether `error` is, or was caused by, a write that stopped before sending.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the import was stopped before the write went out")
    }
}

impl std::error::Error for Stopped {}

/// What kind of list a source names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListKind {
    Playlist,
    Album,
    /// One song, imported as a list of one.
    Track,
    /// The songs an account has liked.
    Likes,
}

/// What a pasted link or a picked file names, read once at the boundary: the source, the kind
/// of list and the source's own id for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceRef {
    pub kind: SourceKind,
    pub list: ListKind,
    /// The source's own id of the list. For a file, a hash of its content.
    pub id: String,
    /// The storefront or country the link names, such as `us` in an Apple Music link.
    pub region: Option<String>,
}

/// A recording's id in the service that issued it. A file can name recordings of several
/// services, so the kind travels with the id rather than coming from the list.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordingId {
    pub kind: SourceKind,
    pub id: String,
}

/// What part an artist had in a recording, as the source credits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Primary,
    /// A guest, credited with "feat." or listed as such by the source.
    Featured,
}

/// One artist credit of a recording. A source whose way of joining names is unknown gives its
/// whole artist text as one credit, so a name with a comma in it is never split.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Credit {
    pub name: String,
    pub role: Role,
}

/// Whether the source marks a recording explicit. Most files say nothing either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Explicit {
    Yes,
    No,
    #[default]
    Unknown,
}

/// Whether the source can still play a recording. An unavailable one was removed, is locked to
/// another region or is greyed out, and is kept in its place rather than dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Availability {
    Available,
    Unavailable,
    #[default]
    Unknown,
}

/// One recording as the source described it. Nothing here is corrected or derived: the title
/// keeps its version suffix, and `raw` keeps every field the source gave.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecording {
    /// The recording's place in the source list, from 0. Repeats keep their own places.
    pub position: u32,
    pub id: Option<RecordingId>,
    pub title: String,
    /// In the source's order. The first primary credit is the main artist.
    pub artists: Vec<Credit>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration: Option<Duration>,
    pub year: Option<i32>,
    pub isrc: Option<Isrc>,
    pub explicit: Explicit,
    pub artwork: Option<String>,
    pub availability: Availability,
    /// The playable song, set only when the source is one Musicat plays itself.
    pub native: Option<TrackId>,
    /// The recording's web address, when the source gave one. A SoundCloud address has to be
    /// resolved before it names a playable song, so it stays here rather than in `native`.
    pub link: Option<String>,
    /// Every field the source gave, by its own name, in its own order.
    pub raw: Vec<(String, String)>,
}

/// A list as it was read from its source, with how much of it could be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retrieved {
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    /// How many recordings the source says the list holds.
    pub expected: Option<u32>,
    pub entries: Vec<SourceRecording>,
    pub completeness: Completeness,
}

/// How much of a list was read. Only a whole list, or a file whose length nothing states, may be
/// reported as imported without a word about what is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Completeness {
    Whole,
    /// Read only in part. `expected` is what the source stated, or `None` when it stated nothing
    /// and the read stopped before the end.
    Partial {
        read: u32,
        expected: Option<u32>,
        why: Shortfall,
    },
    /// Nothing states the list's length, as with a file.
    Unknown,
}

/// Why a list could be read only in part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shortfall {
    /// The route the source allows stops before the end of the list.
    SourceLimit,
    /// A page failed and kept failing.
    PageFailed,
    /// A page came back in a shape the reader does not know.
    Changed,
    /// Some rows of a file could not be read. Imports recorded before [`Shortfall::Rows`] say
    /// this.
    Unreadable,
    /// Some rows of a file could not be brought in: `unreadable` rows could not be read, and
    /// `local` ones point to a file on the computer. Every other row was read.
    Rows { unreadable: u32, local: u32 },
}

impl SourceKind {
    /// The name storage and logs know the kind by. [`SourceKind::read`] reads it back.
    pub fn key(self) -> &'static str {
        match self {
            Self::YouTubeMusic => "youtube-music",
            Self::YouTube => "youtube",
            Self::SoundCloud => "soundcloud",
            Self::Spotify => "spotify",
            Self::AppleMusic => "apple-music",
            Self::Deezer => "deezer",
            Self::Tidal => "tidal",
            Self::Csv => "csv",
            Self::M3u => "m3u",
        }
    }

    /// The kind a stored [`SourceKind::key`] names.
    pub fn read(key: &str) -> Option<Self> {
        [
            Self::YouTubeMusic,
            Self::YouTube,
            Self::SoundCloud,
            Self::Spotify,
            Self::AppleMusic,
            Self::Deezer,
            Self::Tidal,
            Self::Csv,
            Self::M3u,
        ]
        .into_iter()
        .find(|kind| kind.key() == key)
    }

    /// Whether the kind is a file rather than a service.
    pub fn is_file(self) -> bool {
        matches!(self, Self::Csv | Self::M3u)
    }

    /// Whether Musicat plays this service itself, so its lists come in without a search.
    pub fn is_played(self) -> bool {
        matches!(self, Self::YouTubeMusic | Self::YouTube | Self::SoundCloud)
    }

    /// The playable song this service's own `id` names, when Musicat plays this service itself
    /// and `id` has the shape of one of its song ids: an 11-character YouTube video id, or a
    /// SoundCloud track number or URN.
    pub fn native(self, id: &str) -> Option<TrackId> {
        match self {
            Self::YouTubeMusic | Self::YouTube if video_id(id) => {
                Some(TrackId::outside(YOUTUBE, id))
            }
            Self::SoundCloud => crate::soundcloud_track(id)
                .map(|number| TrackId::outside(SOUNDCLOUD, number.to_string())),
            _ => None,
        }
    }
}

impl RecordingId {
    pub fn new(kind: SourceKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }

    /// The playable song this id names, when Musicat plays its service itself.
    pub fn native(&self) -> Option<TrackId> {
        self.kind.native(&self.id)
    }
}

impl Credit {
    pub fn primary(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            role: Role::Primary,
        }
    }

    pub fn featured(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            role: Role::Featured,
        }
    }
}

impl SourceRecording {
    /// A recording known by its place and title alone. Every other field starts empty or
    /// unknown.
    pub fn new(position: u32, title: impl Into<String>) -> Self {
        Self {
            position,
            id: None,
            title: title.into(),
            artists: Vec::new(),
            album: None,
            album_artist: None,
            duration: None,
            year: None,
            isrc: None,
            explicit: Explicit::Unknown,
            artwork: None,
            availability: Availability::Unknown,
            native: None,
            link: None,
            raw: Vec::new(),
        }
    }

    /// The main artist: the first primary credit.
    pub fn primary(&self) -> Option<&str> {
        self.artists
            .iter()
            .find(|credit| credit.role == Role::Primary)
            .map(|credit| credit.name.as_str())
    }

    /// The keys a remembered decision about this recording may be stored under, strongest
    /// first: the source's own id, the ISRC, then the folded title, main artist and length.
    pub fn keys(&self) -> Vec<SourceKey> {
        let mut keys = Vec::new();
        if let Some(id) = &self.id {
            keys.push(SourceKey::Id {
                kind: id.kind,
                id: id.id.clone(),
            });
        }
        if let Some(isrc) = &self.isrc {
            keys.push(SourceKey::Isrc(isrc.clone()));
        }
        if let Some(primary) = self.primary()
            && let Some(key) = SourceKey::text(&self.title, primary, self.duration, self.explicit)
        {
            keys.push(key);
        }
        keys
    }
}

impl Completeness {
    /// Whether part of the list is known to be missing, so the import may not be reported as
    /// done without saying so.
    pub fn is_short(self) -> bool {
        matches!(self, Self::Partial { .. })
    }
}

/// Whether `id` has the shape of a YouTube video id.
fn video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_id_is_made_only_from_a_valid_song_id() {
        assert_eq!(
            SourceKind::YouTubeMusic.native("dQw4w9WgXcQ"),
            Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ"))
        );
        assert_eq!(SourceKind::YouTube.native("dQw4w9WgXc"), None);
        assert_eq!(
            SourceKind::SoundCloud.native("soundcloud:tracks:42"),
            Some(TrackId::outside(SOUNDCLOUD, "42"))
        );
        assert_eq!(SourceKind::SoundCloud.native("artist/song"), None);
        assert_eq!(SourceKind::Spotify.native("3nqQXoyQOWXiESFLlDF1hG"), None);
    }

    #[test]
    fn every_kind_reads_back_from_its_key_and_its_serde_name() {
        for kind in [
            SourceKind::YouTubeMusic,
            SourceKind::YouTube,
            SourceKind::SoundCloud,
            SourceKind::Spotify,
            SourceKind::AppleMusic,
            SourceKind::Deezer,
            SourceKind::Tidal,
            SourceKind::Csv,
            SourceKind::M3u,
        ] {
            assert_eq!(SourceKind::read(kind.key()), Some(kind));
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.key())
            );
        }
    }
}
