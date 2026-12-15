//! Searches that find one recording in a streaming catalog, for matching songs brought in from
//! another service. Each row says what kind of upload it is, as the service itself labels it,
//! and whether it plays now, so a matcher can trust a label's own audio over a fan's upload and
//! never pick a row that does not play.

use anyhow::Result;
use async_trait::async_trait;

use crate::{Album, Track};

/// What kind of upload a catalog row is, as the service labels it. Read at the provider from
/// the service's own label, and never guessed from a title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UploadKind {
    /// The release's own audio, such as a YouTube Music song.
    OfficialAudio,
    /// The music video the artist's label published.
    OfficialVideo,
    /// Anything else: a fan's upload, a live cut, or a video the service gives no kind for.
    FanUpload,
}

/// One row a [`RecordingSearch`] found. `track.playable` says whether it plays now, and a row
/// that does not is kept rather than left out.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordingHit {
    pub track: Track,
    pub kind: UploadKind,
}

/// One upload an [`UploadSearch`] found. The track's title is the upload's own, so an artist
/// written into it stays there, and the account it went up under is kept apart in `uploader`.
/// The ISRC the uploader set, if any, is in `track.meta.isrc`.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadHit {
    /// The upload as the guest catalog lists it. Its artist is `credited` when the uploader
    /// named one, otherwise the uploader's account.
    pub track: Track,
    /// The name of the account the upload went up under.
    pub uploader: Option<String>,
    /// The artist the uploader credited in the upload's details, when they gave one.
    pub credited: Option<String>,
}

/// A streaming catalog's searches for one recording, kept apart by what they find: the label's
/// songs, videos of any kind, albums and an album's tracks. Every search answers in the
/// service's own order, best first. An empty answer means nothing was found, and a failure is
/// always an error, never an empty answer.
#[async_trait]
pub trait RecordingSearch: Send + Sync {
    /// Songs only, such as YouTube Music's songs filter.
    async fn songs(&self, query: &str) -> Result<Vec<RecordingHit>>;

    /// Videos only, official and otherwise, each with its kind.
    async fn videos(&self, query: &str) -> Result<Vec<RecordingHit>>;

    /// Albums for a text query.
    async fn albums(&self, query: &str) -> Result<Vec<Album>>;

    /// The tracks of the album with the provider's id `album_id`, in order, as the app would
    /// play them. A video the provider swaps for its song is listed as that song, and a row that
    /// stays a video is an [`UploadKind::OfficialVideo`], never a song.
    async fn album_tracks(&self, album_id: &str) -> Result<Vec<RecordingHit>>;

    /// The tracks with the provider's ids `ids`, each saying whether it still plays. An id the
    /// service no longer knows is left out.
    async fn tracks(&self, ids: &[&str]) -> Result<Vec<Track>>;
}

/// A public upload catalog's search, such as SoundCloud's, for one recording.
#[async_trait]
pub trait UploadSearch: Send + Sync {
    /// The service whose uploads this searches, as [`crate::TrackId::outside`] names it.
    fn service(&self) -> &'static str;

    /// Uploads for a text query, in the service's order, best first.
    async fn uploads(&self, query: &str) -> Result<Vec<UploadHit>>;

    /// The uploads with the service's own ids `ids`, each saying whether it still plays. An id
    /// the service no longer knows is left out.
    async fn uploads_by_id(&self, ids: &[&str]) -> Result<Vec<Track>>;
}

/// What an import's card shows of a list before anything is imported: its name, owner, cover
/// and stated length, read without its songs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListCard {
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    /// How many songs the service says the list holds, when it says.
    pub expected: Option<u32>,
    /// Whether the first page holds no song and points at no further page.
    pub empty: bool,
}

/// A catalog's card for a playlist, an album or one song, for the import dialog. Each answer
/// costs one request and never looks a song up, so a list of music videos costs no searches
/// to preview. A list or song the service does not have, or keeps private, fails with
/// [`crate::Gone`] in the error's chain.
#[async_trait]
pub trait ListCards: Send + Sync {
    /// The card of the playlist `id`, as the service's own id names it.
    async fn playlist_card(&self, id: &str) -> Result<ListCard>;

    /// The card of the album `id`.
    async fn album_card(&self, id: &str) -> Result<ListCard>;

    /// The card of the one song `id`, imported as a list of one.
    async fn song_card(&self, id: &str) -> Result<ListCard>;
}
