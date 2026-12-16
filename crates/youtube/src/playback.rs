//! Playback for YouTube Music: what [`engine`] needs that is YouTube's own.
//!
//! The track streams through [`sound::stream`] like every other provider's, fed by ytmusic's
//! ranged download, which asks again from the byte a stalled connection stopped at. The file is
//! DASH fMP4, so the decoder opens it unseekable and a seek splices the header onto the segment
//! the `sidx` names, the way Apple Music's does. A segment the download has not reached comes
//! from a [`ranged::Reach`] download of its own, started at the segment's first byte. The
//! threads, the queue, the preload, the gapless join and the loudness gain are the engine's.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use bytes::Bytes;
use engine::{self, Fetch, Loudness};
use music::vault::{Recording, Shelf};
use music::{Ask, EncodedAudio, Encoding, Offer, PlaybackFactory, Quality, TrackId};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use sound::decode::{self, Decoded, Interrupter, Placed, Placement};
use sound::ranged::{self, Address, Reach};
use sound::stream::{PREROLL, Plain, Reader, Source, Stream};
use sound::trim::{self, Trim};
use ytmusic::{AudioStream, Locator, YtMusic};

use crate::segments::Segments;

/// How long the stream metadata, and then the preroll, may each take before the attempt is
/// given up. The stream host has no timeout of its own, so a connection it dropped halfway
/// would otherwise hold the engine on a silent track forever.
const PATIENCE: Duration = Duration::from_secs(15);
/// The attempts a fetch gets before the track is reported unavailable.
const ATTEMPTS: u32 = 2;
/// The level the stream host measures `loudnessDb` against, in LUFS.
const REFERENCE_LUFS: f32 = -14.0;
/// How far past the download a seek may land and still wait for it rather than start another
/// download. The download asks for a mebibyte at a time at full speed, so a quarter of one
/// arrives about as soon as a new request would be answered.
const NEARBY: u64 = 256 * 1024;
/// The levels YouTube Music serves, best first. High is the best AAC stream there is, 256 kbps
/// for a Premium account and 128 kbps otherwise, normal is the 128 kbps one and low the 48 kbps
/// HE-AAC one.
pub(crate) const QUALITIES: &[Offer] = &[
    Offer {
        quality: Quality::High,
        encoding: Encoding::Aac { kbps: 256 },
        up_to: true,
    },
    Offer {
        quality: Quality::Normal,
        encoding: Encoding::Aac { kbps: 128 },
        up_to: false,
    },
    Offer {
        quality: Quality::Low,
        encoding: Encoding::Aac { kbps: 48 },
        up_to: false,
    },
];

/// A track arriving, with what the stream host said about its length and loudness and what its
/// header says about where the music is.
#[derive(Clone)]
pub struct Loaded {
    stream: Stream,
    /// Where each segment starts. `None` for a file with no index, which a seek then has to
    /// decode its way through.
    segments: Option<Arc<Segments>>,
    /// What a seek past the download fetches its segment with. `None` for a file with no index
    /// and for a track from the vault, which is already whole.
    reach: Option<Arc<Reach<Plain>>>,
    /// The edit list, which says how much priming to drop and how long the music runs.
    edit: Option<Trim>,
    loudness_db: Option<f32>,
    duration: Option<Duration>,
    /// The format the stream host picked, `None` when it gave no bit rate.
    encoding: Option<Encoding>,
}

/// How a YouTube playback engine scopes its vault shelf and handles offline playback.
pub(crate) struct Scope {
    /// The vault provider name the shelf files entries under (`"youtube"` or `MUSICAT_ACCOUNT`).
    pub provider: &'static str,
    /// Optional account id within `provider`, empty for an unscoped shelf.
    pub account: Option<String>,
    /// Whether whole cached copies play offline and removed downloads move to the cache.
    pub cached_offline: bool,
    /// Flips true on explicit sign-out before the account's vault is purged, fencing any write
    /// still in flight.
    pub left: Option<Arc<AtomicBool>>,
}

/// Starts the playback engine for a YouTube session, signed in or guest.
pub fn factory(api: Arc<YtMusic>) -> Arc<dyn PlaybackFactory> {
    scoped_factory(
        Some(api),
        Scope {
            provider: "youtube",
            account: None,
            cached_offline: false,
            left: None,
        },
    )
}

/// Starts an offline playback engine for YouTube's own downloads, with no network client.
pub fn offline_factory() -> Arc<dyn PlaybackFactory> {
    scoped_factory(
        None,
        Scope {
            provider: "youtube",
            account: None,
            cached_offline: false,
            left: None,
        },
    )
}

/// Starts a YouTube-backed playback engine under `scope`. With `api` set to `None`, no network
/// client is created and only tracks kept on disk play.
pub(crate) fn scoped_factory(api: Option<Arc<YtMusic>>, scope: Scope) -> Arc<dyn PlaybackFactory> {
    let Scope {
        provider,
        account,
        cached_offline,
        left,
    } = scope;
    engine::factory(move |config| YouTube {
        api: api.clone(),
        media: api
            .as_ref()
            .map(|_| ranged::media(provider, reqwest::Client::new)),
        shelf: config.vault.as_ref().and_then(|vault| {
            let shelf = vault.shelf(provider);
            match &account {
                Some(account) => shelf.for_account(account),
                None => Some(shelf),
            }
        }),
        cached_offline,
        left: left.clone(),
    })
}

struct YouTube {
    /// `None` for an offline engine, which never touches the network.
    api: Option<Arc<YtMusic>>,
    /// The client a seek's own download asks the stream host with. `None` when offline.
    media: Option<reqwest::Client>,
    /// Where played tracks are kept, so playing one again asks YouTube for nothing.
    shelf: Option<Shelf>,
    /// Whether whole cached copies play offline alongside downloads.
    cached_offline: bool,
    /// Flips true once the owning account signs out, fencing any late keep.
    left: Option<Arc<AtomicBool>>,
}

/// What the stream host said about a track, kept beside it in the vault so a kept track plays
/// with the same length, loudness and signal path as a fresh one.
#[derive(Serialize, Deserialize)]
struct Facts {
    loudness_db: Option<f32>,
    duration_ms: Option<u64>,
    codec: String,
    kbps: u32,
    /// The bitrate-ceiling variant this copy was fetched under, so a removed download moves back
    /// into the cache under the same variant it would be recalled at.
    #[serde(default)]
    variant: Option<String>,
}

/// YouTube's response for a track, read as the stream's source.
struct Download(AudioStream);

impl Source for Download {
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        self.0.chunk().await
    }
}

/// What a seek's download asks for a fresh url when the one it has expires.
struct Renewal(Locator);

#[async_trait]
impl ranged::Renew for Renewal {
    /// A fresh url, which reaches the main download too since both share the locator, and the
    /// user agent of the client it came from.
    async fn url(&self) -> Result<(String, HeaderMap)> {
        self.0.renew().await?;
        Ok(request(&self.0))
    }
}

#[async_trait]
impl Fetch for YouTube {
    type Loaded = Loaded;

    fn name(&self) -> &'static str {
        "yt"
    }

    fn shelf(&self) -> Option<&Shelf> {
        self.shelf.as_ref()
    }

    fn variant(&self, ask: Ask) -> Option<String> {
        self.cached_offline.then(|| variant(ceiling(ask.quality)))
    }

    fn variants(&self) -> Vec<String> {
        match self.cached_offline {
            true => all_variants(),
            false => Vec::new(),
        }
    }

    fn any_cached_quality(&self) -> bool {
        self.cached_offline && self.api.is_none()
    }

    fn kept_variant(&self, facts: &[u8]) -> Option<String> {
        if !self.cached_offline {
            return None;
        }
        serde_json::from_slice::<Facts>(facts).ok()?.variant
    }

    /// Opens the stream and waits for the preroll, giving a stalled attempt one more go before
    /// failing. Only a timeout is retried, since a refusal from the stream host is as final the
    /// second time. An offline engine never touches the network and fails when the track is not
    /// kept on disk.
    async fn load(&self, track: &TrackId, ask: Ask) -> Result<Loaded> {
        let id = track.require_provider()?;
        if self.left() {
            anyhow::bail!("the account has signed out");
        }
        let ceiling = ceiling(ask.quality);
        let preferred = variant(ceiling);
        if let Some(loaded) = self.recall(id, &preferred).await {
            return Ok(loaded);
        }
        if self.any_cached_quality() {
            for other in self.variants() {
                if other != preferred
                    && let Some(loaded) = self.recall(id, &other).await
                {
                    return Ok(loaded);
                }
            }
        }
        if self.left() {
            anyhow::bail!("the account has signed out");
        }
        let (Some(api), Some(media)) = (&self.api, &self.media) else {
            anyhow::bail!("cannot play {id} while offline");
        };
        let mut attempt = 1;
        loop {
            if self.left() {
                anyhow::bail!("the account has signed out");
            }
            let opened = attempt_open(
                api,
                media,
                id,
                ceiling,
                self.shelf.as_ref(),
                self.left.as_ref(),
            );
            match opened.await {
                Err(error) if attempt < ATTEMPTS && error.is::<tokio::time::error::Elapsed>() => {
                    log::warn!(
                        "playback: youtube track stalled, trying again: {}",
                        music::trouble::log_category(&error)
                    );
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    fn length(&self, loaded: &Loaded) -> Option<Duration> {
        loaded.duration
    }

    fn loudness(&self, loaded: &Loaded) -> Option<Loudness> {
        loaded.loudness_db.map(|db| Loudness {
            lufs: REFERENCE_LUFS + db,
            peak: None,
        })
    }

    fn encoding(&self, loaded: &Loaded) -> Option<Encoding> {
        loaded.encoding
    }

    /// A seek can read a separate range. Its bytes are not verified against
    /// the main spool, so withhold evidence for the rest of that load.
    fn encoded(&self, loaded: &Loaded) -> Option<EncodedAudio> {
        if loaded
            .reach
            .as_ref()
            .is_some_and(|reach| reach.used_range())
        {
            return None;
        }
        Some(EncodedAudio::stream(&loaded.stream))
    }

    fn gated(&self, error: &anyhow::Error) -> bool {
        error.downcast_ref::<ytmusic::SignInRequired>().is_some()
    }

    fn blocked(&self, error: &anyhow::Error) -> bool {
        error.is::<ytmusic::NetworkBlocked>()
    }

    async fn downloaded(&self, loaded: &Loaded) {
        loaded.stream.finished().await;
    }

    fn progress(&self, loaded: &Loaded) -> Option<f32> {
        let total = loaded.stream.total().filter(|total| *total > 0)?;
        Some(loaded.stream.arrived() as f32 / total as f32)
    }

    /// A fragmented stream opened unseekable cannot move, so a seek opens a second decoder
    /// spliced to the target.
    fn reopen_to_seek(&self) -> bool {
        true
    }

    /// Every decoder opens through [`Placed`], so a stop, seek or load interrupts a read blocked
    /// on the network, and a read that fails ends the track with its error.
    fn interrupts(&self) -> bool {
        true
    }

    fn interrupter(&self, loaded: &Loaded) -> Option<Interrupter> {
        let (segments, reach, edit) = (loaded.segments.clone(), loaded.reach.clone(), loaded.edit);
        let placed = Placed::new("youtube", loaded.stream.clone(), move |stream, open, at| {
            place(
                stream,
                segments.as_deref(),
                reach.as_deref(),
                edit,
                open,
                at,
            )
        });
        Some(Interrupter::Placed(Arc::new(placed)))
    }

    fn open(&self, track: &TrackId, loaded: &Loaded, at: Duration) -> Option<Decoded> {
        track.provider()?;
        self.interrupter(loaded)?.prepare_seek().open(at).ok()
    }
}

impl YouTube {
    fn left(&self) -> bool {
        is_left(self.left.as_ref())
    }

    /// The track from the vault, when it was kept under `variant`. Nothing here reaches
    /// YouTube, so a kept track needs no player request and no token.
    async fn recall(&self, id: &str, variant: &str) -> Option<Loaded> {
        if self.left() {
            return None;
        }
        let kept = self.shelf.as_ref()?.find(id, variant).await?;
        if self.left() {
            return None;
        }
        let facts = serde_json::from_slice::<Facts>(&kept.facts)
            .inspect_err(|error| {
                log::warn!(
                    "playback: cannot read cached metadata: {:?}",
                    error.classify()
                )
            })
            .ok()?;
        let stream = Stream::pulling(kept.source, Some(kept.length), Plain)
            .primed()
            .await
            .inspect_err(|error| {
                log::warn!(
                    "playback: the cached track failed: {}",
                    music::trouble::log_category(error)
                )
            })
            .ok()?;
        let (segments, edit) = front(&stream);
        log::debug!("playback: youtube track started from the vault");
        Some(Loaded {
            stream,
            segments: segments.map(Arc::new),
            reach: None,
            edit,
            loudness_db: facts.loudness_db,
            duration: facts.duration_ms.map(Duration::from_millis),
            encoding: served(&facts.codec, facts.kbps),
        })
    }
}

/// Builds a decoder over `stream` through `open`, trimmed to what the edit list says is heard,
/// and places it at `at`.
///
/// The decoder is told neither the length nor that it may seek. Told either, symphonia walks
/// every top-level box of the file before the first packet, which waits for the whole download.
/// Starting anywhere but the beginning splices the header onto the segment that covers the
/// position, and the part of that segment before it is trimmed off the front. A segment well
/// past the download is read from a download of its own started at its first byte.
fn place(
    stream: &Stream,
    segments: Option<&Segments>,
    reach: Option<&Reach<Plain>>,
    edit: Option<Trim>,
    open: &mut dyn FnMut(Reader) -> Option<decode::Decoder>,
    at: Duration,
) -> Option<Placement> {
    let priming = edit.map(|edit| edit.skip).unwrap_or_default();
    let entry = match at.is_zero() {
        true => None,
        false => segments.and_then(|segments| segments.entry(at + priming)),
    };
    let decoder = match (entry, reach) {
        (Some(entry), Some(reach)) => reach.exact(stream, entry.head, entry.graft as u64, open),
        (Some(entry), None) => open(stream.spliced(entry.head, entry.graft)),
        (None, _) => open(stream.reader()),
    }?;
    let take = edit.and_then(|edit| edit.take);
    // Without an index the only way to a position is through every sample before it.
    let (skip, take) = match entry {
        Some(entry) => (entry.into, None),
        None => (priming + at, take.map(|take| take.saturating_sub(at))),
    };
    Some((decoder, skip, take))
}

/// Opens the stream and waits for the preroll, each under its own deadline. With a shelf, the
/// track is kept in the vault once all of it has arrived. A file with a segment index gets a
/// reach, whose downloads ask the stream host through `media`.
async fn attempt_open(
    api: &Arc<YtMusic>,
    media: &reqwest::Client,
    id: &str,
    ceiling: Option<u32>,
    shelf: Option<&Shelf>,
    left: Option<&Arc<AtomicBool>>,
) -> Result<Loaded> {
    let started = Instant::now();
    let (format, audio) = tokio::time::timeout(PATIENCE, api.open_audio_within(id, ceiling))
        .await
        .context("stream metadata timed out")??;
    let total = audio.total();
    let locator = Arc::new(Renewal(audio.locator()));
    let audio = Download(audio);
    let audio = match shelf.filter(|_| !is_left(left)) {
        Some(shelf) => {
            let kept_variant = variant(ceiling);
            let facts = Facts {
                loudness_db: format.loudness_db,
                duration_ms: format.duration.map(|duration| duration.as_millis() as u64),
                codec: format.codec.clone(),
                kbps: format.bitrate / 1000,
                variant: Some(kept_variant.clone()),
            };
            let left = left.cloned();
            shelf.keep(
                id,
                &kept_variant,
                move || match is_left(left.as_ref()) {
                    true => None,
                    false => serde_json::to_vec(&facts).ok(),
                },
                audio,
            )
        }
        None => Recording::through(audio),
    };
    // The stream host's own download stops at a few failures in a row, however quickly they
    // come, so it is asked again the way a ranged download is, and a reader waits as long.
    let audio = ranged::Patient::new("yt", audio);
    let stream = tokio::time::timeout(PATIENCE, Stream::pulling(audio, total, Plain).primed())
        .await
        .context("stream preroll timed out")??;
    let (segments, edit) = front(&stream);
    log::debug!(
        "playback: youtube track started, itag {} {} {} kbps, {:.1} MiB, {} segments, in {:?}",
        format.itag,
        format.codec,
        format.bitrate / 1000,
        total.unwrap_or_default() as f64 / (1024.0 * 1024.0),
        segments.as_ref().map_or(0, Segments::count),
        started.elapsed()
    );
    match edit {
        Some(edit) => log::debug!(
            "playback: youtube track trims {:?} of priming, plays {:?}",
            edit.skip,
            edit.take
        ),
        None => log::debug!("playback: youtube track carries no edit list"),
    }
    let reach = segments.is_some().then(|| {
        let media = media.clone();
        let reach = Reach::new("youtube", move |_| {
            let (url, headers) = request(&locator.0);
            let address = Address::new("youtube", media.clone(), url)
                .capped(ytmusic::stream::CHUNK)
                .renewed(locator.clone());
            (address.headers(headers), Plain)
        });
        Arc::new(reach.nearby(NEARBY))
    });
    Ok(Loaded {
        stream,
        segments: segments.map(Arc::new),
        reach,
        edit,
        loudness_db: format.loudness_db,
        duration: format.duration,
        encoding: served(&format.codec, format.bitrate / 1000),
    })
}

/// The segment index and the edit list, which sit at the front of the file inside what the
/// preroll waited for.
fn front(stream: &Stream) -> (Option<Segments>, Option<Trim>) {
    stream
        .with(|_, spool| {
            let front = spool.bytes(0..spool.len().min(PREROLL)).unwrap_or_default();
            (Segments::read(&front), trim::from_mp4(&front))
        })
        .unwrap_or_default()
}

/// The url of the file and the headers ytmusic sends with every request for it, as reqwest
/// takes them.
fn request(locator: &Locator) -> (String, HeaderMap) {
    let (url, headers) = locator.request();
    let headers = headers.into_iter().filter_map(|(name, value)| {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        Some((name, HeaderValue::from_str(value).ok()?))
    });
    (url, headers.collect())
}

/// Whether the owning account has explicitly signed out.
fn is_left(left: Option<&Arc<AtomicBool>>) -> bool {
    left.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Every bitrate-ceiling variant YouTube caches tracks under.
fn all_variants() -> Vec<String> {
    let mut variants = Vec::new();
    for offer in QUALITIES {
        let name = variant(ceiling(offer.quality));
        if !variants.contains(&name) {
            variants.push(name);
        }
    }
    variants
}

/// What tells two kept copies of one track apart: the bitrate ceiling it was fetched under.
fn variant(ceiling: Option<u32>) -> String {
    ceiling.map_or_else(|| "best".to_owned(), |ceiling| ceiling.to_string())
}

/// The bitrate ceiling a level stands for, in bits per second. Each sits between two streams,
/// since the bitrate YouTube reports runs a little above the nominal one.
fn ceiling(quality: Quality) -> Option<u32> {
    match quality.within(QUALITIES) {
        Quality::HiRes
        | Quality::Original
        | Quality::Lossless
        | Quality::VeryHigh
        | Quality::High => None,
        Quality::Normal => Some(160_000),
        Quality::Low => Some(64_000),
    }
}

/// The encoding of the stream the host serves, by its codec name and bit rate in kilobits a
/// second, `None` when it gave no bit rate.
fn served(codec: &str, kbps: u32) -> Option<Encoding> {
    (kbps > 0).then(|| match codec {
        "opus" => Encoding::Opus { kbps },
        codec if codec.starts_with("mp4a") => Encoding::Aac { kbps },
        _ => Encoding::Other,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Read as _;
    use std::path::PathBuf;

    use music::vault::{MASTER, Vault};

    use super::*;

    const KEY: [u8; MASTER] = [0x24; MASTER];
    const LIMIT: u64 = 16 * 1024 * 1024;
    const PROVIDER: &str = "musicat";

    /// A throwaway folder removed on drop, keeping playback tests off the host's real vault.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "musicat-yt-playback-{}-{:016x}",
                std::process::id(),
                fastrand::u64(..)
            ));
            std::fs::create_dir_all(&path).expect("scratch dir");
            Self(path)
        }

        fn vault(&self) -> Arc<Vault> {
            Arc::new(Vault::new(
                self.0.join("cache"),
                self.0.join("pinned"),
                LIMIT,
            ))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Chunks(VecDeque<Bytes>);

    impl Chunks {
        fn new(body: &[u8]) -> Self {
            Self(VecDeque::from([Bytes::copy_from_slice(body)]))
        }
    }

    impl Source for Chunks {
        async fn chunk(&mut self) -> Result<Option<Bytes>> {
            Ok(self.0.pop_front())
        }
    }

    fn ask(quality: Quality) -> Ask {
        Ask {
            quality,
            ..Ask::default()
        }
    }

    fn offline(shelf: Shelf, cached_offline: bool, left: Option<Arc<AtomicBool>>) -> YouTube {
        YouTube {
            api: None,
            media: None,
            shelf: Some(shelf),
            cached_offline,
            left,
        }
    }

    fn facts_json(
        loudness_db: Option<f32>,
        duration_ms: Option<u64>,
        codec: &str,
        kbps: u32,
        variant: Option<&str>,
    ) -> Vec<u8> {
        serde_json::to_vec(&Facts {
            loudness_db,
            duration_ms,
            codec: codec.to_owned(),
            kbps,
            variant: variant.map(str::to_owned),
        })
        .expect("facts json")
    }

    async fn keep(
        shelf: &Shelf,
        id: &str,
        variant: &str,
        pinned: bool,
        facts: Vec<u8>,
        body: &[u8],
    ) {
        if pinned {
            shelf.want(id, None);
        }
        let mut rec = shelf.keep(id, variant, move || Some(facts), Chunks::new(body));
        while rec.chunk().await.expect("chunk").is_some() {}
        if pinned {
            shelf.unwant(id);
        }
    }

    async fn read_loaded(loaded: &Loaded) -> Vec<u8> {
        loaded.stream.finished().await;
        let mut bytes = Vec::new();
        loaded
            .stream
            .reader()
            .read_to_end(&mut bytes)
            .expect("read loaded stream");
        bytes
    }

    /// A download that hands over `body` and then fails, or waits for ever.
    struct Broken {
        body: Option<Bytes>,
        fails: bool,
    }

    impl Source for Broken {
        async fn chunk(&mut self) -> Result<Option<Bytes>> {
            if let Some(body) = self.body.take() {
                return Ok(Some(body));
            }
            match self.fails {
                true => anyhow::bail!("connection reset by peer"),
                false => std::future::pending().await,
            }
        }
    }

    fn bare(stream: Stream) -> Loaded {
        Loaded {
            stream,
            segments: None,
            reach: None,
            edit: None,
            loudness_db: None,
            duration: None,
            encoding: None,
        }
    }

    /// A download that breaks fails the open with its own error rather than reading as a track
    /// that has nothing in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_broken_download_fails_the_open_with_its_error() {
        let source = Broken {
            body: Some(Bytes::from_static(b"\0\0\0\x18ftypdash")),
            fails: true,
        };
        let loaded = bare(Stream::pulling(source, Some(1 << 20), Plain));
        let scratch = Scratch::new();
        let fetch = offline(scratch.vault().shelf(PROVIDER), false, None);
        let prepared = fetch
            .interrupter(&loaded)
            .expect("interrupter")
            .prepare_seek();
        let error = tokio::task::spawn_blocking(move || prepared.open(Duration::ZERO))
            .await
            .unwrap()
            .err()
            .expect("a broken download must not open");
        assert!(
            format!("{error:#}").contains("connection reset by peer"),
            "{error:#}"
        );
    }

    /// A stop, seek or load interrupts an open blocked on a download that went quiet, rather than
    /// waiting out the download's patience.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_blocked_on_a_quiet_download_gives_way_to_an_interrupt() {
        let source = Broken {
            body: None,
            fails: false,
        };
        let loaded = bare(Stream::pulling(source, Some(1 << 20), Plain));
        let scratch = Scratch::new();
        let fetch = offline(scratch.vault().shelf(PROVIDER), false, None);
        let handle = fetch.interrupter(&loaded).expect("interrupter");
        let prepared = handle.prepare_seek();
        let opening = tokio::task::spawn_blocking(move || prepared.open(Duration::ZERO));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        handle.interrupt();
        let opened = tokio::time::timeout(Duration::from_secs(2), opening)
            .await
            .expect("the interrupt must end the open")
            .unwrap();
        assert!(opened.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn offline_variants_and_kept_variant_follow_cached_offline_flag() {
        let scratch = Scratch::new();
        let vault = scratch.vault();
        let shelf = vault.shelf(PROVIDER).within("acct-a");
        let scoped = offline(shelf.clone(), true, None);
        let plain = offline(shelf, false, None);

        assert_eq!(scoped.variant(ask(Quality::HiRes)), Some("best".to_owned()));
        assert_eq!(scoped.variant(ask(Quality::High)), Some("best".to_owned()));
        assert_eq!(
            scoped.variant(ask(Quality::Normal)),
            Some("160000".to_owned())
        );
        assert_eq!(scoped.variant(ask(Quality::Low)), Some("64000".to_owned()));
        assert_eq!(scoped.variants(), vec!["best", "160000", "64000"]);

        assert_eq!(plain.variant(ask(Quality::High)), None);
        assert!(plain.variants().is_empty());

        let with_variant = facts_json(None, None, "opus", 128, Some("160000"));
        let without_variant = facts_json(None, None, "opus", 128, None);
        assert_eq!(
            scoped.kept_variant(&with_variant),
            Some("160000".to_owned())
        );
        assert_eq!(scoped.kept_variant(&without_variant), None);
        assert_eq!(scoped.kept_variant(b"not-json"), None);
        assert_eq!(plain.kept_variant(&with_variant), None);
    }

    #[tokio::test]
    async fn offline_load_recalls_scoped_entries_without_network_and_isolates_accounts() {
        let scratch = Scratch::new();
        let vault = scratch.vault();
        vault.unlock(&KEY);
        let shelf_a = vault.shelf(PROVIDER).within("acct-a");
        let shelf_b = vault.shelf(PROVIDER).within("acct-b");
        let track = TrackId::Provider("vid1".to_owned());

        keep(
            &shelf_a,
            "vid1",
            "160000",
            false,
            facts_json(Some(-2.0), Some(123_000), "mp4a.40.2", 128, Some("160000")),
            b"acct-a-cached",
        )
        .await;
        keep(
            &shelf_b,
            "vid1",
            "best",
            true,
            facts_json(Some(-4.0), Some(200_000), "opus", 160, Some("best")),
            b"acct-b-pinned",
        )
        .await;

        let yt_a = offline(shelf_a.clone(), true, None);
        let yt_b = offline(shelf_b, true, None);

        let loaded = yt_a
            .load(&track, ask(Quality::Normal))
            .await
            .expect("acct-a cached load");
        assert!(loaded.reach.is_none());
        assert_eq!(yt_a.length(&loaded), Some(Duration::from_millis(123_000)));
        assert_eq!(
            yt_a.loudness(&loaded),
            Some(Loudness {
                lufs: -16.0,
                peak: None,
            })
        );
        assert_eq!(yt_a.encoding(&loaded), Some(Encoding::Aac { kbps: 128 }));
        assert_eq!(read_loaded(&loaded).await, b"acct-a-cached");

        let fallback = yt_a
            .load(&track, ask(Quality::High))
            .await
            .expect("fall back to the cached Normal copy while offline");
        assert_eq!(read_loaded(&fallback).await, b"acct-a-cached");
        let missing = yt_a
            .load(
                &TrackId::Provider("missing".to_owned()),
                ask(Quality::Normal),
            )
            .await
            .err()
            .expect("missing track");
        assert!(missing.to_string().contains("while offline"));

        let loaded = yt_b
            .load(&track, ask(Quality::Low))
            .await
            .expect("acct-b download load");
        assert!(loaded.reach.is_none());
        assert_eq!(yt_b.length(&loaded), Some(Duration::from_millis(200_000)));
        assert_eq!(yt_b.encoding(&loaded), Some(Encoding::Opus { kbps: 160 }));
        assert_eq!(read_loaded(&loaded).await, b"acct-b-pinned");

        shelf_a.forget_cache();
        shelf_a.forget_downloads();
        assert!(yt_a.load(&track, ask(Quality::Normal)).await.is_err());
        let loaded = yt_b
            .load(&track, ask(Quality::Low))
            .await
            .expect("acct-b survives purge");
        assert_eq!(read_loaded(&loaded).await, b"acct-b-pinned");
    }

    #[tokio::test]
    async fn left_fence_blocks_offline_load_including_after_locked_wait() {
        let scratch = Scratch::new();
        {
            let seed = scratch.vault();
            seed.unlock(&KEY);
            let shelf_a = seed.shelf(PROVIDER).within("acct-a");
            keep(
                &shelf_a,
                "vid1",
                "best",
                true,
                facts_json(None, Some(60_000), "opus", 128, Some("best")),
                b"secret-audio",
            )
            .await;
        }

        let vault = scratch.vault();
        let left = Arc::new(AtomicBool::new(false));
        let yt = Arc::new(offline(
            vault.shelf(PROVIDER).within("acct-a"),
            true,
            Some(left.clone()),
        ));
        let track = TrackId::Provider("vid1".to_owned());

        let waiting = {
            let yt = yt.clone();
            let track = track.clone();
            tokio::spawn(async move { yt.load(&track, ask(Quality::High)).await })
        };
        tokio::task::yield_now().await;
        left.store(true, Ordering::Release);
        vault.unlock(&KEY);

        let err = waiting
            .await
            .expect("join")
            .err()
            .expect("signed out error");
        assert!(err.to_string().contains("signed out"));

        let err = yt
            .load(&track, ask(Quality::High))
            .await
            .err()
            .expect("signed out error");
        assert!(err.to_string().contains("signed out"));
    }

    /// A kept track names its file, which versions the same as the bytes kept, differs from a
    /// file of the same length with other bytes, and stays unversioned until all of it is in.
    #[tokio::test]
    async fn a_track_names_the_encoded_file_it_plays() {
        let scratch = Scratch::new();
        let vault = scratch.vault();
        vault.unlock(&KEY);
        let shelf = vault.shelf(PROVIDER).within("acct-a");
        keep(
            &shelf,
            "vid1",
            "best",
            true,
            facts_json(None, Some(60_000), "opus", 128, Some("best")),
            b"encoded-one",
        )
        .await;
        let yt = offline(shelf, true, None);
        let loaded = yt
            .load(&TrackId::Provider("vid1".to_owned()), ask(Quality::High))
            .await
            .expect("kept track");
        assert_eq!(read_loaded(&loaded).await, b"encoded-one");
        let heard = yt
            .encoded(&loaded)
            .expect("encoded")
            .heard_at(Duration::ZERO);

        let same = bare(Stream::pulling(
            Chunks::new(b"encoded-one"),
            Some(11),
            Plain,
        ));
        let other = bare(Stream::pulling(
            Chunks::new(b"encoded-two"),
            Some(11),
            Plain,
        ));
        same.stream.finished().await;
        other.stream.finished().await;
        let version = |loaded: &Loaded| {
            yt.encoded(loaded)
                .expect("encoded")
                .heard_at(Duration::ZERO)
                .version()
        };
        assert!(heard.version().is_some());
        assert_eq!(heard.version(), version(&same));
        assert_ne!(version(&same), version(&other));

        // A decoder can splice a range fetched separately. Exercise the choice
        // of reader synchronously, before the runtime ever polls the download.
        let mut ranged = same;
        let reach = Arc::new(
            Reach::new("test", |_| {
                (
                    Address::new("test", reqwest::Client::new(), "http://127.0.0.1:0".into()),
                    Plain,
                )
            })
            .nearby(0),
        );
        ranged.reach = Some(reach.clone());
        assert!(reach.exact(&ranged.stream, 1, 4, Some).is_some());
        assert!(yt.encoded(&ranged).is_some());
        assert!(reach.exact(&ranged.stream, 1, 12, Some).is_some());
        assert!(yt.encoded(&ranged).is_none());
        drop(ranged);
        drop(reach);

        let arriving = Broken {
            body: Some(Bytes::from_static(b"encoded")),
            fails: false,
        };
        let partial = bare(Stream::pulling(arriving, Some(11), Plain));
        assert_eq!(version(&partial), None);
        let failed = Broken {
            body: Some(Bytes::from_static(b"encoded")),
            fails: true,
        };
        let failed = bare(Stream::pulling(failed, None, Plain));
        failed.stream.finished().await;
        assert_eq!(version(&failed), None);
    }
}
