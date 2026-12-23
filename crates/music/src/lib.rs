//! What every provider implements and the app reads: the `MusicApi`, `MusicProvider` and
//! `Player` contracts, the models they hand over, and what more than one provider needs, such
//! as kept tracks, covers and links. Each provider is a crate of its own on top of this
//! one, so `state` and `views` depend on the contract and never on a provider.

pub mod ai_lists;
pub mod calendar;
pub mod connect;
pub mod cover;
pub mod credentials;
pub mod escape;
mod evidence;
pub use evidence::{AudioEvidence, EncodedAudio, MOST_ENCODED};
pub mod features;
pub mod import;
mod item_id;
pub mod link;
pub mod linked;
pub mod lyrics_wire;
mod models;
pub mod musicbrainz;
pub mod order;
pub mod outside;
pub mod pace;
pub mod playlist_file;
pub mod potoken;
pub mod progress;
mod redact;
pub mod retired;
pub mod smart;
pub mod sync;
pub mod text;
pub mod tls;
pub use item_id::ItemId;
mod track_id;
pub use track_id::{OutsideSong, TrackId, soundcloud_track};
pub mod trouble;
pub mod vault;
pub mod version;
pub mod watch;
pub use version::Version;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use async_trait::async_trait;
use jiff::fmt::temporal::DateTimeParser;

pub use calendar::ReleaseDate;
pub use features::{Feature, Features};
pub use models::SearchPart;
pub use models::{
    Album, AlbumCatalogue, AlbumDetail, Arrival, Artist, ArtistCatalogue, ArtistProfile, ArtistRef,
    Comment, ContentKind, Contributor, CoverOrigin, CoverSize, Credit, CreditSection, Fan, Fans,
    Featured, Filed, Found, Genre, GenreDetail, GenreItem, GenreSection, HomeFeed,
    ImportedPlaylist, Lyrics, LyricsHit, LyricsLane, LyricsLine, LyricsQuery, LyricsWord, Meta,
    MusicBrainzRelease, OutlineEntry, PinOutcome, PinTarget, PinTargetKind, Playlist,
    PlaylistDetail, PlaylistFolder, ReleaseType, RomanizedText, SavedArtist, ScanDepth, ScanReport,
    SectionLink, SkipSegment, SongNotes, Track, TrackKey, TrackMeta, TrackTags, UpcomingRelease,
    UserDetail, UserProfile, Voice, WritingSystem, share_text,
};
pub use redact::redact;
pub use smart::{
    Condition, FieldKind, Operand, OperandShape, Operator, Problem, Rule, RuleGroup, RuleProblem,
    RuleVocabulary, SmartPlaylist, SmartPlaylistUpdate, SmartRules, field_kind, parse_number,
};
pub use sound::audio::Meter;
pub use sound::equalizer::{self, Equalizer};
pub use sound::output::{self, Server as SoundServer, missing_bridge};
pub use sound::spectrum::{Analyzer, Level, Listening, Spectrum, Watch};

pub const LOCAL_TRACK_PREFIX: &str = "local:";
pub const LOCAL_ALBUM_PREFIX: &str = "local-album:";
pub const LOCAL_ARTIST_PREFIX: &str = "local-artist:";
pub const LOCAL_PLAYLIST_PREFIX: &str = "local-playlist:";
/// Browse categories derived from the genre tags of local files.
pub const LOCAL_GENRE_PREFIX: &str = "local-genre:";
/// What the track id of an internet radio station starts with, ahead of the address its stream
/// plays from. The address is the whole of the rest, so a queued station plays without asking
/// anyone where it lives.
pub const STATION_PREFIX: &str = "station:";
/// What the track id of a song of an outside service's catalog starts with, ahead of the
/// service's kind, a colon and the service's own id for the song.
pub const OUTSIDE_TRACK_PREFIX: &str = "outside:";
/// The service key used by Musicat playlist rows and the guest playback route.
pub const SOUNDCLOUD: &str = "soundcloud";
/// The service key of a YouTube video in Musicat playlist rows and outside song ids.
pub const YOUTUBE: &str = "youtube";

/// The most recommendations a provider hands one list of an album or artist page, so a
/// rail never asks for or draws more than this many releases or artists.
pub const SUGGESTIONS: usize = 10;
/// The slug of the Musicat account signed in through the system browser. Only
/// [`MusicProvider::is_musicat_account`] reads it, so no caller compares slugs.
pub const MUSICAT_ACCOUNT: &str = "musicat-account";

/// The duration tolerance for recognizing the same recording across releases.
const SAME_SONG: Duration = Duration::from_secs(5);

pub fn distinct_covers<'a>(
    tracks: impl IntoIterator<Item = &'a Track>,
    wanted: usize,
) -> Vec<String> {
    distinct_cover_urls(
        tracks
            .into_iter()
            .filter_map(|track| track.cover.as_deref()),
        wanted,
    )
}

pub fn distinct_cover_urls<'a>(
    urls: impl IntoIterator<Item = &'a str>,
    wanted: usize,
) -> Vec<String> {
    let mut covers = Vec::with_capacity(wanted);
    for cover in urls {
        if covers.len() == wanted {
            break;
        }
        if !covers.iter().any(|kept| kept == cover) {
            covers.push(cover.to_owned());
        }
    }

    covers
}

/// Track membership and artwork candidates for a playlist already listed in the library.
pub struct PlaylistMembership {
    pub tracks: HashSet<TrackId>,
    pub covers: Vec<String>,
    pub revision: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Track,
    Album,
    Artist,
    Playlist,
}

/// What `MusicApi::report` tells the provider's server about the current track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    Playing,
    /// Still playing, repeated every few seconds so the server's playhead keeps moving between
    /// events. A server that moves the position on by itself ignores it.
    Progress,
    Paused,
    Stopped,
}

/// Why a stretch of playback began or ended, as `MusicApi::streamed` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The listener started it, or stopped it before the track ran out.
    Listener,
    /// The track before it played to its end, or this one did.
    Finished,
    /// The listener moved on to another track.
    Skipped,
}

/// One track playing from the moment it started until playback left it. A pause or a seek in the
/// middle stays inside the same stream.
#[derive(Clone, Debug)]
pub struct Stream {
    pub track_id: String,
    /// The collection the track was queued from, when the device network has a name for it.
    pub context: Option<connect::Collection>,
    pub started: SystemTime,
    pub ended: SystemTime,
    /// How long it actually played. Pauses and the distance a seek jumped are not counted.
    pub played: Duration,
    pub began: Cause,
    pub stopped: Cause,
    pub shuffle: bool,
}

#[async_trait]
pub trait MusicApi: Send + Sync {
    /// Diagnostics and reconciled moves from the last local scan, empty for streaming sources.
    fn scan_report(&self) -> ScanReport {
        ScanReport::default()
    }
    fn alive(&self) -> bool {
        true
    }

    /// The provider's device network, for a provider that has one. Spotify Connect is the
    /// only one so far.
    fn connect(&self) -> Option<Arc<connect::Connect>> {
        None
    }

    /// Issues a single-use code that signs the device asking for `pairing` in as this account,
    /// so the device needs no app of the provider's to pick it. Only a provider with a device
    /// network answers.
    async fn pairing_code(&self, _pairing: &connect::Pairing) -> Result<String> {
        anyhow::bail!("this provider cannot pair devices")
    }

    /// A cover url this provider handed out, at `size`. It is worked out from the url alone,
    /// so `None` means the provider cannot tell and the caller loads the album instead.
    fn cover_at(&self, _cover: &str, _size: CoverSize) -> Option<String> {
        None
    }

    /// The provider's original-resolution url for a cover it handed out, when the url alone
    /// names one. Only the explicit full-size cover view asks for this, so a provider that
    /// cannot name an original keeps showing the large cover.
    fn cover_original(&self, _cover: &str) -> Option<String> {
        None
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String>;

    async fn profile(&self) -> Result<UserProfile>;

    async fn user(&self, _user_id: &str) -> Result<UserDetail> {
        anyhow::bail!("user profiles are not supported")
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist>;

    /// The rest of an artist page, fetched once `artist` has put the overview up: the whole
    /// discography and the popular tracks that only the discography can rank. `known` is the
    /// top tracks already on the page, so the provider can rank around them. A provider whose
    /// `artist` already answers with everything leaves the default, which is nothing more to
    /// fetch.
    async fn artist_catalogue(
        &self,
        _artist_id: &str,
        _known: &[Track],
    ) -> Result<ArtistCatalogue> {
        Ok(ArtistCatalogue::default())
    }

    /// Optionally publishes a usable part of the catalogue before the full result.
    async fn artist_catalogue_with_preview(
        &self,
        id: &str,
        known: &[Track],
        _preview: tokio::sync::mpsc::Sender<ArtistCatalogue>,
    ) -> Result<ArtistCatalogue> {
        self.artist_catalogue(id, known).await
    }

    /// The artist's songs for playback, with popular tracks first when available.
    /// Providers extend the overview's tracks with their ranked catalogue or release order.
    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        Ok(self.artist(artist_id).await?.top_tracks)
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile>;
    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>>;

    /// The tracks the user starred. On a `Shape::Saved` provider this is the whole songs
    /// library; on a `Shape::Catalog` one it only feeds the hearts and the favorites filter.
    async fn saved_tracks(&self) -> Result<Vec<Track>>;

    /// The favorites a page at a time, for a library page that shows its first rows while the
    /// rest arrive. A provider that lists in one go leaves the default, which is one page.
    async fn saved_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(whole(self.saved_tracks().await?))
    }

    /// Opens both saved lists together when the provider can read them in one pass.
    async fn saved_collection_paged(&self) -> Option<SavedCollectionPages> {
        None
    }

    /// Every track the provider has. Only a `Shape::Catalog` provider answers.
    async fn all_tracks(&self) -> Result<Vec<Track>> {
        Ok(Vec::new())
    }

    async fn all_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(whole(self.all_tracks().await?))
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()>;

    async fn track(&self, track_id: &str) -> Result<Track>;

    /// Everyone the provider credits on a track: performers, writers, producers and engineers,
    /// then the labels it names as sources. Only the song page asks. A provider that knows
    /// nobody beyond the track's artists answers an empty list, and the page credits the artists
    /// by itself.
    async fn credits(&self, track_id: &str) -> Result<Vec<Credit>>;

    /// Resolves a group of track IDs, omitting unavailable rows.
    async fn tracks_by_id(&self, ids: &[String]) -> Result<HashMap<String, Track>> {
        use futures::StreamExt as _;
        Ok(futures::stream::iter(ids.to_vec())
            .map(|id| async move {
                let track = self.track(&id).await.ok()?;
                track.has_id(&id).then_some((id, track))
            })
            .buffer_unordered(8)
            .filter_map(std::future::ready)
            .collect()
            .await)
    }

    /// Tells the provider's own server whether a track is playing and where it is. It is sent on
    /// every start, pause, seek and stop, and as `Report::Progress` every few seconds while the
    /// track plays, and never counts as a listen. A provider that keeps no
    /// listening record keeps the default and makes no request.
    async fn report(&self, _track_id: &str, _report: Report, _position: Duration) -> Result<()> {
        Ok(())
    }

    /// Records a finished listen that started at `at` on the provider's own server. It is sent
    /// at the same moment and under the same rules as a scrobble. A provider that keeps no
    /// listening record keeps the default and makes no request.
    async fn played(&self, _track_id: &str, _at: SystemTime) -> Result<()> {
        Ok(())
    }

    /// Tells the provider a track has started playing, so the play counts on the provider's
    /// own side. `playlist_id` names the playlist it came from, when there is one. A provider
    /// that keeps no history keeps the default and makes no request.
    async fn report_play(&self, _track_id: &str, _playlist_id: Option<&str>) -> Result<()> {
        Ok(())
    }

    /// Hands over one finished stretch of playback, for a provider that counts plays from what
    /// its own players say they streamed. It is sent once for every track the engine leaves,
    /// however short. A provider that counts plays some other way keeps the default.
    async fn streamed(&self, _stream: Stream) -> Result<()> {
        Ok(())
    }

    /// The tracks the account has recently played, newest first, across every device. A provider
    /// that keeps no cross-device history keeps the default and answers with nothing.
    async fn recently_played(&self) -> Result<Vec<Track>> {
        Ok(Vec::new())
    }

    async fn playlists(&self) -> Result<Vec<Playlist>>;

    /// Refreshes named playlists independently, leaving failed snapshots out of the result.
    async fn playlist_snapshots(&self, _ids: Vec<String>) -> Option<Vec<Playlist>> {
        None
    }

    async fn create_playlist(&self, name: &str) -> Result<String>;
    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()>;
    async fn delete_playlist(&self, playlist_id: &str) -> Result<()>;
    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()>;
    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()>;

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()>;

    /// Whether a playlist may hold the same track more than once. One that holds each track once
    /// keeps a repeated track at its first place.
    fn playlist_repeats(&self) -> bool {
        true
    }

    /// Adds tracks to the end of a playlist in order, and a track named twice goes in twice. A
    /// provider that takes many at once does it in one write. The default adds them one by one
    /// and stops at the first that fails, leaving the ones before it in and attaching them as
    /// [`PartialAddition`].
    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        PartialAddition::write_chunks(track_ids, 1, |chunk| {
            self.add_track_to_playlist(playlist_id, &chunk[0])
        })
        .await
    }
    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()>;

    /// Removes tracks from a playlist, every copy of a named track going with it. A provider
    /// that takes many at once does it in one write. The default removes them one by one and
    /// stops at the first that fails, leaving the ones before it out.
    async fn remove_tracks_from_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<()> {
        for (removed, track_id) in track_ids.iter().enumerate() {
            if let Err(error) = self.remove_track_from_playlist(playlist_id, track_id).await {
                return Err(match removed {
                    0 => error,
                    _ => error.context(PartialRemoval(removed)),
                });
            }
        }
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>>;

    /// Every album the provider has. Only a `Shape::Catalog` provider answers.
    async fn all_albums(&self) -> Result<Vec<Album>> {
        Ok(Vec::new())
    }

    async fn saved_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(whole(self.saved_albums().await?))
    }

    async fn all_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(whole(self.all_albums().await?))
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()>;
    async fn saved_artists(&self) -> Result<Vec<SavedArtist>>;

    /// Every artist the provider has. Only a `Shape::Catalog` provider answers.
    async fn all_artists(&self) -> Result<Vec<SavedArtist>> {
        Ok(Vec::new())
    }

    async fn saved_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        Ok(whole(self.saved_artists().await?))
    }

    async fn all_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        Ok(whole(self.all_artists().await?))
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()>;
    async fn album(&self, album_id: &str) -> Result<AlbumDetail>;
    /// Reads album metadata for a song page when the provider can fetch it without the tracks.
    async fn song_album(&self, _album_id: &str) -> Result<Option<Album>> {
        Ok(None)
    }
    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>>;

    /// The rest of an album page, fetched once `album` has put the tracks up: the releases
    /// the provider lists as related, with more from the same artist first and similar
    /// artists' releases topping the rail up. `artist_id` is
    /// the page's artist when the album names one the app can follow. A provider whose
    /// `album` already answers with everything leaves the default, which is nothing more
    /// to fetch.
    async fn album_catalogue(
        &self,
        _album_id: &str,
        _artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        Ok(AlbumCatalogue::default())
    }
    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail>;

    /// Loads a playlist in full, optionally sending ordered track batches as they arrive.
    async fn playlist_with_preview(
        &self,
        playlist_id: &str,
        _preview: tokio::sync::mpsc::Sender<PlaylistPreview>,
    ) -> Result<PlaylistDetail> {
        self.playlist(playlist_id).await
    }

    async fn playlist_continuation(
        &self,
        _continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        anyhow::bail!("playlist pagination is not supported")
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>>;
    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>>;

    /// Reads artwork candidates in request order, with an independent result for each playlist.
    async fn playlist_cover_batch(
        &self,
        ids: &[String],
        wanted: usize,
    ) -> Vec<Result<Vec<String>>> {
        use futures::StreamExt as _;
        futures::stream::iter(ids.iter().cloned())
            .map(|id| async move { self.playlist_covers(&id, wanted).await })
            .buffered(4)
            .collect()
            .await
    }
    /// Reads membership in request order. Each request also specifies how many covers it needs.
    async fn playlist_memberships(
        &self,
        requests: &[(String, usize)],
    ) -> Vec<Result<PlaylistMembership>> {
        use futures::StreamExt as _;
        futures::stream::iter(requests.iter().cloned())
            .map(|(id, wanted)| async move {
                let tracks = self.playlist_tracks(&id).await?;
                let covers = distinct_covers(&tracks, wanted);
                Ok(PlaylistMembership {
                    tracks: tracks.into_iter().filter_map(|track| track.id).collect(),
                    covers,
                    revision: None,
                })
            })
            .buffered(4)
            .collect()
            .await
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>>;

    async fn search_albums(&self, _query: &str) -> Result<Vec<Album>> {
        Ok(Vec::new())
    }

    async fn search_playlists(&self, _query: &str) -> Result<Vec<Playlist>> {
        Ok(Vec::new())
    }

    /// The artists the provider finds for `query`, best match first. A provider without an
    /// artist search keeps the default of none, and search then names only the artists behind
    /// the songs and albums it found.
    async fn search_artists(&self, _query: &str) -> Result<Vec<SavedArtist>> {
        Ok(Vec::new())
    }

    /// Songs, albums, playlists and artists for `query`, which is what the search page and the
    /// command line show. The default runs the four searches at once. A provider that can
    /// answer every kind in one request overrides it, so a query costs one round trip.
    async fn search_all(&self, query: &str) -> Found {
        let (tracks, albums, playlists, artists) = futures::join!(
            self.search(query),
            self.search_albums(query),
            self.search_playlists(query),
            self.search_artists(query),
        );
        Found {
            tracks,
            albums,
            playlists,
            artists,
        }
    }

    /// Optionally delivers successful categories while the combined search is in flight.
    async fn search_with_preview(
        &self,
        query: &str,
        _preview: tokio::sync::mpsc::Sender<SearchPart>,
    ) -> Found {
        self.search_all(query).await
    }

    async fn home(&self) -> Result<HomeFeed> {
        Ok(HomeFeed::default())
    }

    /// The home feed as it fills, so a page draws its first shelves before its last have
    /// arrived. Defaults to `home` delivered at once, so a provider that has the feed in one go
    /// writes nothing.
    async fn home_paged(&self) -> Result<Feed> {
        Ok(at_once(self.home().await?))
    }

    async fn name_home_playlists(&self, sections: Vec<GenreSection>) -> Vec<GenreSection> {
        sections
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        Ok(Vec::new())
    }

    async fn genre(&self, _genre_id: &str) -> Result<GenreDetail> {
        Ok(GenreDetail::default())
    }

    /// Reads a category, optionally delivering its first ready shelves before the rest.
    async fn genre_with_preview(
        &self,
        id: &str,
        _title: Option<&str>,
        _preview: tokio::sync::mpsc::Sender<GenreDetail>,
    ) -> Result<GenreDetail> {
        self.genre(id).await
    }

    /// A picture for a genre that `genres` listed without one, found with as few requests as
    /// the provider allows. Defaults to none, for a provider whose genres come with covers.
    async fn genre_cover(&self, _genre_id: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

/// How a streamed lyrics lookup ended: the batch a single source returns at the end, and
/// whether the source said its whole answer was a saved one due to be asked again.
#[derive(Debug, Default)]
pub struct Streamed {
    pub hits: Vec<LyricsHit>,
    pub stale: bool,
}

#[async_trait]
pub trait LyricsProvider: Send + Sync {
    fn name(&self) -> &'static str;
    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>>;

    /// A worker can give a source its deadline so it can return partial results before
    /// cancellation. Single-request sources need no special handling.
    async fn search_until(
        &self,
        query: &LyricsQuery,
        _deadline: tokio::time::Instant,
    ) -> Result<Vec<LyricsHit>> {
        self.search(query).await
    }

    /// Forward upstream answers as they arrive. Single sources return their one batch at the end.
    async fn search_stream(
        &self,
        query: &LyricsQuery,
        _replies: tokio::sync::mpsc::UnboundedSender<(&'static str, Vec<LyricsHit>)>,
    ) -> Result<Streamed> {
        Ok(Streamed {
            hits: self.search(query).await?,
            stale: false,
        })
    }

    /// [`search_stream`](Self::search_stream) for a source that can check a held complete
    /// lookup, `prior`, instead of fetching it again, and that returns the revision of a whole
    /// fresh answer for the next lookup. A held revision that is still current is replayed as
    /// a complete lookup through the same `replies`. Defaults to an ordinary stream that keeps
    /// no revision.
    async fn revalidate(
        &self,
        query: &LyricsQuery,
        replies: tokio::sync::mpsc::UnboundedSender<(&'static str, Vec<LyricsHit>)>,
        _prior: Option<lyrics_wire::Revision>,
    ) -> Result<(Streamed, Option<lyrics_wire::Revision>)> {
        Ok((self.search_stream(query, replies).await?, None))
    }

    /// One background request for `query`, without retries or fallback to discovery.
    /// The caller cancels by dropping the future and checks permission before calling. Defaults
    /// to an error without any network request, for a source that keeps no revisions.
    async fn background(
        &self,
        _query: &LyricsQuery,
        _request: lyrics_wire::BackgroundRequest,
    ) -> Result<lyrics_wire::Background> {
        anyhow::bail!("lyrics source has no background check")
    }

    /// Read approved snapshots for a public asset. The player matches encoded bytes locally.
    async fn approvals(
        &self,
        _request: lyrics_wire::ApprovalRequest,
    ) -> Result<Vec<lyrics_wire::Approval>> {
        anyhow::bail!("lyrics source has no approved sheets")
    }

    /// On explicit Send only, give the relay a chance to see a cached candidate again.
    /// This best-effort read cannot change the chosen sheet or the report.
    async fn replay_for_report(
        &self,
        _prior: &lyrics_wire::Revision,
        _candidate: lyrics_wire::Candidate,
    ) {
    }

    /// Submit one report the listener chose to send. Only the guest lyrics service accepts
    /// reports. Other sources never receive a request.
    async fn report(&self, _report: &lyrics_wire::Report) -> Result<()> {
        anyhow::bail!("lyrics source does not accept reports")
    }

    /// Whether this source alone may be asked about `track`, because the track belongs to a
    /// service that decides itself where its title and artist may go. While any source says
    /// so, no other source is asked about the track and no other source's stored sheet is shown
    /// for it, whatever this one answers, even nothing or an error.
    fn sole(&self, _track: &TrackKey) -> bool {
        false
    }
}

/// What an engine is started with. `equalizer` is shared rather than copied: the engine keeps
/// reading it, so a change reaches the output without a restart.
#[derive(Clone, Debug)]
pub struct PlaybackConfig {
    pub tuning: Tuning,
    pub position_interval: Duration,
    pub gain: f32,
    pub equalizer: Equalizer,
    /// Shared like `equalizer`: every output the engine opens reports its loudest sample here.
    pub meter: Meter,
    /// Shared like `equalizer`: every output the engine opens lets it hear the music ahead of the
    /// equalizer while it is watched.
    pub analyzer: Analyzer,
    /// Where tracks are kept, the downloads and, while caching is on, the ones that played.
    pub vault: Option<Arc<vault::Vault>>,
}

/// The settings a running player can take without being rebuilt, through [`Player::retune`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tuning {
    pub normalisation: bool,
    /// Only Soloist reads this. Musicat's own engine joins whatever track the app lines up.
    pub gapless: bool,
    pub ask: Ask,
}

/// What a track is fetched at. The engine hands it to every fetch, so a change reaches the
/// next track fetched and leaves the ones already fetched as they are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    pub quality: Quality,
    pub transcode: Transcode,
}

/// How good a stream to ask a streaming service for. Each provider lists the levels it serves in
/// [`features::Qualities`], plays any other level as the nearest of those through
/// [`Quality::within`], and steps further down by itself when the account or the track has
/// nothing at that level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Quality {
    Low,
    Normal,
    High,
    /// A lossy stream above `High`, such as Opus at 320 kbps. Never lossless.
    VeryHigh,
    Lossless,
    /// The file as it was uploaded, in whatever format that was, which can be lossy. It ranks
    /// just below `HiRes` so the default level plays the upload on a service that offers it,
    /// while a listener who asked for `Lossless` is never handed an upload that may be lossy.
    Original,
    #[default]
    HiRes,
}

impl Quality {
    /// Every level, best first.
    pub const ALL: [Self; 7] = [
        Self::HiRes,
        Self::Original,
        Self::Lossless,
        Self::VeryHigh,
        Self::High,
        Self::Normal,
        Self::Low,
    ];

    /// The name settings store the level by.
    pub fn id(self) -> &'static str {
        match self {
            Self::HiRes => "hi-res",
            Self::Original => "original",
            Self::Lossless => "lossless",
            Self::VeryHigh => "very-high",
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|quality| quality.id() == id)
    }

    /// The level out of `offers` that stands in for this one: the best at or below it, or the
    /// lowest offered when every one is above it. It is this level itself when `offers` is
    /// empty.
    pub fn within(self, offers: &[Offer]) -> Self {
        let levels = || offers.iter().map(|offer| offer.quality);
        let below = levels().filter(|level| *level <= self).max();
        below.or_else(|| levels().min()).unwrap_or(self)
    }
}

/// One level a service serves and what it streams at that level, so the listener can choose by
/// what they will hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub quality: Quality,
    pub encoding: Encoding,
    /// The figures are the most a track comes at. Many come lower, such as an album that was
    /// never mastered in hi-res, or a plan that does not reach that far.
    pub up_to: bool,
}

/// What a stream or a file is encoded as: a lossless encoding with its bit depth, a lossy one
/// with its bit rate in kilobits a second, zero when nothing says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Encoding {
    /// FLAC at this bit depth and sample rate in hertz.
    Flac {
        depth: u8,
        rate: u32,
    },
    /// Apple Lossless at this bit depth.
    Alac {
        depth: u8,
    },
    /// Uncompressed, as in WAV or AIFF, at this bit depth.
    Pcm {
        depth: u8,
    },
    Aac {
        kbps: u32,
    },
    Vorbis {
        kbps: u32,
    },
    Mp3 {
        kbps: u32,
    },
    Opus {
        kbps: u32,
    },
    /// A codec Musicat has no name for.
    Other,
}

/// What an engine knows about one track, reported as `PlaybackEvent::Signal` as it starts
/// decoding it.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackSignal {
    /// How the provider encodes it, when it says.
    pub encoding: Option<Encoding>,
    /// The rate and channel count it decodes to, before Musicat resamples it to the device's.
    pub rate: u32,
    pub channels: u16,
    pub normalisation: Normalisation,
    /// Whether the engine plays it to the system's output by itself, as Soloist does. Nothing
    /// of Musicat's own sound path then touches it: no equalizer, no resampler, no chosen device.
    pub direct: bool,
}

/// What loudness normalisation does to a track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Normalisation {
    Off,
    /// A fixed gain in decibels, zero when nothing says how loud the track is.
    Gain(f32),
}

/// What a server that converts audio on request is asked to send. Only Subsonic honours it, and
/// the default leaves both choices to the server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transcode {
    pub codec: Option<Codec>,
    /// The highest bitrate to send, in kilobits per second.
    pub bitrate: Option<u32>,
}

impl Encoding {
    /// The bits per sample of a lossless encoding, which a lossy one has none of.
    pub fn depth(self) -> Option<u8> {
        match self {
            Self::Flac { depth, .. } | Self::Alac { depth } | Self::Pcm { depth } => Some(depth),
            _ => None,
        }
    }

    /// The bit rate of a lossy encoding in kilobits a second, `None` for one of zero, which
    /// says that nothing told it.
    pub fn kbps(self) -> Option<u32> {
        match self {
            Self::Aac { kbps }
            | Self::Vorbis { kbps }
            | Self::Mp3 { kbps }
            | Self::Opus { kbps } => (kbps > 0).then_some(kbps),
            _ => None,
        }
    }

    /// The codec's name as the command line prints it. `None` for one Musicat has no name for.
    pub fn codec(self) -> Option<&'static str> {
        Some(match self {
            Self::Flac { .. } => "flac",
            Self::Alac { .. } => "alac",
            Self::Pcm { .. } => "pcm",
            Self::Aac { .. } => "aac",
            Self::Vorbis { .. } => "vorbis",
            Self::Mp3 { .. } => "mp3",
            Self::Opus { .. } => "opus",
            Self::Other => return None,
        })
    }
}

impl Transcode {
    /// The bitrates offered as a ceiling, highest first.
    pub const BITRATES: [u32; 7] = [320, 256, 192, 160, 128, 96, 64];
}

/// A lossy format a streaming server can convert a track into before sending it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Mp3,
    Opus,
    Aac,
}

impl Codec {
    pub const ALL: [Self; 3] = [Self::Mp3, Self::Opus, Self::Aac];

    /// The name Subsonic servers know the format by, which is also how settings store it.
    pub fn id(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Aac => "aac",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|codec| codec.id() == id)
    }
}

/// Identifies one play request across the asynchronous engine and UI queues.
/// Replaying the same recording gets a new request, including on a gapless handoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlayRequest(u64);

impl PlayRequest {
    pub fn fresh() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What an engine reports back. `Playing` and `Seeked` mean audio from `at` is reaching the
/// output, not that a decoder is ready, so whatever follows the sound can start on them.
#[derive(Clone, Debug, PartialEq)]
pub enum PlaybackEvent {
    Loading {
        id: Option<TrackId>,
        request: PlayRequest,
        at: Duration,
    },
    Playing {
        id: Option<TrackId>,
        request: PlayRequest,
        at: Duration,
    },
    Paused {
        id: Option<TrackId>,
        request: PlayRequest,
        at: Duration,
    },
    /// A progress report from the decoder. It runs ahead of what is audible by whatever the
    /// output has queued, and none arrive while the engine is busy with a seek.
    Position {
        id: Option<TrackId>,
        request: PlayRequest,
        at: Duration,
    },
    /// Audio from the new position has reached the output after a seek.
    Seeked {
        id: Option<TrackId>,
        request: PlayRequest,
        at: Duration,
    },
    Length {
        id: Option<TrackId>,
        duration: Duration,
    },
    /// The whole of the current track has arrived, so fetching the next one takes nothing from
    /// it. Engines that cannot tell never send this.
    Downloaded {
        id: Option<TrackId>,
    },
    Ended {
        id: Option<TrackId>,
        request: PlayRequest,
    },
    /// The engine went back from `id` to the track before it, as another app of the service
    /// asked. That track already plays, and the queue steps back to it.
    SteppedBack {
        id: Option<TrackId>,
    },
    /// Track `id` could not be loaded. `timed_out` says the host it came from never answered in
    /// time, so the listener can be pointed at their connection rather than at the track.
    Unavailable {
        id: Option<TrackId>,
        request: PlayRequest,
        timed_out: bool,
    },
    /// The provider turned the load down for now, as it does under a rate limit, so the same
    /// track may play after a wait.
    Throttled {
        id: Option<TrackId>,
    },
    /// Another app of the service asked this engine for `command`, which the app carries out
    /// as it does a command that reaches it over Connect. A start names the track the engine
    /// already plays, which it keeps playing once the queue loads it.
    Commanded(connect::Command),
    Gated,
    /// The account's plan streams no full tracks, so no track of this provider will load until
    /// the account changes. `upgrade` is the provider's page for a plan that does.
    Unsubscribed {
        upgrade: &'static str,
    },
    /// The provider refuses the network the app connects from, so no track will load until the
    /// network changes.
    Blocked,
    /// The audio output was lost or changed, so the engine is gone. `heard` is the track being
    /// heard and how far into it the output had played, when the engine knew. A restart resumes
    /// there rather than where a clock that kept running during the switch would say.
    OutputChanged {
        heard: Option<(TrackId, Duration)>,
    },
    /// What the engine knows about the sound of track `id`, sent as it starts decoding it, and
    /// again when a load takes over a decoder already open rather than opening one. A track
    /// queued behind the current one reports before it is heard.
    Signal {
        id: TrackId,
        track: TrackSignal,
    },
}

impl PlaybackEvent {
    pub fn id(&self) -> Option<&TrackId> {
        match self {
            Self::Loading { id, .. }
            | Self::Playing { id, .. }
            | Self::Paused { id, .. }
            | Self::Position { id, .. }
            | Self::Seeked { id, .. }
            | Self::Length { id, .. }
            | Self::Downloaded { id }
            | Self::Ended { id, .. }
            | Self::SteppedBack { id }
            | Self::Unavailable { id, .. }
            | Self::Throttled { id } => id.as_ref(),
            Self::Signal { id, .. } => Some(id),
            _ => None,
        }
    }
}

/// Transport control of one engine. Loads return a request id immediately. The outcome arrives as a
/// `PlaybackEvent`.
pub trait Player: Send + Sync {
    /// Fetches a track and plays it from `at`. A `seamless` load is a queue segue: a gapless
    /// engine keeps what it has queued so the join has no gap, any other load drops it.
    fn load(&self, track_id: &TrackId, at: Duration, seamless: bool) -> Result<PlayRequest>;

    /// Fetches a track and leaves it paused at `at`, ready for `play`.
    fn load_paused_at(&self, track_id: &TrackId, at: Duration) -> Result<PlayRequest>;

    /// Fetches a track ahead of time so a later `load` starts at once. `segue` marks the next
    /// queue item, which a gapless engine may already line up behind the current one.
    fn preload(&self, track_id: &TrackId, segue: bool) -> Result<()>;

    /// Takes back what `preload` lined up behind the current track, as when a change of repeat
    /// altered what follows it. An engine that cannot is left as it is.
    fn unline(&self) {}

    /// Drops whatever `preload` fetched or is still fetching, along with the track lined up
    /// behind the current one, so nothing more of it downloads. The current track plays on. An
    /// engine that fetches nothing ahead is left as it is.
    fn unfetch(&self) {}

    /// Names the collection the next `load` or `load_paused_at` plays inside, given only while
    /// the queue follows that collection's own order. An engine whose service shows its queue
    /// to the account's other devices plays the track there so they see what comes next.
    fn within(&self, _collection: Option<&connect::Collection>) {}

    /// Names the provider's songs the queue plays after the current track, in its own order, for
    /// an engine whose service shows them to the account's other apps. It comes ahead of every
    /// load and again whenever the queue changes, often with the same songs.
    fn lineup(&self, _upcoming: Vec<connect::QueuedTrack>) {}

    /// Tells the engine how the queue repeats, for an engine whose service shows that to the
    /// account's other apps. The queue still decides what plays.
    fn repeat(&self, _mode: connect::Repeat) {}
    fn play(&self);
    fn pause(&self);
    /// Drops the track and everything fetched for it, as stopping a radio station does. Play
    /// does nothing afterwards until another track is loaded.
    fn stop(&self) {
        self.pause();
    }

    /// Moves to `position`. While loading, the track starts there instead; while playing, a
    /// `Seeked` event follows once audio from there reaches the output.
    fn seek(&self, position: Duration);
    fn set_gain(&self, gain: f32);

    /// Applies changed settings to the running player. A change of `ask` reaches only what is
    /// fetched next, so the caller reloads the current track. A player that reads its settings
    /// only as it starts returns false, and the caller rebuilds it.
    fn retune(&self, _tuning: Tuning) -> bool {
        false
    }

    /// Whether the player sounds through a program of its own that stays on the device it opened
    /// when the system's default output moves. The caller rebuilds such a player to follow it.
    fn keeps_device(&self) -> bool {
        false
    }

    /// Whether the player sounds through a program of its own that takes the chosen output
    /// device only as it starts. The caller rebuilds such a player when that device comes or goes.
    fn takes_device_at_start(&self) -> bool {
        false
    }

    /// Whether a seek interrupts an older one still waiting on the network, so the caller sends
    /// each seek at once rather than holding it behind the one in flight.
    fn interrupts_seeks(&self) -> bool {
        false
    }

    fn spectrum(&self) -> Option<Spectrum> {
        None
    }

    /// What the track heard here right now is, for a lyrics report: `None` unless the sound
    /// being heard is `track_id` played under `request`, and the engine can name its encoded
    /// file. It reads no bytes and asks no network; hashing waits for
    /// [`AudioEvidence::version`].
    fn audio_evidence(&self, _track_id: &TrackId, _request: PlayRequest) -> Option<AudioEvidence> {
        None
    }

    /// Fetches all of a track into the downloads without playing it. The future answers once it
    /// is kept, or why it could not be. A player that cannot download says so at once.
    /// The caller may build the future outside Tokio and poll it on the I/O runtime.
    /// `progress` follows how much of it has arrived.
    fn download(
        &self,
        _track_id: &TrackId,
        _progress: Fraction,
    ) -> futures::future::BoxFuture<'static, Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("this player cannot download")) })
    }

    /// Whether a track has been downloaded.
    fn downloaded(&self, _track_id: &TrackId) -> bool {
        false
    }

    /// What checks and removes this player's downloads away from the thread that asked, for a
    /// release pass that works through many tracks at once. `None` for a player that keeps none.
    fn releases(&self) -> Option<Arc<dyn Releases>> {
        None
    }

    /// Whether a track plays with no network, which a download can, and a whole cached copy for
    /// a provider that plays those offline. While the vault is
    /// still unlocking, a player whose downloads play offline answers yes for every track, since
    /// it cannot tell yet which are downloaded, so the caller checks its own list then.
    fn plays_offline(&self, track_id: &TrackId) -> bool {
        self.downloaded(track_id)
    }

    /// Removes the download of a track.
    fn discard(&self, _track_id: &TrackId) {}

    /// Removes the download of a track the provider no longer serves, with its cached copies,
    /// rather than keeping it to play offline as [`discard`](Self::discard) may.
    fn revoke(&self, track_id: &TrackId) {
        self.discard(track_id);
    }

    /// Rewrites the downloads `track_ids` that are still sealed as plain files, for a player
    /// that keeps plain downloads. The future answers once every one is done. A track already
    /// plain, or not downloaded, costs a lookup.
    fn unseal(&self, _track_ids: Vec<TrackId>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Checks and removes the downloads of one player on a blocking thread, as
/// [`Player::releases`] hands it out. It answers for the settings the player had when it was
/// handed out.
pub trait Releases: Send + Sync {
    /// Whether the download of a track is still on disk. It fails while that cannot be told,
    /// such as while the vault is locked or the track is downloading, and only a verified
    /// absence may retire a durable release.
    fn present(&self, track_id: &TrackId) -> Result<bool>;

    /// Removes the download of a track, as [`Player::discard`] does.
    fn discard(&self, track_id: &TrackId);
}

#[async_trait]
pub trait PlaybackEvents: Send {
    async fn next(&mut self) -> Option<PlaybackEvent>;
}

/// How far a download has got, from 0 to 1, shared between the player that fetches it and the
/// app that shows it. It reads `None` until the player can tell.
#[derive(Clone, Debug)]
pub struct Fraction(Arc<std::sync::atomic::AtomicU32>);

impl Default for Fraction {
    fn default() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU32::new(
            f32::NAN.to_bits(),
        )))
    }
}

impl Fraction {
    pub fn get(&self) -> Option<f32> {
        let value = f32::from_bits(self.0.load(std::sync::atomic::Ordering::Relaxed));
        (!value.is_nan()).then_some(value)
    }

    pub fn set(&self, value: f32) {
        self.0.store(
            value.clamp(0.0, 1.0).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Builds a provider's player from the app's playback settings. The app builds a fresh one when
/// the session changes, when the output device changes, and when a setting reaches a player that
/// cannot take it while running.
pub trait PlaybackFactory: Send + Sync {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>);

    /// The stream levels the next engine serves, when they differ from the ones the provider
    /// signed in with. A provider with a second way to play answers here, since which one is in
    /// use can change while the account stays signed in.
    fn qualities(&self) -> Option<&'static [Offer]> {
        None
    }

    /// Whether the next engine can download, on top of what the provider signed in with. A
    /// provider with a second way to play that keeps no downloads answers no while it is in use.
    fn downloads(&self) -> bool {
        true
    }
}

/// What a provider's library is made of. It decides which `MusicApi` methods fill the library
/// pages and whether a favorites filter is offered on them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Shape {
    /// The library is what the user starred, read through the `saved_*` methods.
    Saved,
    /// The library is a catalog read through the `all_*` methods, with the `saved_*` set drawn
    /// on top as hearts and a filter.
    Catalog(Catalog),
}

impl Shape {
    pub fn is_catalog(self) -> bool {
        matches!(self, Self::Catalog(_))
    }

    /// Whether the listener can put things into the library and take them out, apart from
    /// favoriting them.
    pub fn editable(self) -> bool {
        self == Self::Catalog(Catalog::Editable)
    }
}

/// A collection a radio can be started from, the way a track seeds one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RadioSeed {
    Album,
    Playlist,
    Artist,
}

/// Whether the listener can change what a catalog holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Catalog {
    /// Everything the provider has, which changes only with the files behind it, as with local
    /// files and a self-hosted server.
    Fixed,
    /// A set the listener picked out of a bigger catalog, which tracks and albums are put into
    /// and taken out of through [`features::EditableLibrary`], as on Apple Music. A favorite is a mark on a
    /// library item, so taking an item out of the library takes its favorite with it.
    Editable,
}

pub struct ProviderSession {
    pub profile: UserProfile,
    pub api: Arc<dyn MusicApi>,
    pub playback: Arc<dyn PlaybackFactory>,
    pub shape: Shape,
    pub authenticated: bool,
    /// What the provider can do beyond listing and playing, fixed for the session's lifetime.
    pub features: Features,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignIn {
    Default,
    Anonymous,
    Secret,
    Path(Vec<PathBuf>),
    Credentials {
        server: String,
        username: String,
        password: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInProblem {
    Premium,
    /// Apple Music says the signed-in Apple ID has no active subscription.
    Subscription,
    Region,
    Credentials,
    /// The server did not accept the username and password typed for a new sign-in.
    Password,
    Network,
    /// The provider refuses the network the app connects from, as Google does for some VPN
    /// servers. Another network gets through.
    Blocked,
    Cancelled,
    Refused,
    /// The cookies handed over for a cookie sign-in are not those of a signed-in account.
    Cookies,
}

/// A provider refusing for now because too much was asked of it too quickly. Whoever asked can
/// try again later, and finds this in the error's chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttled;

impl std::fmt::Display for Throttled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the provider is refusing for now")
    }
}

impl std::error::Error for Throttled {}

/// A provider answering that what was asked for is not there for this account: deleted, or no
/// longer shared with it. Unlike a failure to reach the provider, asking again finds nothing, so
/// whoever finds this in the error's chain may drop what it kept of the thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gone;

impl Gone {
    /// Whether `error` is, or was caused by, a provider answering that the thing is gone.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the provider has no such item for this account")
    }
}

impl std::error::Error for Gone {}

/// Songs a provider confirmed before refusing the rest of a playlist addition.
#[derive(Debug)]
pub struct PartialAddition(pub Vec<TrackId>);

impl PartialAddition {
    /// Write ordered, nonempty batches of up to `size` songs. A failure leaves
    /// earlier batches in place and reports their IDs without retrying them.
    pub async fn write_chunks<'a, F: Future<Output = Result<()>>>(
        ids: &'a [String],
        size: usize,
        mut write: impl FnMut(&'a [String]) -> F,
    ) -> Result<()> {
        let mut added = 0;
        for chunk in ids.chunks(size) {
            if let Err(error) = write(chunk).await {
                if added == 0 {
                    return Err(error);
                }
                return Err(error.context(Self(ids[..added].iter().map(TrackId::from).collect())));
            }
            added += chunk.len();
        }
        Ok(())
    }
}

impl std::fmt::Display for PartialAddition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "added {} songs before the playlist write failed",
            self.0.len()
        )
    }
}

/// A write was sent but its result could not be confirmed. Check the playlist before retrying.
#[derive(Debug)]
pub struct UnconfirmedPlaylistWrite;

/// IDs sent in a single append whose response was lost. A sequential writer may
/// still have an unsent suffix, which must not supersede an earlier removal.
#[derive(Debug)]
pub struct UnconfirmedAddition(pub Vec<TrackId>);

impl UnconfirmedAddition {
    /// Distinguish an interrupted reply from connection setup and explicit HTTP failures.
    pub fn classify<'a>(
        error: anyhow::Error,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Error {
        if let Some(cause) = error.downcast_ref::<reqwest::Error>()
            && !cause.is_connect()
            && !cause.is_builder()
            && !cause.is_status()
        {
            return error
                .context(UnconfirmedPlaylistWrite)
                .context(Self(ids.into_iter().map(TrackId::from).collect()));
        }
        error
    }
}

impl std::fmt::Display for UnconfirmedAddition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot confirm the playlist addition")
    }
}

impl std::fmt::Display for UnconfirmedPlaylistWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot confirm the playlist write")
    }
}

/// How many leading track IDs a sequential playlist removal committed before failing.
#[derive(Clone, Copy, Debug)]
pub struct PartialRemoval(pub usize);

impl std::fmt::Display for PartialRemoval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "removed {} tracks before the playlist write failed",
            self.0
        )
    }
}

/// A provider refusing a write because what it acts on changed somewhere else since the listener
/// read it. Whoever finds this in the error's chain refreshes what is shown and tells the
/// listener rather than silently overwriting the newer version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conflict;

impl Conflict {
    /// Whether `error` is, or was caused by, a provider refusing a write against a stale revision.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the item changed somewhere else since it was read")
    }
}

impl std::error::Error for Conflict {}

/// A provider refusing a write as malformed or not allowed, such as a song it will not take
/// into a playlist. Sending the same write again is refused again, so whoever finds this in the
/// error's chain gives up on it rather than retrying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusedWrite;

impl RefusedWrite {
    /// Whether `error` is, or was caused by, a provider refusing a write as it stands.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl std::fmt::Display for RefusedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the provider refused the write as it stands")
    }
}

impl std::error::Error for RefusedWrite {}

/// A lyrics source that is still looking for a track's lyrics and expects to have an answer
/// later. Whoever asked finds this in the error's chain, and must not take it for a source that
/// found nothing: asking again later may find lyrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LyricsPending;

impl std::fmt::Display for LyricsPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the lyrics source is still looking")
    }
}

impl std::error::Error for LyricsPending {}

/// A provider refusing to stream full tracks because the account's plan does not include them.
/// Every other track fails the same way, so the engine reports it once and playback stops.
/// `upgrade` is the provider's page for a plan that does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsubscribed {
    pub upgrade: &'static str,
}

impl std::fmt::Display for Unsubscribed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the account's plan streams no full tracks")
    }
}

impl std::error::Error for Unsubscribed {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignInFailure(pub SignInProblem);

impl std::fmt::Display for SignInFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.0 {
            SignInProblem::Premium => "the account has no subscription",
            SignInProblem::Subscription => "the account has no active Apple Music subscription",
            SignInProblem::Region => "the account is out of its home region",
            SignInProblem::Credentials => "the stored credentials are no longer valid",
            SignInProblem::Password => "the server did not accept that username and password",
            SignInProblem::Network => "the provider could not be reached",
            SignInProblem::Blocked => "the provider refuses requests from this network",
            SignInProblem::Cancelled => "authorization was cancelled in the browser",
            SignInProblem::Refused => "the service refused the session",
            SignInProblem::Cookies => "the cookies are not those of a signed-in account",
        };
        write!(f, "{reason}")
    }
}

impl std::error::Error for SignInFailure {}

/// One account or profile a sign-in can go on as. The picked `id` comes back on the prompt's
/// input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountChoice {
    pub id: String,
    pub name: String,
    pub detail: Option<String>,
}

/// What the choices in a `SignInPrompt::Accounts` are, which decides how the picker asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKind {
    /// Separate accounts that one browser session is signed in to at once.
    Session,
    /// Profiles inside one account, such as the members of a family plan.
    Profile,
    /// Servers one account can use.
    Server,
    /// Libraries one server has.
    Library,
}

/// The accounts a sign-in asks the user to pick from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountChoices {
    pub kind: AccountKind,
    pub accounts: Vec<AccountChoice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInPrompt {
    Accounts(AccountChoices),
    Code {
        code: String,
        url: String,
    },
    Url(String),
    /// A page the provider's sign-in finishes on, which the app shows in a browser window. The
    /// provider notices the end of the sign-in itself, so nothing is handed back.
    Window(String),
    Secret,
}

pub type PromptSink = Arc<dyn Fn(SignInPrompt) + Send + Sync>;
pub type InputSource = tokio::sync::mpsc::UnboundedReceiver<String>;

/// One page of a listing that arrives in pieces. `total` is how long the whole listing will
/// be, on the pages of a provider that knows before the last one; a page that does not know
/// carries `None`, and the count so far stands in.
pub struct Page<T> {
    pub total: Option<usize>,
    pub items: Vec<T>,
}

/// A listing arriving a page at a time, in order. The channel closes after the last page, or
/// carries the error a page broke on, after which nothing more comes. Dropping it stops the
/// provider fetching.
pub type Pages<T> = tokio::sync::mpsc::Receiver<Result<Page<T>>>;

/// The next ordered rows of a playlist and its header.
pub struct PlaylistPreview {
    pub playlist: Playlist,
    pub tracks: Vec<Track>,
}

/// The independently delivered tracks and albums from a shared collection read.
pub struct SavedCollectionPages {
    pub tracks: Pages<Track>,
    pub albums: Pages<Album>,
}

/// The home feed arriving a lot at a time: every message is the whole feed so far, arranged
/// the way the provider wants it drawn, so each one can replace the last on the page. The
/// channel closes after the last lot, or carries the error one broke on, after which nothing
/// more comes. Dropping it stops the provider fetching.
pub type Feed = tokio::sync::mpsc::Receiver<Result<HomeFeed>>;

/// A home feed that arrived whole, as its one and only message.
pub fn at_once(feed: HomeFeed) -> Feed {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    // Room for one message was made above, so this never waits and never fails.
    sender.try_send(Ok(feed)).ok();
    receiver
}

/// A listing that arrived whole, as its one and only page. What a provider that lists in one
/// go answers the paged calls with.
pub fn whole<T: Send + 'static>(items: Vec<T>) -> Pages<T> {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let total = Some(items.len());
    // Room for one page was made above, so this never waits and never fails.
    sender.try_send(Ok(Page { total, items })).ok();
    receiver
}

/// A cookie sign-in the app runs in its own browser window. `url` opens first and `landing` scopes
/// URL-based cookie reads. The user is through once the cookies for `domain` carry one of the
/// `proof` names. The header those cookies make is what `SignInPrompt::Secret` then receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebSignIn {
    pub url: &'static str,
    pub landing: &'static str,
    pub domain: &'static str,
    pub proof: &'static [&'static str],
    /// A user agent the window presents instead of its default. Some providers' anti-bot
    /// checks reject an agent that does not match the engine behind it (a Firefox string on a
    /// WebKit window); the string must match what the backend's engine would say. Backends
    /// whose default is already engine-consistent may ignore it.
    pub agent: Option<&'static str>,
}

#[async_trait]
pub trait MusicProvider: Send + Sync {
    fn name(&self) -> &'static str;
    /// The slug this account goes by in settings, caches and downloads. A provider's further
    /// accounts carry a suffix after the provider's own slug.
    fn slug(&self) -> &'static str;

    /// The provider this account is one of, the same slug for each of its accounts. Only a
    /// provider that keeps several accounts tells it apart from [`MusicProvider::slug`].
    fn kind(&self) -> &'static str {
        self.slug()
    }

    /// Whether this is the Musicat account signed in through the system browser, the identity
    /// every run opens on.
    fn is_musicat_account(&self) -> bool {
        self.slug() == MUSICAT_ACCOUNT
    }

    /// Whether the user can keep more than one account of this provider, one per server, and
    /// switch between them.
    fn keeps_several(&self) -> bool {
        false
    }
    /// An empty account slot of the same provider under a slug no account uses yet, for adding
    /// another server. Only a provider that keeps several accounts makes one.
    fn spare(&self) -> Option<Arc<dyn MusicProvider>> {
        None
    }
    /// The further accounts of this provider that have a sign-in kept on disk, each as a provider
    /// of its own, oldest first. Only the provider's first account answers.
    fn siblings(&self) -> Vec<Arc<dyn MusicProvider>> {
        Vec::new()
    }

    /// A factory for the provider's playback engine that can work without sign-in and scan,
    /// so playback can start before the library has loaded. Only for a provider whose tracks
    /// are files.
    fn playback_factory(&self) -> Option<Arc<dyn PlaybackFactory>> {
        None
    }

    /// Tells when files change in the folders the library is read from, whether or not a scan
    /// of them has finished. Only a provider whose library is folders on disk answers.
    fn folder_watcher(&self) -> Option<Arc<dyn watch::FolderWatcher>> {
        None
    }

    /// The provider's public catalog, searched with no account and keeping nothing on disk, so
    /// it can be asked beside another provider's session. Only `search`, `share_url` and, for
    /// the page of an artist of one of its songs, `artist` are asked of it. Only a provider with
    /// a public catalog answers.
    fn catalog(&self) -> Option<Arc<dyn MusicApi>> {
        None
    }
    /// The engine that plays songs of the provider's public catalog with no account and keeps
    /// no sign-in, so they can play beside another provider's session. It knows the songs by the
    /// provider's own ids; [`outside::route`] puts it in front of outside songs. Only a provider
    /// that answers [`MusicProvider::catalog`] answers.
    fn catalog_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        None
    }
    /// Reads an arbitrary file on disk as a track, for a provider whose tracks are files. Used
    /// by file-association opens, which may point outside any scanned folder.
    fn track_from_path(&self, _path: &Path) -> Option<Track> {
        None
    }

    /// Music files directly inside the folder, in path order, or `None` when it's not a folder.
    fn files_from_folder(&self, _path: &Path) -> Option<Vec<PathBuf>> {
        None
    }

    /// Files named by the given playlist, in order, or `None` when it's not a playlist.
    fn files_from_playlist(&self, _path: &Path) -> Option<Vec<PathBuf>> {
        None
    }
    fn sign_in_options(&self) -> Vec<SignIn>;
    fn stored(&self) -> bool;
    /// Whether what is stored is an anonymous session rather than an account, so a caller
    /// can tell the two apart. A provider without an anonymous sign-in never says yes.
    fn stored_guest(&self) -> bool {
        false
    }
    /// A stable, opaque owner for per-song timing when the provider's visible profile
    /// can describe more than one channel. This never scopes downloads or sign-out.
    fn stored_timing_owner(&self) -> Option<String> {
        None
    }
    /// The id of the account whose sign-in is stored, the same id its profile carries once
    /// signed in, read from what is stored with no network, so what is kept per account can be
    /// found before the sign-in finishes or while it cannot. `None` when the provider cannot
    /// tell.
    fn stored_account(&self) -> Option<String> {
        None
    }
    /// Reads the saved owner for sign-out. An error must leave the credential in place.
    fn cleanup_owner(&self) -> Result<Option<String>> {
        Ok(self.stored_account())
    }
    /// Guard the saved credential while publishing a staged sign-out on a worker.
    fn publish_sign_out(
        &self,
        _owner: Option<&str>,
        _staged: &mut tempfile::TempPath,
        publish: Box<dyn FnOnce() -> Result<()> + '_>,
    ) -> Result<()> {
        publish()
    }
    /// Prevent late playback writes once cleanup is committed, before detaching any cache.
    fn fence_playback(&self, _until: std::sync::Weak<()>) {}
    /// The owner of playback opened in this run, for scoped sign-out cleanup when the
    /// keychain cannot answer. This does not establish that a credential is stored.
    fn playback_account(&self) -> Option<String> {
        None
    }
    /// A short name that tells this account apart from the provider's other accounts without
    /// giving away where its server is: the server's own name, or the username where the server
    /// has none. `None` while nothing is stored.
    fn account_name(&self) -> Option<String> {
        None
    }
    fn location(&self) -> Option<String> {
        None
    }
    /// The host to open a connection to when checking whether the network is back. `None`
    /// where the provider needs no network, which is what keeps a local library from ever
    /// looking for one.
    fn reach(&self) -> Option<String> {
        None
    }
    /// Makes an unauthenticated reachability check using the provider's transport.
    fn network_probe(&self) -> Option<futures::future::BoxFuture<'static, bool>> {
        let host = self.reach()?;
        Some(Box::pin(async move {
            tokio::net::TcpStream::connect((host.as_str(), 443))
                .await
                .is_ok()
        }))
    }
    /// Whether the artwork urls this provider hands out can be given to another service. A path
    /// on disk means nothing elsewhere, and a self-hosted url carries the credentials that fetch
    /// it, so the default is no.
    fn public_art(&self) -> bool {
        false
    }
    /// Whether the listener can heart a `kind` here: favorite a track, album or artist, or keep
    /// someone else's playlist in the library. A heart shows only where it does something.
    fn saves(&self, _kind: MediaKind) -> bool {
        true
    }
    /// A playback factory built from the stored sign-in alone, with no network, for a provider
    /// whose downloads play offline. The session starts it when the account cannot be reached,
    /// inside the app's tokio runtime.
    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        None
    }
    /// What `link` points at when it is one of this provider's own, on its website or in its
    /// app's scheme. It reads the text alone and fetches nothing, so a short link comes back as
    /// `Linked::Short` for the caller to follow and ask again.
    fn link(&self, _link: &str) -> Option<link::Linked> {
        None
    }
    async fn restore(&self) -> Result<Option<ProviderSession>>;
    /// Scans local folders under a reservation made before the worker was scheduled. `depth`
    /// says how much of the last scan to trust, and only a provider that scans files reads it.
    async fn scan(
        &self,
        paths: Vec<PathBuf>,
        _ticket: progress::Ticket,
        _depth: ScanDepth,
    ) -> Result<ProviderSession> {
        let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.sign_in(SignIn::Path(paths), Arc::new(|_| {}), receiver)
            .await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        prompt: PromptSink,
        input: InputSource,
    ) -> Result<ProviderSession>;
    fn abandon(&self) {}
    fn sign_out(&self);
    /// Signs out as [`Self::sign_out`] does, and answers an error when what is kept could not
    /// be removed, so it would sign back in on the next launch. Signing out again tries the
    /// removal again. A provider whose sign-out cannot fail keeps this default.
    fn try_sign_out(&self) -> Result<()> {
        self.sign_out();
        Ok(())
    }
    /// How to run `SignIn::Secret` in a browser window. `None` means the provider has no cookie
    /// sign-in, and the app offers no `Secret` option for it.
    fn web_sign_in(&self) -> Option<WebSignIn> {
        None
    }
    /// An account of this provider's service that can be connected beside the account the app
    /// runs on and read without ever being written. It is asked before any session exists, and
    /// the connection comes and goes while the session stays, so it is not a session feature.
    /// Only a provider with such an account answers.
    fn linked(&self) -> Option<Arc<dyn linked::LinkedLibrary>> {
        None
    }
}

/// Leniently convert an ISO8601 timestamp to unix epoch seconds. Accepts only
/// the date portion, date and time portions, or full date and time with offset.
pub fn iso_8601_to_epoch(value: Option<&str>) -> Option<i64> {
    let value = value?;
    let parser = DateTimeParser::new();
    let timestamp = parser
        .parse_timestamp(value)
        .or_else(|_| {
            parser
                .parse_datetime(value)
                .and_then(|datetime| jiff::tz::TimeZone::UTC.to_timestamp(datetime))
        })
        .or_else(|_| {
            parser
                .parse_date(value)
                .and_then(|date| jiff::tz::TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)))
        })
        .ok()?;
    Some(timestamp.as_second())
}

/// Keeps playable songs credited to the artist in their supplied order, collapsing repeat
/// ids and matching titles of similar duration across releases. Remaster labels do not
/// distinguish songs.
pub fn artist_songs(tracks: Vec<Track>, artist_id: &str) -> Vec<Track> {
    let mut kept: HashMap<String, Vec<Duration>> = HashMap::new();
    let mut ids = HashSet::new();
    tracks
        .into_iter()
        .filter(|track| {
            if !track.playable {
                return false;
            }
            let named = track
                .artist_refs
                .iter()
                .filter_map(|artist| artist.id.as_ref().map(ItemId::as_str));
            named.clone().next().is_none() || named.into_iter().any(|id| id == artist_id)
        })
        .filter(|track| {
            if let Some(id) = &track.id
                && !ids.insert(id.clone())
            {
                return false;
            }
            let lengths = kept.entry(song_title(&track.name)).or_default();
            let repeat = lengths.iter().any(|length| {
                !length.is_zero()
                    && !track.duration.is_zero()
                    && length.abs_diff(track.duration) <= SAME_SONG
            });
            if !repeat {
                lengths.push(track.duration);
            }
            !repeat
        })
        .collect()
}

/// A track title reduced to what tells songs apart: lowercase, without a remaster note in
/// brackets or after a dash, and with its spacing collapsed.
fn song_title(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut rest = match lower.rsplit_once(" - ") {
        Some((head, tail)) if remaster_note(tail) => head,
        _ => lower.as_str(),
    };
    let mut title = String::with_capacity(rest.len());
    while let Some(open) = rest.find(['(', '[']) {
        let close = match rest.as_bytes()[open] {
            b'(' => ')',
            _ => ']',
        };
        let Some(length) = rest[open..].find(close) else {
            break;
        };
        let end = open + length + 1;
        title.push_str(&rest[..open]);
        if !remaster_note(&rest[open + 1..end - 1]) {
            title.push_str(&rest[open..end]);
        }
        rest = &rest[end..];
    }
    title.push_str(rest);
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Recognizes remaster labels without discarding version names such as live or acoustic.
fn remaster_note(note: &str) -> bool {
    note.contains("remaster")
        && note.split_whitespace().all(|word| {
            matches!(
                word,
                "remaster" | "remastered" | "digitally" | "digital" | "version"
            ) || word.chars().all(|character| character.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_8601_to_epoch_parses_correctly() {
        // None and malformed input
        assert_eq!(iso_8601_to_epoch(None), None);
        assert_eq!(iso_8601_to_epoch(Some("")), None);
        assert_eq!(iso_8601_to_epoch(Some("malformed")), None);

        // Basic epoch format
        assert_eq!(iso_8601_to_epoch(Some("1970-01-01")), Some(0));
        assert_eq!(iso_8601_to_epoch(Some("1970-01-01T00:00:00")), Some(0));
        assert_eq!(iso_8601_to_epoch(Some("1970-01-01T00:00:00Z")), Some(0));
        assert_eq!(
            iso_8601_to_epoch(Some("1970-01-01T00:00:00+00:00")),
            Some(0)
        );

        // A specific date with/without time/offset
        let date = jiff::civil::date(2021, 3, 20);
        let midnight = jiff::tz::TimeZone::UTC
            .to_timestamp(date.at(0, 0, 0, 0))
            .unwrap()
            .as_second();
        let afternoon = jiff::tz::TimeZone::UTC
            .to_timestamp(date.at(13, 45, 7, 0))
            .unwrap()
            .as_second();
        assert_eq!(iso_8601_to_epoch(Some("2021-03-20")), Some(midnight));
        assert_eq!(
            iso_8601_to_epoch(Some("2021-03-20T13:45:07")),
            Some(afternoon)
        );
        assert_eq!(
            iso_8601_to_epoch(Some("2021-03-20T13:45:07.123456")),
            Some(afternoon)
        );
        assert_eq!(
            iso_8601_to_epoch(Some("2021-03-20T13:45:07Z")),
            Some(afternoon)
        );
        assert_eq!(
            iso_8601_to_epoch(Some("2021-03-20T13:45:07+00:00")),
            Some(afternoon)
        );
        assert_eq!(
            iso_8601_to_epoch(Some("2021-03-20T10:45:07-03:00")),
            Some(afternoon)
        );
    }

    #[tokio::test]
    async fn failed_playlist_add_reports_only_earlier_batches() {
        let ids: Vec<_> = (0..101).map(|i| i.to_string()).collect();
        for (size, fail_at) in [(1, 0), (1, 2), (100, 0), (100, 100)] {
            let mut written = Vec::new();
            let mut attempts = 0;
            let error = PartialAddition::write_chunks(&ids, size, |chunk| {
                attempts += 1;
                std::future::ready(if written.len() == fail_at {
                    Err(anyhow::Error::new(Gone))
                } else {
                    written.extend_from_slice(chunk);
                    Ok(())
                })
            })
            .await
            .unwrap_err();
            assert!(Gone::of(&error));
            assert_eq!(attempts, fail_at / size + 1);
            assert_eq!(written, ids[..fail_at]);
            let partial = error.downcast_ref::<PartialAddition>();
            if fail_at == 0 {
                assert!(partial.is_none());
            } else {
                assert_eq!(
                    partial.unwrap().0,
                    written.iter().map(TrackId::from).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn only_a_lossy_encoding_has_a_bit_rate_and_only_one_that_is_known() {
        for (encoding, kbps) in [
            (Encoding::Aac { kbps: 256 }, Some(256)),
            (Encoding::Vorbis { kbps: 160 }, Some(160)),
            (Encoding::Mp3 { kbps: 320 }, Some(320)),
            (Encoding::Opus { kbps: 128 }, Some(128)),
            (Encoding::Opus { kbps: 0 }, None),
            (
                Encoding::Flac {
                    depth: 16,
                    rate: 44_100,
                },
                None,
            ),
            (Encoding::Alac { depth: 24 }, None),
            (Encoding::Pcm { depth: 16 }, None),
            (Encoding::Other, None),
        ] {
            assert_eq!(encoding.kbps(), kbps, "{encoding:?}");
            // a figure belongs to one kind of encoding only
            assert!(
                encoding.kbps().is_none() || encoding.depth().is_none(),
                "{encoding:?}"
            );
        }
    }

    #[test]
    fn every_named_encoding_has_a_codec_name() {
        for (encoding, codec) in [
            (
                Encoding::Flac {
                    depth: 24,
                    rate: 96_000,
                },
                Some("flac"),
            ),
            (Encoding::Alac { depth: 16 }, Some("alac")),
            (Encoding::Pcm { depth: 16 }, Some("pcm")),
            (Encoding::Aac { kbps: 256 }, Some("aac")),
            (Encoding::Vorbis { kbps: 160 }, Some("vorbis")),
            (Encoding::Mp3 { kbps: 320 }, Some("mp3")),
            (Encoding::Opus { kbps: 128 }, Some("opus")),
            (Encoding::Other, None),
        ] {
            assert_eq!(encoding.codec(), codec, "{encoding:?}");
        }
    }
}
