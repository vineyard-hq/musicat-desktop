//! The narrow set of lookups the matcher asks of a playable catalog, and the requests they are
//! made of, so a replay can answer from recorded fixtures and a wrapper can count them.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use music::{Album, ItemId, Track, TrackId, text};
use serde::{Deserialize, Serialize};

/// What kind of upload a candidate is, as far as the catalog can tell. Only a [`Upload::Song`]
/// can be a confident match by its metadata alone.
///
/// YouTube Music lists an official video and a fan upload as the same
/// [`music::ContentKind::Video`], so a catalog that cannot tell the two apart gives
/// [`Upload::FanVideo`], the kind the matcher trusts least.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Upload {
    /// A catalog song, such as a YouTube Music song from the songs filter or an album listing.
    Song,
    /// A music video the artist's label published.
    OfficialVideo,
    /// Any other video, such as a fan upload or a video whose kind is unknown.
    FanVideo,
    /// A SoundCloud upload.
    SoundCloud,
}

/// A song the catalog offered for a recording, with what kind of upload it is. Stored as JSON
/// with an import's outcomes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub track: Track,
    pub upload: Upload,
}

/// Why a lookup gave no answer. A failed lookup is retried later and never reads as "nothing
/// found": that is an empty answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// The catalog is refusing for now. Try again after `retry_after` when it says.
    Throttled { retry_after: Option<Duration> },
    /// The catalog could not be reached.
    Offline,
    /// The catalog answered with an error or in a shape the reader does not know.
    Failed,
}

/// Which lookup a [`Request`] makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    Songs,
    Videos,
    Albums,
    AlbumTracks,
    SoundCloud,
    Tracks,
}

/// One lookup the matcher makes, describable as its endpoint and query so a replay can answer it
/// and a report can list it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Request {
    Songs(String),
    Videos(String),
    Albums(String),
    AlbumTracks(ItemId),
    SoundCloud(String),
    Tracks(Vec<TrackId>),
}

/// What two requests share when they would get the same answer, so an import asks each once.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestKey {
    /// A text search, by endpoint and folded query, so `Song (Live)` and `song live` are asked
    /// once.
    Search(Endpoint, String),
    /// An album's track list.
    AlbumTracks(ItemId),
    /// A check that the tracks named, in order, still play.
    Tracks(Vec<TrackId>),
}

/// A catalog's answer to one [`Request`].
#[derive(Clone, Debug)]
pub(crate) enum Answer {
    Candidates(Vec<Candidate>),
    Albums(Vec<Album>),
    Tracks(Vec<Track>),
}

/// The lookups the matcher needs of a playable catalog. Every search answers in the catalog's
/// own order, best first, and an empty list means nothing was found. Every method makes one
/// request, so a counting wrapper measures the matcher by wrapping each.
#[async_trait]
pub trait Catalog: Send + Sync {
    /// Whether [`Catalog::soundcloud`] can answer, which also allows the larger request budget.
    fn has_soundcloud(&self) -> bool;

    /// Songs for a text query, such as YouTube Music's songs filter.
    async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup>;

    /// Videos for a text query, official and otherwise.
    async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup>;

    /// Albums for a text query.
    async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup>;

    /// The tracks of an album found by [`Catalog::albums`], in order.
    async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup>;

    /// SoundCloud uploads for a text query.
    async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup>;

    /// The tracks `ids` name, for checking that a remembered pick still plays. An id the catalog
    /// no longer knows is left out.
    async fn tracks(&self, ids: &[TrackId]) -> Result<Vec<Track>, Lookup>;
}

impl Candidate {
    pub fn new(track: Track, upload: Upload) -> Self {
        Self { track, upload }
    }

    /// A catalog song.
    pub fn song(track: Track) -> Self {
        Self::new(track, Upload::Song)
    }
}

impl Request {
    pub fn endpoint(&self) -> Endpoint {
        match self {
            Self::Songs(_) => Endpoint::Songs,
            Self::Videos(_) => Endpoint::Videos,
            Self::Albums(_) => Endpoint::Albums,
            Self::AlbumTracks(_) => Endpoint::AlbumTracks,
            Self::SoundCloud(_) => Endpoint::SoundCloud,
            Self::Tracks(_) => Endpoint::Tracks,
        }
    }

    /// The query as sent, for a report or a recording: the search text, the album's id, or the
    /// track ids separated by commas.
    pub fn query(&self) -> String {
        match self {
            Self::Songs(query) | Self::Videos(query) | Self::Albums(query) => query.clone(),
            Self::SoundCloud(query) => query.clone(),
            Self::AlbumTracks(album) => album.as_str().to_owned(),
            Self::Tracks(ids) => ids
                .iter()
                .map(TrackId::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// The key two requests share when they would get the same answer.
    pub fn key(&self) -> RequestKey {
        match self {
            Self::AlbumTracks(album) => RequestKey::AlbumTracks(album.clone()),
            Self::Tracks(ids) => RequestKey::Tracks(ids.clone()),
            _ => RequestKey::Search(self.endpoint(), text::key(&self.query())),
        }
    }

    /// Asks `catalog`.
    pub(crate) async fn send(&self, catalog: &dyn Catalog) -> Result<Answer, Lookup> {
        Ok(match self {
            Self::Songs(query) => Answer::Candidates(catalog.songs(query).await?),
            Self::Videos(query) => Answer::Candidates(catalog.videos(query).await?),
            Self::Albums(query) => Answer::Albums(catalog.albums(query).await?),
            Self::AlbumTracks(album) => Answer::Candidates(catalog.album_tracks(album).await?),
            Self::SoundCloud(query) => Answer::Candidates(catalog.soundcloud(query).await?),
            Self::Tracks(ids) => Answer::Tracks(catalog.tracks(ids).await?),
        })
    }
}

impl fmt::Display for Lookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Throttled { .. } => f.write_str("the catalog is refusing for now"),
            Self::Offline => f.write_str("the catalog cannot be reached"),
            Self::Failed => f.write_str("the catalog lookup failed"),
        }
    }
}

impl std::error::Error for Lookup {}
