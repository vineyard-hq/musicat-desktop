//! One recording per load. A renewed grant must still describe that recording and
//! transcoding. Neither the account's vault nor another catalogue participates.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use engine::Fetch;
use music::{Ask, Encoding, PlaybackFactory, TrackId};
use reqwest::{Url, header::HeaderMap};
use serde::Deserialize;
use sound::decode::{Decoded, Interrupter, Progressive};
use sound::stream::{Plain, Stream};
use sound::{hls, ranged};

use crate::{Client, api_url, trusted};

const SEGMENT_LIMIT: usize = 4 * 1024 * 1024;

struct Recording {
    id: u64,
    duration: u64,
    track_authorization: Option<String>,
    transcodings: Vec<Transcoding>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Transcoding {
    url: String,
    preset: String,
    /// `hq` marks a subscriber's rendition, which a guest is refused.
    quality: String,
    #[serde(default)]
    snipped: bool,
    format: Format,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Format {
    protocol: String,
    mime_type: String,
}

#[derive(Deserialize)]
struct Location {
    url: String,
}

/// The same rendition is requested again after a signed URL expires. Keep the initial
/// locator to avoid another track lookup on the hot path.
struct Locator {
    client: Client,
    id: u64,
    rendition: Transcoding,
    initial: tokio::sync::Mutex<Option<String>>,
}

#[derive(Clone)]
enum Audio {
    Segmented(hls::Stream),
    Progressive(Arc<Progressive>),
}

#[derive(Clone)]
pub(super) struct Loaded {
    audio: Audio,
    duration: Duration,
    encoding: Encoding,
}

pub(super) fn factory(client: Client) -> Arc<dyn PlaybackFactory> {
    engine::factory(move |_| client.clone())
}

impl Transcoding {
    /// Only complete, clear renditions with a trusted API locator for `track_id` supported by the
    /// decoder are eligible.
    pub(crate) fn encoding_for(&self, track_id: u64) -> Option<Encoding> {
        if self.snipped || self.url.trim().is_empty() || self.url.contains("/preview/") {
            return None;
        }
        let locator = api_url(&self.url).ok()?;
        if locator.path().contains("/preview/") || !locator_matches_track(&locator, track_id) {
            return None;
        }
        let mime = self.format.mime_type.split(';').next()?.trim();
        match (self.format.protocol.as_str(), mime) {
            ("hls", "audio/mp4") => Some(Encoding::Aac {
                kbps: self
                    .preset
                    .strip_prefix("aac_")?
                    .strip_suffix('k')?
                    .parse()
                    .ok()?,
            }),
            ("hls" | "progressive", "audio/mpeg") => Some(Encoding::Mp3 { kbps: 128 }),
            _ => None,
        }
    }

    /// Stable trusted API locator identity used to match the same rendition across renewals.
    fn locator_identity(&self) -> Option<String> {
        if self.url.trim().is_empty() {
            return None;
        }
        let mut url = api_url(&self.url).ok()?;
        url.set_fragment(None);
        let mut kept: Vec<_> = url
            .query_pairs()
            .filter(|(key, _)| key != "client_id" && key != "track_authorization")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        kept.sort();
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
        Some(url.into())
    }

    /// Subscriber renditions go last: a guest is refused them, and each refusal costs an
    /// attempt before the rendition it can play.
    fn priority_for(&self, track_id: u64) -> u8 {
        let rank = match self.encoding_for(track_id) {
            Some(Encoding::Aac { kbps: 160 }) => 0,
            Some(Encoding::Aac { .. }) => 1,
            Some(Encoding::Mp3 { .. }) if self.format.protocol == "hls" => 2,
            Some(Encoding::Mp3 { .. }) => 3,
            _ => 4,
        };
        match self.quality.as_str() {
            "hq" => rank + 5,
            _ => rank,
        }
    }
}

impl Client {
    async fn recording(&self, id: u64) -> Result<Recording> {
        let track: crate::catalog::WireTrack = self.get_once(&format!("/tracks/{id}"), &[]).await?;
        self.verified_recording(id, track)
    }

    fn verified_recording(
        &self,
        id: u64,
        mut track: crate::catalog::WireTrack,
    ) -> Result<Recording> {
        ensure!(
            track.id == Some(id) && track.is_playable_public(),
            "unavailable soundcloud recording"
        );
        let duration = track.duration.context("missing soundcloud duration")?;
        let media = track.media.take().context("missing soundcloud media")?;
        self.remember_track(&track);
        Ok(Recording {
            id,
            duration,
            track_authorization: track.track_authorization,
            transcodings: media
                .transcodings
                .context("missing soundcloud transcodings")?,
        })
    }

    async fn locate(&self, id: u64, rendition: &Transcoding, grant: Option<&str>) -> Result<Url> {
        let request_url = locator_url(id, &rendition.url, grant)?;
        let location: Location = self.get_once(request_url.as_str(), &[]).await?;
        let url = Url::parse(&location.url)?;
        ensure!(media_url(&url), "invalid soundcloud media address");
        Ok(url)
    }

    async fn open_format(
        &self,
        track: &Recording,
        rendition: &Transcoding,
        encoding: Encoding,
    ) -> Result<Loaded> {
        let locator = Arc::new(Locator {
            client: self.clone(),
            id: track.id,
            rendition: rendition.clone(),
            initial: tokio::sync::Mutex::new(Some(
                track.track_authorization.clone().unwrap_or_default(),
            )),
        });
        if rendition.format.protocol == "hls" {
            let stream = hls::Stream::load(locator).await?;
            return Ok(Loaded {
                duration: stream.duration(),
                audio: Audio::Segmented(stream),
                encoding,
            });
        }
        self.open_progressive(track, locator, encoding).await
    }

    async fn open_progressive(
        &self,
        track: &Recording,
        locator: Arc<Locator>,
        encoding: Encoding,
    ) -> Result<Loaded> {
        let url = locator.fresh().await?;
        let address =
            ranged::Address::new("soundcloud", self.http.clone(), url.into()).renewed(locator);
        let source = ranged::Resuming::open(address.clone()).await?;
        let total = source.total();
        let stream = Stream::pulling(source, total, Plain).primed().await?;
        // Probe just the preroll. A bad response must not make the decoder wait
        // for the rest of the download before we can try the next rendition.
        let head = stream
            .with(|_, spool| spool.bytes(0..spool.len().min(sound::stream::PREROLL)))
            .context("cannot read soundcloud preroll")??;
        tokio::task::spawn_blocking(move || probe_progressive(head)).await??;
        let reach =
            ranged::Reach::new("soundcloud", move |_| (address.clone(), Plain)).nearby(128 * 1024);
        let file = ranged::File::detect(&stream, reach);
        let duration = Duration::from_millis(track.duration);
        Ok(Loaded {
            duration,
            audio: Audio::Progressive(Arc::new(Progressive::new(
                "soundcloud",
                duration,
                stream,
                file,
            ))),
            encoding,
        })
    }
}

impl Locator {
    async fn fresh(&self) -> Result<Url> {
        if let Some(grant) = self.initial.lock().await.take() {
            return self
                .client
                .locate(self.id, &self.rendition, Some(&grant))
                .await;
        }
        let track = self.client.recording(self.id).await?;
        let same = select_renewal(self.id, &self.rendition, &track.transcodings)?;
        self.client
            .locate(self.id, same, track.track_authorization.as_deref())
            .await
    }
}

#[async_trait]
impl hls::Source for Locator {
    async fn manifest(&self) -> Result<(Url, String)> {
        let url = self.fresh().await?;
        let playlist = self.client.document(url.clone()).await?;
        Ok((url, playlist))
    }

    async fn segment(&self, url: &Url) -> Result<Bytes> {
        ensure!(media_url(url), "invalid soundcloud segment address");
        self.client.bytes(url.clone(), SEGMENT_LIMIT).await
    }
}

#[async_trait]
impl ranged::Renew for Locator {
    async fn url(&self) -> Result<(String, HeaderMap)> {
        Ok((self.fresh().await?.into(), HeaderMap::new()))
    }
}

#[async_trait]
impl Fetch for Client {
    type Loaded = Loaded;

    fn name(&self) -> &'static str {
        "soundcloud"
    }

    async fn load(&self, id: &TrackId, _: Ask) -> Result<Loaded> {
        let id = track_id(id)?;
        let mut track = self.recording(id).await?;
        track.transcodings.sort_by_key(|t| t.priority_for(id));
        load_renditions(
            id,
            &track.transcodings,
            crate::REQUEST_TIMEOUT,
            |rendition, encoding| self.open_format(&track, rendition, encoding),
        )
        .await
    }

    fn length(&self, loaded: &Loaded) -> Option<Duration> {
        Some(loaded.duration)
    }

    fn encoding(&self, loaded: &Loaded) -> Option<Encoding> {
        Some(loaded.encoding)
    }

    fn abandon(&self, loaded: &Loaded) {
        if let Audio::Segmented(stream) = &loaded.audio {
            stream.cancel();
        }
    }

    /// The engine calls abandon when this future finishes. An HLS stream stays
    /// seekable until the engine drops its watch, including after the last prefetch.
    async fn downloaded(&self, loaded: &Loaded) {
        match &loaded.audio {
            Audio::Segmented(_) => std::future::pending().await,
            Audio::Progressive(file) => file.finished().await,
        }
    }

    fn spoiled(&self, loaded: &Loaded) -> bool {
        matches!(&loaded.audio, Audio::Progressive(file) if file.spoiled())
    }

    fn reopen_to_seek(&self) -> bool {
        true
    }

    fn interrupts(&self) -> bool {
        true
    }

    fn interrupter(&self, loaded: &Loaded) -> Option<Interrupter> {
        Some(match &loaded.audio {
            Audio::Segmented(stream) => Interrupter::Hls(stream.interrupter()),
            Audio::Progressive(file) => Interrupter::Progressive(file.clone()),
        })
    }

    fn open(&self, _: &TrackId, loaded: &Loaded, at: Duration) -> Option<Decoded> {
        self.interrupter(loaded)?.prepare_seek().open(at).ok()
    }
}

/// Limit the entire startup of one rendition, including HLS manifest, init and first-segment
/// retries or a progressive server that keeps delivering tiny chunks.
/// Dropping the open future releases any unprimed spool.
async fn start_within<T>(budget: Duration, open: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(budget, open)
        .await
        .context("timed out starting soundcloud audio")?
}

/// Limit each attempt and the entire startup. Allow two full HLS attempts and
/// reserve a final attempt for progressive audio on the same recording.
async fn load_renditions<'a, T, F, Fut>(
    track_id: u64,
    transcodings: &'a [Transcoding],
    budget: Duration,
    mut open: F,
) -> Result<T>
where
    F: FnMut(&'a Transcoding, Encoding) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let start = tokio::time::Instant::now();
    let mut failure = None;
    for rendition in transcodings {
        let Some(encoding) = rendition.encoding_for(track_id) else {
            continue;
        };
        let limit = match rendition.format.protocol.as_str() {
            "hls" => budget * 2,
            _ => budget * 3,
        };
        let remaining = limit.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            continue;
        }
        match start_within(budget.min(remaining), open(rendition, encoding)).await {
            Ok(loaded) => return Ok(loaded),
            Err(error) => failure = Some(error),
        }
    }
    Err(failure.unwrap_or_else(|| anyhow::anyhow!("no playable soundcloud rendition")))
}

/// Selects the unique refreshed transcoding matching the opened rendition's format and stable
/// trusted API locator, refusing missing or ambiguous renewals.
fn select_renewal<'a>(
    track_id: u64,
    current: &Transcoding,
    candidates: &'a [Transcoding],
) -> Result<&'a Transcoding> {
    let encoding = current
        .encoding_for(track_id)
        .context("soundcloud rendition no longer available")?;
    let identity = current
        .locator_identity()
        .context("soundcloud rendition no longer available")?;
    let mut matches = candidates.iter().filter(|t| {
        t.preset == current.preset
            && t.format.protocol == current.format.protocol
            && t.encoding_for(track_id) == Some(encoding)
            && t.locator_identity().as_deref() == Some(identity.as_str())
    });
    let matched = matches
        .next()
        .context("soundcloud rendition no longer available")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous soundcloud rendition renewal"
    );
    Ok(matched)
}

fn track_id(id: &TrackId) -> Result<u64> {
    music::soundcloud_track(id.require_provider()?).context("invalid soundcloud track")
}

/// A range index is optional, but the engine's forward decoder must produce audio.
fn probe_progressive(head: Vec<u8>) -> Result<()> {
    let mut decoder = ranged::forward("soundcloud", std::io::Cursor::new(head))
        .context("cannot decode soundcloud preroll")?;
    ensure!(
        decoder.next().is_some_and(f32::is_finite),
        "empty soundcloud audio"
    );
    Ok(())
}

/// Builds the trusted API locator URL for a rendition of `track_id`, replacing any embedded
/// `track_authorization` when a fresh grant is supplied while preserving other parameters.
fn locator_url(track_id: u64, raw: &str, grant: Option<&str>) -> Result<Url> {
    let mut url = api_url(raw)?;
    ensure!(
        locator_matches_track(&url, track_id),
        "mismatched soundcloud media locator"
    );
    if let Some(grant) = grant.map(str::trim).filter(|value| !value.is_empty()) {
        let kept: Vec<_> = url
            .query_pairs()
            .filter(|(key, _)| key != "track_authorization")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(kept)
            .append_pair("track_authorization", grant);
    }
    Ok(url)
}

/// Rejects trusted API media locator paths that explicitly name a different SoundCloud track ID
/// (including percent-encoded URNs), while retaining opaque locators that name no track ID.
fn locator_matches_track(url: &Url, track_id: u64) -> bool {
    let Ok(path) = percent_encoding::percent_decode_str(url.path()).decode_utf8() else {
        return false;
    };
    let mut after_resource = false;
    for segment in path.split('/').filter(|part| !part.is_empty()) {
        let lower = segment.to_ascii_lowercase();
        let name = lower.strip_prefix("urn:").unwrap_or(&lower);
        let named = name.starts_with("soundcloud:tracks:")
            || (after_resource && name.bytes().all(|byte| byte.is_ascii_digit()));
        if named && music::soundcloud_track(name) != Some(track_id) {
            return false;
        }
        after_resource = matches!(name, "media" | "tracks");
    }
    true
}

fn media_url(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        trusted(url, host) && (host.ends_with(".sndcdn.com") || host.ends_with(".soundcloud.cloud"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progressive_start_releases_an_unprimed_stream_on_timeout() {
        struct Trickle;
        impl sound::stream::Source for Trickle {
            async fn chunk(&mut self) -> Result<Option<Bytes>> {
                tokio::time::sleep(Duration::from_millis(1)).await;
                Ok(Some(Bytes::from_static(b"x")))
            }
        }
        let stream = Stream::pulling(Trickle, None, Plain);
        let weak = stream.downgrade();
        let result = start_within(Duration::from_millis(20), stream.primed()).await;
        assert!(music::trouble::timed_out(
            &result.err().unwrap().to_string()
        ));
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn hls_startup_timeout_bounds_manifest_and_segment_and_falls_back() {
        struct StalledHls {
            manifest_ready: bool,
        }

        #[async_trait]
        impl hls::Source for StalledHls {
            async fn manifest(&self) -> Result<(Url, String)> {
                if !self.manifest_ready {
                    return std::future::pending().await;
                }
                Ok((
                    Url::parse("https://cf-hls-media.sndcdn.com/playlist.m3u8")?,
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n".to_owned(),
                ))
            }

            async fn segment(&self, _: &Url) -> Result<Bytes> {
                std::future::pending().await
            }
        }

        let formats: Vec<Transcoding> = serde_json::from_value(serde_json::json!([
            {
                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/hls/stream/hls",
                "preset": "aac_160k",
                "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
            },
            {
                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/mp3/stream/progressive",
                "preset": "mp3",
                "format": { "protocol": "progressive", "mime_type": "audio/mpeg" }
            }
        ]))
        .unwrap();

        let mut many = vec![formats[0].clone(); 6];
        many.push(formats[1].clone());
        let mut attempts = 0;
        let chosen = load_renditions(1, &many, Duration::from_millis(40), |rendition, _| {
            attempts += 1;
            async move {
                if rendition.format.protocol == "hls" {
                    return std::future::pending().await;
                }
                Ok("progressive")
            }
        })
        .await
        .unwrap();
        assert_eq!(chosen, "progressive");
        assert!(attempts <= 3);

        for manifest_ready in [false, true] {
            // Alone, a stalled HLS manifest or first segment expires with a timeout error.
            let only_hls = load_renditions(1, &formats[..1], Duration::from_millis(20), |_, _| {
                hls::Stream::load(Arc::new(StalledHls { manifest_ready }))
            })
            .await;
            assert!(music::trouble::timed_out(
                &only_hls.err().unwrap().to_string()
            ));

            // With another rendition on the same recording, expiry falls through to the next format.
            let attempts = std::sync::atomic::AtomicUsize::new(0);
            let picked = load_renditions(
                1,
                &formats,
                Duration::from_millis(20),
                |rendition, encoding| {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    async move {
                        if rendition.format.protocol == "hls" {
                            hls::Stream::load(Arc::new(StalledHls { manifest_ready })).await?;
                        }
                        Ok(encoding)
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(picked, Encoding::Mp3 { kbps: 128 });
            assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn renewal_selects_working_locator_identity_and_rejects_missing_or_ambiguous() {
        let make = |url: &str, snipped: bool| -> Transcoding {
            serde_json::from_value(serde_json::json!({
                "url": url,
                "preset": "aac_160k",
                "snipped": snipped,
                "format": {
                    "protocol": "hls",
                    "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                }
            }))
            .unwrap()
        };

        let failed_first = make(
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/first/stream/hls",
            false,
        );
        let working_second = make(
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/second/stream/hls",
            false,
        );
        let refreshed_second = make(
            "/media/soundcloud:tracks:1/second/stream/hls?client_id=fresh&track_authorization=tok",
            false,
        );

        let refreshed = [failed_first.clone(), refreshed_second.clone()];
        let chosen = select_renewal(1, &working_second, &refreshed).unwrap();
        assert_eq!(chosen.url, refreshed_second.url);

        // Missing working locator must not silently fall back to the earlier failed locator.
        assert!(select_renewal(1, &working_second, std::slice::from_ref(&failed_first)).is_err());

        // Ambiguous duplicate locators are rejected rather than substituting the first match.
        assert!(
            select_renewal(
                1,
                &working_second,
                &[working_second.clone(), refreshed_second]
            )
            .is_err()
        );

        // Existing format/snipped guards still apply even when the locator URL matches.
        let snipped_second = make(&working_second.url, true);
        assert!(select_renewal(1, &working_second, &[snipped_second]).is_err());
    }

    #[test]
    fn locator_url_replaces_embedded_grant_and_preserves_other_params() {
        let embedded = "/media/soundcloud:tracks:1/second/stream/hls?client_id=old&foo=1&track_authorization=stale&tag=a&track_authorization=older&tag=b&bar=2";
        let built = locator_url(1, embedded, Some("fresh-grant")).unwrap();
        let request = crate::api_request_url(built.as_str(), &[]).unwrap();
        let pairs: Vec<(String, String)> = request
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("foo".to_owned(), "1".to_owned()),
                ("tag".to_owned(), "a".to_owned()),
                ("tag".to_owned(), "b".to_owned()),
                ("bar".to_owned(), "2".to_owned()),
                ("track_authorization".to_owned(), "fresh-grant".to_owned()),
            ]
        );

        // Without an embedded grant, a fresh grant is appended alongside other params.
        let plain =
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:1/second/stream/hls?foo=1&bar=2";
        let appended = locator_url(1, plain, Some("fresh-grant")).unwrap();
        let appended_pairs: Vec<(String, String)> = appended
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            appended_pairs,
            vec![
                ("foo".to_owned(), "1".to_owned()),
                ("bar".to_owned(), "2".to_owned()),
                ("track_authorization".to_owned(), "fresh-grant".to_owned()),
            ]
        );

        // Without a fresh grant (or with an empty grant), any embedded grant and other params stay intact.
        for empty in [None, Some(""), Some("   ")] {
            let preserved = locator_url(
                1,
                "/media/soundcloud:tracks:1/second/stream/hls?foo=1&track_authorization=embedded&bar=2",
                empty,
            )
            .unwrap();
            let preserved_pairs: Vec<(String, String)> = preserved
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            assert_eq!(
                preserved_pairs,
                vec![
                    ("foo".to_owned(), "1".to_owned()),
                    ("track_authorization".to_owned(), "embedded".to_owned()),
                    ("bar".to_owned(), "2".to_owned()),
                ]
            );
        }

        assert!(
            locator_url(
                1,
                "https://evil.example/media/soundcloud:tracks:1/stream/hls",
                Some("fresh-grant"),
            )
            .is_err()
        );
    }

    #[test]
    fn verified_recording_caches_canonical_public_track_permalink() {
        use music::MediaKind;
        use music::features::GuestCatalog as _;

        let client = Client::new();
        let track: crate::catalog::WireTrack = serde_json::from_value(serde_json::json!({
            "id": 291,
            "title": "Soulhack",
            "permalink_url": "https://www.soundcloud.com/forss/soulhack",
            "duration": 180_000,
            "public": true,
            "sharing": "public",
            "state": "finished",
            "streamable": true,
            "policy": "ALLOW",
            "user": {
                "id": 183,
                "username": "Forss",
                "permalink_url": "https://soundcloud.com/forss"
            },
            "media": {
                "transcodings": [{
                    "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:291/a/stream/hls",
                    "preset": "aac_160k",
                    "snipped": false,
                    "format": {
                        "protocol": "hls",
                        "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                    }
                }]
            }
        }))
        .unwrap();

        assert_eq!(client.share_url(MediaKind::Track, "291"), None);
        client.verified_recording(291, track).unwrap();
        assert_eq!(
            client.share_url(MediaKind::Track, "291").as_deref(),
            Some("https://soundcloud.com/forss/soulhack")
        );

        // Unplayable or mismatched recordings must fail without caching their permalink.
        let private_track: crate::catalog::WireTrack = serde_json::from_value(serde_json::json!({
            "id": 292,
            "title": "Secret",
            "permalink_url": "https://soundcloud.com/forss/secret",
            "duration": 180_000,
            "public": false,
            "sharing": "private",
            "state": "finished",
            "streamable": true,
            "policy": "ALLOW",
            "media": { "transcodings": [] }
        }))
        .unwrap();
        assert!(client.verified_recording(292, private_track).is_err());
        assert_eq!(client.share_url(MediaKind::Track, "292"), None);
    }

    #[tokio::test]
    async fn unusable_preroll_falls_through_to_decodable_audio_on_the_same_track() {
        let formats: Vec<Transcoding> = ["bad", "working"].map(|variant| {
            serde_json::from_value(serde_json::json!({
                "url": format!("https://api-v2.soundcloud.com/media/soundcloud:tracks:1/{variant}/stream/progressive"),
                "preset": "mp3",
                "format": { "protocol": "progressive", "mime_type": "audio/mpeg" }
            })).unwrap()
        }).into();
        // Padding prevents detection by the four-byte range sniffer. The forward
        // decoder can still synchronize on the first MPEG-1 Layer III frame.
        let mut bytes = vec![0; 32];
        let mut frame = vec![0xff, 0xfb, 0x90, 0];
        frame.resize(417, 0);
        bytes.extend(frame.repeat(20));
        let mut responses = [b"<html>unavailable</html>".to_vec(), bytes].into_iter();
        let picked = load_renditions(1, &formats, Duration::from_secs(1), |format, _| {
            let head = responses.next().unwrap();
            async move {
                probe_progressive(head)?;
                anyhow::Ok(&format.url)
            }
        })
        .await
        .unwrap();
        assert_eq!(picked, &formats[1].url);
    }

    /// Decode a public recording through the same Fetch and Decoded path as the app.
    /// This probe never opens an output device or writes media to disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a public SoundCloud track id and network access"]
    async fn live_playback() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::new();
        let id = TrackId::Provider(std::env::var("SOUNDCLOUD_TEST_TRACK")?);
        let start = std::time::Instant::now();
        let loaded = if std::env::var_os("SOUNDCLOUD_TEST_PROGRESSIVE").is_some() {
            let recording = client.recording(track_id(&id)?).await?;
            let rendition = recording
                .transcodings
                .iter()
                .find(|item| {
                    item.format.protocol == "progressive"
                        && item.encoding_for(recording.id).is_some()
                })
                .context("no progressive rendition")?;
            start_within(
                crate::REQUEST_TIMEOUT,
                client.open_format(
                    &recording,
                    rendition,
                    rendition.encoding_for(recording.id).unwrap(),
                ),
            )
            .await?
        } else {
            client.load(&id, Ask::default()).await?
        };
        eprintln!(
            "loaded {:?} {:?} in {:?}",
            loaded.encoding,
            loaded.duration,
            start.elapsed()
        );
        tokio::task::spawn_blocking(move || {
            let mut decoder = client
                .open(&id, &loaded, Duration::ZERO)
                .context("cannot open decoder")?;
            let rate = decoder.sample_rate() as usize * usize::from(decoder.channels());
            for (at, seconds) in [
                (Duration::ZERO, 13),
                (loaded.duration * 4 / 5, 2),
                (loaded.duration / 5, 2),
            ] {
                let started = std::time::Instant::now();
                if !at.is_zero() {
                    let handle = decoder.interrupter().context("missing seek handle")?;
                    handle.interrupt();
                    decoder = handle.prepare_seek().open(at)?;
                }
                let mut peak = 0.0f32;
                let mut samples = Vec::new();
                for _ in 0..seconds {
                    samples.clear();
                    samples = decoder.take(rate, 1.0, samples);
                    ensure!(
                        samples.len() == rate && samples.iter().all(|s| s.is_finite()),
                        "short or corrupt audio"
                    );
                    peak = samples.iter().fold(peak, |p, s| p.max(s.abs()));
                }
                eprintln!(
                    "decoded {seconds}s at {at:?}, {rate} samples/s, peak {peak:.4} in {:?}",
                    started.elapsed()
                );
                ensure!(peak > 0., "silent audio");
            }
            client.abandon(&loaded);
            anyhow::Ok(())
        })
        .await?
    }

    #[test]
    fn full_aac_precedes_fallbacks_but_previews_and_drm_never_play() {
        let mut formats: Vec<Transcoding> = serde_json::from_str(r#"[
            {"url":"/stream","preset":"aac_256k","quality":"hq","format":{"protocol":"hls","mime_type":"audio/mp4"}},
            {"url":"/stream","preset":"mp3","format":{"protocol":"progressive","mime_type":"audio/mpeg"}},
            {"url":"/stream","preset":"aac_96k","format":{"protocol":"hls","mime_type":"audio/mp4"}},
            {"url":"/stream","preset":"aac_160k","snipped":true,"format":{"protocol":"hls","mime_type":"audio/mp4"}},
            {"url":"/stream","preset":"aac_160k","format":{"protocol":"cbc-encrypted-hls","mime_type":"audio/mp4"}},
            {"url":"/stream","preset":"aac_160k","format":{"protocol":"hls","mime_type":"audio/mp4; codecs=\"mp4a.40.2\""}}
        ]"#).unwrap();
        formats.sort_by_key(|format| format.priority_for(1));
        assert_eq!(
            formats
                .iter()
                .filter_map(|format| format.encoding_for(1))
                .collect::<Vec<_>>(),
            [
                Encoding::Aac { kbps: 160 },
                Encoding::Aac { kbps: 96 },
                Encoding::Mp3 { kbps: 128 },
                Encoding::Aac { kbps: 256 }
            ]
        );
        for url in [
            "https://sndcdn.com.invalid/",
            "http://a.sndcdn.com/",
            "https://a.sndcdn.com@localhost/",
        ] {
            assert!(!media_url(&Url::parse(url).unwrap()));
        }
    }

    #[test]
    fn transcoding_requires_trusted_api_locator() {
        for bad_url in [
            "",
            "   ",
            "https://evil.example/media/1/stream/hls",
            "//evil.example/media/1/stream/hls",
            "http://api-v2.soundcloud.com/media/1/stream/hls",
            "https://api-v2.soundcloud.com:8443/media/1/stream/hls",
            "https://user:pass@api-v2.soundcloud.com/media/1/stream/hls",
            "https://api-v2.soundcloud.com.evil.example/media/1/stream/hls",
            "https://api-v2.soundcloud.com/media/1/x/../preview/hls",
            "javascript:alert(1)",
        ] {
            let rendition: Transcoding = serde_json::from_value(serde_json::json!({
                "url": bad_url,
                "preset": "aac_160k",
                "snipped": false,
                "format": {
                    "protocol": "hls",
                    "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                }
            }))
            .unwrap();
            assert_eq!(
                rendition.encoding_for(1),
                None,
                "expected rejection for {bad_url}"
            );
        }
    }

    #[tokio::test]
    async fn media_locators_reject_foreign_track_ids_and_keep_opaque_or_same_id_fallbacks() {
        let make = |url: &str, preset: &str, protocol: &str, mime: &str| -> Transcoding {
            serde_json::from_value(serde_json::json!({
                "url": url,
                "preset": preset,
                "snipped": false,
                "format": {
                    "protocol": protocol,
                    "mime_type": mime
                }
            }))
            .unwrap()
        };

        for foreign in [
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:999/a/stream/hls",
            "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A999/a/stream/hls",
            "https://api-v2.soundcloud.com/media/soundcloud%3atracks%3a999/a/stream/hls",
            "/media/soundcloud%3Atracks%3A999%2Fa/stream/hls",
            "https://api-v2.soundcloud.com/media/999/stream/hls",
            "https://api-v2.soundcloud.com/tracks/999/stream",
            "https://api-v2.soundcloud.com/tracks/soundcloud%3Atracks%3A999/stream",
        ] {
            let rendition = make(
                foreign,
                "aac_160k",
                "hls",
                "audio/mp4; codecs=\"mp4a.40.2\"",
            );
            assert_eq!(rendition.encoding_for(291), None, "encoding {foreign}");
            assert!(
                locator_url(291, foreign, Some("grant")).is_err(),
                "locator_url {foreign}"
            );
            assert!(
                select_renewal(291, &rendition, std::slice::from_ref(&rendition)).is_err(),
                "renewal {foreign}"
            );
        }

        for allowed in [
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:291/999/stream/hls",
            "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A291/a/stream/hls",
            "https://api-v2.soundcloud.com/media/291/stream/hls",
            "https://api-v2.soundcloud.com/tracks/291/stream",
            "https://api-v2.soundcloud.com/media/opaque-uuid-token/stream/hls",
            "/stream",
        ] {
            let rendition = make(
                allowed,
                "aac_160k",
                "hls",
                "audio/mp4; codecs=\"mp4a.40.2\"",
            );
            assert_eq!(
                rendition.encoding_for(291),
                Some(Encoding::Aac { kbps: 160 }),
                "encoding {allowed}"
            );
            assert!(
                locator_url(291, allowed, Some("grant")).is_ok(),
                "locator_url {allowed}"
            );
            assert_eq!(
                select_renewal(291, &rendition, std::slice::from_ref(&rendition))
                    .unwrap()
                    .url,
                allowed,
                "renewal {allowed}"
            );
        }

        // Actual playback skips a higher-priority foreign-ID locator and opens a same-ID fallback.
        let mut formats = vec![
            make(
                "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A999/a/stream/hls",
                "aac_160k",
                "hls",
                "audio/mp4; codecs=\"mp4a.40.2\"",
            ),
            make(
                "https://api-v2.soundcloud.com/media/soundcloud:tracks:291/b/stream/progressive",
                "mp3",
                "progressive",
                "audio/mpeg",
            ),
        ];
        formats.sort_by_key(|format| format.priority_for(291));
        let opened = load_renditions(
            291,
            &formats,
            Duration::from_secs(1),
            |format, encoding| async move { Ok((format.url.as_str(), encoding)) },
        )
        .await
        .unwrap();
        assert_eq!(
            opened,
            (
                "https://api-v2.soundcloud.com/media/soundcloud:tracks:291/b/stream/progressive",
                Encoding::Mp3 { kbps: 128 }
            )
        );

        // Verified recordings reject tracks whose only transcodings name a different track ID.
        let client = Client::new();
        let foreign_only: crate::catalog::WireTrack = serde_json::from_value(serde_json::json!({
            "id": 291,
            "title": "Soulhack",
            "permalink_url": "https://soundcloud.com/forss/soulhack",
            "duration": 180_000,
            "public": true,
            "sharing": "public",
            "state": "finished",
            "streamable": true,
            "policy": "ALLOW",
            "media": {
                "transcodings": [{
                    "url": "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A999/a/stream/hls",
                    "preset": "aac_160k",
                    "snipped": false,
                    "format": {
                        "protocol": "hls",
                        "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                    }
                }]
            }
        }))
        .unwrap();
        assert!(client.verified_recording(291, foreign_only).is_err());
    }

    #[test]
    fn track_id_parses_numeric_and_canonical_urns() {
        assert_eq!(
            track_id(&TrackId::Provider("201247503".to_owned())).unwrap(),
            201_247_503
        );
        assert_eq!(
            track_id(&TrackId::Provider("soundcloud:tracks:201247503".to_owned())).unwrap(),
            201_247_503
        );
        for bad in [
            "",
            "0",
            "soundcloud:tracks:0",
            "soundcloud:tracks:abc",
            "abc",
        ] {
            assert!(
                track_id(&TrackId::Provider(bad.to_owned())).is_err(),
                "expected error for {bad:?}"
            );
        }
        assert!(track_id(&TrackId::outside(music::SOUNDCLOUD, "201247503")).is_err());
    }
}
