//! The Musicat account as a signed-in session: its playlists, kept by the self-hosted Musicat
//! API, with its saved songs, albums and artists in [`library`]. Everything else, such as
//! search, home, albums, artists and playback, uses anonymous guest catalogues.
//!
//! A playlist is an ordered list of songs of other services, every one named by its service and
//! that service's own id, with the text the listener saw when adding it, and holding each song
//! once. A YouTube Music song is a song of the catalogue by its own id and a SoundCloud song an
//! outside song of that service. Each plays through its own guest engine.
//! Every write sends back each song it does not change as it was. A write replaces the whole
//! list against the revision it was read at, so a change made elsewhere in between is refused
//! rather than overwritten.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use music::features::{
    ArtistReleases, CollectionRadio, DownloadGap, Downloads, GuestCatalog, HistorySync, Keeps,
    ManagedPlaylistCovers, NewReleases, OutsideInPlaylists, Placed, Placement, PlaybackSync,
    PlaylistManagement, PlaylistOrder, PlaylistPatch, Radio, ReleasePages, ServerShares,
    SongDetails, SongFavorites, TrackClassification,
};
use music::import::Stopped;
use music::linked::{LinkedLibrary, NotConnected};
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, ArtistRef,
    Conflict, ContentKind, CoverOrigin, CoverSize, Credit, Features, Feed, Found, Genre,
    GenreDetail, GenreSection, Gone, HomeFeed, ItemId, MediaKind, MusicApi, PlaybackFactory,
    Playlist, PlaylistDetail, PlaylistPreview, ProviderSession, RadioSeed, SOUNDCLOUD, SavedArtist,
    SearchPart, Shape, SignInFailure, SignInProblem, Throttled, Track, TrackId, UserProfile,
};
use reqwest::header::ACCEPT;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc::Sender};
use tokio::task::JoinSet;
use uuid::Uuid;

mod blend;
mod classification;
mod covers;
mod library;
mod sync;
mod together;

/// How long one request to the API may take, and how long it may take to connect.
const REQUEST_WAIT: Duration = Duration::from_secs(20);
const CONNECT_WAIT: Duration = Duration::from_secs(10);
/// The API's source for a YouTube Music song, and the app's kind for the service it plays from.
const YOUTUBE_MUSIC: &str = "youtube_music";
const YOUTUBE: &str = "youtube";
/// The longest text the API keeps, counted in UTF-16 units as it counts them.
const NAME_LENGTH: usize = 200;
const DESCRIPTION_LENGTH: usize = 500;
const TITLE_LENGTH: usize = 500;
const ARTIST_LENGTH: usize = 200;
const ARTWORK_LENGTH: usize = 2048;
/// The most artists the API keeps for a song, and the most songs for a playlist.
const ARTISTS: usize = 50;
const SONGS: usize = 5000;
/// The most removed rows a session keeps for an Undo, the oldest going first.
const REMOVED: usize = SONGS;
/// How many times an import write is read and made again after the listener's own edit beat it.
const PLACE_TRIES: usize = 3;
/// How many songs added by id the catalogue is asked about at once.
const LOOKUPS: usize = 8;
/// Initial interval between guest-backed downloads, keeping them one at a time and paced.
const DOWNLOAD_GAP: Duration = Duration::from_secs(2);
/// How many private playlist covers [`AccountApi::playlists`] downloads at once.
const COVER_FETCHES: usize = 4;

/// The session cover cache owned by a live session's [`Inner`] and referenced weakly by
/// [`crate::BrowserProvider`] so dropping the final session reference purges cached private
/// covers automatically while sign-out or session replacement can still purge immediately.
pub(crate) struct CoverStore(covers::CoverCache);

impl CoverStore {
    /// Creates a fresh private playlist cover cache for a session.
    pub(crate) fn new() -> Self {
        Self(covers::CoverCache::new())
    }

    /// Purges cached cover files and fences in-flight downloads for this cache.
    pub(crate) fn purge(&self) {
        self.0.purge();
    }

    #[cfg(test)]
    pub(crate) fn with_dir(dir: std::path::PathBuf) -> Self {
        Self(covers::CoverCache::with_dir(dir))
    }

    #[cfg(test)]
    pub(crate) fn store_for_test(
        &self,
        playlist: Uuid,
        revision: u32,
        bytes: &[u8],
    ) -> Option<String> {
        self.0.store_for_test(playlist, revision, bytes)
    }
}

/// A signed-in session of the Musicat account over `catalog`, a guest session of the public
/// catalogue, playing through `playback`, which scopes kept audio to this account. The account
/// keeps its profile and its playlists, and everything the catalogue shows, plays and offers
/// beyond them comes from `catalog`, which never sees the account.
pub(crate) fn session(
    account: identity::Account,
    config: identity::Config,
    lyrics: &LookupAccount,
    catalog: ProviderSession,
    playback: Arc<dyn PlaybackFactory>,
    covers: Arc<CoverStore>,
    beside: Beside,
) -> ProviderSession {
    let profile = UserProfile {
        id: account.id.clone(),
        display_name: account.label().to_owned(),
        avatar: None,
    };
    let playlist_management = account.playlist_management;
    let managed_playlist_covers =
        supports_playlist_covers(account.playlist_management, account.playlist_covers);
    let client = ApiClient::new(account, config.api);
    lyrics.attach(&client);
    let api = Arc::new(AccountApi(Arc::new(Inner {
        client: client.clone(),
        guest: catalog.features.get::<dyn GuestCatalog>(),
        soundcloud_search: beside.soundcloud_search,
        linked: beside.linked,
        radio: catalog.features.get::<dyn Radio>(),
        collection_radio: catalog.features.get::<dyn CollectionRadio>(),
        song_details: catalog.features.get::<dyn SongDetails>(),
        catalog: catalog.api,
        removed: Mutex::default(),
        covers,
    })));
    let features = register_listen_together(
        register_track_classification(
            register_sync(
                followed_releases(catalog.features, client.library_sync())
                    .with::<dyn music::features::PlaylistInsert>(api.clone())
                    .with_if::<dyn Radio>(api.0.guest.is_some(), || api.clone())
                    .with_if::<dyn CollectionRadio>(api.0.collection_radio.is_some(), || {
                        api.clone()
                    })
                    .with_if::<dyn SongDetails>(api.0.song_details.is_some(), || api.clone())
                    .with_if::<dyn ServerShares>(api.0.guest.is_some(), || api.clone())
                    .with_if::<dyn ArtistReleases>(api.0.guest.is_some(), || api.clone())
                    .with::<dyn OutsideInPlaylists>(api.clone())
                    .with::<dyn music::features::PlaylistImport>(api.clone())
                    .with::<dyn PlaylistOrder>(api.clone())
                    .with::<dyn music::features::SongIdentity>(api.clone())
                    .with::<dyn SongFavorites>(api.clone())
                    .with_if::<dyn PlaylistManagement>(playlist_management, || api.clone())
                    .with_if::<dyn ManagedPlaylistCovers>(managed_playlist_covers, || api.clone())
                    .fact(Keeps)
                    .fact(Downloads)
                    .fact(DownloadGap(DOWNLOAD_GAP)),
                &client,
            ),
            &client,
        ),
        &client,
    );
    ProviderSession {
        profile,
        features,
        api,
        playback,
        shape: Shape::Saved,
        authenticated: true,
    }
}

/// Keeps the catalogue's [`NewReleases`] only for an account whose API keeps a library. The
/// feed reads the releases of the artists the account follows, which [`MusicApi::saved_artists`]
/// lists from that library, so an account without one has nobody to read and is offered no feed.
fn followed_releases(features: Features, library_sync: bool) -> Features {
    match library_sync {
        true => features,
        false => features.without::<dyn NewReleases>(),
    }
}

/// Registers cross-device sync features on `features` only when the account's API advertises
/// `playback_sync` in `GET /me`.
pub(super) fn register_sync(features: Features, client: &ApiClient) -> Features {
    if !client.playback_sync() {
        return features;
    }
    let sync = Arc::new(sync::SyncApi::new(client.clone()));
    features
        .with::<dyn HistorySync>(sync.clone())
        .with::<dyn PlaybackSync>(sync)
}

/// Registers [`ListenTogether`](music::features::ListenTogether) on `features` only when the
/// account's API advertises `listen_together` in `GET /me`, so a deployment without a listen
/// together server never shows the control.
pub(super) fn register_listen_together(features: Features, client: &ApiClient) -> Features {
    if !client.listen_together() {
        return features;
    }
    features
        .with::<dyn music::features::ListenTogether>(Arc::new(together::TicketApi(client.clone())))
}

/// Registers [`TrackClassification`] on `features` only when the account's API advertises
/// `track_classification` in `GET /me`.
pub(super) fn register_track_classification(features: Features, client: &ApiClient) -> Features {
    if !client.track_classification() {
        return features;
    }
    features.with::<dyn TrackClassification>(Arc::new(classification::ClassificationApi::new(
        client.clone(),
    )))
}

/// Shared authenticated transport to the Musicat API. Clones share one account and one
/// credential-rejection flag across playlists, library and cross-device sync.
#[derive(Clone)]
pub(super) struct ApiClient(Arc<ClientInner>);

/// Lyrics outlive individual sessions. A weak link lets each lookup use the current
/// account without keeping a signed-out session or a copy of its token alive.
#[derive(Clone, Default)]
pub(super) struct LookupAccount(Arc<Mutex<Weak<ClientInner>>>);

impl LookupAccount {
    fn slot(&self) -> std::sync::MutexGuard<'_, Weak<ClientInner>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn attach(&self, client: &ApiClient) {
        *self.slot() = Arc::downgrade(&client.0);
    }

    pub(super) fn clear(&self) {
        *self.slot() = Weak::new();
    }

    /// Fall back to guest access if the account changes during a refresh.
    pub(super) async fn token(&self, endpoint: &str) -> Option<String> {
        let session = self.slot().clone();
        let client = ApiClient(session.upgrade()?);
        if !client.alive() || endpoint != client.url("/lyrics") {
            return None;
        }
        let token = client.access_token().await.ok()?;
        (client.alive() && self.slot().ptr_eq(&session)).then_some(token)
    }
}

/// Marks transport failures after obtaining credentials for the actual API request.
#[derive(Debug)]
struct RequestFailed(&'static str);

impl std::fmt::Display for RequestFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

struct ClientInner {
    credentials: Credentials,
    /// The API's base address with no trailing slash.
    base: String,
    /// Whether the sign-in service or the API turned the account's credentials away, which
    /// makes the session stale so the app restores it, or asks for a new sign-in.
    rejected: AtomicBool,
}

enum Credentials {
    Account(identity::Account),
    #[cfg(test)]
    Test {
        token: String,
        playback_sync: bool,
        track_classification: bool,
        /// Set while the token is handed out, as a Stop pressed during a token refresh is.
        stops: Option<Arc<AtomicBool>>,
    },
}

/// The Musicat API as the signed-in account sees it. Clones share the account.
#[derive(Clone)]
struct AccountApi(Arc<Inner>);

struct Inner {
    client: ApiClient,
    guest: Option<Arc<dyn GuestCatalog>>,
    soundcloud_search: Arc<AtomicBool>,
    /// The account connected beside this one, which reads the playlists listed under linked
    /// ids. It is asked as this account alone and never handed the account's token.
    linked: Option<Arc<dyn LinkedLibrary>>,
    radio: Option<Arc<dyn Radio>>,
    /// The catalogue's own collection radio, which knows only the catalogue's collections.
    collection_radio: Option<Arc<dyn CollectionRadio>>,
    /// What the catalogue reads for the page of one of its own songs beyond the plain lookup.
    song_details: Option<Arc<dyn SongDetails>>,
    /// The public catalogue every read beyond the account's own playlists goes to. It is a guest
    /// client, so it is never handed the account's token or a Musicat playlist id.
    catalog: Arc<dyn MusicApi>,
    /// The rows this account's removals took out, kept so an Undo puts a song back exactly as it
    /// was, artist ids included, which the page's [`Track`] does not carry.
    removed: Mutex<Removed>,
    /// Private playlist covers cached for this session, purged and fenced on sign-out or drop.
    covers: Arc<CoverStore>,
}

/// Rows taken out of the account's playlists, each under its playlist, at most [`REMOVED`].
/// A row is handed back only for a song shown exactly as the row shows it, which is what an
/// Undo sends, and is then forgotten.
#[derive(Default)]
struct Removed(VecDeque<(Uuid, Row)>);

/// The account's playlists as `GET /playlists` lists them.
#[derive(Deserialize)]
struct Listing {
    playlists: Vec<Summary>,
}

#[derive(Deserialize)]
struct Summary {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    revision: u32,
    track_count: u32,
    updated_at: String,
    #[serde(default)]
    has_cover: Option<bool>,
}

/// A playlist with its songs, as the API answers for one.
#[derive(Deserialize)]
struct Sheet {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    revision: u32,
    updated_at: String,
    #[serde(default)]
    has_cover: Option<bool>,
    tracks: Vec<Row>,
}

/// One song of a playlist. `source` and `provider_id` are the song's identity, and the rest is
/// the text this playlist keeps for it. It is sent back as it came, less when it was added, which
/// the API keeps by itself.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct Row {
    source: String,
    provider_id: String,
    title: String,
    #[serde(default)]
    artists: Vec<Credited>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    duration_ms: Option<u32>,
    #[serde(default)]
    artwork_url: Option<String>,
    #[serde(default, skip_serializing)]
    added_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct Credited {
    name: String,
    #[serde(default)]
    provider_id: Option<String>,
}

/// The body of `PUT /playlists/:id/tracks`.
#[derive(Serialize)]
struct Replace<'a> {
    base_revision: u32,
    tracks: &'a [Row],
}

/// The body of `PATCH /playlists/:id`.
#[derive(Debug, PartialEq, Serialize)]
struct Patch {
    base_revision: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<Option<String>>,
}

/// The body of `DELETE /playlists/:id`.
#[derive(Debug, PartialEq, Serialize)]
struct DeletePlaylist {
    base_revision: u32,
}

/// The body `DELETE /playlists/:id` answers with on success.
#[derive(Deserialize)]
struct Deleted {
    ok: bool,
}

/// What the API says when it refuses.
#[derive(Default, Deserialize)]
pub(super) struct Refusal {
    #[serde(default)]
    pub(super) error: String,
    #[serde(default)]
    pub(super) message: String,
}

/// How HTTP `403 Forbidden` affects the shared session's credential state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForbiddenPolicy {
    /// `403 Forbidden` means the session's credentials were rejected, matching `401 Unauthorized`.
    RejectCredentials,
    /// `403 Forbidden` only disables the requested feature while leaving the session valid.
    FeatureOnly,
}

/// Where a playlist id read at the boundary lives. A Musicat id, which is a UUID, is one of the
/// account's own playlists and goes to the API alone. A linked id is a playlist of the account
/// connected beside this one, under that account's own id, and goes to that connection alone.
/// Any other id is a public playlist of the catalogue.
#[derive(Debug, PartialEq)]
enum Held<'a> {
    Account(Uuid),
    Linked(&'a str),
    Catalog(&'a str),
}

/// What a session reads beside the account's own playlists and the public catalogue.
pub(crate) struct Beside {
    /// Whether ordinary searches ask SoundCloud too, shared with the desktop's setting.
    pub(crate) soundcloud_search: Arc<AtomicBool>,
    /// The account connected beside this one, when a provider offers one.
    pub(crate) linked: Option<Arc<dyn LinkedLibrary>>,
}

/// What marks a continuation token as one of a linked playlist's, so the next page is asked of
/// the connection that handed it out. No token of the catalogue holds a colon.
const LINKED_PAGE: &str = "linked:";

impl ForbiddenPolicy {
    /// Whether `status` invalidates the shared session's credentials on receipt of response
    /// headers.
    fn rejects_credentials(self, status: StatusCode) -> bool {
        match status {
            StatusCode::UNAUTHORIZED => true,
            StatusCode::FORBIDDEN => matches!(self, Self::RejectCredentials),
            _ => false,
        }
    }
}

impl ApiClient {
    fn new(account: identity::Account, base: String) -> Self {
        Self(Arc::new(ClientInner {
            credentials: Credentials::Account(account),
            base,
            rejected: AtomicBool::new(false),
        }))
    }

    #[cfg(test)]
    pub(super) fn for_test(base: String, token: impl Into<String>, playback_sync: bool) -> Self {
        Self(Arc::new(ClientInner {
            credentials: Credentials::Test {
                token: token.into(),
                playback_sync,
                track_classification: false,
                stops: None,
            },
            base,
            rejected: AtomicBool::new(false),
        }))
    }

    #[cfg(test)]
    pub(super) fn with_track_classification(
        base: String,
        token: impl Into<String>,
        track_classification: bool,
    ) -> Self {
        Self(Arc::new(ClientInner {
            credentials: Credentials::Test {
                token: token.into(),
                playback_sync: false,
                track_classification,
                stops: None,
            },
            base,
            rejected: AtomicBool::new(false),
        }))
    }

    /// A test client that sets `stop` while it hands out its token.
    #[cfg(test)]
    pub(super) fn stopping_on_sign_in(base: String, stop: Arc<AtomicBool>) -> Self {
        Self(Arc::new(ClientInner {
            credentials: Credentials::Test {
                token: "token".to_owned(),
                playback_sync: false,
                track_classification: false,
                stops: Some(stop),
            },
            base,
            rejected: AtomicBool::new(false),
        }))
    }

    pub(super) fn alive(&self) -> bool {
        !self.0.rejected.load(Ordering::Relaxed)
    }

    pub(super) fn library_sync(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.library_sync,
            #[cfg(test)]
            Credentials::Test { .. } => false,
        }
    }

    pub(super) fn playback_sync(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.playback_sync,
            #[cfg(test)]
            Credentials::Test { playback_sync, .. } => *playback_sync,
        }
    }

    pub(super) fn listen_together(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.listen_together,
            #[cfg(test)]
            Credentials::Test { .. } => false,
        }
    }

    pub(super) fn track_classification(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.track_classification,
            #[cfg(test)]
            Credentials::Test {
                track_classification,
                ..
            } => *track_classification,
        }
    }

    fn playlist_management(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.playlist_management,
            #[cfg(test)]
            Credentials::Test { .. } => false,
        }
    }

    fn playlist_covers(&self) -> bool {
        match &self.0.credentials {
            Credentials::Account(account) => account.playlist_covers,
            #[cfg(test)]
            Credentials::Test { .. } => false,
        }
    }

    fn account_id(&self) -> &str {
        match &self.0.credentials {
            Credentials::Account(account) => &account.id,
            #[cfg(test)]
            Credentials::Test { .. } => "test-account",
        }
    }

    fn account_label(&self) -> &str {
        match &self.0.credentials {
            Credentials::Account(account) => account.label(),
            #[cfg(test)]
            Credentials::Test { .. } => "Test",
        }
    }

    pub(super) fn base(&self) -> &str {
        &self.0.base
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.0.base)
    }

    /// Marks the shared session credentials as rejected so the app restores or signs in again.
    pub(super) fn mark_rejected(&self) {
        self.0.rejected.store(true, Ordering::Relaxed);
    }

    async fn bearer(&self) -> Result<String> {
        match &self.0.credentials {
            Credentials::Account(account) => account.bearer().await,
            #[cfg(test)]
            Credentials::Test { token, stops, .. } => {
                if let Some(stop) = stops {
                    stop.store(true, Ordering::Relaxed);
                }
                Ok(token.clone())
            }
        }
    }

    /// A bearer token for the Musicat API, marking the shared client rejected when the sign-in
    /// has ended.
    pub(super) async fn access_token(&self) -> Result<String> {
        match self.bearer().await {
            Ok(token) => Ok(token),
            // the sign-in has ended, so the app asks for a new one
            Err(error) if identity::Problem::of(&error) == Some(identity::Problem::Refused) => {
                self.mark_rejected();
                Err(error.context(SignInFailure(SignInProblem::Credentials)))
            }
            Err(error) => Err(error.context("cannot sign in to the musicat api")),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(http()?.get(self.url(path))).await
    }

    /// Like [`Self::get`], but `stop` is read once the access token is in hand, immediately
    /// before the request goes out, so a Stop pressed while the token refreshes sends nothing
    /// and answers [`Stopped`].
    async fn get_unless_stopped<T: DeserializeOwned>(
        &self,
        path: &str,
        stop: &AtomicBool,
    ) -> Result<T> {
        self.dispatch(
            http()?.get(self.url(path)),
            ForbiddenPolicy::RejectCredentials,
            refused,
            Some(stop),
        )
        .await
    }

    async fn write<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T> {
        self.send(http()?.request(method, self.url(path)).json(body))
            .await
    }

    /// Like [`Self::write`], but `stop` is read once the access token is in hand, immediately
    /// before the request goes out, so a Stop pressed while the token refreshes sends nothing
    /// and answers [`Stopped`].
    async fn write_unless_stopped<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
        stop: &AtomicBool,
    ) -> Result<T> {
        self.dispatch(
            http()?.request(method, self.url(path)).json(body),
            ForbiddenPolicy::RejectCredentials,
            refused,
            Some(stop),
        )
        .await
    }

    async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        self.send_refusing(request, refused).await
    }

    /// Sends `request` with the account's access token and reads the answer, turning a refusal
    /// into an error through `on_refusal` and treating both `401` and `403` as credential
    /// rejection.
    pub(super) async fn send_refusing<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        on_refusal: fn(StatusCode, Refusal) -> anyhow::Error,
    ) -> Result<T> {
        self.send_refusing_with(request, ForbiddenPolicy::RejectCredentials, on_refusal)
            .await
    }

    /// Sends `request` with the account's access token and reads the answer, marking credentials
    /// rejected on receipt of response headers according to `forbidden` before reading any
    /// refusal body and turning the refusal into an error through `on_refusal`.
    pub(super) async fn send_refusing_with<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        forbidden: ForbiddenPolicy,
        on_refusal: fn(StatusCode, Refusal) -> anyhow::Error,
    ) -> Result<T> {
        self.dispatch(request, forbidden, on_refusal, None).await
    }

    /// Sends `request` as [`Self::send_refusing_with`] does, answering [`Stopped`] without
    /// sending anything when `stop` is set once the access token is in hand.
    async fn dispatch<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        forbidden: ForbiddenPolicy,
        on_refusal: fn(StatusCode, Refusal) -> anyhow::Error,
        stop: Option<&AtomicBool>,
    ) -> Result<T> {
        let token = self.access_token().await?;
        if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            return Err(Stopped.into());
        }
        let response = request
            .header(ACCEPT, "application/json")
            .bearer_auth(token)
            .send()
            .await
            .context(RequestFailed("cannot reach the musicat api"))?;
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .context(RequestFailed("cannot read the musicat api's answer"));
        }
        if forbidden.rejects_credentials(status) {
            self.mark_rejected();
        }
        let refusal = response.json().await.unwrap_or_default();
        let error = on_refusal(status, refusal);
        // A feature may be forbidden while the account is still valid.
        if error.is::<SignInFailure>() {
            self.mark_rejected();
        }
        Err(error)
    }
}

/// The account's catalogue lists every release of its own artists at once, so only the public
/// catalogue's artists read more of theirs a page at a time.
#[async_trait]
impl ArtistReleases for AccountApi {
    async fn artist_releases(&self, id: &ItemId) -> Result<Option<ReleasePages>> {
        match id.soundcloud_id() {
            Some(raw) => self.guest()?.artist_releases(raw).await,
            None => Ok(None),
        }
    }
}

impl AccountApi {
    /// The account connected beside this one, as this account reads it. With none offered, a
    /// linked id answers [`NotConnected`] like any read with no connection behind it.
    fn linked(&self) -> Result<Connection<'_>> {
        Connection::of(self.0.linked.as_deref(), self.0.client.account_id())
    }

    fn guest(&self) -> Result<&dyn GuestCatalog> {
        self.0
            .guest
            .as_deref()
            .context("guest catalogue unavailable")
    }

    /// Keep the primary provider's incremental results while both queries are in flight.
    /// A link must never be sent as a text search to a different service. A typed query asks
    /// the guest for songs alone, and a guest link resolves in full so its artist, set or likes
    /// page still opens.
    async fn combined(&self, query: &str, preview: Option<Sender<SearchPart>>) -> Found {
        let interactive = preview.is_some();
        let primary = async {
            match preview {
                Some(tx) => self.0.catalog.search_with_preview(query, tx).await,
                None => self.0.catalog.search_all(query).await,
            }
        };
        if music::link::soundcloud(query) {
            return match self.guest() {
                Ok(guest) => guest.search(query).await,
                Err(error) => Found::failed(error),
            };
        }
        let Some(guest) = &self.0.guest else {
            return primary.await;
        };
        if web_link(query) || !self.0.soundcloud_search.load(Ordering::Relaxed) {
            return primary.await;
        }
        if interactive {
            return blend::interactive(query, primary, guest.search_tracks(query)).await;
        }
        let (primary, extra) = tokio::join!(primary, guest.search_tracks(query));
        blend::merge(query, primary, extra)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.0.client.get(path).await
    }

    /// A read that sends nothing once `stop` is set, read after authentication.
    async fn get_unless_stopped<T: DeserializeOwned>(
        &self,
        path: &str,
        stop: &AtomicBool,
    ) -> Result<T> {
        self.0.client.get_unless_stopped(path, stop).await
    }

    async fn write<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T> {
        self.0.client.write(method, path, body).await
    }

    /// A write that sends nothing once `stop` is set, read after authentication.
    async fn write_unless_stopped<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
        stop: &AtomicBool,
    ) -> Result<T> {
        self.0
            .client
            .write_unless_stopped(method, path, body, stop)
            .await
    }

    fn removed(&self) -> std::sync::MutexGuard<'_, Removed> {
        self.0
            .removed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refuses a playlist metadata or deletion write when the API does not advertise playlist
    /// management, before anything is sent.
    fn playlist_management(&self) -> Result<()> {
        anyhow::ensure!(
            self.0.client.playlist_management(),
            "the musicat account does not support playlist management"
        );
        Ok(())
    }

    /// Refuses a playlist cover write when the API does not advertise both playlist management
    /// and playlist covers, before anything is sent.
    fn managed_playlist_covers(&self) -> Result<()> {
        anyhow::ensure!(
            supports_playlist_covers(
                self.0.client.playlist_management(),
                self.0.client.playlist_covers(),
            ),
            "the musicat account does not support playlist covers"
        );
        Ok(())
    }

    async fn sheet(&self, id: Uuid) -> Result<Sheet> {
        self.sheet_unless_stopped(id, None).await
    }

    /// Reads the playlist `id`. With `stop`, nothing is sent once it is set, read after
    /// authentication.
    async fn sheet_unless_stopped(&self, id: Uuid, stop: Option<&AtomicBool>) -> Result<Sheet> {
        let path = format!("/playlists/{id}");
        let read: Result<Sheet> = match stop {
            Some(stop) => self.get_unless_stopped(&path, stop).await,
            None => self.get(&path).await,
        };
        let sheet = read.context("cannot read the musicat playlist")?;
        anyhow::ensure!(
            playlist_uuid(&sheet.id)? == id,
            "the musicat api returned a different playlist"
        );
        Ok(sheet)
    }

    /// Reads the playlist, lets `change` make its new list of songs, and writes that list
    /// against the revision it read. `None` from `change` leaves the playlist alone.
    async fn rewrite(
        &self,
        playlist_id: &str,
        change: impl FnOnce(Vec<Row>) -> Result<Option<Vec<Row>>>,
    ) -> Result<bool> {
        let id = playlist_uuid(playlist_id)?;
        let sheet = self.sheet(id).await?;
        let Some(tracks) = change(sheet.tracks)? else {
            return Ok(false);
        };
        self.replace_tracks(id, sheet.revision, &tracks, None).await
    }

    /// Only replace the revision used to decide which songs belong in the new list. With
    /// `stop`, nothing is sent once it is set, read after authentication.
    async fn replace_tracks(
        &self,
        id: Uuid,
        base_revision: u32,
        tracks: &[Row],
        stop: Option<&AtomicBool>,
    ) -> Result<bool> {
        anyhow::ensure!(
            tracks.len() <= SONGS,
            "a musicat playlist holds at most {SONGS} songs"
        );
        let body = Replace {
            base_revision,
            tracks,
        };
        let path = format!("/playlists/{id}/tracks");
        let written: Result<Sheet> = match stop {
            Some(stop) => {
                self.write_unless_stopped(Method::PUT, &path, &body, stop)
                    .await
            }
            None => self.write(Method::PUT, &path, &body).await,
        };
        let sheet = written.map_err(|error| match error.downcast_ref::<reqwest::Error>() {
            Some(cause)
                if error.is::<RequestFailed>()
                    && !cause.is_connect()
                    && !cause.is_builder()
                    && !cause.is_status() =>
            {
                error.context(music::UnconfirmedPlaylistWrite)
            }
            _ => error.context("musicat did not save the playlist"),
        })?;
        // an answer about another playlist confirms nothing of this one, which is read back
        if playlist_uuid(&sheet.id).ok() != Some(id) {
            return Err(
                anyhow::anyhow!("the musicat api answered for a different playlist")
                    .context(music::UnconfirmedPlaylistWrite),
            );
        }
        Ok(true)
    }

    fn listed(&self, summary: Summary, cover: Option<String>) -> Playlist {
        let cover_origin = cover_origin_of(&summary.id, summary.has_cover);
        Playlist {
            id: ItemId::provider(summary.id),
            name: summary.name,
            description: clean_description(summary.description),
            owner: self.0.client.account_label().to_owned(),
            owner_id: self.0.client.account_id().to_owned(),
            owned: true,
            cover,
            cover_origin,
            track_count: summary.track_count,
            modified_at: music::iso_8601_to_epoch(Some(&summary.updated_at)),
            revision: Some(summary.revision.to_be_bytes().to_vec()),
            ..Playlist::default()
        }
    }

    async fn detail(&self, sheet: Sheet) -> PlaylistDetail {
        let cover = match wants_cover(&sheet.id, sheet.has_cover) {
            true => self.cached_cover(&sheet.id, sheet.revision).await,
            false => None,
        };
        let tracks: Vec<Track> = sheet.tracks.iter().map(Row::track).collect();
        let track_count = u32::try_from(tracks.len()).unwrap_or(u32::MAX);
        PlaylistDetail {
            playlist: self.listed(
                Summary {
                    id: sheet.id,
                    name: sheet.name,
                    description: sheet.description,
                    revision: sheet.revision,
                    track_count,
                    updated_at: sheet.updated_at,
                    has_cover: sheet.has_cover,
                },
                cover,
            ),
            tracks,
            continuation: None,
        }
    }

    /// The rows for `songs` in order: a row this session removed from `playlist` as it was, and
    /// any other song as the catalogue answers for it, [`LOOKUPS`] at a time. It stops at the
    /// first song it cannot make a row for, with that song's error.
    async fn catalogued(
        &self,
        playlist: Uuid,
        songs: &[TrackId],
    ) -> (Vec<Row>, Option<anyhow::Error>) {
        let mut rows = Vec::with_capacity(songs.len());
        for batch in songs.chunks(LOOKUPS) {
            let lookups: Vec<_> = batch
                .iter()
                .map(|song| {
                    let kept = self.removed().named(playlist, song);
                    let catalog = self.clone();
                    let song = song.clone();
                    tokio::spawn(async move {
                        match kept {
                            Some(row) => Ok(row),
                            None => catalogued(&catalog, &song).await,
                        }
                    })
                })
                .collect();
            for lookup in lookups {
                let made = lookup
                    .await
                    .context("the song lookup stopped")
                    .and_then(|made| made);
                match made {
                    Ok(row) => rows.push(row),
                    Err(error) => return (rows, Some(error)),
                }
            }
        }
        (rows, None)
    }

    /// Resolve bare ids on behalf of both the ordinary and mixed-source playlist paths.
    async fn add_ids(
        &self,
        playlist_id: &str,
        ids: impl Iterator<Item = TrackId>,
    ) -> Result<Vec<TrackId>> {
        let id = playlist_uuid(playlist_id)?;
        let songs = distinct_songs(ids)?;
        if songs.is_empty() {
            return Ok(Vec::new());
        }
        let sheet = self.sheet(id).await?;
        let songs = missing_songs(&sheet.tracks, &songs);
        let (rows, refused) = self.catalogued(id, &songs).await;
        self.append(id, sheet, rows, refused).await
    }

    /// Appends `rows` to the playlist in one write against the revision it read, then forgets
    /// the removed rows that went back in. Answers `refused`, the error that cut the list short,
    /// once the rows before it are in.
    async fn append(
        &self,
        playlist: Uuid,
        sheet: Sheet,
        rows: Vec<Row>,
        refused: Option<anyhow::Error>,
    ) -> Result<Vec<TrackId>> {
        if rows.is_empty() {
            return refused.map_or(Ok(Vec::new()), Err);
        }
        let (updated, inserted) = append_change(sheet.tracks, rows);
        if let Some(tracks) = updated {
            self.replace_tracks(playlist, sheet.revision, &tracks, None)
                .await
                .map_err(|error| append_error(error, &inserted))?;
        }
        if inserted.is_empty() {
            return refused.map_or(Ok(Vec::new()), Err);
        }
        self.removed().forget(playlist, &inserted);
        let confirmed = inserted.iter().filter_map(Row::track_id).collect();
        match refused {
            Some(error) => Err(error.context(music::PartialAddition(confirmed))),
            None => Ok(confirmed),
        }
    }
}

#[async_trait]
impl music::features::PlaylistInsert for AccountApi {
    async fn insert_track(&self, playlist_id: &str, track: &TrackId) -> Result<bool> {
        let id = playlist_uuid(playlist_id)?;
        let song = native(track.clone());
        let sheet = self.sheet(id).await?;
        insert_missing(sheet, &song, async |sheet| {
            let (rows, refused) = self.catalogued(id, std::slice::from_ref(&song)).await;
            self.append(id, sheet, rows, refused)
                .await
                .map(|ids| !ids.is_empty())
        })
        .await
    }
}

/// A playlist holds one row for a YouTube video, whether it went in as the catalogue's song or
/// as an outside YouTube one.
impl music::features::SongIdentity for AccountApi {
    fn recording(&self, song: &TrackId) -> TrackId {
        native(song.clone())
    }
}

#[async_trait]
impl MusicApi for AccountApi {
    /// Stale once the credentials were turned away, so the heartbeat restores the session from
    /// the keychain. A request that only failed to get through leaves it alive.
    fn alive(&self) -> bool {
        self.0.client.alive()
    }

    fn cover_at(&self, cover: &str, size: CoverSize) -> Option<String> {
        self.0.catalog.cover_at(cover, size)
    }

    fn cover_original(&self, cover: &str) -> Option<String> {
        self.0.catalog.cover_original(cover)
    }

    /// The catalogue's link, and none for one of the account's own playlists, which is private.
    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        if let Some(raw) = ItemId::read(id).soundcloud_id() {
            return self.guest().ok()?.share_url(kind, raw);
        }
        if let TrackId::Outside(song) = TrackId::from(id) {
            let guest = self.guest().ok()?;
            if song.service != guest.service() {
                return None;
            }
            let number = music::soundcloud_track(&song.id)?;
            return guest.share_url(kind, &number.to_string());
        }
        match (kind, Held::read(id)) {
            // neither a Musicat playlist nor one of the connected account has a public address
            (MediaKind::Playlist, Held::Account(_) | Held::Linked(_)) => None,
            _ => self.0.catalog.share_url(kind, id),
        }
    }

    async fn profile(&self) -> Result<UserProfile> {
        Ok(UserProfile {
            id: self.0.client.account_id().to_owned(),
            display_name: self.0.client.account_label().to_owned(),
            avatar: None,
        })
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        if let Some(id) = ItemId::read(artist_id).soundcloud_id() {
            return self.guest()?.artist(id).await;
        }
        self.0.catalog.artist(artist_id).await
    }

    async fn artist_catalogue(&self, artist_id: &str, known: &[Track]) -> Result<ArtistCatalogue> {
        if let Some(id) = ItemId::read(artist_id).soundcloud_id() {
            return self.guest()?.artist_catalogue(id).await;
        }
        self.0.catalog.artist_catalogue(artist_id, known).await
    }

    async fn artist_catalogue_with_preview(
        &self,
        artist_id: &str,
        known: &[Track],
        preview: Sender<ArtistCatalogue>,
    ) -> Result<ArtistCatalogue> {
        if let Some(id) = ItemId::read(artist_id).soundcloud_id() {
            return self.guest()?.artist_catalogue(id).await;
        }
        self.0
            .catalog
            .artist_catalogue_with_preview(artist_id, known, preview)
            .await
    }

    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        if let Some(id) = ItemId::read(artist_id).soundcloud_id() {
            return self.guest()?.artist_tracks(id).await;
        }
        self.0.catalog.artist_tracks(artist_id).await
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        if ItemId::read(artist_id).soundcloud_id().is_some() {
            let artist = self.artist(artist_id).await?;
            return Ok(ArtistProfile {
                name: artist.name,
                cover_large: artist.cover_large,
                biography: artist.biography,
            });
        }
        self.0.catalog.artist_profile(artist_id).await
    }

    async fn artist_images(&self, mut ids: Vec<String>) -> Result<HashMap<String, String>> {
        ids.retain(|id| ItemId::read(id).soundcloud_id().is_none());
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.0.catalog.artist_images(ids).await
    }

    /// The account's saved songs, an empty list when its API keeps no library.
    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        self.library_tracks().await
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        self.keep_track(track_id, saved).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        if let TrackId::Outside(song) = TrackId::from(track_id) {
            anyhow::ensure!(song.service == SOUNDCLOUD, "unknown guest recording");
            let id = music::soundcloud_track(&song.id).context("invalid soundcloud recording")?;
            let mut track = self.guest()?.track(&id.to_string()).await?;
            anyhow::ensure!(
                track.id.as_ref() == Some(&TrackId::outside(SOUNDCLOUD, id.to_string())),
                "guest answered for a different recording"
            );
            // Keep the spelling the playlist used, including older canonical URNs.
            track.id = Some(TrackId::Outside(song));
            return Ok(track);
        }
        self.0.catalog.track(track_id).await
    }

    async fn credits(&self, track_id: &str) -> Result<Vec<Credit>> {
        if TrackId::from(track_id).is_outside() {
            return Ok(Vec::new());
        }
        self.0.catalog.credits(track_id).await
    }

    async fn tracks_by_id(&self, ids: &[String]) -> Result<HashMap<String, Track>> {
        self.0.catalog.tracks_by_id(ids).await
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let listing: Listing = self
            .get("/playlists")
            .await
            .context("cannot list the musicat playlists")?;
        let covers = resolve_covers(&listing.playlists, COVER_FETCHES, |id, revision| {
            let api = self.clone();
            async move { api.cached_cover(&id, revision).await }
        })
        .await;
        Ok(listing
            .playlists
            .into_iter()
            .zip(covers)
            .map(|(summary, cover)| self.listed(summary, cover))
            .collect())
    }

    /// Makes the playlist under an id chosen here, so a request sent twice makes it once.
    async fn create_playlist(&self, name: &str) -> Result<String> {
        let name = fit(name, NAME_LENGTH);
        anyhow::ensure!(!name.is_empty(), "the playlist needs a name");
        let id = Uuid::new_v4().to_string();
        let sheet: Sheet = self
            .write(
                Method::POST,
                "/playlists",
                &serde_json::json!({ "id": id, "name": name }),
            )
            .await
            .context("musicat did not make the playlist")?;
        Ok(sheet.id)
    }

    async fn rename_playlist(&self, _playlist_id: &str, _name: &str) -> Result<()> {
        anyhow::bail!("musicat playlist edits require playlist management with a base revision")
    }

    async fn delete_playlist(&self, _playlist_id: &str) -> Result<()> {
        anyhow::bail!("musicat playlist deletion requires playlist management with a base revision")
    }

    async fn remove_playlist_from_library(&self, _playlist_id: &str) -> Result<()> {
        anyhow::bail!("every musicat playlist is the account's own")
    }

    async fn add_playlist_to_library(&self, _playlist_id: &str) -> Result<()> {
        anyhow::bail!("every musicat playlist is the account's own")
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.add_tracks_to_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    fn playlist_repeats(&self) -> bool {
        false
    }

    /// Adds songs of the catalogue by id in one write, each with the text the catalogue gives
    /// for it. A song this session removed from the playlist goes back as the row it was, which
    /// is how an Undo returns it whole. The first song that cannot be looked up or is refused
    /// stops the list there, with the ones before it still going in.
    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        self.add_ids(playlist_id, track_ids.iter().map(TrackId::from))
            .await
            .map(drop)
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.remove_tracks_from_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    async fn remove_tracks_from_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<()> {
        let gone: Vec<TrackId> = track_ids
            .iter()
            .map(|id| {
                native(TrackId::from(id.as_str()))
                    .membership_key()
                    .into_owned()
            })
            .collect();
        let mut taken = Vec::new();
        self.rewrite(playlist_id, |rows| {
            taken = rows
                .iter()
                .filter(|row| removed_row(row, &gone))
                .cloned()
                .collect();
            Ok(without(rows, &gone))
        })
        .await?;
        let id = playlist_uuid(playlist_id)?;
        self.removed().keep(id, taken);
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        self.library_albums().await
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.keep_album(album_id, saved).await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        self.library_artists().await
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.keep_artist(artist_id, saved).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        if let Some(id) = ItemId::read(album_id).soundcloud_id() {
            return self.guest()?.album(id).await;
        }
        self.0.catalog.album(album_id).await
    }

    async fn song_album(&self, album_id: &str) -> Result<Option<Album>> {
        if ItemId::read(album_id).soundcloud_id().is_some() {
            return Ok(Some(self.album(album_id).await?.album));
        }
        self.0.catalog.song_album(album_id).await
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        if ItemId::read(album_id).soundcloud_id().is_some() {
            return Ok(self.album(album_id).await?.tracks);
        }
        self.0.catalog.album_tracks(album_id).await
    }

    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        if ItemId::read(album_id).soundcloud_id().is_some() {
            return Ok(AlbumCatalogue::default());
        }
        self.0.catalog.album_catalogue(album_id, artist_id).await
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        if let Some(id) = ItemId::read(playlist_id).soundcloud_id() {
            return self.guest()?.playlist(id).await;
        }
        match Held::read(playlist_id) {
            Held::Account(id) => Ok(self.detail(self.sheet(id).await?).await),
            Held::Linked(id) => self.linked()?.playlist(id).await,
            Held::Catalog(id) => self.0.catalog.playlist(id).await,
        }
    }

    async fn playlist_with_preview(
        &self,
        playlist_id: &str,
        preview: Sender<PlaylistPreview>,
    ) -> Result<PlaylistDetail> {
        if ItemId::read(playlist_id).soundcloud_id().is_some() {
            return self.playlist(playlist_id).await;
        }
        match Held::read(playlist_id) {
            Held::Account(_) | Held::Linked(_) => self.playlist(playlist_id).await,
            Held::Catalog(id) => self.0.catalog.playlist_with_preview(id, preview).await,
        }
    }

    /// A catalogue playlist pages, and so does one of the connected account, whose tokens carry
    /// this session's mark. The API answers with a whole playlist at once.
    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        match linked_token(continuation) {
            Some(token) => self.linked()?.more(token).await,
            None => self.0.catalog.playlist_continuation(continuation).await,
        }
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        if ItemId::read(playlist_id).soundcloud_id().is_some() {
            return Ok(self.playlist(playlist_id).await?.tracks);
        }
        match Held::read(playlist_id) {
            Held::Account(id) => Ok(self
                .sheet(id)
                .await?
                .tracks
                .iter()
                .map(Row::track)
                .collect()),
            Held::Linked(id) => self.linked()?.tracks(id).await,
            Held::Catalog(id) => self.0.catalog.playlist_tracks(id).await,
        }
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        if ItemId::read(playlist_id).soundcloud_id().is_some() {
            return Ok(music::distinct_covers(
                &self.playlist_tracks(playlist_id).await?,
                wanted,
            ));
        }
        match Held::read(playlist_id) {
            Held::Account(_) => {
                let tracks = self.playlist_tracks(playlist_id).await?;
                Ok(music::distinct_covers(&tracks, wanted))
            }
            // a mosaic needs a few covers, which the first page has
            Held::Linked(_) => {
                let tracks = self.playlist(playlist_id).await?.tracks;
                Ok(music::distinct_covers(&tracks, wanted))
            }
            Held::Catalog(id) => self.0.catalog.playlist_covers(id, wanted).await,
        }
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        self.search_all(query).await.tracks
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        self.search_all(query).await.albums
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        self.search_all(query).await.playlists
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        self.search_all(query).await.artists
    }

    async fn search_all(&self, query: &str) -> Found {
        self.combined(query, None).await
    }

    async fn search_with_preview(&self, query: &str, preview: Sender<SearchPart>) -> Found {
        self.combined(query, Some(preview)).await
    }

    async fn home(&self) -> Result<HomeFeed> {
        self.0.catalog.home().await
    }

    async fn home_paged(&self) -> Result<Feed> {
        self.0.catalog.home_paged().await
    }

    async fn name_home_playlists(&self, sections: Vec<GenreSection>) -> Vec<GenreSection> {
        self.0.catalog.name_home_playlists(sections).await
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        self.0.catalog.genres().await
    }

    async fn genre(&self, genre_id: &str) -> Result<GenreDetail> {
        self.0.catalog.genre(genre_id).await
    }

    async fn genre_with_preview(
        &self,
        genre_id: &str,
        title: Option<&str>,
        preview: Sender<GenreDetail>,
    ) -> Result<GenreDetail> {
        self.0
            .catalog
            .genre_with_preview(genre_id, title, preview)
            .await
    }

    async fn genre_cover(&self, genre_id: &str) -> Result<Option<String>> {
        self.0.catalog.genre_cover(genre_id).await
    }
}

#[async_trait]
impl SongFavorites for AccountApi {
    async fn save_song(&self, track: &Track) -> Result<()> {
        self.keep_song(track).await
    }
}

#[async_trait]
impl Radio for AccountApi {
    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        match TrackId::from(track_id) {
            TrackId::Outside(song) if song.service == SOUNDCLOUD => {
                let id = music::soundcloud_track(&song.id).context("invalid soundcloud seed")?;
                Ok((self.guest()?.related(&id.to_string()).await?, None))
            }
            TrackId::Provider(_) => {
                self.0
                    .radio
                    .as_ref()
                    .context("radio unavailable")?
                    .track_radio(track_id, from)
                    .await
            }
            _ => anyhow::bail!("unrecognized song for musicat radio"),
        }
    }
}

/// The catalogue builds the radio of its own collections only. A SoundCloud set or profile, or
/// one of the account's playlists, is refused here without a request, so the station blends it
/// from its songs and the catalogue never sees an id it does not hold.
#[async_trait]
impl CollectionRadio for AccountApi {
    fn seeds(&self) -> &'static [RadioSeed] {
        self.0
            .collection_radio
            .as_ref()
            .map_or(&[], |radio| radio.seeds())
    }

    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        anyhow::ensure!(
            catalog_collection(seed, id),
            "the catalogue builds no radio from this collection"
        );
        self.0
            .collection_radio
            .as_ref()
            .context("radio unavailable")?
            .collection_radio(seed, id, from)
            .await
    }
}

/// The catalogue reads more for the page of its own songs only. A song of an outside service is
/// looked up the way [`MusicApi::track`] does, through that service's own catalogue, so the
/// catalogue never sees an id it does not hold.
#[async_trait]
impl SongDetails for AccountApi {
    async fn song_track(&self, track_id: &str) -> Result<Track> {
        match &self.0.song_details {
            Some(details) if catalog_song(track_id) => details.song_track(track_id).await,
            _ => self.track(track_id).await,
        }
    }
}

/// Whether `track_id` names a song of the catalogue itself rather than one of an outside
/// service, a file or a station.
fn catalog_song(track_id: &str) -> bool {
    matches!(TrackId::from(track_id), TrackId::Provider(_))
}

/// Only public guest recordings have a remote fallback for a missing link.
fn public_recording(kind: MediaKind, id: &str) -> bool {
    kind == MediaKind::Track
        && matches!(
            TrackId::from(id),
            TrackId::Outside(song)
                if song.service == SOUNDCLOUD && music::soundcloud_track(&song.id).is_some()
        )
}

/// A restored track may predate this session's permalink cache. Resolve it only
/// on explicit request, through the same public lookup used by its detail page.
#[async_trait]
impl ServerShares for AccountApi {
    fn can_share(&self, kind: MediaKind, id: &str) -> bool {
        public_recording(kind, id)
    }

    async fn server_share(&self, kind: MediaKind, id: &str) -> Result<String> {
        anyhow::ensure!(self.can_share(kind, id), "no public link for this item");
        self.track(id).await?;
        self.share_url(kind, id)
            .context("missing public soundcloud permalink")
    }
}

#[async_trait]
impl OutsideInPlaylists for AccountApi {
    fn takes(&self, service: &str) -> bool {
        service == YOUTUBE
            || self
                .0
                .guest
                .as_ref()
                .is_some_and(|catalog| service == catalog.service())
    }

    fn validate_new_playlist(&self, tracks: &[Track]) -> Result<()> {
        distinct_songs(tracks.iter().filter_map(|track| track.id.clone())).map(drop)
    }

    /// Adds the songs in one write, songs of the catalogue and outside YouTube songs alike, each
    /// with the text the listener saw. A song the playlist holds already keeps its place, and the
    /// first song refused stops the list there, with the ones before it still going in.
    /// A song shown exactly as a row this session removed from the playlist goes back as that
    /// row, which is how an Undo returns it whole.
    async fn add_songs(&self, playlist_id: &str, tracks: &[Track]) -> Result<Vec<TrackId>> {
        // The CLI supplies bare ids. Ask the owning catalogue for their metadata
        // before writing the playlist, just as for a bare video id.
        if !tracks.is_empty()
            && tracks
                .iter()
                .all(|track| track.name.is_empty() && track.id.is_some())
        {
            return self
                .add_ids(
                    playlist_id,
                    tracks.iter().filter_map(|track| track.id.clone()),
                )
                .await;
        }
        let id = playlist_uuid(playlist_id)?;
        let mut rows = Vec::with_capacity(tracks.len());
        let mut refused = None;
        for track in tracks {
            let made = if track.name.is_empty()
                && let Some(song) = track.id.clone()
            {
                let song = native(song);
                let kept = self.removed().named(id, &song);
                match kept {
                    Some(row) => Ok(row),
                    None => catalogued(self, &song).await,
                }
            } else {
                self.removed()
                    .find(id, track)
                    .map_or_else(|| Row::of(track), Ok)
            };
            match made {
                Ok(row) => rows.push(row),
                Err(error) => {
                    refused = Some(error);
                    break;
                }
            }
        }
        if rows.is_empty() {
            return refused.map_or(Ok(Vec::new()), Err);
        }
        self.append(id, self.sheet(id).await?, rows, refused).await
    }
}

#[async_trait]
impl music::features::PlaylistImport for AccountApi {
    fn mint_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    /// The API answers a repeated create with the playlist it already made, so a resent
    /// request is a success. An id another account holds answers 404, which stays an error.
    async fn create_with_id(&self, id: &str, name: &str, stop: &AtomicBool) -> Result<()> {
        let uuid = playlist_uuid(id)?;
        let name = fit(name, NAME_LENGTH);
        anyhow::ensure!(!name.is_empty(), "the playlist needs a name");
        let sheet: Sheet = self
            .write_unless_stopped(
                Method::POST,
                "/playlists",
                &serde_json::json!({ "id": uuid.to_string(), "name": name }),
                stop,
            )
            .await
            .context("musicat did not make the playlist")?;
        anyhow::ensure!(
            playlist_uuid(&sheet.id)? == uuid,
            "the musicat api made a different playlist"
        );
        Ok(())
    }

    async fn held(&self, playlist_id: &str) -> Result<Vec<TrackId>> {
        let sheet = self.sheet(playlist_uuid(playlist_id)?).await?;
        Ok(sheet.tracks.iter().filter_map(Row::track_id).collect())
    }

    /// A write the listener's own edit beat to the playlist is read and made again, a few
    /// times, before the conflict is handed back. Stop is heard before every read and write.
    async fn place(
        &self,
        playlist_id: &str,
        songs: &[Placed],
        stop: &AtomicBool,
    ) -> Result<Placement> {
        let id = playlist_uuid(playlist_id)?;
        let wanted: Vec<(Row, &Placed)> = songs
            .iter()
            .filter_map(|song| match Row::of(&song.track) {
                Ok(row) => Some((row, song)),
                Err(error) => {
                    log::warn!("playlists: an imported song cannot go in: {error:#}");
                    None
                }
            })
            .collect();
        if wanted.is_empty() {
            return Ok(Placement::default());
        }
        let mut tries = 0;
        loop {
            tries += 1;
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            let sheet = self.sheet_unless_stopped(id, Some(stop)).await?;
            let (updated, placement) = placed(sheet.tracks, &wanted);
            let Some(updated) = updated else {
                return Ok(placement);
            };
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            match self
                .replace_tracks(id, sheet.revision, &updated, Some(stop))
                .await
            {
                Ok(_) => return Ok(placement),
                Err(error) if Conflict::of(&error) && tries < PLACE_TRIES => {
                    log::info!("playlists: the playlist changed under an import write, again");
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn limit(&self) -> usize {
        SONGS
    }
}

#[async_trait]
impl PlaylistOrder for AccountApi {
    async fn reorder_playlist(
        &self,
        playlist_id: &str,
        seen: &[String],
        wanted: &[String],
    ) -> Result<()> {
        self.rewrite(playlist_id, |rows| reordered(rows, seen, wanted).map(Some))
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl PlaylistManagement for AccountApi {
    fn manages(&self, playlist_id: &str) -> bool {
        manages_playlist(self.0.client.playlist_management(), playlist_id)
    }

    fn name_limit(&self) -> usize {
        NAME_LENGTH
    }

    fn description_limit(&self) -> usize {
        DESCRIPTION_LENGTH
    }

    async fn update_playlist(
        &self,
        playlist_id: &str,
        revision: Option<&[u8]>,
        patch: &PlaylistPatch,
    ) -> Result<PlaylistDetail> {
        self.playlist_management()?;
        let id = playlist_uuid(playlist_id)?;
        let body = Patch::build(revision, patch)?;
        let sheet: Sheet = self
            .write(Method::PATCH, &format!("/playlists/{id}"), &body)
            .await
            .context("musicat did not update the playlist")?;
        Ok(self.detail(sheet).await)
    }

    async fn delete_playlist(&self, playlist_id: &str, revision: Option<&[u8]>) -> Result<()> {
        self.playlist_management()?;
        let id = playlist_uuid(playlist_id)?;
        let base_revision = base_revision(revision)?;
        let deleted: Deleted = self
            .write(
                Method::DELETE,
                &format!("/playlists/{id}"),
                &DeletePlaylist { base_revision },
            )
            .await
            .context("musicat did not delete the playlist")?;
        anyhow::ensure!(deleted.ok, "musicat did not confirm deleting the playlist");
        self.0.covers.0.invalidate_before_async(id, u64::MAX).await;
        Ok(())
    }
}

#[async_trait]
impl ManagedPlaylistCovers for AccountApi {
    async fn change_cover(
        &self,
        playlist_id: &str,
        revision: Option<&[u8]>,
        image: Option<&[u8]>,
    ) -> Result<PlaylistDetail> {
        self.managed_playlist_covers()?;
        let id = playlist_uuid(playlist_id)?;
        let seen = base_revision(revision)?;
        let canonical = id.to_string();
        match image {
            Some(bytes) => {
                let webp = encode_cover_webp(bytes.to_vec()).await?;
                let _ = self.upload_playlist_cover(&canonical, seen, &webp).await?;
            }
            None => {
                let _ = self.delete_playlist_cover(&canonical, seen).await?;
            }
        }
        let sheet = self.sheet(id).await?;
        Ok(self.detail(sheet).await)
    }
}

impl Patch {
    /// Validates and builds the `PATCH /playlists/:id` body from `revision` and `patch`. Refuses
    /// an empty patch, a missing or unreadable revision, a blank or over-long name, or a
    /// description past [`DESCRIPTION_LENGTH`] UTF-16 units.
    fn build(revision: Option<&[u8]>, patch: &PlaylistPatch) -> Result<Self> {
        let base_revision = base_revision(revision)?;
        anyhow::ensure!(
            !patch.is_empty(),
            "a playlist update must change at least one field"
        );
        let name = match &patch.name {
            Some(raw) => {
                let name = raw.trim();
                anyhow::ensure!(!name.is_empty(), "the playlist needs a name");
                anyhow::ensure!(
                    !name.chars().any(char::is_control),
                    "a musicat playlist name cannot hold control characters"
                );
                anyhow::ensure!(
                    name.encode_utf16().count() <= NAME_LENGTH,
                    "a musicat playlist name holds at most {NAME_LENGTH} UTF-16 units"
                );
                Some(name.to_owned())
            }
            None => None,
        };
        let description = match &patch.description {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let text = raw.trim();
                if text.is_empty() {
                    Some(None)
                } else {
                    anyhow::ensure!(
                        !text
                            .chars()
                            .any(|c| c.is_control() && c != '\n' && c != '\r'),
                        "a musicat playlist description cannot hold control characters"
                    );
                    anyhow::ensure!(
                        text.encode_utf16().count() <= DESCRIPTION_LENGTH,
                        "a musicat playlist description holds at most {DESCRIPTION_LENGTH} UTF-16 units"
                    );
                    Some(Some(text.to_owned()))
                }
            }
        };
        Ok(Self {
            base_revision,
            name,
            description,
        })
    }
}

impl<'a> Held<'a> {
    /// Reads a playlist id the app handed back. It is read the way every write reads it, so an
    /// id the API would take never goes to the catalogue, even when the API cannot find it.
    fn read(id: &'a str) -> Self {
        if let Ok(id) = Uuid::parse_str(id) {
            return Self::Account(id);
        }
        match linked_id(id) {
            Some(id) => Self::Linked(id),
            None => Self::Catalog(id),
        }
    }
}

/// The connected account's own id inside a linked id's text, read by the id's own reader.
fn linked_id(id: &str) -> Option<&str> {
    let linked = ItemId::read(id).linked_id()?.len();
    Some(&id[id.len() - linked..])
}

/// Marks the token of a linked playlist's next page as the connection's.
fn linked_page(token: Option<String>) -> Option<String> {
    token.map(|token| format!("{LINKED_PAGE}{token}"))
}

/// The connection's own token inside one [`linked_page`] marked, or `None` for a token of the
/// catalogue.
fn linked_token(continuation: &str) -> Option<&str> {
    continuation.strip_prefix(LINKED_PAGE)
}

/// The account connected beside the Musicat account, as that account reads it. Every read is
/// made for the Musicat account's own id, which the connection checks against the account it
/// was made for, and the token of a next page goes out marked so that it comes back here and
/// never to the catalogue.
struct Connection<'a> {
    library: &'a dyn LinkedLibrary,
    owner: &'a str,
}

impl<'a> Connection<'a> {
    /// The connection `library` as `owner` reads it, or [`NotConnected`] when no provider
    /// offers one.
    fn of(library: Option<&'a dyn LinkedLibrary>, owner: &'a str) -> Result<Self> {
        let library = library.ok_or_else(|| anyhow::Error::new(NotConnected))?;
        Ok(Self { library, owner })
    }

    async fn playlist(&self, id: &str) -> Result<PlaylistDetail> {
        let mut detail = self.library.playlist(self.owner, id).await?;
        detail.continuation = linked_page(detail.continuation);
        Ok(detail)
    }

    /// The page after the one that handed out `token`.
    async fn more(&self, token: &str) -> Result<(Vec<Track>, Option<String>)> {
        let (tracks, next) = self
            .library
            .playlist_continuation(self.owner, token)
            .await?;
        Ok((tracks, linked_page(next)))
    }

    async fn tracks(&self, id: &str) -> Result<Vec<Track>> {
        self.library.playlist_tracks(self.owner, id).await
    }
}

impl Row {
    /// The app's id for the song, whether or not it plays, so it can be named to remove or move
    /// it: a YouTube Music song as a song of the catalogue by its own id, and a SoundCloud song
    /// as an outside song of that service. `None` only for a source the app does not know.
    fn track_id(&self) -> Option<TrackId> {
        if self.provider_id.is_empty() {
            return None;
        }
        match self.source.as_str() {
            YOUTUBE_MUSIC => Some(TrackId::Provider(self.provider_id.clone())),
            SOUNDCLOUD => Some(TrackId::outside(SOUNDCLOUD, &self.provider_id)),
            _ => None,
        }
    }

    /// Only a recognized id in its own service's format can play.
    fn plays(&self) -> bool {
        match self.source.as_str() {
            YOUTUBE_MUSIC => video_id(&self.provider_id),
            SOUNDCLOUD => music::soundcloud_track(&self.provider_id).is_some(),
            _ => false,
        }
    }

    fn track(&self) -> Track {
        let id = self.track_id();
        let artists: Vec<ArtistRef> = match self.source == YOUTUBE_MUSIC {
            true => artist_refs(&self.artists),
            false => self
                .artists
                .iter()
                .map(|artist| ArtistRef {
                    name: artist.name.clone(),
                    id: artist
                        .provider_id
                        .as_deref()
                        .filter(|_| self.source == SOUNDCLOUD)
                        .and_then(soundcloud_artist)
                        .map(|id| ItemId::soundcloud(&id)),
                    ..ArtistRef::default()
                })
                .collect(),
        };
        let line = artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        Track {
            playable: id.is_some() && self.plays(),
            id,
            name: self.title.clone(),
            artists: line.into(),
            artist_refs: artists.into(),
            album: self.album.clone().unwrap_or_default().into(),
            cover: self.artwork_url.as_deref().map(Into::into),
            duration: Duration::from_millis(self.duration_ms.unwrap_or(0).into()),
            added_at: music::iso_8601_to_epoch(self.added_at.as_deref()),
            ..Track::default()
        }
    }

    /// Preserve the source and credits shown at add time. Undo also accepts opaque legacy ids.
    /// A song that is an account's own is refused, as [`shared`] tells.
    fn of(track: &Track) -> Result<Self> {
        anyhow::ensure!(
            shared(track),
            "a musicat playlist takes no song that is an account's own"
        );
        let (source, id) = match &track.id {
            Some(TrackId::Provider(id)) if video_id(id) => (YOUTUBE_MUSIC, id),
            Some(TrackId::Outside(song)) if song.service == YOUTUBE && video_id(&song.id) => {
                (YOUTUBE_MUSIC, &song.id)
            }
            Some(TrackId::Outside(song)) if song.service == SOUNDCLOUD && !song.id.is_empty() => {
                (SOUNDCLOUD, &song.id)
            }
            _ => {
                anyhow::bail!("unsupported song for a musicat playlist")
            }
        };
        let title = fit(&track.name, TITLE_LENGTH);
        anyhow::ensure!(
            !title.is_empty(),
            "a song needs its title to go in a musicat playlist"
        );
        let mut artists = match source {
            SOUNDCLOUD => normalized_credits(&track.artist_refs, |artist| {
                soundcloud_artist(artist.id.as_ref()?.soundcloud_id()?)
            }),
            _ => credits(&track.artist_refs),
        };
        let line = fit(&track.artists, ARTIST_LENGTH);
        if artists.is_empty() && !line.is_empty() {
            artists.push(Credited {
                name: line,
                provider_id: None,
            });
        }
        let album = fit(&track.album, TITLE_LENGTH);
        let duration_ms = u32::try_from(track.duration.as_millis())
            .ok()
            .filter(|ms| (1..=i32::MAX as u32).contains(ms));
        let artwork_url = track
            .cover
            .as_deref()
            .filter(|cover| artwork(cover))
            .map(str::to_owned);
        Ok(Self {
            source: source.to_owned(),
            provider_id: id.clone(),
            title,
            artists,
            album: (!album.is_empty()).then_some(album),
            duration_ms,
            artwork_url,
            added_at: None,
        })
    }

    /// Whether `track` is this row as the playlist's page lists it, leaving out when it was added.
    fn shows(&self, track: &Track) -> bool {
        Track {
            added_at: None,
            ..track.clone()
        } == self.track()
    }

    /// Whether two rows are the same song, which a playlist holds once.
    fn same(&self, other: &Self) -> bool {
        self.source == other.source
            && (self.provider_id == other.provider_id
                || (self.source == SOUNDCLOUD
                    && music::soundcloud_track(&self.provider_id).is_some_and(|number| {
                        Some(number) == music::soundcloud_track(&other.provider_id)
                    })))
    }
}

impl Removed {
    /// Keeps `rows` as just removed from `playlist`, each in place of any older copy of it.
    fn keep(&mut self, playlist: Uuid, rows: Vec<Row>) {
        for row in rows {
            self.0
                .retain(|(held, kept)| *held != playlist || !kept.same(&row));
            self.0.push_back((
                playlist,
                Row {
                    added_at: None,
                    ..row
                },
            ));
        }
        while self.0.len() > REMOVED {
            self.0.pop_front();
        }
    }

    /// The row removed from `playlist` that `track` shows exactly, as the page listed it. A
    /// SoundCloud row is matched by its id alone so a page that
    /// went stale after a failed read of the library still names the song the listener removed.
    fn find(&self, playlist: Uuid, track: &Track) -> Option<Row> {
        self.0
            .iter()
            .find(|(held, row)| {
                *held == playlist
                    && match row.source == SOUNDCLOUD {
                        true => row.track_id().is_some() && row.track_id() == track.id,
                        false => row.shows(track),
                    }
            })
            .map(|(_, row)| row.clone())
    }

    /// The row removed from `playlist` for `song`, by its normalized membership key. A song added
    /// by id carries no text of its own, so the row it left is the truest text there is for it.
    fn named(&self, playlist: Uuid, song: &TrackId) -> Option<Row> {
        let key = song.membership_key();
        self.0
            .iter()
            .find(|(held, row)| {
                *held == playlist
                    && row
                        .track_id()
                        .is_some_and(|id| id.membership_key().as_ref() == key.as_ref())
            })
            .map(|(_, row)| row.clone())
    }

    /// Forgets the rows of `playlist` that went back in.
    fn forget(&mut self, playlist: Uuid, back: &[Row]) {
        self.0
            .retain(|(held, kept)| *held != playlist || !back.iter().any(|row| row.same(kept)));
    }
}

/// The client every request goes through: no redirects, so the token never follows one, and
/// bounded waits.
pub(super) fn http() -> Result<&'static Client> {
    static CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            music::tls::preconfigure(Client::builder())
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_WAIT)
                .timeout(REQUEST_WAIT)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| anyhow!("cannot build the musicat api client: {error}"))
}

/// Whether a Musicat account with `playlist_management` manages `playlist_id`: only when the API
/// advertises playlist management and the id is a Musicat playlist UUID, never a catalogue id.
fn manages_playlist(playlist_management: bool, playlist_id: &str) -> bool {
    playlist_management && matches!(Held::read(playlist_id), Held::Account(_))
}

/// Whether the account offers [`ManagedPlaylistCovers`]: only when the API advertises both
/// playlist management and playlist covers.
fn supports_playlist_covers(playlist_management: bool, playlist_covers: bool) -> bool {
    playlist_management && playlist_covers
}

/// Whether a playlist from the API should fetch a private cached cover: only for an account-owned
/// playlist UUID with `has_cover == Some(true)`.
fn wants_cover(id: &str, has_cover: Option<bool>) -> bool {
    has_cover == Some(true) && matches!(Held::read(id), Held::Account(_))
}

/// Maps a Musicat playlist id and its optional `has_cover` flag to a [`CoverOrigin`]. An absent
/// flag stays [`CoverOrigin::Unknown`] for older API responses, `false` marks no custom cover,
/// and `true` marks an uploaded cover even when its download fails.
fn cover_origin_of(id: &str, has_cover: Option<bool>) -> CoverOrigin {
    if !matches!(Held::read(id), Held::Account(_)) {
        return CoverOrigin::Unknown;
    }
    match has_cover {
        Some(true) => CoverOrigin::Own { fallback: None },
        Some(false) => CoverOrigin::Provider,
        None => CoverOrigin::Unknown,
    }
}

/// Resolves private covers for `summaries` in order with at most `limit` concurrent downloads.
/// Skips playlists without `has_cover` or outside UUIDs, and resolves any failed download to
/// `None` so the caller falls back to the mosaic.
async fn resolve_covers<F, Fut>(
    summaries: &[Summary],
    limit: usize,
    fetch: F,
) -> Vec<Option<String>>
where
    F: Fn(String, u32) -> Fut,
    Fut: Future<Output = Option<String>> + Send + 'static,
{
    let mut covers = vec![None; summaries.len()];
    let semaphore = Arc::new(Semaphore::new(limit.max(1)));
    let mut tasks = JoinSet::new();
    for (index, summary) in summaries.iter().enumerate() {
        if !wants_cover(&summary.id, summary.has_cover) {
            continue;
        }
        let Ok(permit) = semaphore.clone().acquire_owned().await else {
            break;
        };
        let fut = fetch(summary.id.clone(), summary.revision);
        tasks.spawn(async move {
            let _permit = permit;
            (index, fut.await)
        });
    }
    while let Some(done) = tasks.join_next().await {
        if let Ok((index, cover)) = done {
            covers[index] = cover;
        }
    }
    covers
}

/// Converts raw cover image bytes into a square WebP on a blocking thread, preserving
/// [`music::cover::Unusable`] errors in the chain.
async fn encode_cover_webp(source: Vec<u8>) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || music::cover::square_webp(&source))
        .await
        .context("the playlist cover conversion stopped")?
}

/// Keeps a non-empty playlist description and turns a blank one into `None`.
fn clean_description(description: Option<String>) -> Option<String> {
    description.filter(|text| !text.trim().is_empty())
}

/// Decodes the 32-bit big-endian playlist revision that [`AccountApi::listed`] stored on a
/// [`Playlist`]. Refuses when no revision was carried or the bytes do not hold a `u32`, so a
/// write never invents or silently re-fetches a revision the listener did not see.
fn base_revision(revision: Option<&[u8]>) -> Result<u32> {
    let bytes = revision.context("missing musicat playlist revision")?;
    let bytes: [u8; 4] = bytes
        .try_into()
        .map_err(|_| anyhow!("unreadable musicat playlist revision"))?;
    Ok(u32::from_be_bytes(bytes))
}

/// A playlist id as the API names one, so nothing else ever reaches the request's path.
fn playlist_uuid(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).context("not a musicat playlist id")
}

/// Builds an error from an API refusal, attaching shared auth and rate-limit contexts before
/// handing other statuses to `map`.
pub(super) fn refusal_with(
    status: StatusCode,
    said: anyhow::Error,
    map: fn(StatusCode, anyhow::Error) -> anyhow::Error,
) -> anyhow::Error {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            said.context(SignInFailure(SignInProblem::Credentials))
        }
        StatusCode::TOO_MANY_REQUESTS => said.context(Throttled),
        _ => map(status, said),
    }
}

/// What a refusal of the API means on playlist and library routes, as an error a caller can act
/// on.
fn refused(status: StatusCode, refusal: Refusal) -> anyhow::Error {
    let said = anyhow!(
        "the musicat api answered {status}: {} {}",
        refusal.error,
        refusal.message
    );
    refusal_with(status, said, |status, said| match status {
        StatusCode::NOT_FOUND => said.context(Gone),
        StatusCode::CONFLICT => said.context(Conflict),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            said.context(music::RefusedWrite)
        }
        _ => said,
    })
}

/// A failed lookup can cut a batch short before the write. Only the resolved prefix
/// was sent, even when the server never returned its final revision.
fn append_error(error: anyhow::Error, attempted: &[Row]) -> anyhow::Error {
    if error.is::<music::UnconfirmedPlaylistWrite>() {
        return error.context(music::UnconfirmedAddition(
            attempted.iter().filter_map(Row::track_id).collect(),
        ));
    }
    error
}

/// Pending removals still have a provider row, even if the catalog is now unavailable.
/// The append checks duplicates again against the revision it writes.
async fn insert_missing(
    sheet: Sheet,
    song: &TrackId,
    insert: impl AsyncFnOnce(Sheet) -> Result<bool>,
) -> Result<bool> {
    let key = song.membership_key();
    if sheet
        .tracks
        .iter()
        .filter_map(Row::track_id)
        .any(|id| id.membership_key() == key)
    {
        return Ok(false);
    }
    insert(sheet).await
}

/// Skip existing songs before a failed catalogue lookup can block a later addition.
fn missing_songs(rows: &[Row], ids: &[TrackId]) -> Vec<TrackId> {
    let mut seen: HashSet<_> = rows
        .iter()
        .filter_map(Row::track_id)
        .map(native)
        .map(|id| id.membership_key().into_owned())
        .collect();
    ids.iter()
        .filter(|song| seen.insert(song.membership_key().into_owned()))
        .cloned()
        .collect()
}

/// Count the same recording only once, retaining its first spelling for lookup
/// and Undo. Apply the server limit before creating a destination or fetching ids.
fn distinct_songs(ids: impl Iterator<Item = TrackId>) -> Result<Vec<TrackId>> {
    let mut seen = HashSet::new();
    let mut songs = Vec::new();
    for id in ids.map(native) {
        if seen.insert(id.membership_key().into_owned()) {
            anyhow::ensure!(
                songs.len() < SONGS,
                "a musicat playlist holds at most {SONGS} songs"
            );
            songs.push(id);
        }
    }
    Ok(songs)
}

/// `rows` with each of `wanted` put after the nearest of its `after` songs still there, else
/// before the nearest of its `before` songs, else at the end, and the songs of `wanted` the
/// list holds afterwards. A song the list holds already keeps its place, and a new one that
/// would take the list past [`SONGS`] is left out and named as such. `None` when nothing is new.
fn placed(mut rows: Vec<Row>, wanted: &[(Row, &Placed)]) -> (Option<Vec<Row>>, Placement) {
    let place_of = |rows: &[Row], song: &TrackId| {
        let key = native(song.clone()).membership_key().into_owned();
        rows.iter().position(|row| {
            row.track_id()
                .is_some_and(|id| *native(id).membership_key() == key)
        })
    };
    let mut changed = false;
    let mut placement = Placement::default();
    for (row, song) in wanted {
        let held = rows.iter().any(|kept| kept.same(row));
        if !held && rows.len() >= SONGS {
            placement.no_room.extend(row.track_id());
            continue;
        }
        placement.placed.extend(row.track_id());
        if held {
            continue;
        }
        let at = song
            .after
            .iter()
            .find_map(|after| place_of(&rows, after).map(|at| at + 1))
            .or_else(|| {
                song.before
                    .iter()
                    .find_map(|before| place_of(&rows, before))
            })
            .unwrap_or(rows.len());
        rows.insert(at, row.clone());
        changed = true;
    }
    (changed.then_some(rows), placement)
}

/// Derive the acknowledgement from the same revision and normalized rows as the write.
fn append_change(held: Vec<Row>, rows: Vec<Row>) -> (Option<Vec<Row>>, Vec<Row>) {
    let start = held.len();
    let Some(updated) = appended(held, rows) else {
        return (None, Vec::new());
    };
    let inserted = updated[start..].to_vec();
    (Some(updated), inserted)
}

/// `rows` with `added` at the end, each song the list holds already left where it is. `None`
/// when nothing is new.
fn appended(mut rows: Vec<Row>, added: Vec<Row>) -> Option<Vec<Row>> {
    let held = rows.len();
    for row in added {
        if !rows.iter().any(|kept| kept.same(&row)) {
            rows.push(row);
        }
    }
    (rows.len() > held).then_some(rows)
}

/// `rows` without the songs `gone` names. `None` when it names none of them.
fn without(mut rows: Vec<Row>, gone: &[TrackId]) -> Option<Vec<Row>> {
    let held = rows.len();
    rows.retain(|row| !removed_row(row, gone));
    (rows.len() < held).then_some(rows)
}

/// Compare membership keys while keeping the exact row for Undo.
fn removed_row(row: &Row, gone: &[TrackId]) -> bool {
    row.track_id()
        .is_some_and(|id| gone.contains(id.membership_key().as_ref()))
}

/// `rows` in the order `wanted` names them. It refuses when the playlist no longer lists exactly
/// `seen`, or holds a song of a source the app does not know, whose place `wanted` could not say.
/// A YouTube song named as an outside one is the catalogue's song of the same id.
fn reordered(rows: Vec<Row>, seen: &[String], wanted: &[String]) -> Result<Vec<Row>> {
    let read = |ids: &[String]| -> Vec<String> {
        ids.iter()
            .map(|id| native(TrackId::from(id)).to_string())
            .collect()
    };
    let (seen, wanted) = (read(seen), read(wanted));
    let mut named = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(id) = row.track_id() else {
            anyhow::bail!(
                "a musicat playlist with a song of an unknown source cannot be reordered"
            );
        };
        named.push((id.to_string(), row));
    }
    anyhow::ensure!(
        named.iter().map(|(id, _)| id).eq(seen.iter()),
        "the musicat playlist changed somewhere else, so the order was not saved"
    );
    anyhow::ensure!(
        wanted.len() == named.len(),
        "the new order does not name the playlist's songs"
    );
    let mut by_id: HashMap<String, Row> = named.into_iter().collect();
    wanted
        .iter()
        .map(|id| {
            by_id
                .remove(id)
                .context("the new order does not name the playlist's songs")
        })
        .collect()
}

/// Text as the API keeps it: no control characters, trimmed, and at most `limit` UTF-16 units.
fn fit(text: &str, limit: usize) -> String {
    let mut units = 0;
    let text: String = text
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take_while(|c| {
            units += c.len_utf16();
            units <= limit
        })
        .collect();
    text.trim().to_owned()
}

/// A colon in a title can parse as an opaque URL. Only web links bypass blended search.
fn web_link(query: &str) -> bool {
    music::link::address(query)
        .is_some_and(|url| matches!(url.scheme(), "https" | "http") && url.has_host())
}

/// Whether the API takes `url` as a song's artwork.
fn artwork(url: &str) -> bool {
    url.encode_utf16().count() <= ARTWORK_LENGTH
        && url.strip_prefix("https://").is_some_and(|rest| {
            !rest.is_empty() && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
        })
}

/// `song` as a playlist's page names it: an outside YouTube song is the catalogue's song of the
/// same id, so a page or an Undo from before the catalogue became YouTube's still finds its row.
fn native(song: TrackId) -> TrackId {
    match song.service() == Some(YOUTUBE) {
        true => song.inside().unwrap_or(song),
        false => song,
    }
}

/// The row for a song by its exact source id, with the text the catalogue answers for
/// it. A song the catalogue cannot find, or answers for under another id, is refused rather than
/// written with text made up for it.
async fn catalogued(catalog: &dyn MusicApi, song: &TrackId) -> Result<Row> {
    anyhow::ensure!(
        song.provider().is_some_and(video_id) || song.service() == Some(SOUNDCLOUD),
        "unsupported playlist recording"
    );
    let track = catalog
        .track(&song.to_string())
        .await
        .context("cannot look up the song to add to the musicat playlist")?;
    anyhow::ensure!(
        track.id.as_ref() == Some(song),
        "the catalogue answered for another song than the one to add"
    );
    Row::of(&track)
}

/// Whether `track` may be named to Musicat's servers at all. One that is an account's own, as a
/// file it uploaded or a video of the connected account that nothing public was found for,
/// stays on this device: it is never saved, synced, kept in the history or put in a playlist
/// there. The provider that listed it says so in its kind, since its id reads like any other.
pub(crate) fn shared(track: &Track) -> bool {
    track.content_kind != ContentKind::Upload
}

/// Whether `id` has the form of a YouTube video id.
pub(crate) fn video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(id_byte)
}

/// Whether the `seed` collection `id` is the catalogue's own, rather than a SoundCloud set or
/// profile or one of the account's playlists.
fn catalog_collection(seed: RadioSeed, id: &str) -> bool {
    let held = match seed {
        RadioSeed::Playlist => Held::read(id),
        RadioSeed::Album | RadioSeed::Artist => Held::Catalog(id),
    };
    ItemId::read(id).soundcloud_id().is_none() && matches!(held, Held::Catalog(_))
}

/// Older clients also stored SoundCloud user URNs in credits; return the canonical positive
/// numeric spelling so artist links never carry leading zeroes the catalogue rejects.
fn soundcloud_artist(id: &str) -> Option<String> {
    let raw = id.strip_prefix("soundcloud:users:").unwrap_or(id);
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = raw.parse::<u64>().ok().filter(|number| *number > 0)?;
    Some(number.to_string())
}

/// Whether `id` has the form of a YouTube channel id, the id of an artist's page: `UC` and 22
/// more characters.
fn channel_id(id: &str) -> bool {
    id.len() == 24 && id.starts_with("UC") && id.bytes().all(id_byte)
}

/// Whether `b` is a character of a YouTube id.
fn id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// The YouTube artist credits of a song as the API keeps them, in their order: each name cut to
/// what the API keeps, an empty one left out with its id, and at most [`ARTISTS`]. A name is never
/// split, so one with a comma stays one credit. Only an artist page's own channel id goes with
/// it, whole: a local, empty or malformed id, or the id of a plain video channel that is not an
/// artist, leaves the name without one.
fn credits(refs: &[ArtistRef]) -> Vec<Credited> {
    normalized_credits(refs, |artist| {
        artist
            .id
            .as_ref()
            .filter(|id| !artist.channel && !id.is_local() && channel_id(id.as_str()))
            .map(|id| id.as_str().to_owned())
    })
}

/// Normalize each credit together with its own provider id before applying the limit.
fn normalized_credits(
    refs: &[ArtistRef],
    id: impl Fn(&ArtistRef) -> Option<String>,
) -> Vec<Credited> {
    refs.iter()
        .filter_map(|artist| {
            let name = fit(&artist.name, ARTIST_LENGTH);
            (!name.is_empty()).then(|| Credited {
                name,
                provider_id: id(artist),
            })
        })
        .take(ARTISTS)
        .collect()
}

/// The artists of a YouTube song from the credits the API kept, in their order. A credit links
/// to its artist only by a channel id of the right form, so text another client wrote never
/// becomes an id the catalogue is asked about; any other credit is its name alone.
fn artist_refs(credits: &[Credited]) -> Vec<ArtistRef> {
    credits
        .iter()
        .map(|credit| ArtistRef {
            name: credit.name.clone(),
            id: credit
                .provider_id
                .as_deref()
                .filter(|id| channel_id(id))
                .map(ItemId::provider),
            channel: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colon_separated_searches_still_reach_both_catalogues() {
        assert!(!web_link("Muse: Uprising"));
        assert!(!web_link("Artist:Title"));
        assert!(web_link("https://music.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(web_link("http://example.org/private?query=secret"));
    }

    /// Shared examples exercised against the API's routes in its private CI.
    pub(super) fn desktop_contract() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../contracts/desktop.json")).unwrap()
    }

    #[test]
    fn desktop_contract_renames_a_playlist() {
        let contract = desktop_contract();
        let sheet: Sheet = serde_json::from_value(contract["playlist"].clone()).unwrap();
        let patch = Patch {
            base_revision: sheet.revision - 1,
            name: Some(sheet.name),
            description: None,
        };
        assert_eq!(serde_json::to_value(patch).unwrap(), contract["patch"]);
        assert_eq!(sheet.description.as_deref(), Some("First mix"));
    }

    fn row(source: &str, id: &str) -> Row {
        Row {
            source: source.to_owned(),
            provider_id: id.to_owned(),
            title: format!("song {id}"),
            artists: Vec::new(),
            album: None,
            duration_ms: None,
            artwork_url: None,
            added_at: Some("2026-12-01T00:00:00.000Z".to_owned()),
        }
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.provider_id.as_str()).collect()
    }

    #[test]
    fn an_imported_song_lands_beside_its_nearest_remaining_neighbour() {
        const A: &str = "aaaaaaaaaaa";
        const B: &str = "bbbbbbbbbbb";
        const C: &str = "ccccccccccc";
        const D: &str = "ddddddddddd";
        const E: &str = "eeeeeeeeeee";
        let song = |id: &str| TrackId::Provider(id.to_owned());
        let placed_song = |after: &[&str], before: &[&str]| Placed {
            track: Track::default(),
            after: after.iter().map(|id| song(id)).collect(),
            before: before.iter().map(|id| song(id)).collect(),
        };
        let held = vec![row(YOUTUBE_MUSIC, A), row(YOUTUBE_MUSIC, C)];
        // B's earlier neighbour E was removed by the listener, so it goes after A
        let b = placed_song(&[E, A], &[C]);
        // D's earlier neighbours are gone, so it goes before C
        let d = placed_song(&[E], &[C]);
        // an outside YouTube spelling of a held song is that song
        let again = placed_song(&[], &[]);
        let wanted = [
            (row(YOUTUBE_MUSIC, B), &b),
            (row(YOUTUBE_MUSIC, D), &d),
            (row(YOUTUBE_MUSIC, A), &again),
        ];
        let (rows, held) = placed(held, &wanted);
        assert_eq!(ids(&rows.unwrap()), [A, B, D, C]);
        assert_eq!(held.placed, [song(B), song(D), song(A)]);
        assert!(held.no_room.is_empty());

        let (rows, _) = placed(vec![row(YOUTUBE_MUSIC, A)], &wanted[2..]);
        assert!(rows.is_none());
    }

    #[test]
    fn an_import_write_leaves_out_what_a_full_playlist_has_no_room_for() {
        let id = |n: usize| format!("{n:011}");
        let song = |n: usize| TrackId::Provider(id(n));
        let anywhere = Placed {
            track: Track::default(),
            after: Vec::new(),
            before: Vec::new(),
        };
        let wanted = [
            (row(YOUTUBE_MUSIC, &id(SONGS + 1)), &anywhere),
            (row(YOUTUBE_MUSIC, &id(1)), &anywhere),
            (row(YOUTUBE_MUSIC, &id(SONGS + 2)), &anywhere),
        ];
        // one place left: the first new song takes it, a held song stays, the next is left out
        let almost: Vec<Row> = (1..SONGS).map(|n| row(YOUTUBE_MUSIC, &id(n))).collect();
        let (rows, placement) = placed(almost, &wanted);
        assert_eq!(rows.unwrap().len(), SONGS);
        assert_eq!(placement.placed, [song(SONGS + 1), song(1)]);
        assert_eq!(placement.no_room, [song(SONGS + 2)]);

        // a full playlist is not written at all, so nothing is sent to fail again
        let full: Vec<Row> = (1..=SONGS).map(|n| row(YOUTUBE_MUSIC, &id(n))).collect();
        let (rows, placement) = placed(full, &wanted);
        assert!(rows.is_none());
        assert_eq!(placement.placed, [song(1)]);
        assert_eq!(placement.no_room, [song(SONGS + 1), song(SONGS + 2)]);
    }

    #[test]
    fn collection_radio_reaches_the_catalogue_only_for_its_own_collections() {
        let set = ItemId::soundcloud("123");
        for seed in [RadioSeed::Album, RadioSeed::Playlist, RadioSeed::Artist] {
            assert!(!catalog_collection(seed, set.as_str()));
            assert!(catalog_collection(seed, "VLPLabc"));
        }
        let own = "6f1c0c5e-8a5b-4a51-9b0e-2f6a1d2c3b4a";
        assert!(!catalog_collection(RadioSeed::Playlist, own));
    }

    /// Only a song of the catalogue has its page read through the catalogue's own details, so
    /// a SoundCloud song with a video-shaped id is never asked of the video catalogue.
    #[test]
    fn song_details_reach_the_catalogue_only_for_its_own_songs() {
        assert!(catalog_song("dQw4w9WgXcQ"));
        for outside in [
            TrackId::outside(SOUNDCLOUD, "123"),
            TrackId::outside(SOUNDCLOUD, "dQw4w9WgXcQ"),
            TrackId::outside(SOUNDCLOUD, "soundcloud:tracks:123"),
        ] {
            assert!(!catalog_song(&outside.to_string()));
        }
    }

    /// A video id in a SoundCloud row never falls through to the video catalogue.
    #[test]
    fn recordings_play_only_under_their_own_service() {
        for raw in ["123", "soundcloud:tracks:123"] {
            let song = row(SOUNDCLOUD, raw).track();
            assert!(song.playable);
            assert_eq!(song.id, Some(TrackId::outside(SOUNDCLOUD, raw)));
            let target = song.id.as_ref().unwrap().to_string();
            assert!(public_recording(MediaKind::Track, &target));
            assert!(!public_recording(MediaKind::Playlist, &target));
            assert_eq!(Row::of(&song).unwrap().provider_id, raw);
        }
        let youtube = row(YOUTUBE_MUSIC, "dQw4w9WgXcQ").track();
        assert_eq!(
            youtube.id,
            Some(TrackId::Provider("dQw4w9WgXcQ".to_owned()))
        );
        assert!(youtube.playable);
        let soundcloud = row(SOUNDCLOUD, "dQw4w9WgXcQ").track();
        assert_eq!(
            soundcloud.id,
            Some(TrackId::outside(SOUNDCLOUD, "dQw4w9WgXcQ"))
        );
        assert!(!soundcloud.playable);
        assert!(!public_recording(
            MediaKind::Track,
            &soundcloud.id.unwrap().to_string()
        ));
        assert!(!public_recording(MediaKind::Track, "dQw4w9WgXcQ"));
        let odd = row(YOUTUBE_MUSIC, "not a video").track();
        assert_eq!(odd.id, Some(TrackId::Provider("not a video".to_owned())));
        assert!(!odd.playable);
        let mut unknown = row("bandcamp", "1");
        unknown.artists.push(Credited {
            name: "Artist".into(),
            provider_id: Some("42".into()),
        });
        let track = unknown.track();
        assert_eq!(track.id, None);
        assert!(!track.playable);
        assert_eq!(track.artist_refs.last().unwrap().name, "Artist");
        assert_eq!(track.artist_refs.last().unwrap().id, None);
    }

    /// The same raw id can name different recordings. The source must survive both
    /// a Musicat playlist round trip and restoring a queue across launches.
    #[test]
    fn a_mixed_queue_resumes_on_the_original_recording() {
        let raw = "12345678901";
        let mut guest = row(SOUNDCLOUD, raw);
        guest.artists.push(Credited {
            name: "Artist".into(),
            provider_id: Some("42".into()),
        });
        let tracks = [
            row(YOUTUBE_MUSIC, raw),
            guest,
            row(YOUTUBE_MUSIC, "abcdefghijk"),
        ]
        .iter()
        .map(Row::track)
        .collect();
        let mut order = logic::queue::Order::<()>::new(false);
        assert_eq!(
            order.start(tracks, 0, None).unwrap().id,
            Some(TrackId::from(raw))
        );
        let current = order.advance().unwrap();
        assert!(current.playable);
        let saved = serde_json::to_vec(&order.record("musicat").unwrap()).unwrap();
        let mut restored = logic::queue::Order::<()>::new(false);
        let current = restored
            .revive(serde_json::from_slice(&saved).unwrap())
            .unwrap();
        assert_eq!(current.id, Some(TrackId::outside(SOUNDCLOUD, raw)));
        let written = Row::of(&current).unwrap();
        assert_eq!(written.source, SOUNDCLOUD);
        assert_eq!(written.artists[0].provider_id.as_deref(), Some("42"));
        assert_eq!(
            restored.advance().unwrap().id,
            Some(TrackId::from("abcdefghijk"))
        );
        assert_eq!(restored.previous().unwrap().id, current.id);
    }

    /// A playlist mixing both sources is named whole by the ids its page shows, so a SoundCloud
    /// song can be removed or moved, and every song keeps its source and its text.
    #[test]
    fn a_mixed_playlist_removes_and_reorders_by_the_ids_it_shows() {
        let mut soundcloud = row(SOUNDCLOUD, "293:track/1");
        soundcloud.album = Some("Tape".to_owned());
        soundcloud.artwork_url = Some("https://i1.sndcdn.com/a.jpg".to_owned());
        let rows = vec![soundcloud.clone(), row(YOUTUBE_MUSIC, "aaaaaaaaaaa")];
        let shown: Vec<String> = rows
            .iter()
            .map(|row| row.track().id.unwrap().to_string())
            .collect();
        let wanted = [shown[1].clone(), shown[0].clone()];
        let moved = reordered(rows.clone(), &shown, &wanted).unwrap();
        assert_eq!(ids(&moved), ["aaaaaaaaaaa", "293:track/1"]);
        assert_eq!(moved[1], soundcloud);
        let gone = [TrackId::from(shown[0].as_str())];
        assert_eq!(ids(&without(rows, &gone).unwrap()), ["aaaaaaaaaaa"]);
    }

    /// A write sends back every song it does not change, including one that does not play, and
    /// never the date the API keeps by itself.
    #[test]
    fn a_song_that_does_not_play_survives_every_write() {
        let rows = vec![row(SOUNDCLOUD, "123"), row(YOUTUBE_MUSIC, "aaaaaaaaaaa")];
        let added = appended(rows.clone(), vec![row(YOUTUBE_MUSIC, "bbbbbbbbbbb")]).unwrap();
        assert_eq!(ids(&added), ["123", "aaaaaaaaaaa", "bbbbbbbbbbb"]);
        let left = without(rows, &[TrackId::from("aaaaaaaaaaa"), TrackId::from("123")]).unwrap();
        assert_eq!(ids(&left), ["123"]);
        let sent = serde_json::to_value(&left[0]).unwrap();
        assert!(sent.get("added_at").is_none());
    }

    #[test]
    fn import_capacity_counts_distinct_recordings_before_creation() {
        let ids = || (1..=SONGS).map(|id| TrackId::outside(SOUNDCLOUD, id.to_string()));
        let legacy = TrackId::outside(SOUNDCLOUD, "soundcloud:tracks:1");
        let songs = distinct_songs(std::iter::once(legacy.clone()).chain(ids())).unwrap();
        assert_eq!(songs.len(), SONGS);
        assert_eq!(songs[0], legacy);
        assert!(distinct_songs(ids().chain([TrackId::from("another")])).is_err());
    }

    /// The API holds each song once, so a song already in keeps its place and a write that
    /// changes nothing is not sent.
    #[tokio::test]
    async fn existing_destination_needs_no_catalog_lookup() {
        let rows = [row(YOUTUBE_MUSIC, "aaaaaaaaaaa")];
        let song = native(TrackId::outside(YOUTUBE, "aaaaaaaaaaa"));
        let sheet = |tracks| Sheet {
            id: String::new(),
            name: String::new(),
            description: None,
            revision: 1,
            updated_at: String::new(),
            has_cover: None,
            tracks,
        };
        let missing = async |_| anyhow::bail!("catalog unavailable");
        assert!(
            !insert_missing(sheet(rows.into()), &song, missing)
                .await
                .unwrap()
        );
        assert!(insert_missing(sheet(vec![]), &song, missing).await.is_err());
        let legacy = vec![row(SOUNDCLOUD, "soundcloud:tracks:42")];
        let numeric = TrackId::outside(SOUNDCLOUD, "42");
        assert!(
            !insert_missing(sheet(legacy.clone()), &numeric, missing)
                .await
                .unwrap()
        );
        assert!(
            insert_missing(sheet(legacy), &TrackId::Provider("42".into()), missing)
                .await
                .is_err()
        );
    }

    #[test]
    fn lost_reply_only_covers_the_resolved_prefix() {
        let rows = [
            row(YOUTUBE_MUSIC, "aaaaaaaaaaa"),
            row(YOUTUBE_MUSIC, "bbbbbbbbbbb"),
        ];
        let lost = anyhow::anyhow!("lost reply").context(music::UnconfirmedPlaylistWrite);
        let error = append_error(lost, &rows[..1]);
        assert_eq!(
            error
                .downcast_ref::<music::UnconfirmedAddition>()
                .unwrap()
                .0,
            [rows[0].track_id().unwrap()]
        );
        assert!(error.is::<music::UnconfirmedPlaylistWrite>());
    }

    #[test]
    fn a_song_goes_in_once() {
        let rows = vec![row(YOUTUBE_MUSIC, "aaaaaaaaaaa")];
        assert_eq!(
            appended(rows.clone(), vec![row(YOUTUBE_MUSIC, "aaaaaaaaaaa")]),
            None
        );
        let added = appended(
            rows.clone(),
            vec![
                row(YOUTUBE_MUSIC, "bbbbbbbbbbb"),
                row(YOUTUBE_MUSIC, "bbbbbbbbbbb"),
            ],
        )
        .unwrap();
        assert_eq!(ids(&added), ["aaaaaaaaaaa", "bbbbbbbbbbb"]);
        assert_eq!(without(rows, &[TrackId::from("ccccccccccc")]), None);
    }

    #[test]
    fn a_reorder_lands_only_on_the_list_the_listener_saw() {
        let rows = vec![
            row(YOUTUBE_MUSIC, "aaaaaaaaaaa"),
            row(YOUTUBE_MUSIC, "bbbbbbbbbbb"),
        ];
        let seen = ["aaaaaaaaaaa".to_owned(), "bbbbbbbbbbb".to_owned()];
        let wanted = ["bbbbbbbbbbb".to_owned(), "aaaaaaaaaaa".to_owned()];
        let moved = reordered(rows.clone(), &seen, &wanted).unwrap();
        assert_eq!(ids(&moved), ["bbbbbbbbbbb", "aaaaaaaaaaa"]);
        assert!(reordered(rows.clone(), &wanted, &seen).is_err());
        assert!(reordered(rows.clone(), &seen, &["aaaaaaaaaaa".to_owned()]).is_err());
        assert!(
            reordered(
                rows,
                &seen,
                &["aaaaaaaaaaa".to_owned(), "aaaaaaaaaaa".to_owned()]
            )
            .is_err()
        );
        let unknown = vec![row("bandcamp", "1"), row(YOUTUBE_MUSIC, "aaaaaaaaaaa")];
        assert!(reordered(unknown, &[], &[]).is_err());
    }

    /// Text is cut by the UTF-16 units the API counts, never inside a character.
    #[test]
    fn text_fits_what_the_api_keeps() {
        assert_eq!(fit("  a\u{0}b\n ", 10), "a b");
        assert_eq!(fit("😀😀", 3), "😀");
        assert_eq!(fit(&"x".repeat(250), NAME_LENGTH).len(), NAME_LENGTH);
    }

    #[test]
    fn empty_normalized_soundcloud_credit_does_not_shift_artist_ids() {
        let track = Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, "42")),
            ..song(vec![
                credit("\x01", Some(ItemId::soundcloud("1"))),
                credit("Real", Some(ItemId::soundcloud("2"))),
            ])
        };
        let artists = Row::of(&track).unwrap().artists;
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Real");
        assert_eq!(artists[0].provider_id.as_deref(), Some("2"));
    }

    /// Undo preserves even a legacy opaque id that cannot be played.
    #[test]
    fn an_undo_puts_a_soundcloud_song_back_as_it_was() {
        let mut kept = row(SOUNDCLOUD, "293:track/1");
        kept.artists = vec![Credited {
            name: "Someone".to_owned(),
            provider_id: None,
        }];
        kept.album = Some("Tape".to_owned());
        kept.duration_ms = Some(3000);
        kept.artwork_url = Some("https://i1.sndcdn.com/a.jpg".to_owned());
        let shown = kept.track();
        let back = Row::of(&shown).unwrap();
        assert_eq!(
            back,
            Row {
                added_at: None,
                ..kept
            }
        );
        assert!(!back.track().playable);
    }

    /// An Undo hands back the removed row whole, artist ids included, but only for the song
    /// shown as the row was (a SoundCloud song by its id alone), only in its own playlist, and
    /// only once.
    #[test]
    fn an_undo_keeps_the_artist_ids_of_the_removed_row() {
        let playlist = Uuid::from_u128(1);
        let mut kept = row(SOUNDCLOUD, "293:track/1");
        kept.artists = vec![Credited {
            name: "Someone".to_owned(),
            provider_id: Some("soundcloud:users:42".to_owned()),
        }];
        let shown = kept.track();
        assert_eq!(shown.artist_refs[0].id, Some(ItemId::soundcloud("42")));
        let mut removed = Removed::default();
        removed.keep(playlist, vec![kept.clone()]);

        assert_eq!(removed.find(Uuid::from_u128(2), &shown), None);
        let stale = Track {
            name: "Other title".to_owned(),
            ..shown.clone()
        };
        let other = Track {
            id: Some(TrackId::outside(SOUNDCLOUD, "293:track/2")),
            ..shown.clone()
        };
        assert_eq!(removed.find(playlist, &other), None);
        assert_eq!(removed.find(Uuid::from_u128(2), &stale), None);
        let stale_back = removed.find(playlist, &stale).unwrap();
        assert_eq!(
            stale_back.artists[0].provider_id.as_deref(),
            Some("soundcloud:users:42")
        );
        let back = removed.find(playlist, &shown).unwrap();
        assert_eq!(
            back,
            Row {
                added_at: None,
                ..kept
            }
        );
        removed.forget(playlist, &[back]);
        assert_eq!(removed.find(playlist, &shown), None);

        let video = row(YOUTUBE_MUSIC, "aaaaaaaaaaa");
        removed.keep(playlist, vec![video.clone()]);
        let renamed = Track {
            name: "Other title".to_owned(),
            ..video.track()
        };
        assert_eq!(removed.find(playlist, &renamed), None);
        assert!(removed.find(playlist, &video.track()).is_some());
    }

    #[test]
    fn playlist_writes_require_a_title_and_supported_source() {
        let mut track = Track {
            id: Some(TrackId::outside(YOUTUBE, "aaaaaaaaaaa")),
            name: "Song".to_owned(),
            artists: "Someone".into(),
            cover: Some("http://example.com/cover.jpg".into()),
            duration: Duration::from_secs(3),
            ..Track::default()
        };
        let made = Row::of(&track).unwrap();
        assert_eq!(made.source, YOUTUBE_MUSIC);
        assert_eq!(made.artists[0].name, "Someone");
        assert_eq!(made.duration_ms, Some(3000));
        assert_eq!(made.artwork_url, None);
        track.name = " ".to_owned();
        assert!(Row::of(&track).is_err());
        track.name = "Song".to_owned();
        track.id = Some(TrackId::outside("tidal", "aaaaaaaaaaa"));
        assert!(Row::of(&track).is_err());
        track.id = Some(TrackId::from("upload"));
        assert!(Row::of(&track).is_err());
    }

    #[test]
    fn append_acknowledges_only_recordings_missing_from_the_saved_revision() {
        let legacy = row(SOUNDCLOUD, "soundcloud:tracks:42");
        let same = row(SOUNDCLOUD, "42");
        let new = row(SOUNDCLOUD, "43");
        assert_eq!(
            append_change(vec![legacy.clone()], vec![same.clone()]),
            (None, vec![])
        );
        let (written, confirmed) =
            append_change(vec![legacy.clone()], vec![same, new.clone(), new.clone()]);
        assert_eq!(written.unwrap(), [legacy, new.clone()]);
        assert_eq!(confirmed, [new]);
    }

    #[test]
    fn legacy_soundcloud_urn_prevents_duplicate_append_without_rewriting_the_row() {
        let legacy = row(SOUNDCLOUD, "soundcloud:tracks:1234");
        let numeric = row(SOUNDCLOUD, "1234");
        assert!(appended(vec![legacy.clone()], vec![numeric]).is_none());
        let other = row(SOUNDCLOUD, "1235");
        let result = appended(vec![legacy.clone()], vec![other.clone()]).unwrap();
        assert_eq!(result, [legacy, other.clone()]);
        let gone = [TrackId::outside(SOUNDCLOUD, "1234")];
        assert_eq!(without(result, &gone).unwrap(), [other]);
    }

    /// A song of the catalogue and the outside YouTube song of the same video are one row, which
    /// the page names by the catalogue's id. Nothing but a YouTube video id goes in, so a song of
    /// another service never lands as a YouTube one.
    #[test]
    fn a_catalogue_song_and_an_outside_youtube_song_are_one_row() {
        let track = Track {
            id: Some(TrackId::Provider("aaaaaaaaaaa".to_owned())),
            name: "Song".to_owned(),
            artists: "Someone".into(),
            album: "Record".into(),
            cover: Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg".into()),
            duration: Duration::from_secs(200),
            ..Track::default()
        };
        let made = Row::of(&track).unwrap();
        let outside = Track {
            id: Some(TrackId::outside(YOUTUBE, "aaaaaaaaaaa")),
            ..track.clone()
        };
        assert_eq!(Row::of(&outside).unwrap(), made);
        assert_eq!(
            missing_songs(
                std::slice::from_ref(&made),
                &[
                    "aaaaaaaaaaa".into(),
                    "bbbbbbbbbbb".into(),
                    "bbbbbbbbbbb".into()
                ]
            ),
            vec![TrackId::Provider("bbbbbbbbbbb".into())]
        );
        assert_eq!(made.source, YOUTUBE_MUSIC);
        assert_eq!(made.album.as_deref(), Some("Record"));
        assert_eq!(made.duration_ms, Some(200_000));
        assert_eq!(
            made.artwork_url.as_deref(),
            Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg")
        );
        let shown = made.track();
        assert_eq!(shown.id, track.id);
        assert!(shown.playable);
        assert_eq!(Row::of(&shown).unwrap(), made);
        assert!(appended(vec![made], vec![Row::of(&outside).unwrap()]).is_none());

        for id in [
            TrackId::Provider("4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            TrackId::outside("spotify", "aaaaaaaaaaa"),
            TrackId::outside("soundcloud", ""),
            TrackId::Local("a.flac".into()),
            TrackId::Station("https://radio.example/stream".to_owned()),
        ] {
            let other = Track {
                id: Some(id),
                ..track.clone()
            };
            assert!(Row::of(&other).is_err());
        }
    }

    /// A page or an Undo that still names a YouTube song as an outside one removes and moves
    /// the same row the catalogue's id does, and a SoundCloud song keeps its own id beside it.
    #[test]
    fn an_outside_youtube_name_finds_the_catalogue_row() {
        let rows = vec![
            row(YOUTUBE_MUSIC, "aaaaaaaaaaa"),
            row(SOUNDCLOUD, "aaaaaaaaaaa"),
            row(YOUTUBE_MUSIC, "bbbbbbbbbbb"),
        ];
        let outside = TrackId::outside(YOUTUBE, "aaaaaaaaaaa");
        let gone = [native(outside.clone())];
        assert_eq!(gone[0], TrackId::Provider("aaaaaaaaaaa".to_owned()));
        let left = without(rows.clone(), &gone).unwrap();
        assert_eq!(
            left.iter()
                .map(|row| row.source.as_str())
                .collect::<Vec<_>>(),
            [SOUNDCLOUD, YOUTUBE_MUSIC]
        );
        let soundcloud = TrackId::outside(SOUNDCLOUD, "aaaaaaaaaaa");
        assert_eq!(native(soundcloud.clone()), soundcloud);

        let seen = [
            outside.to_string(),
            soundcloud.to_string(),
            "bbbbbbbbbbb".to_owned(),
        ];
        let wanted = [
            "bbbbbbbbbbb".to_owned(),
            "aaaaaaaaaaa".to_owned(),
            soundcloud.to_string(),
        ];
        let moved = reordered(rows, &seen, &wanted).unwrap();
        assert_eq!(
            moved
                .iter()
                .map(|row| (row.source.as_str(), row.provider_id.as_str()))
                .collect::<Vec<_>>(),
            [
                (YOUTUBE_MUSIC, "bbbbbbbbbbb"),
                (YOUTUBE_MUSIC, "aaaaaaaaaaa"),
                (SOUNDCLOUD, "aaaaaaaaaaa"),
            ]
        );
    }

    /// A song added back by id after a removal is the row it was, artist ids included, only in
    /// its own playlist, and a SoundCloud song is never taken for the YouTube video of its id.
    #[test]
    fn a_song_added_back_by_id_is_the_row_it_was() {
        let playlist = Uuid::from_u128(1);
        let mut kept = row(YOUTUBE_MUSIC, "aaaaaaaaaaa");
        kept.artists = vec![Credited {
            name: "Someone".to_owned(),
            provider_id: Some("UCchannel".to_owned()),
        }];
        let mut removed = Removed::default();
        removed.keep(playlist, vec![kept.clone(), row(SOUNDCLOUD, "bbbbbbbbbbb")]);
        let song = native(TrackId::outside(YOUTUBE, "aaaaaaaaaaa"));
        assert_eq!(
            removed.named(playlist, &song),
            Some(Row {
                added_at: None,
                ..kept
            })
        );
        assert_eq!(removed.named(Uuid::from_u128(2), &song), None);
        let video = TrackId::Provider("bbbbbbbbbbb".to_owned());
        assert_eq!(removed.named(playlist, &video), None);
        assert!(
            removed
                .named(playlist, &TrackId::outside(SOUNDCLOUD, "bbbbbbbbbbb"))
                .is_some()
        );
    }

    #[test]
    fn bare_id_add_restores_removed_soundcloud_row_across_equivalent_spellings() {
        let playlist = Uuid::from_u128(1);
        let mut legacy = row(SOUNDCLOUD, "soundcloud:tracks:42");
        legacy.title = "Saved Title".to_owned();
        legacy.artists = vec![Credited {
            name: "Someone".to_owned(),
            provider_id: Some("soundcloud:users:00042".to_owned()),
        }];
        let mut removed = Removed::default();
        removed.keep(playlist, vec![legacy.clone()]);

        let restored = removed
            .named(playlist, &TrackId::outside(SOUNDCLOUD, "42"))
            .unwrap();
        assert_eq!(
            restored,
            Row {
                added_at: None,
                ..legacy
            }
        );
        assert_eq!(
            removed.named(Uuid::from_u128(2), &TrackId::outside(SOUNDCLOUD, "42")),
            None
        );
        assert_eq!(
            removed.named(playlist, &TrackId::Provider("42".to_owned())),
            None
        );
        removed.forget(playlist, &[restored]);
        assert_eq!(
            removed.named(playlist, &TrackId::outside(SOUNDCLOUD, "42")),
            None
        );

        let numeric = row(SOUNDCLOUD, "99");
        removed.keep(playlist, vec![numeric.clone()]);
        assert_eq!(
            removed.named(
                playlist,
                &TrackId::outside(SOUNDCLOUD, "soundcloud:tracks:99")
            ),
            Some(Row {
                added_at: None,
                ..numeric
            })
        );
    }

    #[test]
    fn soundcloud_artist_links_use_canonical_numeric_ids_while_undo_preserves_stored_row() {
        let playlist = Uuid::from_u128(1);
        let mut kept = row(SOUNDCLOUD, "42");
        kept.artists = vec![
            Credited {
                name: "Padded URN".to_owned(),
                provider_id: Some("soundcloud:users:00042".to_owned()),
            },
            Credited {
                name: "Padded Numeric".to_owned(),
                provider_id: Some("0007".to_owned()),
            },
            Credited {
                name: "Zero".to_owned(),
                provider_id: Some("soundcloud:users:0".to_owned()),
            },
        ];
        let shown = kept.track();
        assert_eq!(shown.artist_refs[0].id, Some(ItemId::soundcloud("42")));
        assert_eq!(shown.artist_refs[1].id, Some(ItemId::soundcloud("7")));
        assert_eq!(shown.artist_refs[2].id, None);

        let mut removed = Removed::default();
        removed.keep(playlist, vec![kept]);
        let back = removed.find(playlist, &shown).unwrap();
        assert_eq!(
            back.artists[0].provider_id.as_deref(),
            Some("soundcloud:users:00042")
        );

        let rewritten = Track {
            id: Some(TrackId::outside(SOUNDCLOUD, "42")),
            ..song(vec![
                credit("Padded", Some(ItemId::soundcloud("00042"))),
                credit("Zero", Some(ItemId::soundcloud("0"))),
            ])
        };
        let credits = Row::of(&rewritten).unwrap().artists;
        assert_eq!(credits[0].provider_id.as_deref(), Some("42"));
        assert_eq!(credits[1].provider_id, None);
    }

    /// An artist page's channel id, shared with the library tests.
    pub(super) const CHANNEL: &str = "UCabcdefghijklmnopqrstuv";

    pub(super) fn credit(name: &str, id: Option<ItemId>) -> ArtistRef {
        ArtistRef {
            name: name.to_owned(),
            id,
            channel: false,
        }
    }

    /// A YouTube song credited to `refs`.
    pub(super) fn song(refs: Vec<ArtistRef>) -> Track {
        Track {
            id: Some(TrackId::Provider("aaaaaaaaaaa".to_owned())),
            name: "Song".to_owned(),
            artist_refs: refs.into(),
            ..Track::default()
        }
    }

    /// A YouTube song's credits survive a write and a read in order: an artist's channel id goes
    /// whole, a comma stays inside its name, and a local, malformed, non-artist or video channel
    /// id is dropped, as is an empty name.
    #[test]
    fn youtube_artist_credits_survive_a_write_and_a_read() {
        let uploader = ArtistRef {
            channel: true,
            ..credit("Uploader", Some(ItemId::provider(CHANNEL)))
        };
        let made = Row::of(&song(vec![
            credit("Tyler, The Creator", Some(ItemId::provider(CHANNEL))),
            credit("Featured", None),
            credit("Folder", Some(ItemId::local(CHANNEL))),
            credit("Album", Some(ItemId::provider("MPREb_abcdefghijk"))),
            credit("Cut", Some(ItemId::provider(&CHANNEL[..20]))),
            uploader,
            credit(" ", Some(ItemId::provider(CHANNEL))),
        ]))
        .unwrap();
        let ids: Vec<_> = made
            .artists
            .iter()
            .map(|a| a.provider_id.as_deref())
            .collect();
        assert_eq!(ids, [Some(CHANNEL), None, None, None, None, None]);
        let shown = made.track();
        assert_eq!(
            &*shown.artists,
            "Tyler, The Creator, Featured, Folder, Album, Cut, Uploader"
        );
        assert_eq!(Row::of(&shown).unwrap().artists, made.artists);
    }

    /// Credits keep to the API's limits, each name cut and its id whole, and a song with no
    /// credits keeps its artist line as one name.
    #[test]
    fn youtube_artist_credits_keep_to_the_api_limits() {
        let long = credit(
            &"x".repeat(ARTIST_LENGTH + 5),
            Some(ItemId::provider(CHANNEL)),
        );
        let kept = credits(&vec![long; ARTISTS + 5]);
        assert_eq!(kept.len(), ARTISTS);
        assert_eq!(kept[0].name.encode_utf16().count(), ARTIST_LENGTH);
        assert_eq!(kept[0].provider_id.as_deref(), Some(CHANNEL));

        let line = Track {
            artists: "One, Two".into(),
            ..song(Vec::new())
        };
        let written = Row::of(&line).unwrap().artists;
        assert_eq!(written.len(), 1);
        assert_eq!(
            (written[0].name.as_str(), written[0].provider_id.as_deref()),
            ("One, Two", None)
        );
    }

    /// A stored credit links only by a channel id of the right form, and a SoundCloud song's
    /// artists go in as names alone.
    #[test]
    fn only_a_youtube_channel_id_links_a_stored_artist() {
        let stored = |id: &str| Credited {
            name: "A".to_owned(),
            provider_id: Some(id.to_owned()),
        };
        let read = artist_refs(&[
            stored(CHANNEL),
            stored("UCchannel"),
            stored("soundcloud:users:42"),
        ]);
        let ids: Vec<_> = read.into_iter().map(|artist| artist.id).collect();
        assert_eq!(ids, [Some(ItemId::provider(CHANNEL)), None, None]);

        let soundcloud = Track {
            id: Some(TrackId::outside(SOUNDCLOUD, "293:track/1")),
            ..song(vec![credit("Someone", Some(ItemId::provider(CHANNEL)))])
        };
        assert_eq!(Row::of(&soundcloud).unwrap().artists[0].provider_id, None);
    }

    #[test]
    fn a_playlist_id_never_reaches_the_path_unchecked() {
        assert!(playlist_uuid("../me").is_err());
        assert!(playlist_uuid("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11").is_ok());
    }

    /// Every id the writes would send to the API is read as the account's, so a Musicat playlist
    /// id never reaches the public catalogue, and a catalogue playlist never reaches the API.
    #[test]
    fn a_playlist_goes_where_its_id_says() {
        let musicat = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
        for id in [musicat, &musicat.to_ascii_uppercase()] {
            assert_eq!(Held::read(id), Held::Account(playlist_uuid(id).unwrap()));
        }
        for id in [
            "VLPL4fGSI1pDJn6O1LS0XSdF3RyO0Rq_LDeI",
            "RDCLAK5uy_k",
            "LM",
            "../me",
        ] {
            assert_eq!(Held::read(id), Held::Catalog(id));
            assert!(playlist_uuid(id).is_err());
        }
    }

    /// A playlist listed through the connected account goes to that connection under the
    /// account's own id, never to the API or to the guest catalogue, and has no public address,
    /// radio or cover of the account's to offer. The same playlist read as a guest keeps going
    /// to the catalogue.
    #[test]
    fn a_linked_playlist_goes_to_the_connection_alone() {
        for raw in ["PLprivate123", "LM"] {
            let linked = ItemId::linked(raw).to_string();
            assert_eq!(Held::read(&linked), Held::Linked(raw));
            assert!(playlist_uuid(&linked).is_err());
            assert!(!catalog_collection(RadioSeed::Playlist, &linked));
            assert_eq!(Held::read(raw), Held::Catalog(raw));
        }

        // the next page of a linked playlist is asked of the connection that handed it out
        let token = linked_page(Some("4qmFsgI".to_owned())).unwrap();
        assert_eq!(linked_token(&token), Some("4qmFsgI"));
        assert_eq!(linked_token("4qmFsgI"), None);
        assert_eq!(linked_page(None), None);
    }

    /// A connection that answers for one Musicat account, as the real one does, until it is
    /// ended, and notes what it was asked.
    #[derive(Default)]
    struct FakeConnection {
        ended: std::sync::atomic::AtomicBool,
        asked: Mutex<Vec<String>>,
    }

    impl FakeConnection {
        fn answer<T>(&self, owner: &str, asked: String, answer: T) -> Result<T> {
            let live = owner == "musicat-a" && !self.ended.load(Ordering::Relaxed);
            anyhow::ensure!(live, NotConnected);
            self.asked.lock().unwrap().push(asked);
            Ok(answer)
        }

        fn row(id: &str) -> Track {
            Track {
                id: Some(TrackId::Provider(id.to_owned())),
                name: "Song".to_owned(),
                ..Track::default()
            }
        }
    }

    #[async_trait]
    impl LinkedLibrary for FakeConnection {
        fn sign_in_options(&self) -> Vec<music::SignIn> {
            Vec::new()
        }

        async fn connect(
            &self,
            _owner: &str,
            _method: music::SignIn,
            _prompt: music::PromptSink,
            _input: music::InputSource,
        ) -> Result<UserProfile> {
            anyhow::bail!("no sign-in here")
        }

        fn keep(&self) -> Result<()> {
            Ok(())
        }

        fn abandon(&self) {}

        fn epoch(&self) -> u64 {
            0
        }

        async fn restore(&self, _owner: &str, _epoch: u64) -> Result<music::linked::Link> {
            Ok(music::linked::Link::Absent)
        }

        fn release(&self) {
            self.ended.store(true, Ordering::Relaxed);
        }

        fn disconnect(&self) -> Result<()> {
            self.ended.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn stored(&self) -> Option<music::linked::Stored> {
            None
        }

        async fn playlists(&self, owner: &str) -> Result<Vec<Playlist>> {
            self.answer(owner, "playlists".to_owned(), Vec::new())
        }

        async fn albums(&self, owner: &str) -> Result<Vec<Album>> {
            self.answer(owner, "albums".to_owned(), Vec::new())
        }

        async fn playlist(&self, owner: &str, id: &str) -> Result<PlaylistDetail> {
            let detail = PlaylistDetail {
                playlist: Playlist {
                    id: ItemId::linked(id),
                    ..Playlist::default()
                },
                tracks: vec![Self::row("aaaaaaaaaaa")],
                continuation: Some("4qmFsgI".to_owned()),
            };
            self.answer(owner, format!("playlist {id}"), detail)
        }

        async fn playlist_continuation(
            &self,
            owner: &str,
            token: &str,
        ) -> Result<(Vec<Track>, Option<String>)> {
            let page = (vec![Self::row("bbbbbbbbbbb")], None);
            self.answer(owner, format!("more {token}"), page)
        }

        async fn playlist_tracks(&self, owner: &str, id: &str) -> Result<Vec<Track>> {
            self.answer(
                owner,
                format!("tracks {id}"),
                vec![Self::row("aaaaaaaaaaa")],
            )
        }
    }

    /// The account's client asks the connection as its own account alone, sends the next page
    /// of a linked playlist back to the connection that handed its token out, and answers
    /// [`NotConnected`] once the connection has ended or when none is offered.
    #[tokio::test]
    async fn a_linked_read_is_asked_of_the_connection_as_this_account() {
        let fake = FakeConnection::default();
        let connection = Connection::of(Some(&fake), "musicat-a").unwrap();

        let detail = connection.playlist("PLprivate").await.unwrap();
        assert_eq!(detail.playlist.id, ItemId::linked("PLprivate"));
        // the token goes out marked, and comes back as the connection handed it out
        let token = detail.continuation.unwrap();
        let (more, next) = connection
            .more(linked_token(&token).unwrap())
            .await
            .unwrap();
        assert_eq!((more.len(), next), (1, None));
        assert_eq!(connection.tracks("PLprivate").await.unwrap().len(), 1);
        assert_eq!(
            *fake.asked.lock().unwrap(),
            ["playlist PLprivate", "more 4qmFsgI", "tracks PLprivate"]
        );

        // another Musicat account on this device reads nothing through it
        let stranger = Connection::of(Some(&fake), "musicat-b").unwrap();
        assert!(NotConnected::of(
            &stranger.playlist("PLprivate").await.unwrap_err()
        ));

        // once it has ended, every read says so and nothing more is asked of it
        fake.disconnect().unwrap();
        for ended in [
            connection.playlist("PLprivate").await.map(drop),
            connection.more("4qmFsgI").await.map(drop),
            connection.tracks("PLprivate").await.map(drop),
        ] {
            assert!(NotConnected::of(&ended.unwrap_err()));
        }
        assert_eq!(fake.asked.lock().unwrap().len(), 3);

        // and with no provider that offers a connection
        assert!(NotConnected::of(
            &Connection::of(None, "musicat-a").err().unwrap()
        ));
    }

    /// Playlist management is offered only when the API advertises it and only for a Musicat
    /// playlist UUID, never for a catalogue playlist id.
    #[test]
    fn only_a_capable_api_manages_musicat_owned_playlists() {
        let musicat = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
        assert!(!manages_playlist(false, musicat));
        assert!(manages_playlist(true, musicat));
        assert!(!manages_playlist(
            true,
            "VLPL4fGSI1pDJn6O1LS0XSdF3RyO0Rq_LDeI"
        ));
        assert!(!manages_playlist(true, "RDCLAK5uy_k"));
        assert!(!manages_playlist(true, ""));
    }

    /// `PATCH /playlists/:uuid` serializes only the fields that changed, sends `null` to clear a
    /// description, and enforces the 500 UTF-16 unit description and 200 UTF-16 unit name limits.
    #[test]
    fn playlist_patch_serializes_exact_wire_contract_and_utf16_limits() {
        let rev = 7u32.to_be_bytes();

        let renamed = Patch::build(
            Some(&rev),
            &PlaylistPatch {
                name: Some("  Night drive  ".to_owned()),
                description: None,
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&renamed).unwrap(),
            serde_json::json!({ "base_revision": 7, "name": "Night drive" })
        );

        let described = Patch::build(
            Some(&rev),
            &PlaylistPatch {
                name: None,
                description: Some(Some("  Synth & rain  ".to_owned())),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&described).unwrap(),
            serde_json::json!({ "base_revision": 7, "description": "Synth & rain" })
        );

        let cleared = Patch::build(
            Some(&rev),
            &PlaylistPatch {
                name: None,
                description: Some(None),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&cleared).unwrap(),
            serde_json::json!({ "base_revision": 7, "description": null })
        );

        let blank_clears = Patch::build(
            Some(&rev),
            &PlaylistPatch {
                name: None,
                description: Some(Some("   ".to_owned())),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&blank_clears).unwrap(),
            serde_json::json!({ "base_revision": 7, "description": null })
        );

        // Surrogate pairs count as 2 UTF-16 units each: 250 emoji = 500 units fits, 251 does not.
        let exact_emoji = "😀".repeat(DESCRIPTION_LENGTH / 2);
        assert!(
            Patch::build(
                Some(&rev),
                &PlaylistPatch {
                    name: None,
                    description: Some(Some(exact_emoji)),
                },
            )
            .is_ok()
        );
        let over_emoji = "😀".repeat(DESCRIPTION_LENGTH / 2 + 1);
        assert!(
            Patch::build(
                Some(&rev),
                &PlaylistPatch {
                    name: None,
                    description: Some(Some(over_emoji)),
                },
            )
            .is_err()
        );

        // Missing or malformed revisions, empty patches, and blank or over-long names are refused.
        assert!(
            Patch::build(
                None,
                &PlaylistPatch {
                    name: Some("Mix".to_owned()),
                    description: None,
                },
            )
            .is_err()
        );
        assert!(Patch::build(Some(&rev), &PlaylistPatch::default()).is_err());
        assert!(
            Patch::build(
                Some(&rev),
                &PlaylistPatch {
                    name: Some("   ".to_owned()),
                    description: None,
                },
            )
            .is_err()
        );
        assert!(
            Patch::build(
                Some(&rev),
                &PlaylistPatch {
                    name: Some("x".repeat(NAME_LENGTH + 1)),
                    description: None,
                },
            )
            .is_err()
        );
    }

    /// 409 maps to `music::Conflict` and 404 maps to `music::Gone`, even behind added context.
    #[test]
    fn api_refusals_carry_conflict_and_gone_markers() {
        let conflict = refused(StatusCode::CONFLICT, Refusal::default())
            .context("musicat did not update the playlist");
        assert!(Conflict::of(&conflict));
        assert!(!Gone::of(&conflict));

        let gone = refused(StatusCode::NOT_FOUND, Refusal::default())
            .context("musicat did not delete the playlist");
        assert!(Gone::of(&gone));
        assert!(!Conflict::of(&gone));
    }

    /// `PATCH` and `DELETE` against a loopback HTTP server send the exact method, path, bearer
    /// header and JSON body, parse the full playlist or `{ok: true}`, and surface 409 / 404.
    #[tokio::test]
    async fn patch_and_delete_wire_round_trips_preserve_revision_and_status() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        let playlist_id = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for response in [
                (
                    "200 OK",
                    serde_json::json!({
                        "id": playlist_id,
                        "name": "Renamed",
                        "description": null,
                        "revision": 4,
                        "updated_at": "2026-12-12T00:00:00Z",
                        "tracks": [],
                    }),
                ),
                (
                    "409 Conflict",
                    serde_json::json!({ "error": "revision_conflict", "message": "stale" }),
                ),
                ("200 OK", serde_json::json!({ "ok": true })),
                (
                    "404 Not Found",
                    serde_json::json!({ "error": "not_found", "message": "gone" }),
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut first = String::new();
                reader.read_line(&mut first).await.unwrap();
                let mut headers = HashMap::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let Some((name, value)) = line.trim_end().split_once(": ") else {
                        break;
                    };
                    headers.insert(name.to_ascii_lowercase(), value.to_owned());
                }
                let length = headers
                    .get("content-length")
                    .map_or(0, |length| length.parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                seen.push((
                    first.trim().to_owned(),
                    headers.get("authorization").cloned(),
                    body,
                ));
                let json = response.1.to_string();
                let reply = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    response.0,
                    json.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            seen
        });

        let client = ApiClient::for_test(base, "tok-1", false);
        let path = format!("/playlists/{playlist_id}");
        let rev3 = 3u32.to_be_bytes();

        // 1. PATCH succeeds and returns full playlist at revision 4 with cleared description.
        let patch = Patch::build(
            Some(&rev3),
            &PlaylistPatch {
                name: Some("Renamed".to_owned()),
                description: Some(None),
            },
        )
        .unwrap();
        let sheet: Sheet = client.write(Method::PATCH, &path, &patch).await.unwrap();
        assert_eq!(sheet.name, "Renamed");
        assert_eq!(sheet.description, None);
        assert_eq!(sheet.revision, 4);

        // 2. Stale PATCH answers 409 Conflict.
        let conflict: Result<Sheet> = client.write(Method::PATCH, &path, &patch).await;
        let conflict = conflict.err().expect("409 must fail");
        assert!(Conflict::of(&conflict));

        // 3. DELETE with original revision sends JSON {base_revision} and accepts {ok: true}.
        let delete = DeletePlaylist {
            base_revision: base_revision(Some(&4u32.to_be_bytes())).unwrap(),
        };
        let deleted: Deleted = client.write(Method::DELETE, &path, &delete).await.unwrap();
        assert!(deleted.ok);

        // 4. DELETE on missing playlist answers 404 Gone.
        let gone: Result<Deleted> = client.write(Method::DELETE, &path, &delete).await;
        let gone = gone.err().expect("404 must fail");
        assert!(Gone::of(&gone));
        assert!(client.alive());

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(
            seen[0].0,
            format!("PATCH /playlists/{playlist_id} HTTP/1.1")
        );
        assert_eq!(seen[0].1.as_deref(), Some("Bearer tok-1"));
        assert_eq!(
            seen[0].2,
            serde_json::json!({ "base_revision": 3, "name": "Renamed", "description": null })
        );
        assert_eq!(
            seen[2].0,
            format!("DELETE /playlists/{playlist_id} HTTP/1.1")
        );
        assert_eq!(seen[2].2, serde_json::json!({ "base_revision": 4 }));
    }

    /// Managed playlist covers require both `playlist_management` and `playlist_covers`, and
    /// cached cover lookups only run for account-owned UUID playlists with `has_cover`.
    #[test]
    fn playlist_covers_require_both_capabilities_and_owned_uuids() {
        assert!(!supports_playlist_covers(false, false));
        assert!(!supports_playlist_covers(true, false));
        assert!(!supports_playlist_covers(false, true));
        assert!(supports_playlist_covers(true, true));

        let musicat = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
        assert!(wants_cover(musicat, Some(true)));
        assert!(wants_cover(&musicat.to_ascii_uppercase(), Some(true)));
        assert!(!wants_cover(musicat, Some(false)));
        assert!(!wants_cover(musicat, None));
        assert!(!wants_cover(
            "VLPL4fGSI1pDJn6O1LS0XSdF3RyO0Rq_LDeI",
            Some(true)
        ));
        assert!(!wants_cover("", Some(true)));

        assert_eq!(
            cover_origin_of(musicat, Some(true)),
            CoverOrigin::Own { fallback: None }
        );
        assert_eq!(cover_origin_of(musicat, Some(false)), CoverOrigin::Provider);
        assert_eq!(cover_origin_of(musicat, None), CoverOrigin::Unknown);
        assert_eq!(
            cover_origin_of("VLPL4fGSI1pDJn6O1LS0XSdF3RyO0Rq_LDeI", Some(false)),
            CoverOrigin::Unknown
        );
    }

    /// `Summary` and `Sheet` distinguish omitted `has_cover` (older APIs) from explicit `false`
    /// and `true`, and ignore any extra storage metadata fields.
    #[test]
    fn summary_and_sheet_distinguish_absent_false_and_true_has_cover() {
        let id = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
        let old_summary: Summary = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 1,
            "track_count": 0,
            "updated_at": "2026-12-12T00:00:00Z",
        }))
        .unwrap();
        assert_eq!(old_summary.has_cover, None);
        assert_eq!(
            cover_origin_of(&old_summary.id, old_summary.has_cover),
            CoverOrigin::Unknown
        );

        let bare_summary: Summary = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 1,
            "track_count": 0,
            "updated_at": "2026-12-12T00:00:00Z",
            "has_cover": false,
        }))
        .unwrap();
        assert_eq!(bare_summary.has_cover, Some(false));
        assert_eq!(
            cover_origin_of(&bare_summary.id, bare_summary.has_cover),
            CoverOrigin::Provider
        );

        let new_summary: Summary = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 2,
            "track_count": 0,
            "updated_at": "2026-12-12T00:00:00Z",
            "has_cover": true,
            "cover_key": "private/should-not-leak",
        }))
        .unwrap();
        assert_eq!(new_summary.has_cover, Some(true));
        assert_eq!(
            cover_origin_of(&new_summary.id, new_summary.has_cover),
            CoverOrigin::Own { fallback: None }
        );

        let old_sheet: Sheet = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 1,
            "updated_at": "2026-12-12T00:00:00Z",
            "tracks": [],
        }))
        .unwrap();
        assert_eq!(old_sheet.has_cover, None);

        let bare_sheet: Sheet = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 1,
            "updated_at": "2026-12-12T00:00:00Z",
            "has_cover": false,
            "tracks": [],
        }))
        .unwrap();
        assert_eq!(bare_sheet.has_cover, Some(false));

        let new_sheet: Sheet = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "Mix",
            "revision": 2,
            "updated_at": "2026-12-12T00:00:00Z",
            "has_cover": true,
            "tracks": [],
        }))
        .unwrap();
        assert_eq!(new_sheet.has_cover, Some(true));
    }

    /// Playlist list cover downloads stay bounded, skip playlists without `has_cover` or outside
    /// UUIDs, preserve order, and fall back to `None` when a download fails.
    #[tokio::test]
    async fn list_cover_downloads_are_bounded_skip_unowned_or_bare_and_fallback_to_none() {
        use std::sync::atomic::AtomicUsize;

        let make = |id: &str, revision: u32, has_cover: Option<bool>| Summary {
            id: id.to_owned(),
            name: "Mix".to_owned(),
            description: None,
            revision,
            track_count: 1,
            updated_at: "2026-12-12T00:00:00Z".to_owned(),
            has_cover,
        };
        let a = Uuid::from_u128(1).to_string();
        let b = Uuid::from_u128(2).to_string();
        let c = Uuid::from_u128(3).to_string();
        let d = Uuid::from_u128(4).to_string();
        let bare = Uuid::from_u128(5).to_string();
        let summaries = vec![
            make(&a, 1, Some(true)),
            make(&bare, 2, Some(false)),
            make(&b, 3, Some(true)),
            make("VLPL_public", 4, Some(true)),
            make(&c, 5, Some(true)),
            make(&d, 6, Some(true)),
        ];

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::<(String, u32)>::new()));
        let failing = b.clone();

        let covers = resolve_covers(&summaries, 2, |id, revision| {
            let in_flight = in_flight.clone();
            let peak = peak.clone();
            let seen = seen.clone();
            let failing = failing.clone();
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                seen.lock().unwrap().push((id.clone(), revision));
                tokio::time::sleep(Duration::from_millis(20)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                (id != failing).then(|| format!("file:///cache/{id}-{revision}.webp"))
            }
        })
        .await;

        assert!(peak.load(Ordering::SeqCst) <= 2);
        assert_eq!(seen.lock().unwrap().len(), 4);
        assert_eq!(
            covers,
            vec![
                Some(format!("file:///cache/{a}-1.webp")),
                None,
                None,
                None,
                Some(format!("file:///cache/{c}-5.webp")),
                Some(format!("file:///cache/{d}-6.webp")),
            ]
        );
    }

    /// Blocking WebP cover encoding preserves `music::cover::Unusable` errors for invalid inputs.
    #[tokio::test]
    async fn encode_cover_webp_surfaces_unusable_errors_from_blocking_task() {
        let error = encode_cover_webp(b"not an image".to_vec())
            .await
            .unwrap_err();
        assert_eq!(
            music::cover::unusable(&error),
            Some(music::cover::Unusable::NotAPicture)
        );
    }

    /// `401` and ordinary credential `403` responses mark credentials rejected on receipt of
    /// headers before a stalled body completes, while classification `403` stays feature-only.
    #[tokio::test]
    async fn credential_refusals_mark_rejected_before_stalled_body() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        async fn read_request(socket: &mut tokio::net::TcpStream) {
            let mut reader = BufReader::new(socket);
            let mut content_length = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(": ")
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.parse().unwrap();
                }
                line.clear();
            }
            if content_length > 0 {
                let mut body = vec![0; content_length];
                reader.read_exact(&mut body).await.unwrap();
            }
        }

        for status in ["401 Unauthorized", "403 Forbidden"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let client = ApiClient::for_test(base, "token", false);
            let request = client.clone();
            let task =
                tokio::spawn(async move { request.get::<serde_json::Value>("/playlists").await });
            tokio::time::timeout(Duration::from_secs(5), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_request(&mut socket).await;
                // Keep the body outstanding until the test cancels the request.
                let headers = format!("HTTP/1.1 {status}\r\nContent-Length: 64\r\n\r\n");
                socket.write_all(headers.as_bytes()).await.unwrap();
                while client.alive() {
                    tokio::task::yield_now().await;
                }
                assert!(!task.is_finished());
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            })
            .await
            .unwrap_or_else(|_| {
                panic!("{status} must invalidate credentials on receipt of headers")
            });
            assert!(!client.alive());
        }

        // Classification 403 is feature-only: neither headers nor body invalidate credentials.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = ApiClient::with_track_classification(base, "token", true);
        let api = classification::ClassificationApi::new(client.clone());
        let task = tokio::spawn(async move {
            api.classify(&[TrackId::Provider("aaaaaaaaaaa".to_owned())])
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 64\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(client.alive());
            assert!(!task.is_finished());
            let body = format!("{:<64}", "{}");
            socket.write_all(body.as_bytes()).await.unwrap();
            let error = task.await.unwrap().unwrap_err();
            assert!(!error.is::<SignInFailure>());
        })
        .await
        .expect("classification 403 must complete without invalidating credentials");
        assert!(client.alive());
    }

    /// A Stop that lands while the token is being fetched sends nothing: the playlist create,
    /// the import's track replace and the placement's read of the playlist all go this way.
    #[tokio::test]
    async fn a_stop_during_sign_in_sends_no_import_write() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let client = ApiClient::stopping_on_sign_in(base, stop.clone());
        for method in [Method::POST, Method::PUT] {
            let answer = client
                .write_unless_stopped::<serde_json::Value>(
                    method,
                    "/playlists",
                    &serde_json::json!({}),
                    &stop,
                )
                .await;
            assert!(Stopped::of(&answer.unwrap_err()));
        }
        // the placement's read of the playlist goes the same way
        let answer = client
            .get_unless_stopped::<serde_json::Value>("/playlists/x", &stop)
            .await;
        assert!(Stopped::of(&answer.unwrap_err()));
        let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(accepted.is_err(), "no request may reach the account");
    }
}
