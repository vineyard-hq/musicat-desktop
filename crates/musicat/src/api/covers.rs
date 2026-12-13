//! Custom covers for the Musicat account's own playlists: requesting a single-use upload grant
//! from the API, sending the WebP bytes straight to object storage without account credentials,
//! attaching or removing the cover against its playlist revision, reading a private cover back
//! within a fixed size cap, and caching it in a private per-session directory.

use std::collections::HashMap;
use std::fmt;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use music::cover::WEBP_MAX_BYTES;
use reqwest::header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use uuid::Uuid;

use super::{AccountApi, ApiClient, Refusal, http, playlist_uuid, refused};

/// The media type every Musicat playlist cover is uploaded and served as.
const WEBP: &str = "image/webp";
/// The largest cover the client uploads or downloads.
const MAX_COVER_BYTES: usize = WEBP_MAX_BYTES;
/// The largest JSON error body read from `GET /playlists/:id/cover` on failure.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// The Cloudflare R2 host suffix accepted for presigned cover upload URLs.
const R2_SUFFIX: &str = ".r2.cloudflarestorage.com";
/// Subdirectory under the instance cache folder holding per-session playlist cover caches.
const COVER_CACHE_DIR: &str = "playlist-covers";

/// Private per-session disk cache for custom Musicat playlist covers. Clones share the same
/// backing directory; [`Self::purge`] synchronously removes all cached files and blocks late
/// writes, and dropping the final clone purges automatically.
#[derive(Clone)]
pub(super) struct CoverCache(Arc<CoverCacheInner>);

struct CoverCacheInner {
    root: CacheRoot,
    purged: AtomicBool,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    purged: bool,
    dir: Option<TempDir>,
    entries: HashMap<(Uuid, u32), String>,
    /// Minimum revision (inclusive) still valid for each playlist. Any revision strictly below
    /// this floor is obsolete and must neither be returned nor written to disk.
    min_revisions: HashMap<Uuid, u64>,
}

/// Where a session's unique cover directory is created: under the active instance's cache folder
/// when available, or directly inside the system temp directory otherwise.
enum CacheRoot {
    Private(PathBuf),
    Temp { parent: PathBuf, prefix: String },
}

enum Lookup {
    Hit(String),
    Miss,
    Skip,
}

/// A single-use cover upload grant returned by `POST /playlists/:id/cover/uploads`.
/// Its presigned URL is omitted from [`fmt::Debug`] so its signature never reaches a log.
#[derive(Clone)]
pub(super) struct CoverUpload {
    pub(super) upload_id: Uuid,
    pub(super) size: usize,
    url: Url,
}

impl fmt::Debug for CoverUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoverUpload")
            .field("upload_id", &self.upload_id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// What the API answers after attaching or removing a playlist's cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(super) struct CoverState {
    pub(super) revision: u32,
    pub(super) has_cover: bool,
}

/// The body of `POST /playlists/:id/cover/uploads`.
#[derive(Serialize)]
struct UploadRequest {
    base_revision: u32,
    size: usize,
}

/// What `POST /playlists/:id/cover/uploads` answers on the wire.
#[derive(Deserialize)]
struct UploadGrant {
    upload_id: String,
    url: String,
}

/// The body of `PUT /playlists/:id/cover`.
#[derive(Serialize)]
struct CommitCover {
    base_revision: u32,
    upload_id: String,
}

/// The body of `DELETE /playlists/:id/cover`.
#[derive(Serialize)]
struct DeleteCover {
    base_revision: u32,
}

/// What a `GET /playlists/:id/cover` round trip answered before account-level error mapping.
enum Fetched {
    Cover(Vec<u8>),
    Missing,
    Refused(StatusCode, Refusal),
}

impl CoverCache {
    /// Creates an empty per-session cover cache rooted under the active instance's cache folder.
    /// The backing directory is created lazily off the async runtime on first write.
    pub(super) fn new() -> Self {
        Self::with_root(default_cache_root())
    }

    /// Synchronously removes the session's cached cover files and prevents any in-flight or
    /// subsequent writes from creating new files.
    pub(super) fn purge(&self) {
        self.0.purge();
    }

    /// Records `state` after a cover write succeeds, fencing and removing any cached revisions
    /// of `playlist` that it supersedes without touching fresher revisions or other playlists.
    async fn invalidate_for_state(&self, playlist: Uuid, state: CoverState) {
        self.invalidate_before_async(playlist, next_valid_revision(state))
            .await;
    }

    /// Fences and removes cached covers for `playlist` strictly older than `min_revision`.
    pub(super) async fn invalidate_before_async(&self, playlist: Uuid, min_revision: u64) {
        let stale = self.fence_before(playlist, min_revision);
        if stale.is_empty() {
            return;
        }
        let _ = tokio::task::spawn_blocking(move || remove_files(&stale)).await;
    }

    #[cfg(test)]
    pub(super) fn with_dir(dir: PathBuf) -> Self {
        Self::with_root(CacheRoot::Private(dir))
    }

    #[cfg(test)]
    pub(super) fn store_for_test(
        &self,
        playlist: Uuid,
        revision: u32,
        bytes: &[u8],
    ) -> Option<String> {
        self.store(playlist, revision, bytes)
    }

    fn with_root(root: CacheRoot) -> Self {
        Self(Arc::new(CoverCacheInner {
            root,
            purged: AtomicBool::new(false),
            state: Mutex::default(),
        }))
    }

    fn fence_before(&self, playlist: Uuid, min_revision: u64) -> Vec<PathBuf> {
        let mut state = self.0.lock();
        if state.purged {
            return Vec::new();
        }
        let entry = state.min_revisions.entry(playlist).or_insert(0);
        *entry = (*entry).max(min_revision);
        let floor = *entry;
        let dir = state.dir.as_ref().map(|dir| dir.path().to_path_buf());
        let mut stale = Vec::new();
        state.entries.retain(|&(id, revision), _| {
            if id == playlist && u64::from(revision) < floor {
                if let Some(dir) = &dir {
                    stale.push(cover_path(dir, id, revision));
                }
                false
            } else {
                true
            }
        });
        stale
    }

    fn lookup(&self, playlist: Uuid, revision: u32) -> Lookup {
        if self.0.purged.load(Ordering::Acquire) {
            return Lookup::Skip;
        }
        let state = self.0.lock();
        if state.purged || state.is_obsolete(playlist, revision) {
            return Lookup::Skip;
        }
        match state.entries.get(&(playlist, revision)) {
            Some(url) => Lookup::Hit(url.clone()),
            None => Lookup::Miss,
        }
    }

    /// Returns a cached `file://` URL for `(playlist, revision)` or invokes `fetch` outside any
    /// lock on a miss and persists the WebP bytes off the async runtime.
    async fn get_or_fetch<F, Fut>(&self, playlist: Uuid, revision: u32, fetch: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<Vec<u8>>>>,
    {
        match self.lookup(playlist, revision) {
            Lookup::Hit(url) => return Some(url),
            Lookup::Skip => return None,
            Lookup::Miss => {}
        }
        let bytes = match fetch().await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return None,
            Err(error) => {
                log::debug!("musicat: cannot fetch cover for playlist {playlist}: {error:#}");
                return None;
            }
        };
        self.store_async(playlist, revision, bytes).await
    }

    async fn store_async(&self, playlist: Uuid, revision: u32, bytes: Vec<u8>) -> Option<String> {
        if self.0.purged.load(Ordering::Acquire) {
            return None;
        }
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.store(playlist, revision, &bytes))
            .await
            .ok()
            .flatten()
    }

    fn store(&self, playlist: Uuid, revision: u32, bytes: &[u8]) -> Option<String> {
        let mut state = self.0.lock();
        if state.purged || state.is_obsolete(playlist, revision) {
            return None;
        }
        let key = (playlist, revision);
        if let Some(url) = state.entries.get(&key) {
            return Some(url.clone());
        }
        let dir = match state.ensure_dir(&self.0.root) {
            Ok(dir) => dir,
            Err(error) => {
                log::warn!("musicat: cannot create playlist cover cache: {error}");
                return None;
            }
        };
        let path = cover_path(&dir, playlist, revision);
        if let Err(error) = write_private_file(&dir, &path, bytes) {
            log::warn!("musicat: cannot write cached playlist cover: {error}");
            return None;
        }
        let url = file_url(&path);
        state.entries.insert(key, url.clone());
        Some(url)
    }
}

impl CoverCacheInner {
    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn purge(&self) {
        self.purged.store(true, Ordering::Release);
        let mut state = self.lock();
        state.purged = true;
        state.entries.clear();
        state.min_revisions.clear();
        if let Some(dir) = state.dir.take()
            && let Err(error) = dir.close()
        {
            log::debug!("musicat: cannot remove playlist cover cache: {error}");
        }
    }
}

impl Drop for CoverCacheInner {
    fn drop(&mut self) {
        self.purge();
    }
}

impl CacheState {
    fn is_obsolete(&self, playlist: Uuid, revision: u32) -> bool {
        self.min_revisions
            .get(&playlist)
            .is_some_and(|&floor| u64::from(revision) < floor)
    }

    fn ensure_dir(&mut self, root: &CacheRoot) -> std::io::Result<PathBuf> {
        if let Some(dir) = &self.dir {
            return Ok(dir.path().to_path_buf());
        }
        let dir = root.create_session_dir()?;
        let path = dir.path().to_path_buf();
        self.dir = Some(dir);
        Ok(path)
    }
}

impl CacheRoot {
    fn create_session_dir(&self) -> std::io::Result<TempDir> {
        let (parent, prefix) = match self {
            Self::Private(root) => {
                ensure_private_dir(root)?;
                (root.as_path(), "session-")
            }
            Self::Temp { parent, prefix } => (parent.as_path(), prefix.as_str()),
        };
        let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }
}

impl AccountApi {
    /// Requests a single-use presigned upload URL for a WebP cover of `size` bytes against
    /// `base_revision`. Refuses non-UUID playlist ids and untrusted storage hosts.
    pub(super) async fn request_cover_upload(
        &self,
        playlist_id: &str,
        base_revision: u32,
        size: usize,
    ) -> Result<CoverUpload> {
        let id = playlist_uuid(playlist_id)?;
        validate_size(size)?;
        let grant: UploadGrant = self
            .write(
                Method::POST,
                &format!("/playlists/{id}/cover/uploads"),
                &UploadRequest {
                    base_revision,
                    size,
                },
            )
            .await
            .context("musicat did not grant a playlist cover upload")?;
        parse_upload(grant, size, self.0.client.base())
    }

    /// Uploads raw WebP bytes directly to the validated presigned URL in `upload` with exact
    /// `Content-Type` and `Content-Length`, no account authorization, and no redirects.
    pub(super) async fn put_cover_upload(&self, upload: &CoverUpload, webp: &[u8]) -> Result<()> {
        ensure!(
            webp.len() == upload.size,
            "the playlist cover size does not match the upload grant"
        );
        put_cover_bytes(&upload.url, webp).await
    }

    /// Attaches a previously uploaded cover to the playlist against `base_revision`.
    pub(super) async fn commit_playlist_cover(
        &self,
        playlist_id: &str,
        base_revision: u32,
        upload_id: Uuid,
    ) -> Result<CoverState> {
        let id = playlist_uuid(playlist_id)?;
        let state: CoverState = self
            .write(
                Method::PUT,
                &format!("/playlists/{id}/cover"),
                &CommitCover {
                    base_revision,
                    upload_id: upload_id.to_string(),
                },
            )
            .await
            .context("musicat did not save the playlist cover")?;
        self.0.covers.0.invalidate_for_state(id, state).await;
        Ok(state)
    }

    /// Runs the full cover upload flow: requests a grant, uploads the raw WebP bytes to storage,
    /// and commits the cover against `base_revision`.
    pub(super) async fn upload_playlist_cover(
        &self,
        playlist_id: &str,
        base_revision: u32,
        webp: &[u8],
    ) -> Result<CoverState> {
        let _ = playlist_uuid(playlist_id)?;
        validate_webp_payload(webp)?;
        let upload = self
            .request_cover_upload(playlist_id, base_revision, webp.len())
            .await?;
        self.put_cover_upload(&upload, webp).await?;
        self.commit_playlist_cover(playlist_id, base_revision, upload.upload_id)
            .await
    }

    /// Removes a playlist's custom cover against `base_revision`.
    pub(super) async fn delete_playlist_cover(
        &self,
        playlist_id: &str,
        base_revision: u32,
    ) -> Result<CoverState> {
        let id = playlist_uuid(playlist_id)?;
        let state: CoverState = self
            .write(
                Method::DELETE,
                &format!("/playlists/{id}/cover"),
                &DeleteCover { base_revision },
            )
            .await
            .context("musicat did not remove the playlist cover")?;
        self.0.covers.0.invalidate_for_state(id, state).await;
        Ok(state)
    }

    /// Fetches a playlist's private WebP cover directly from the API with a bounded read.
    /// Returns `Ok(None)` when the playlist has no custom cover.
    pub(super) async fn playlist_cover(&self, playlist_id: &str) -> Result<Option<Vec<u8>>> {
        let id = playlist_uuid(playlist_id)?;
        fetch_cover(&self.0.client, &format!("/playlists/{id}/cover")).await
    }

    /// Returns a `file://` URL for the cached WebP cover of playlist `id` at `revision`,
    /// fetching it via [`Self::playlist_cover`] on a miss. Returns `None` for non-UUID ids,
    /// playlists without a custom cover, purged sessions, or fetch/cache failures.
    pub(super) async fn cached_cover(&self, id: &str, revision: u32) -> Option<String> {
        let playlist = playlist_uuid(id).ok()?;
        self.0
            .covers
            .0
            .get_or_fetch(playlist, revision, || self.playlist_cover(id))
            .await
    }
}

/// Fetches a playlist's private WebP cover through the shared [`ApiClient`], marking the session
/// credentials rejected on 401 or 403.
async fn fetch_cover(client: &ApiClient, path: &str) -> Result<Option<Vec<u8>>> {
    let token = client.access_token().await?;
    match fetch_cover_bytes(&client.url(path), &token, MAX_COVER_BYTES).await? {
        Fetched::Cover(bytes) => Ok(Some(bytes)),
        Fetched::Missing => Ok(None),
        Fetched::Refused(status, refusal) => {
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                client.mark_rejected();
            }
            Err(refused(status, refusal))
        }
    }
}

fn default_cache_root() -> CacheRoot {
    let folder = instance::Instance::current().folder();
    match dirs::cache_dir() {
        Some(dir) => CacheRoot::Private(dir.join(folder).join(COVER_CACHE_DIR)),
        None => CacheRoot::Temp {
            parent: std::env::temp_dir(),
            prefix: format!("{folder}-covers-"),
        },
    }
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(dir: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(bytes)?;
    let _ = temp.persist(target).map_err(|error| error.error)?;
    Ok(())
}

fn cover_path(dir: &Path, playlist: Uuid, revision: u32) -> PathBuf {
    dir.join(format!("{playlist}-{revision}.webp"))
}

/// The lowest playlist revision whose cached cover remains valid after `state`: the new revision
/// itself after a cover replacement, or the next revision after a removal.
fn next_valid_revision(state: CoverState) -> u64 {
    match state.has_cover {
        true => u64::from(state.revision),
        false => u64::from(state.revision) + 1,
    }
}

fn remove_files(paths: &[PathBuf]) {
    for path in paths {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::debug!("musicat: cannot remove stale playlist cover: {error}");
        }
    }
}

fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Validates and wraps a wire upload grant returned by the API.
fn parse_upload(grant: UploadGrant, size: usize, api_base: &str) -> Result<CoverUpload> {
    let upload_id = Uuid::parse_str(&grant.upload_id)
        .context("the musicat api sent an unreadable cover upload id")?;
    let url = validate_upload_url(&grant.url, api_base)?;
    Ok(CoverUpload {
        upload_id,
        size,
        url,
    })
}

/// Uploads `webp` straight to a validated presigned storage URL without auth headers, redirects,
/// or URL secrets in errors.
async fn put_cover_bytes(url: &Url, webp: &[u8]) -> Result<()> {
    validate_webp_payload(webp)?;
    let response = http()?
        .put(url.clone())
        .header(CONTENT_TYPE, WEBP)
        .header(CONTENT_LENGTH, webp.len())
        .body(webp.to_vec())
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot upload the playlist cover to storage")?;
    let status = response.status();
    if !status.is_success() {
        bail!("playlist cover storage refused the upload ({status})");
    }
    Ok(())
}

/// Fetches a private WebP cover from `url` with `token`, enforcing `image/webp` content type,
/// no redirects, and a hard `max_bytes` read cap.
async fn fetch_cover_bytes(url: &str, token: &str, max_bytes: usize) -> Result<Fetched> {
    let mut response = http()?
        .get(url)
        .header(ACCEPT, WEBP)
        .bearer_auth(token)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach the musicat api")?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(Fetched::Missing);
    }
    if status != StatusCode::OK {
        let refusal = read_bounded(&mut response, MAX_ERROR_BYTES)
            .await
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or_default();
        return Ok(Fetched::Refused(status, refusal));
    }
    ensure!(
        is_webp_content_type(response.headers().get(CONTENT_TYPE)),
        "the musicat api sent a playlist cover that is not webp"
    );
    let bytes = read_bounded(&mut response, max_bytes)
        .await
        .context("cannot read the musicat playlist cover")?;
    tokio::task::spawn_blocking(move || {
        music::cover::validate_webp(&bytes)
            .context("the musicat api sent an unreadable playlist cover")?;
        Ok(Fetched::Cover(bytes))
    })
    .await
    .context("cannot check the musicat playlist cover")?
}

/// Reads a response body up to `max_bytes`, failing before allocating or buffering beyond the cap.
async fn read_bounded(response: &mut Response, max_bytes: usize) -> Result<Vec<u8>> {
    let initial = match response.content_length() {
        Some(length) => {
            ensure!(
                length <= max_bytes as u64,
                "the response exceeds the {max_bytes}-byte limit"
            );
            usize::try_from(length).unwrap_or(0)
        }
        None => 0,
    };
    let mut bytes = Vec::with_capacity(initial);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot read the response body")?
    {
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= max_bytes,
            "the response exceeds the {max_bytes}-byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Checks that `raw` is an HTTPS `*.r2.cloudflarestorage.com` URL on the default port, or a
/// loopback HTTP(S) URL when `api_base` itself points to loopback. Never includes `raw` in errors.
fn validate_upload_url(raw: &str, api_base: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow!("cover upload address is not valid"))?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "cover upload address must not carry credentials"
    );
    ensure!(
        url.fragment().is_none(),
        "cover upload address must not carry a fragment"
    );
    let host = url
        .host_str()
        .context("cover upload address is missing a host")?;
    if url.scheme() == "https" && url.port().is_none() && is_r2_host(host) {
        return Ok(url);
    }
    if is_loopback_url(api_base)
        && matches!(url.scheme(), "http" | "https")
        && is_loopback_host(host)
    {
        return Ok(url);
    }
    bail!("cover upload address is not an allowed storage host")
}

fn validate_size(size: usize) -> Result<()> {
    ensure!(
        (1..=MAX_COVER_BYTES).contains(&size),
        "the playlist cover size must be between 1 and {MAX_COVER_BYTES} bytes"
    );
    Ok(())
}

fn validate_webp_payload(webp: &[u8]) -> Result<()> {
    validate_size(webp.len())?;
    ensure!(is_webp(webp), "the playlist cover must be a webp image");
    Ok(())
}

fn is_r2_host(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(R2_SUFFIX) else {
        return false;
    };
    !prefix.is_empty()
        && !prefix.starts_with('.')
        && !prefix.ends_with('.')
        && !prefix.contains("..")
        && prefix.split('.').all(valid_label)
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn is_loopback_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .and_then(|url| url.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_webp_content_type(header: Option<&HeaderValue>) -> bool {
    header
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case(WEBP))
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    const PROD_API: &str = "https://musicat-api.vinn.network";
    // One lossless pixel.
    const SAMPLE_WEBP: &[u8] =
        b"RIFF\x1a\0\0\0WEBPVP8L\r\0\0\0/\0\0\0\x10\x07\x10\x11\x11\x88\x88\xfe\x07\0";

    struct SeenRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> SeenRequest {
        let mut reader = BufReader::new(socket);
        let mut first = String::new();
        reader.read_line(&mut first).await.unwrap();
        let mut parts = first.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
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
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        SeenRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn http_reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut reply = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    async fn spawn_server(
        respond: impl Fn(&SeenRequest) -> Vec<u8> + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<SeenRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let respond = respond.clone();
                tokio::spawn(async move {
                    let request = read_request(&mut socket).await;
                    let reply = respond(&request);
                    recorded.lock().unwrap().push(request);
                    let _ = socket.write_all(&reply).await;
                });
            }
        });
        (base, seen)
    }

    /// Only HTTPS `*.r2.cloudflarestorage.com` hosts are allowed against production APIs;
    /// loopback targets require a loopback API, and errors never echo URL query secrets.
    #[test]
    fn upload_url_validation_and_redaction() {
        for ok in [
            "https://acct.r2.cloudflarestorage.com/k?X-Amz-Signature=sig",
            "https://bucket.acct.r2.cloudflarestorage.com:443/k",
            "https://ACCT-1.r2.cloudflarestorage.com/k",
        ] {
            assert!(validate_upload_url(ok, PROD_API).is_ok(), "{ok}");
        }

        let secret = "top-secret-r2-signature";
        for bad in [
            format!("http://acct.r2.cloudflarestorage.com/k?sig={secret}"),
            format!("https://r2.cloudflarestorage.com/k?sig={secret}"),
            format!("https://acct.r2.cloudflarestorage.com.evil.test/k?sig={secret}"),
            format!("https://acct.r2.cloudflarestorage.com:8443/k?sig={secret}"),
            format!("https://u:p@acct.r2.cloudflarestorage.com/k?sig={secret}"),
            format!("https://acct.r2.cloudflarestorage.com/k?sig={secret}#frag"),
            format!("http://127.0.0.1:9000/k?sig={secret}"),
            format!("https://localhost:9000/k?sig={secret}"),
        ] {
            let error = format!("{:#}", validate_upload_url(&bad, PROD_API).unwrap_err());
            assert!(!error.contains(secret), "secret leaked: {error}");
        }

        assert!(validate_upload_url("http://127.0.0.1:9000/k", "http://127.0.0.1:3000").is_ok());
        assert!(validate_upload_url("http://[::1]:9000/k", "http://localhost:3000").is_ok());
        assert!(validate_upload_url("http://192.168.1.5:9000/k", "http://127.0.0.1:3000").is_err());

        let id = Uuid::from_u128(0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00);
        let upload = parse_upload(
            UploadGrant {
                upload_id: id.to_string(),
                url: format!("https://acct.r2.cloudflarestorage.com/k?sig={secret}"),
            },
            512,
            PROD_API,
        )
        .unwrap();
        assert_eq!(upload.upload_id, id);
        assert!(!format!("{upload:?}").contains(secret));
        assert!(playlist_uuid("../me").is_err());
    }

    /// Direct cover PUT sends exact WebP headers without auth, refuses redirects, and redacts
    /// presigned URL secrets and storage error bodies.
    #[tokio::test]
    async fn put_cover_sends_exact_headers_without_auth_or_redirects() {
        let (base, seen) = spawn_server(|request| {
            if request.path.starts_with("/ok") {
                http_reply("200 OK", "", b"")
            } else if request.path.starts_with("/redirect") {
                http_reply("302 Found", "Location: /ok\r\n", b"")
            } else {
                http_reply("403 Forbidden", "", b"secret-storage-body")
            }
        })
        .await;

        let secret = "super-secret-presigned-sig";
        let ok_url = Url::parse(&format!("{base}/ok?X-Amz-Signature={secret}")).unwrap();
        put_cover_bytes(&ok_url, SAMPLE_WEBP).await.unwrap();
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "PUT");
            assert_eq!(
                requests[0].headers.get("content-type").map(String::as_str),
                Some(WEBP)
            );
            assert_eq!(
                requests[0]
                    .headers
                    .get("content-length")
                    .map(String::as_str),
                Some(SAMPLE_WEBP.len().to_string().as_str())
            );
            assert!(!requests[0].headers.contains_key("authorization"));
            assert_eq!(requests[0].body, SAMPLE_WEBP);
        }

        let redirect_url = Url::parse(&format!("{base}/redirect?sig={secret}")).unwrap();
        let error = format!(
            "{:#}",
            put_cover_bytes(&redirect_url, SAMPLE_WEBP)
                .await
                .unwrap_err()
        );
        assert!(!error.contains(secret));
        assert_eq!(seen.lock().unwrap().len(), 2);

        let denied_url = Url::parse(&format!("{base}/denied?sig={secret}")).unwrap();
        let error = format!(
            "{:#}",
            put_cover_bytes(&denied_url, SAMPLE_WEBP).await.unwrap_err()
        );
        assert!(error.contains("403"));
        assert!(!error.contains(secret));
        assert!(!error.contains("secret-storage-body"));
    }

    /// Private cover GET sends bearer auth and `Accept: image/webp`, enforces content type, WebP
    /// decoding, and size limits (sized and chunked), maps 404 to `Missing`, and refuses
    /// redirects.
    #[tokio::test]
    async fn fetch_cover_reads_authenticated_webp_with_bounds_and_no_redirects() {
        let (base, hits) = spawn_server(|request| match request.path.as_str() {
            "/ok" => http_reply("200 OK", "Content-Type: image/webp\r\n", SAMPLE_WEBP),
            "/missing" => http_reply("404 Not Found", "", b""),
            "/wrong-type" => http_reply("200 OK", "Content-Type: image/jpeg\r\n", SAMPLE_WEBP),
            "/not-webp" => http_reply("200 OK", "Content-Type: image/webp\r\n", b"not-webp"),
            "/truncated" => http_reply("200 OK", "Content-Type: image/webp\r\n", &SAMPLE_WEBP[..16]),
            "/too-large-header" => {
                let body = [SAMPLE_WEBP, SAMPLE_WEBP].concat();
                http_reply("200 OK", "Content-Type: image/webp\r\n", &body)
            }
            "/too-large-chunked" => {
                let body = [SAMPLE_WEBP, SAMPLE_WEBP].concat();
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/webp\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                    body.len()
                )
                .into_bytes();
                reply.extend_from_slice(&body);
                reply.extend_from_slice(b"\r\n0\r\n\r\n");
                reply
            }
            "/redirect" => http_reply("302 Found", "Location: /ok\r\n", b""),
            _ => http_reply(
                "401 Unauthorized",
                "Content-Type: application/json\r\n",
                br#"{"error":"unauthorized","message":"bad token"}"#,
            ),
        })
        .await;

        let limit = SAMPLE_WEBP.len();
        let ok = fetch_cover_bytes(&format!("{base}/ok"), "bearer-1", limit)
            .await
            .unwrap();
        assert!(matches!(ok, Fetched::Cover(ref bytes) if bytes == SAMPLE_WEBP));
        {
            let recorded = hits.lock().unwrap();
            assert_eq!(
                recorded[0].headers.get("authorization").map(String::as_str),
                Some("Bearer bearer-1")
            );
            assert_eq!(
                recorded[0].headers.get("accept").map(String::as_str),
                Some(WEBP)
            );
        }

        assert!(matches!(
            fetch_cover_bytes(&format!("{base}/missing"), "bearer-1", limit)
                .await
                .unwrap(),
            Fetched::Missing
        ));
        for path in [
            "/wrong-type",
            "/not-webp",
            "/truncated",
            "/too-large-header",
            "/too-large-chunked",
        ] {
            assert!(
                fetch_cover_bytes(&format!("{base}{path}"), "bearer-1", limit)
                    .await
                    .is_err(),
                "{path}"
            );
        }

        let before = hits.lock().unwrap().len();
        assert!(matches!(
            fetch_cover_bytes(&format!("{base}/redirect"), "bearer-1", limit)
                .await
                .unwrap(),
            Fetched::Refused(StatusCode::FOUND, _)
        ));
        assert_eq!(hits.lock().unwrap().len(), before + 1);

        let denied = fetch_cover_bytes(&format!("{base}/denied"), "bearer-1", limit)
            .await
            .unwrap();
        assert!(matches!(
            denied,
            Fetched::Refused(StatusCode::UNAUTHORIZED, ref refusal)
                if refusal.error == "unauthorized" && refusal.message == "bad token"
        ));

        let client = ApiClient::for_test(base, "bearer-1", false);
        assert!(client.alive());
        assert_eq!(
            fetch_cover(&client, "/ok").await.unwrap(),
            Some(SAMPLE_WEBP.to_vec())
        );
        assert_eq!(fetch_cover(&client, "/missing").await.unwrap(), None);
        assert!(client.alive());
        let rejected = fetch_cover(&client, "/denied").await.unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<music::SignInFailure>(),
            Some(&music::SignInFailure(music::SignInProblem::Credentials))
        );
        assert!(!client.alive());
    }

    /// Session cover cache fetches over HTTP on misses, returns `file://` paths named by UUID and
    /// revision, reuses hits, purges synchronously via clone or final drop, and blocks late writes.
    #[tokio::test]
    async fn cover_cache_fetches_over_http_reuses_hits_and_purges_safely() {
        let folder = instance::Instance::current().folder();
        match default_cache_root() {
            CacheRoot::Private(path) => assert!(path.to_string_lossy().contains(folder)),
            CacheRoot::Temp { prefix, .. } => assert!(prefix.starts_with(folder)),
        }

        let (base, hits) =
            spawn_server(|_| http_reply("200 OK", "Content-Type: image/webp\r\n", SAMPLE_WEBP))
                .await;
        let uuid = Uuid::from_u128(0x2f1c_2a4e_8b0a_4d3e_9a43_0f6f_1f0a_9b11);
        let root = tempfile::tempdir().unwrap();
        let cache = CoverCache::with_root(CacheRoot::Private(root.path().to_path_buf()));
        let logout = cache.clone();

        let fetch = || {
            let url = format!("{base}/playlists/{uuid}/cover");
            async move {
                match fetch_cover_bytes(&url, "tok", MAX_COVER_BYTES).await? {
                    Fetched::Cover(bytes) => Ok(Some(bytes)),
                    Fetched::Missing => Ok(None),
                    Fetched::Refused(status, refusal) => Err(refused(status, refusal)),
                }
            }
        };

        let rev1 = cache.get_or_fetch(uuid, 1, fetch).await.unwrap();
        let path1 = PathBuf::from(rev1.strip_prefix("file://").unwrap());
        assert_eq!(
            path1.file_name().and_then(|name| name.to_str()),
            Some(format!("{uuid}-1.webp").as_str())
        );
        assert_eq!(std::fs::read(&path1).unwrap(), SAMPLE_WEBP);
        assert_eq!(hits.lock().unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(path1.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path1).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Same revision hits cache without a second HTTP request; newer revision fetches again.
        assert_eq!(
            cache.get_or_fetch(uuid, 1, fetch).await.as_deref(),
            Some(rev1.as_str())
        );
        assert_eq!(hits.lock().unwrap().len(), 1);
        let rev2 = cache.get_or_fetch(uuid, 2, fetch).await.unwrap();
        assert!(rev2.ends_with(&format!("{uuid}-2.webp")));
        assert_eq!(hits.lock().unwrap().len(), 2);

        // Explicit logout purge via clone synchronously deletes files and blocks further fetches.
        let session_dir = path1.parent().unwrap().to_path_buf();
        logout.purge();
        assert!(!path1.exists());
        assert!(!session_dir.exists());
        assert_eq!(cache.get_or_fetch(uuid, 3, fetch).await, None);
        assert_eq!(hits.lock().unwrap().len(), 2);

        // An in-flight fetch finishing after purge never writes to disk.
        let late_root = tempfile::tempdir().unwrap();
        let late_cache = CoverCache::with_root(CacheRoot::Private(late_root.path().to_path_buf()));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let worker = late_cache.clone();
        let task = tokio::spawn(async move {
            worker
                .get_or_fetch(uuid, 1, || async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(Some(SAMPLE_WEBP.to_vec()))
                })
                .await
        });
        started_rx.await.unwrap();
        late_cache.purge();
        let _ = release_tx.send(());
        assert_eq!(task.await.unwrap(), None);
        assert_eq!(std::fs::read_dir(late_root.path()).unwrap().count(), 0);

        // Dropping an intermediate clone keeps files alive; dropping the final clone purges.
        let drop_root = tempfile::tempdir().unwrap();
        let first = CoverCache::with_root(CacheRoot::Private(drop_root.path().to_path_buf()));
        let second = first.clone();
        let dropped_url = first
            .get_or_fetch(uuid, 1, || async { Ok(Some(SAMPLE_WEBP.to_vec())) })
            .await
            .unwrap();
        let dropped_path = PathBuf::from(dropped_url.strip_prefix("file://").unwrap());
        drop(first);
        assert!(dropped_path.exists());
        drop(second);
        assert!(!dropped_path.exists());
        assert!(!dropped_path.parent().unwrap().exists());
    }

    /// Successful cover changes and removals delete obsolete cached files, fence concurrent old
    /// reads from writing stale revisions back to disk, and leave fresher revisions and other
    /// playlists intact.
    #[tokio::test]
    async fn cover_cache_invalidates_obsolete_revisions_without_deleting_fresh_or_other_files() {
        use std::sync::atomic::AtomicUsize;

        let root = tempfile::tempdir().unwrap();
        let cache = CoverCache::with_root(CacheRoot::Private(root.path().to_path_buf()));
        let playlist_a = Uuid::from_u128(0xaaaa);
        let playlist_b = Uuid::from_u128(0xbbbb);
        let file_of = |url: &str| PathBuf::from(url.strip_prefix("file://").unwrap());
        let ok = || async { Ok(Some(SAMPLE_WEBP.to_vec())) };
        let unexpected = Arc::new(AtomicUsize::new(0));
        let count_fetch = || {
            let unexpected = unexpected.clone();
            async move {
                unexpected.fetch_add(1, Ordering::SeqCst);
                Ok(Some(SAMPLE_WEBP.to_vec()))
            }
        };

        let a1 = file_of(&cache.get_or_fetch(playlist_a, 1, ok).await.unwrap());
        let a2 = file_of(&cache.get_or_fetch(playlist_a, 2, ok).await.unwrap());
        let a3_url = cache.get_or_fetch(playlist_a, 3, ok).await.unwrap();
        let a3 = file_of(&a3_url);
        let b1_url = cache.get_or_fetch(playlist_b, 1, ok).await.unwrap();
        let b1 = file_of(&b1_url);

        // Replacing the cover at revision 3 removes older revisions but keeps fresh rev 3 and B.
        cache
            .invalidate_for_state(
                playlist_a,
                CoverState {
                    revision: 3,
                    has_cover: true,
                },
            )
            .await;
        assert!(!a1.exists());
        assert!(!a2.exists());
        assert!(a3.exists());
        assert!(b1.exists());
        assert_eq!(cache.get_or_fetch(playlist_a, 2, count_fetch).await, None);
        assert_eq!(
            cache
                .get_or_fetch(playlist_a, 3, count_fetch)
                .await
                .as_deref(),
            Some(a3_url.as_str())
        );
        assert_eq!(unexpected.load(Ordering::SeqCst), 0);

        // Removing the cover at revision 5 deletes rev 3, fences an in-flight read of rev 4 and
        // any read of rev 5, and preserves an already-cached fresher rev 6.
        let a6_url = cache.get_or_fetch(playlist_a, 6, ok).await.unwrap();
        let a6 = file_of(&a6_url);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let reader = cache.clone();
        let stale_read = tokio::spawn(async move {
            reader
                .get_or_fetch(playlist_a, 4, || async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(Some(SAMPLE_WEBP.to_vec()))
                })
                .await
        });
        started_rx.await.unwrap();

        cache
            .invalidate_for_state(
                playlist_a,
                CoverState {
                    revision: 5,
                    has_cover: false,
                },
            )
            .await;
        let _ = release_tx.send(());

        assert_eq!(stale_read.await.unwrap(), None);
        assert!(!a3.exists());
        assert!(!cover_path(a6.parent().unwrap(), playlist_a, 4).exists());
        assert!(a6.exists());
        assert!(b1.exists());
        assert_eq!(cache.get_or_fetch(playlist_a, 5, count_fetch).await, None);
        assert_eq!(
            cache
                .get_or_fetch(playlist_a, 6, count_fetch)
                .await
                .as_deref(),
            Some(a6_url.as_str())
        );
        assert_eq!(unexpected.load(Ordering::SeqCst), 0);
        assert_eq!(
            next_valid_revision(CoverState {
                revision: u32::MAX,
                has_cover: false,
            }),
            u64::from(u32::MAX) + 1
        );
    }
}
