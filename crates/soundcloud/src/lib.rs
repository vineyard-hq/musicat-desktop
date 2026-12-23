//! SoundCloud's public web catalogue. A session has its own anonymous connection pool
//! and remembers the public application identifier only for the life of that session.

mod catalog;
mod playback;

use std::collections::HashSet;
use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use futures::{StreamExt as _, stream};
use music::features::GuestCatalog;
use reqwest::{Response, StatusCode, Url};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

const HOME: &str = "https://soundcloud.com/";
const API: &str = "https://api-v2.soundcloud.com/";
/// The GraphQL service behind the side column of the web player's track page.
const GRAPH: &str = "https://graph.soundcloud.com/graphql";
/// The most a GraphQL answer may weigh.
const GRAPH_LIMIT: usize = 1024 * 1024;
const DOCUMENT_LIMIT: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
/// How many times in all a read is sent while SoundCloud answers that it is busy (429 or 503),
/// the first wait when it does not say how long, and the longest wait whatever it asks.
const BUSY_ATTEMPTS: u32 = 3;
const BUSY_BACKOFF: Duration = Duration::from_millis(500);
const BUSY_WAIT_CAP: Duration = Duration::from_secs(4);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
/// A refusal soon after a discovery is about the resource, such as a region or subscriber
/// lock, not about the application id, which SoundCloud rotates far less often than this.
const REDISCOVERY_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// After a failed discovery the kept id may really be retired, so a refusal tries again much
/// sooner, though still not on every request.
const FAILED_DISCOVERY_COOLDOWN: Duration = Duration::from_secs(30);
/// Distinct resources refused with the cached id, with no request served by it in between, that
/// mark the id itself as refused even within the cooldown. A lock refuses one resource while
/// others still answer; a retired id refuses everything.
const REFUSED_RESOURCES: usize = 3;

/// A guest client, created without making a request or loading any account credentials.
pub fn guest() -> Arc<dyn GuestCatalog> {
    Arc::new(Client::new())
}

/// Offers one guest client on `features` as both the public catalog and the upload search, so
/// the two share its application id and its link cache.
pub fn register(features: music::Features) -> music::Features {
    let client = Arc::new(Client::new());
    features
        .with::<dyn GuestCatalog>(client.clone())
        .with::<dyn music::features::UploadSearch>(client)
}

#[derive(Clone)]
struct Client {
    http: reqwest::Client,
    application: Arc<ApplicationCache>,
    links: Arc<std::sync::Mutex<catalog::ShareUrls>>,
    /// What the tracks lately read one by one noted for their pages.
    notes: Arc<std::sync::Mutex<catalog::Notes>>,
}

/// Separates fast synchronous reads of the cached application id from single-flight async refresh
/// coordination so unrelated cached requests never wait behind an in-flight refresh.
#[derive(Default)]
struct ApplicationCache {
    cached: std::sync::Mutex<CachedApplication>,
    refresh: Mutex<()>,
    /// Keys the hash a refused request is remembered by, fresh for each session.
    resource_keys: RandomState,
}

#[derive(Default)]
struct CachedApplication {
    id: Option<String>,
    generation: u64,
    last_failure: Option<String>,
    /// When the last discovery finished, successful or not. `last_failure` says which.
    discovered: Option<Instant>,
    /// Keyed hashes of the requests refused with `id` since it last served one or was
    /// discovered, up to `REFUSED_RESOURCES`. Never logged.
    refused: HashSet<u64>,
    /// The last discovery ran inside the cooldown because of `refused`, so another may not until
    /// the cooldown ends. This bounds the cost of locks that happen to cluster.
    early: bool,
}

impl CachedApplication {
    /// The cached id, unless the caller was refused with it and it may be worth replacing. Within
    /// the cooldown a refused id is kept, so a refusal fails alone instead of rediscovering,
    /// unless several different resources were refused with it and none served. The cooldown is
    /// shorter after a failed discovery, and nothing cuts it shorter still. An early discovery
    /// that failed keeps the full cooldown, so early discoveries stay at one per window.
    fn usable(&self, rejected: Option<&str>) -> Option<String> {
        let id = self.id.as_deref()?;
        let settled = self.within_cooldown()
            && (self.early || self.last_failure.is_some() || !self.refused_everywhere());
        (Some(id) != rejected || settled).then(|| id.to_owned())
    }

    fn within_cooldown(&self) -> bool {
        let cooldown = match self.last_failure.is_some() && !self.early {
            true => FAILED_DISCOVERY_COOLDOWN,
            false => REDISCOVERY_COOLDOWN,
        };
        self.discovered.is_some_and(|at| at.elapsed() < cooldown)
    }

    fn refused_everywhere(&self) -> bool {
        self.refused.len() >= REFUSED_RESOURCES
    }
}

impl ApplicationCache {
    /// Notes that `id` was refused `resource`, a request URL without the id. Requests that differ
    /// only in their query count apart, but only a keyed hash is kept, since a query can carry a
    /// playback grant. Only the cached id counts, so a request still in flight with a replaced id
    /// changes nothing.
    fn refused(&self, id: &str, resource: &str) {
        let resource = self.resource_keys.hash_one(resource);
        let mut state = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.id.as_deref() == Some(id) && !state.refused_everywhere() {
            state.refused.insert(resource);
        }
    }

    /// Notes that `id` was served a request, which shows the refusals before it were about
    /// their resources.
    fn served(&self, id: &str) {
        let mut state = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.id.as_deref() == Some(id) {
            state.refused.clear();
        }
    }

    /// Returns a usable cached application id without waiting on the refresh mutex, or
    /// coordinates a single-flight discovery when no usable id is cached. A failed or
    /// interrupted rediscovery keeps the refused id, which may only have been refused one resource.
    async fn resolve<F, Fut>(&self, rejected: Option<&str>, discover: F) -> Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let seen = {
            let state = self
                .cached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(id) = state.usable(rejected) {
                return Ok(id);
            }
            state.generation
        };

        let _refresh = self.refresh.lock().await;
        let early = {
            let state = self
                .cached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(id) = state.usable(rejected) {
                return Ok(id);
            }
            if state.generation != seen {
                if let Some(failure) = state.last_failure.as_deref() {
                    bail!("{failure}");
                }
                if let Some(id) = state.id.as_deref() {
                    return Ok(id.to_owned());
                }
            }
            state.within_cooldown() && state.refused_everywhere()
        };

        let found = tokio::time::timeout(DISCOVERY_TIMEOUT, discover())
            .await
            .context("timed out identifying the soundcloud guest application")
            .and_then(|found| found);
        let mut state = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        state.discovered = Some(Instant::now());
        state.refused.clear();
        state.early = early;
        match found {
            Ok(id) => {
                state.id = Some(id.clone());
                state.last_failure = None;
                Ok(id)
            }
            Err(error) => {
                state.last_failure = Some(format!("{error:#}"));
                Err(error)
            }
        }
    }
}

impl ApplicationCache {
    /// Rediscovers after a refusal in a task of its own, so a caller whose deadline gives up
    /// leaves the discovery running and later callers pick up its result.
    async fn refresh_detached<F, Fut>(
        self: &Arc<Self>,
        rejected: &str,
        discover: F,
    ) -> Result<String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<String>> + Send + 'static,
    {
        let cache = self.clone();
        let rejected = rejected.to_owned();
        tokio::spawn(async move { cache.resolve(Some(&rejected), discover).await })
            .await
            .context("soundcloud discovery stopped")?
    }
}

/// A missing guest resource is not evidence that the Musicat playlist
/// receiving it has been deleted.
#[derive(Debug)]
struct MissingResource;

impl std::fmt::Display for MissingResource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("soundcloud resource unavailable")
    }
}

impl std::error::Error for MissingResource {}

impl Client {
    fn new() -> Self {
        let http = music::tls::preconfigure(reqwest::Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            // It also downloads the audio, whose ranges and lengths must count the stored bytes.
            .no_gzip()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(8))
            .build()
            .expect("cannot create soundcloud client");
        Self {
            http,
            application: Arc::default(),
            links: Arc::default(),
            notes: Arc::default(),
        }
    }

    /// One discovery per session, shared by concurrent searches. Unrelated cached requests
    /// read the cached id directly while concurrent refusals coalesce onto a single refresh.
    async fn application(&self, rejected: Option<&str>) -> Result<String> {
        let Some(rejected) = rejected else {
            return self
                .application
                .resolve(None, || self.discover_application())
                .await;
        };
        let client = self.clone();
        self.application
            .refresh_detached(rejected, move || async move {
                client.discover_application().await
            })
            .await
    }

    async fn discover_application(&self) -> Result<String> {
        let page = self.document(Url::parse(HOME)?).await?;
        let home = Url::parse(HOME)?;
        let scripts: Vec<_> = page
            .split('"')
            .rev()
            .filter(|s| s.ends_with(".js"))
            .filter_map(|s| home.join(s).ok())
            .filter(|url| trusted(url, "a-v2.sndcdn.com") && url.path().starts_with("/assets/"))
            .take(10)
            .collect();
        let mut requests = stream::iter(scripts)
            .map(|url| self.document(url))
            .buffer_unordered(2);
        while let Some(script) = requests.next().await {
            if let Ok(script) = script
                && let Some(id) = identifier(&script)
            {
                return Ok(id.to_owned());
            }
        }
        bail!("cannot identify the soundcloud guest application")
    }

    async fn document(&self, url: Url) -> Result<String> {
        let data = self.bytes(url, DOCUMENT_LIMIT).await?;
        Ok(String::from_utf8(data.to_vec())?)
    }

    /// Reads `url` once. A media segment is not asked for again while SoundCloud is busy, since
    /// the stream above has its own deadline and renews the playlist instead.
    async fn bytes(&self, url: Url, limit: usize) -> Result<Bytes> {
        let response = self
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        body(response, limit).await
    }

    /// Sends a GET to `url`, asking up to `attempts` times in all while SoundCloud answers that
    /// it is busy. Only reads go through here, since asking twice must change nothing.
    async fn read(&self, url: Url, attempts: u32) -> Result<Response> {
        let mut attempt = 1;
        loop {
            let response = self
                .http
                .get(url.clone())
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            let busy = matches!(
                response.status(),
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            );
            if !busy || attempt >= attempts {
                return Ok(response);
            }
            let asked = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            let jitter = RandomState::new().hash_one(attempt) as f64 / u64::MAX as f64;
            tokio::time::sleep(busy_wait(asked, attempt, jitter)).await;
            attempt += 1;
        }
    }

    /// Reads from the API, asking again briefly while SoundCloud is busy.
    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        self.fetch(path, query, BUSY_ATTEMPTS).await
    }

    /// Reads from the API once, busy or not. Playback asks this way, since the stream above it
    /// has a deadline of its own that a wait here would use up.
    async fn get_once<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        self.fetch(path, query, 1).await
    }

    /// Pagination and media locators can be absolute URLs. Only the API host receives
    /// application parameters. Never propagate an obsolete client id from a next_href.
    async fn fetch<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        attempts: u32,
    ) -> Result<T> {
        let url = api_request_url(path, query)?;
        let mut id = self.application(None).await?;
        for attempt in 0..2 {
            let mut request = url.clone();
            request.query_pairs_mut().append_pair("client_id", &id);
            let response = self.read(request, attempts).await?;
            let status = response.status();
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                self.application.refused(&id, url.as_str());
            } else if status.is_success()
                || matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE)
            {
                self.application.served(&id);
            }
            if attempt == 0 && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                let fresh = self.application(Some(&id)).await?;
                if fresh != id {
                    id = fresh;
                    continue;
                }
            }
            if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
                return Err(MissingResource.into());
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait = response.headers().get(reqwest::header::RETRY_AFTER);
                return Err(
                    music::pace::Throttled::after(wait.and_then(|v| v.to_str().ok())).into(),
                );
            }
            let data = body(response, DOCUMENT_LIMIT).await?;
            return serde_json::from_slice(&data).context("cannot read soundcloud response");
        }
        bail!("soundcloud refused the guest request")
    }

    /// Asks SoundCloud's GraphQL service the query `name` with `variables`, as the web player
    /// does for a listener who is not signed in, and answers its `data`. The guest application id
    /// rides along as it does on api-v2, and a refusal finds a fresh one once.
    async fn graph(
        &self,
        name: &str,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = Url::parse(GRAPH)?;
        let payload = serde_json::json!({
            "operationName": name,
            "query": query,
            "variables": variables,
        });
        let mut id = self.application(None).await?;
        for attempt in 0..2 {
            let mut request = url.clone();
            request.query_pairs_mut().append_pair("client_id", &id);
            music::pace::Host::SoundCloud.pace().space().await;
            let response = self
                .http
                .post(request)
                .timeout(REQUEST_TIMEOUT)
                .json(&payload)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            let status = response.status();
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                self.application.refused(&id, url.as_str());
                if attempt == 0 {
                    let fresh = self.application(Some(&id)).await?;
                    if fresh != id {
                        id = fresh;
                        continue;
                    }
                }
                bail!("soundcloud refused the guest request");
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait = response.headers().get(reqwest::header::RETRY_AFTER);
                return Err(
                    music::pace::Throttled::after(wait.and_then(|v| v.to_str().ok())).into(),
                );
            }
            let data = body(response, GRAPH_LIMIT).await?;
            self.application.served(&id);
            let mut answer: serde_json::Value =
                serde_json::from_slice(&data).context("cannot read soundcloud's answer")?;
            // an answer that is not an object holds no data, and indexing it mutably would panic
            let data = answer
                .get_mut("data")
                .map(serde_json::Value::take)
                .unwrap_or_default();
            if data.is_null() {
                let reason = answer["errors"][0]["message"].as_str().unwrap_or("no data");
                bail!("soundcloud's graphql refused {name}: {reason}");
            }
            return Ok(data);
        }
        bail!("soundcloud refused the guest request")
    }

    /// Reads the waveform file at `url`, which the caller checked is SoundCloud's own, up to
    /// `limit` bytes. It goes without the application id, as the web player fetches it.
    async fn waveform_file(&self, url: Url, limit: usize) -> Result<Bytes> {
        let response = self.read(url, BUSY_ATTEMPTS).await?;
        body(response, limit).await
    }

    /// Resolve a short public link without following redirects to arbitrary hosts.
    async fn expand(&self, mut url: Url) -> Result<Url> {
        for redirects in 0..=4 {
            if ["soundcloud.com", "www.soundcloud.com", "m.soundcloud.com"]
                .iter()
                .any(|host| trusted(&url, host))
            {
                return Ok(url);
            }
            if redirects == 4 {
                break;
            }
            ensure!(
                trusted(&url, "on.soundcloud.com"),
                "invalid soundcloud short link"
            );
            let response = self
                .http
                .get(url.clone())
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            ensure!(
                response.status().is_redirection(),
                "unresolved soundcloud link"
            );
            let next = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("missing redirect")?;
            url = url.join(next.to_str()?)?;
        }
        bail!("too many soundcloud redirects")
    }
}

/// Resolves a SoundCloud api-v2 path or absolute URL and ensures it stays on the trusted API host.
pub(crate) fn api_url(path: &str) -> Result<Url> {
    let url = Url::parse(API)?.join(path)?;
    ensure!(
        trusted(&url, "api-v2.soundcloud.com"),
        "invalid soundcloud endpoint"
    );
    Ok(url)
}

/// Builds a trusted api-v2 request URL without propagating any embedded `client_id`.
pub(crate) fn api_request_url(path: &str, query: &[(&str, &str)]) -> Result<Url> {
    let mut url = api_url(path)?;
    let kept: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "client_id")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_query(None);
    if !kept.is_empty() || !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(kept)
            .extend_pairs(query.iter().copied());
    }
    Ok(url)
}

fn trusted(url: &Url, host: &str) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(host)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

/// Extract the public identifier without evaluating any script.
fn identifier(script: &str) -> Option<&str> {
    script.match_indices("client_id").find_map(|(index, key)| {
        if script[..index].ends_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$')) {
            return None;
        }
        let tail = &script[index + key.len()..];
        let value = tail
            .trim_start()
            .strip_prefix([':', '='])?
            .trim_start()
            .strip_prefix('"')?
            .split('"')
            .next()?;
        (value.len() == 32 && value.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(value)
    })
}

/// Enforce the limit even for chunked bodies. Signed media URLs must stay out of errors.
/// How long to wait before asking again after the `attempt`th busy answer: the whole seconds
/// `Retry-After` asks for, or else a doubling backoff stretched by up to half by `jitter`
/// (0 to 1), never longer than `BUSY_WAIT_CAP`.
fn busy_wait(retry_after: Option<&str>, attempt: u32, jitter: f64) -> Duration {
    let asked = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let backoff = || {
        let base = BUSY_BACKOFF * 2u32.pow(attempt.saturating_sub(1));
        base + base.mul_f64(jitter.clamp(0.0, 1.0) / 2.0)
    };
    asked.unwrap_or_else(backoff).min(BUSY_WAIT_CAP)
}

async fn body(mut response: Response, limit: usize) -> Result<Bytes> {
    ensure!(
        response.status().is_success(),
        "soundcloud returned {}",
        response.status()
    );
    let mut bytes = BytesMut::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "oversized soundcloud response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_opens_its_own_page_from_its_title() {
        assert!(guest().songs_stand_alone());
    }

    #[test]
    fn busy_wait_honours_retry_after_within_the_cap() {
        assert_eq!(busy_wait(Some("2"), 1, 0.9), Duration::from_secs(2));
        assert_eq!(busy_wait(Some("120"), 1, 0.0), BUSY_WAIT_CAP);
        // a date or anything else unreadable falls back to the backoff
        assert_eq!(
            busy_wait(Some("Wed, 21 Oct 2026 07:28:00 GMT"), 1, 0.0),
            BUSY_BACKOFF
        );
        assert_eq!(busy_wait(None, 2, 0.0), BUSY_BACKOFF * 2);
        assert_eq!(busy_wait(None, 2, 1.0), BUSY_BACKOFF * 3);
    }

    #[tokio::test]
    #[ignore = "reads a public SoundCloud profile, uploads and likes"]
    async fn live_collections() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::new();
        let url = std::env::var("SOUNDCLOUD_TEST_ARTIST")?;
        let found = client.search(&url).await;
        let artists = found.artists?;
        let artist = artists
            .first()
            .context("missing artist")?
            .id
            .soundcloud_id()
            .context("missing profile id")?;
        let uploads = client.artist_tracks(artist).await?;
        let likes = client.playlist(&format!("likes:{artist}")).await?;
        eprintln!("{} uploads, {} likes", uploads.len(), likes.tracks.len());
        ensure!(!uploads.is_empty());
        ensure!(
            uploads.iter().chain(&likes.tracks).all(|track| track
                .id
                .as_ref()
                .and_then(music::TrackId::service)
                == Some(music::SOUNDCLOUD))
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "queries the live public catalogue"]
    async fn live_catalog() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::new();
        let found = client.search("creative commons").await;
        let tracks = found.tracks?;
        let artists = found.artists?;
        let albums = found.albums?;
        let playlists = found.playlists?;
        eprintln!(
            "tracks {}, artists {}, albums {}, playlists {}",
            tracks.len(),
            artists.len(),
            albums.len(),
            playlists.len()
        );
        let id = tracks[0].id.as_ref().unwrap().inside().unwrap();
        let id = id.require_provider()?;
        let track = client.track(id).await?;
        assert_eq!(track.id, tracks[0].id);
        let artist = client
            .artist(artists[0].id.soundcloud_id().unwrap())
            .await?;
        let album = client.album(albums[0].id.soundcloud_id().unwrap()).await?;
        let playlist = client
            .playlist(playlists[0].id.soundcloud_id().unwrap())
            .await?;
        let related = client.related(id).await?;
        eprintln!(
            "artist tracks {}, album tracks {}, playlist tracks {}, related {}",
            artist.top_tracks.len(),
            album.tracks.len(),
            playlist.tracks.len(),
            related.len()
        );
        Ok(())
    }

    #[test]
    fn public_identifier_ignores_decoys() {
        let id = "a".repeat(32);
        let script = format!(
            r#"old_client_id:"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",client_id:"stub",client_id:"{id}""#
        );
        assert_eq!(identifier(&script), Some(id.as_str()));
        assert_eq!(identifier(&format!(r#"client_id:"{id}1""#)), None);
    }

    /// Lets the next refusal rediscover, as it would once the cooldown has passed.
    fn expire(cache: &ApplicationCache) {
        cache.cached.lock().unwrap().discovered = None;
    }

    #[tokio::test]
    async fn refusal_soon_after_discovery_keeps_the_id() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("current".to_owned()) })
            .await
            .unwrap();
        let unexpected = || async { bail!("unexpected rediscovery") };
        for _ in 0..3 {
            assert_eq!(
                cache.resolve(Some("current"), unexpected).await.unwrap(),
                "current"
            );
        }
    }

    #[tokio::test]
    async fn refusals_of_several_resources_rediscover_once_within_the_cooldown() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("retired".to_owned()) })
            .await
            .unwrap();
        let unexpected = || async { bail!("unexpected rediscovery") };
        // One locked resource refused again and again is about that resource.
        for _ in 0..REFUSED_RESOURCES + 1 {
            cache.refused("retired", "/tracks/1");
        }
        // A request served in between shows the earlier refusals were locks.
        for resource in ["/tracks/2", "/tracks/3"] {
            cache.refused("retired", resource);
        }
        cache.served("retired");
        cache.refused("retired", "/tracks/4");
        assert_eq!(
            cache.resolve(Some("retired"), unexpected).await.unwrap(),
            "retired"
        );
        // Several resources refused with nothing served is the id itself.
        for resource in ["/tracks/5", "/tracks/6"] {
            cache.refused("retired", resource);
        }
        let fresh = || async { Ok("fresh".to_owned()) };
        assert_eq!(
            cache.resolve(Some("retired"), fresh).await.unwrap(),
            "fresh"
        );
        // A late refusal of the replaced id changes nothing, and a second cluster of refusals
        // waits for the cooldown rather than rediscovering again.
        cache.refused("retired", "/tracks/7");
        for resource in ["/tracks/8", "/tracks/9", "/tracks/10"] {
            cache.refused("fresh", resource);
        }
        assert_eq!(
            cache.resolve(Some("fresh"), unexpected).await.unwrap(),
            "fresh"
        );
    }

    #[tokio::test]
    async fn refused_links_count_apart_without_keeping_their_text() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("retired".to_owned()) })
            .await
            .unwrap();
        for target in ["a", "b", "c"] {
            cache.refused(
                "retired",
                &format!("{API}resolve?url=https://soundcloud.com/{target}"),
            );
        }
        // Only keyed hashes are held, never the path or a query that may carry a grant.
        let held: HashSet<u64> = cache.cached.lock().unwrap().refused.clone();
        assert_eq!(held.len(), REFUSED_RESOURCES);
        let fresh = || async { Ok("fresh".to_owned()) };
        assert_eq!(
            cache.resolve(Some("retired"), fresh).await.unwrap(),
            "fresh"
        );
    }

    #[tokio::test]
    async fn failed_early_rediscovery_waits_the_full_cooldown() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("kept".to_owned()) })
            .await
            .unwrap();
        for resource in ["/tracks/1", "/tracks/2", "/tracks/3"] {
            cache.refused("kept", resource);
        }
        let failed = cache.resolve(Some("kept"), || async { bail!("discovery failed") });
        assert!(failed.await.is_err());
        // Past the shorter failure cooldown, one refusal of a locked resource still waits.
        let since = FAILED_DISCOVERY_COOLDOWN + Duration::from_secs(1);
        cache.cached.lock().unwrap().discovered = Instant::now().checked_sub(since);
        cache.refused("kept", "/tracks/4");
        let unexpected = || async { bail!("unexpected rediscovery") };
        assert_eq!(
            cache.resolve(Some("kept"), unexpected).await.unwrap(),
            "kept"
        );
    }

    #[tokio::test]
    async fn failed_rediscovery_retries_sooner_than_a_successful_one() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("kept".to_owned()) })
            .await
            .unwrap();
        let backdate = |cache: &ApplicationCache| {
            let since = FAILED_DISCOVERY_COOLDOWN + Duration::from_secs(1);
            cache.cached.lock().unwrap().discovered = Instant::now().checked_sub(since);
        };
        let unexpected = || async { bail!("unexpected rediscovery") };
        // Past the failure cooldown but within the success cooldown, a good id is kept.
        backdate(&cache);
        assert_eq!(
            cache.resolve(Some("kept"), unexpected).await.unwrap(),
            "kept"
        );

        expire(&cache);
        let failed = cache.resolve(Some("kept"), || async { bail!("discovery failed") });
        assert!(failed.await.is_err());
        // Right after the failure the kept id still answers without another discovery, even once
        // several resources are refused with it.
        for resource in ["/tracks/1", "/tracks/2", "/tracks/3"] {
            cache.refused("kept", resource);
        }
        assert_eq!(
            cache.resolve(Some("kept"), unexpected).await.unwrap(),
            "kept"
        );
        // Once the shorter failure cooldown has passed, a refusal rediscovers.
        backdate(&cache);
        assert_eq!(
            cache
                .resolve(Some("kept"), || async { Ok("fresh".to_owned()) })
                .await
                .unwrap(),
            "fresh"
        );
    }

    #[tokio::test]
    async fn refusal_refresh_finishes_after_its_caller_gives_up() {
        let cache = Arc::new(ApplicationCache::default());
        cache
            .resolve(None, || async { Ok("expired".to_owned()) })
            .await
            .unwrap();
        expire(&cache);
        let (release, wait) = tokio::sync::oneshot::channel();
        let caller = cache.refresh_detached("expired", move || async move {
            wait.await?;
            Ok("fresh".to_owned())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), caller)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        // The next refusal waits on the discovery still running rather than starting another.
        let unexpected = || async { bail!("unexpected second discovery") };
        assert_eq!(
            cache.resolve(Some("expired"), unexpected).await.unwrap(),
            "fresh"
        );
    }

    #[tokio::test]
    async fn cached_search_does_not_wait_for_a_refresh_or_repeat_it() {
        let cache = ApplicationCache::default();
        let discover = || async { Ok("original".to_owned()) };
        cache.resolve(None, discover).await.unwrap();
        for fresh in ["original", "updated"] {
            expire(&cache);
            // Hold one refresh open and poll the two other callers deterministically.
            let (release, wait) = tokio::sync::oneshot::channel();
            let mut refresh = std::pin::pin!(cache.resolve(Some("original"), || async {
                wait.await?;
                Ok(fresh.to_owned())
            }));
            assert!(futures::poll!(&mut refresh).is_pending());
            let unexpected = || async { bail!("unexpected second discovery") };
            let mut refusal = std::pin::pin!(cache.resolve(Some("original"), unexpected));
            assert!(futures::poll!(&mut refusal).is_pending());
            let cached = std::pin::pin!(cache.resolve(None, unexpected));
            assert_eq!(
                futures::poll!(cached).map(Result::unwrap),
                std::task::Poll::Ready("original".to_owned())
            );
            release.send(()).unwrap();
            assert_eq!(refresh.await.unwrap(), fresh);
            assert_eq!(refusal.await.unwrap(), fresh);
        }
        assert_eq!(cache.resolve(None, discover).await.unwrap(), "updated");
    }

    #[tokio::test]
    async fn cancelled_refusal_refresh_keeps_the_refused_id() {
        let cache = ApplicationCache::default();
        cache
            .resolve(None, || async { Ok("current".to_owned()) })
            .await
            .unwrap();
        expire(&cache);
        let mut refresh = Box::pin(cache.resolve(Some("current"), std::future::pending));
        assert!(futures::poll!(&mut refresh).is_pending());
        drop(refresh);
        let unexpected = || async { bail!("unexpected discovery") };
        assert_eq!(cache.resolve(None, unexpected).await.unwrap(), "current");
    }

    #[tokio::test]
    async fn cancelled_discovery_releases_the_next_caller() {
        let cache = ApplicationCache::default();
        let mut stalled = Box::pin(cache.resolve(None, std::future::pending));
        assert!(futures::poll!(&mut stalled).is_pending());
        let mut next = std::pin::pin!(cache.resolve(None, || async { Ok("recovered".to_owned()) }));
        assert!(futures::poll!(&mut next).is_pending());
        drop(stalled);
        assert_eq!(next.await.unwrap(), "recovered");
    }

    #[tokio::test]
    async fn failed_refresh_coalesces_for_waiters_and_allows_later_retry() {
        let cache = ApplicationCache::default();
        let unexpected = || async { bail!("unexpected repeated discovery") };

        // Cold-start failure coalesces for concurrent waiters, then recovers on a later attempt.
        let (release_cold, wait_cold) = tokio::sync::oneshot::channel();
        let mut cold_first = std::pin::pin!(cache.resolve(None, || async {
            wait_cold.await?;
            bail!("cold discovery failed")
        }));
        assert!(futures::poll!(&mut cold_first).is_pending());
        let mut cold_waiter = std::pin::pin!(cache.resolve(None, unexpected));
        assert!(futures::poll!(&mut cold_waiter).is_pending());
        release_cold.send(()).unwrap();
        assert!(
            cold_first
                .await
                .unwrap_err()
                .to_string()
                .contains("cold discovery failed")
        );
        assert!(
            cold_waiter
                .await
                .unwrap_err()
                .to_string()
                .contains("cold discovery failed")
        );
        assert_eq!(
            cache
                .resolve(None, || async { Ok("original".to_owned()) })
                .await
                .unwrap(),
            "original"
        );

        // A failed refresh keeps the refused id and coalesces its waiters onto it, while
        // unrelated cached reads still proceed.
        expire(&cache);
        let (release, wait) = tokio::sync::oneshot::channel();
        let mut first = std::pin::pin!(cache.resolve(Some("original"), || async {
            wait.await?;
            bail!("refresh discovery failed")
        }));
        assert!(futures::poll!(&mut first).is_pending());
        let mut waiter = std::pin::pin!(cache.resolve(Some("original"), unexpected));
        assert!(futures::poll!(&mut waiter).is_pending());
        let cached = std::pin::pin!(cache.resolve(None, unexpected));
        assert_eq!(
            futures::poll!(cached).map(Result::unwrap),
            std::task::Poll::Ready("original".to_owned())
        );

        release.send(()).unwrap();
        assert!(
            first
                .await
                .unwrap_err()
                .to_string()
                .contains("refresh discovery failed")
        );
        assert_eq!(waiter.await.unwrap(), "original");
        assert_eq!(cache.resolve(None, unexpected).await.unwrap(), "original");

        // Once the cooldown has passed, a later refusal can start a fresh refresh and recover.
        expire(&cache);
        assert_eq!(
            cache
                .resolve(Some("original"), || async { Ok("recovered".to_owned()) })
                .await
                .unwrap(),
            "recovered"
        );
        assert_eq!(cache.resolve(None, unexpected).await.unwrap(), "recovered");
    }
}
