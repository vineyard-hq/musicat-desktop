//! Reusable incremental VOD HLS streaming for [`crate::decode::Decoded`].
//!
//! Fetches an RFC 8216 VOD media playlist and streams segments incrementally in memory with
//! bounded LRU caching, limited look-ahead prefetch, bounded retries with manifest renewal, and
//! direct EXTINF timestamp seeking through a single continuous decoder (fMP4 AAC with
//! `#EXT-X-MAP`, or packed MP3). Live, encrypted, byte-range, multivariant, and unsupported
//! streams are refused without writing anything to disk or downloading the full track upfront.

mod cache;
mod format;
mod playlist;
mod reader;

use std::future::Future;
use std::io;
use std::mem;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::Url;
use rodio::Source as _;
use rodio::source::SeekError;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::aac::Aac;
use crate::decode::{Decoded, Media};
use cache::{CACHE_MAX_BYTES, CACHE_MAX_SEGMENTS, SegmentCache};
use format::{SegmentError, prepare_segment, validate_fmp4_init};
use playlist::{Format, Playlist, PlaylistError};
use reader::{SegmentQueue, SegmentReader};

/// Maximum number of segments prefetched ahead of the currently decoding segment.
const PREFETCH_AHEAD: usize = 3;
/// Segment fetch attempts against the current manifest before triggering manifest renewal.
const ATTEMPTS_PER_ROUND: usize = 2;
/// Maximum number of manifest renewal rounds per segment or initialization fetch.
const MAX_MANIFEST_RENEWALS: usize = 2;
/// Retries allowed when resolving the initial manifest in [`Stream::load`].
const INITIAL_MANIFEST_RETRIES: usize = 2;
/// Initial retry backoff duration before doubling up to [`MAX_BACKOFF`].
const INITIAL_BACKOFF: Duration = Duration::from_millis(150);
/// Maximum delay between consecutive retry attempts.
const MAX_BACKOFF: Duration = Duration::from_millis(1_500);
/// Shared recovery deadline for fetching a segment (including retries and manifest renewal)
/// and for any synchronous reader or seek waiting on it.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Cancellation poll stride while skipping intra-segment priming samples on seek.
const SKIP_CANCEL_STRIDE: u64 = 1024;

/// Provider-supplied HLS manifest and segment fetcher.
///
/// The caller owns HTTP configuration, URL/network validation, authentication, and response byte
/// caps; [`Stream`] handles playlist parsing, caching, prefetch, retries, and decoding.
#[async_trait]
pub trait Source: Send + Sync {
    /// Resolves a fresh HLS media playlist and returns its final base URL and playlist body.
    async fn manifest(&self) -> Result<(Url, String)>;

    /// Fetches one media or initialization segment from `url`.
    async fn segment(&self, url: &Url) -> Result<Bytes>;
}

/// A loaded incremental VOD HLS stream that can open continuous [`Decoded`] instances.
///
/// Clones share the manifest, initialization segment, bounded segment cache, and cancellation
/// state. Nothing is written to disk and segments are fetched on demand with limited prefetch.
#[derive(Clone)]
pub struct Stream {
    shared: Arc<Shared>,
}

/// Bounded retry and caching settings for a [`Stream`].
#[derive(Clone, Copy, Debug)]
struct Config {
    attempts_per_round: usize,
    max_renewals: usize,
    initial_manifest_retries: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
    recovery_timeout: Duration,
    cache_max_segments: usize,
    cache_max_bytes: usize,
    prefetch_ahead: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            attempts_per_round: ATTEMPTS_PER_ROUND,
            max_renewals: MAX_MANIFEST_RENEWALS,
            initial_manifest_retries: INITIAL_MANIFEST_RETRIES,
            initial_backoff: INITIAL_BACKOFF,
            max_backoff: MAX_BACKOFF,
            recovery_timeout: RECOVERY_TIMEOUT,
            cache_max_segments: CACHE_MAX_SEGMENTS,
            cache_max_bytes: CACHE_MAX_BYTES,
            prefetch_ahead: PREFETCH_AHEAD,
        }
    }
}

/// Mutable playlist snapshot paired with its renewal version counter.
struct ManifestState {
    version: u64,
    playlist: Arc<Playlist>,
}

/// Synchronous waiter registry guarded alongside stream-wide cancellation so no wakeup is lost.
struct CancelState {
    cancelled: bool,
    interrupt_epoch: u64,
    waiters: Vec<Waiter>,
}

enum Waiter {
    Queue(Weak<SegmentQueue>),
    Fetch(Weak<PendingFetch>),
}

impl Waiter {
    fn is_alive(&self) -> bool {
        match self {
            Self::Queue(queue) => queue.strong_count() > 0,
            Self::Fetch(fetch) => fetch.strong_count() > 0,
        }
    }

    fn cancel(&self) {
        match self {
            Self::Queue(queue) => {
                if let Some(queue) = queue.upgrade() {
                    queue.cancel();
                }
            }
            Self::Fetch(fetch) => {
                if let Some(fetch) = fetch.upgrade() {
                    fetch.cancel();
                }
            }
        }
    }
}

/// Synchronous handoff slot for one on-demand segment fetch triggered by `open` or `try_seek`.
struct PendingFetch {
    deadline: Instant,
    state: Mutex<FetchState>,
    ready: Condvar,
    session_cancel: watch::Sender<bool>,
}

enum FetchState {
    Pending,
    Ready(Result<Bytes>),
    Cancelled,
}

impl PendingFetch {
    fn new(deadline: Instant) -> Self {
        let (session_cancel, _) = watch::channel(false);
        Self {
            deadline,
            state: Mutex::new(FetchState::Pending),
            ready: Condvar::new(),
            session_cancel,
        }
    }

    fn subscribe_cancel(&self) -> watch::Receiver<bool> {
        self.session_cancel.subscribe()
    }

    fn complete(&self, result: Result<Bytes>) {
        let mut state = lock(&self.state);
        if matches!(*state, FetchState::Pending) {
            *state = FetchState::Ready(result);
        }
        drop(state);
        self.ready.notify_all();
    }

    fn cancel(&self) {
        let mut state = lock(&self.state);
        *state = FetchState::Cancelled;
        drop(state);
        self.session_cancel.send_replace(true);
        self.ready.notify_all();
    }

    fn wait(&self) -> Result<Bytes> {
        let mut state = lock(&self.state);
        loop {
            match mem::replace(&mut *state, FetchState::Pending) {
                FetchState::Ready(result) => return result,
                FetchState::Cancelled => {
                    *state = FetchState::Cancelled;
                    bail!("hls stream cancelled");
                }
                FetchState::Pending => {}
            }
            let Some(remaining) = self
                .deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
            else {
                drop(state);
                self.session_cancel.send_replace(true);
                bail!("timed out waiting for hls segment fetch");
            };
            let (guard, _) = self
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }
}

/// Outcome of attempting to renew the HLS manifest from [`Source::manifest`].
enum RenewError {
    /// Stream or session was cancelled while waiting on renewal.
    Cancelled,
    /// Shared recovery deadline elapsed while waiting on renewal.
    TimedOut,
    /// The renewed playlist was invalid, unsupported, or incompatible with the initial timing.
    Incompatible(anyhow::Error),
    /// Fetching the manifest failed transiently.
    Source(anyhow::Error),
}

/// Outcome of awaiting an async operation subject to cancellation and a recovery deadline.
enum Wait<T> {
    Ready(T),
    Cancelled,
    TimedOut,
}

/// Shared state owned by all [`Stream`] clones and active [`HlsDecoder`] instances.
struct Shared {
    source: Arc<dyn Source>,
    runtime: tokio::runtime::Handle,
    config: Config,
    format: Format,
    timeline: Arc<Playlist>,
    channels: u16,
    sample_rate: u32,
    init_bytes: Option<Bytes>,
    sample_sizes: format::SampleSizes,
    manifest: Mutex<ManifestState>,
    renew_lock: AsyncMutex<()>,
    cache: Mutex<SegmentCache>,
    cancelled: AtomicBool,
    interrupt_epoch: AtomicU64,
    cancel_tx: watch::Sender<bool>,
    cancel_state: Mutex<CancelState>,
}

/// Interrupts active reads or seeks on one HLS stream without cancelling the stream or cache.
#[derive(Clone)]
pub struct Interrupter {
    shared: Arc<Shared>,
}

impl Interrupter {
    /// Capture the current generation while the caller still holds its seek lock.
    pub fn prepare_seek(&self) -> PreparedSeek {
        PreparedSeek {
            stream: Stream {
                shared: self.shared.clone(),
            },
            epoch: self.shared.interrupt_epoch(),
        }
    }

    pub fn interrupt(&self) {
        self.shared.interrupt();
    }
}

/// A seek which a later command can interrupt even before its first fetch begins.
pub struct PreparedSeek {
    stream: Stream,
    epoch: u64,
}

impl PreparedSeek {
    /// Open on the decoder thread, after releasing the caller's seek lock.
    pub fn open(self, at: Duration) -> Result<Decoded> {
        self.stream.open_in_epoch(at, self.epoch)
    }
}

/// Cancels a playback session's prefetch queue as soon as the decoder is dropped or seeked.
struct SessionGuard {
    queue: Arc<SegmentQueue>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.queue.cancel();
    }
}

/// A decoder opened at a seek target, its first sample, and the prefetch session behind it.
type Opened = (rodio::Decoder<'static, Media>, f32, Option<SessionGuard>);

/// Continuous VOD HLS decoder held inside [`Decoded`] supporting direct EXTINF seeking.
pub(crate) struct HlsDecoder {
    shared: Arc<Shared>,
    channels: u16,
    sample_rate: u32,
    decoder: Option<rodio::Decoder<'static, Media>>,
    first: Option<f32>,
    session: Option<SessionGuard>,
    epoch: u64,
    interrupted: bool,
    error: Option<String>,
}

impl Stream {
    /// Available before the first decoder opens, including a resume at an uncached segment.
    pub fn interrupter(&self) -> Interrupter {
        Interrupter {
            shared: self.shared.clone(),
        }
    }

    /// Resolves and validates a VOD HLS playlist, primes the initialization and first media
    /// segments, verifies decodability, and returns a reusable stream handle.
    pub async fn load(source: Arc<dyn Source>) -> Result<Self> {
        Self::load_with_config(source, Config::default()).await
    }

    /// Opens a continuous [`Decoded`] starting at the beginning of the stream.
    ///
    /// Uses the cached first segment when present and starts bounded look-ahead prefetch for
    /// subsequent segments without downloading the full track.
    pub fn open(&self) -> Result<Decoded> {
        self.open_at(Duration::ZERO)
    }

    /// Reopen at the target segment, even when segment zero has been evicted.
    /// Call on the audio thread since a cache miss waits for the network.
    pub fn open_at(&self, at: Duration) -> Result<Decoded> {
        self.open_in_epoch(at, self.shared.interrupt_epoch())
    }

    fn open_in_epoch(&self, at: Duration, epoch: u64) -> Result<Decoded> {
        self.shared.check_open(epoch)?;
        let (decoder, first, session) = match self.shared.locate(at) {
            Some((index, offset)) => match self.shared.open_at(index, offset, epoch)? {
                Some((decoder, first, session)) => (Some(decoder), Some(first), session),
                None => (None, None, None),
            },
            None => (None, None, None),
        };
        Ok(Decoded::hls(HlsDecoder {
            shared: self.shared.clone(),
            channels: self.shared.channels,
            sample_rate: self.shared.sample_rate,
            decoder,
            first,
            session,
            epoch,
            interrupted: false,
            error: None,
        }))
    }

    /// Total duration declared by the playlist's `#EXTINF` entries.
    pub fn duration(&self) -> Duration {
        self.shared.timeline.duration
    }

    /// Cancels all active prefetch tasks, retries, and pending synchronous reads or seeks.
    pub fn cancel(&self) {
        self.shared.cancel();
    }

    /// Loads a stream with explicit retry, cache, and prefetch bounds.
    async fn load_with_config(source: Arc<dyn Source>, config: Config) -> Result<Self> {
        let playlist = fetch_initial_playlist(source.as_ref(), config).await?;
        let mut shared = Shared::new(source, config, playlist);
        let mut cancel_rx = shared.cancel_tx.subscribe();
        let init_bytes = match shared.timeline.init_url {
            Some(_) => Some(
                shared
                    .fetch_init_segment(Instant::now() + config.recovery_timeout, &mut cancel_rx)
                    .await?,
            ),
            None => None,
        };
        if let Some(init) = &init_bytes {
            shared.sample_sizes = format::sample_sizes(init)?;
        }
        shared.init_bytes = init_bytes.clone();

        let first_segment = shared
            .fetch_segment(
                0,
                Instant::now() + config.recovery_timeout,
                &mut cancel_rx,
                None,
            )
            .await?;
        let (probe_reader, _) = SegmentReader::new(init_bytes, first_segment, None);
        let mut probe = build_decoder(shared.format, probe_reader)
            .context("hls stream could not be decoded from its initial segment")?;
        probe
            .next()
            .context("hls initial segment contains no decoded audio")?;
        shared.channels = probe.channels().get();
        shared.sample_rate = probe.sample_rate().get();

        Ok(Self {
            shared: Arc::new(shared),
        })
    }
}

impl Shared {
    /// Bind the cache and cancellation state to the original timeline before probing audio.
    fn new(source: Arc<dyn Source>, config: Config, playlist: Playlist) -> Self {
        let playlist = Arc::new(playlist);
        let (cancel_tx, _) = watch::channel(false);
        Self {
            source,
            runtime: tokio::runtime::Handle::current(),
            config,
            format: playlist.format,
            timeline: playlist.clone(),
            channels: 0,
            sample_rate: 0,
            init_bytes: None,
            sample_sizes: format::SampleSizes::new(),
            manifest: Mutex::new(ManifestState {
                version: 0,
                playlist,
            }),
            renew_lock: AsyncMutex::new(()),
            cache: Mutex::new(SegmentCache::with_limits(
                config.cache_max_segments,
                config.cache_max_bytes,
            )),
            cancelled: AtomicBool::new(false),
            interrupt_epoch: AtomicU64::new(0),
            cancel_tx,
            cancel_state: Mutex::new(CancelState {
                cancelled: false,
                interrupt_epoch: 0,
                waiters: Vec::new(),
            }),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_tx.send_replace(true);
        let waiters = {
            let mut state = lock(&self.cancel_state);
            state.cancelled = true;
            mem::take(&mut state.waiters)
        };
        for waiter in waiters {
            waiter.cancel();
        }
    }

    fn interrupt_epoch(&self) -> u64 {
        self.interrupt_epoch.load(Ordering::Acquire)
    }

    fn interrupt(&self) {
        let waiters = {
            let mut state = lock(&self.cancel_state);
            state.interrupt_epoch = state.interrupt_epoch.wrapping_add(1);
            self.interrupt_epoch
                .store(state.interrupt_epoch, Ordering::Release);
            mem::take(&mut state.waiters)
        };
        for waiter in waiters {
            waiter.cancel();
        }
    }

    fn register_waiter(&self, waiter: Waiter, open_epoch: u64) -> Result<()> {
        let mut state = lock(&self.cancel_state);
        if state.cancelled || self.is_cancelled() {
            bail!("hls stream cancelled");
        }
        if state.interrupt_epoch != open_epoch {
            bail!("hls seek interrupted");
        }
        state.waiters.retain(Waiter::is_alive);
        state.waiters.push(waiter);
        Ok(())
    }

    fn locate(&self, position: Duration) -> Option<(usize, Duration)> {
        self.timeline.locate(position)
    }

    fn segment_count(&self) -> usize {
        self.timeline.segments.len()
    }

    fn cached_segment(&self, index: usize) -> Option<Bytes> {
        lock(&self.cache).get(index)
    }

    fn store_segment(&self, index: usize, bytes: Bytes) {
        lock(&self.cache).insert(index, bytes);
    }

    /// Fetches and validates the fMP4 initialization segment with bounded retries and renewal.
    async fn fetch_init_segment(
        &self,
        deadline: Instant,
        stream_cancel: &mut watch::Receiver<bool>,
    ) -> Result<Bytes> {
        let mut backoff = self.config.initial_backoff;
        let mut last_error: Option<anyhow::Error> = None;

        for round in 0..=self.config.max_renewals {
            let mut seen_version = 0;
            for attempt in 0..self.config.attempts_per_round.max(1) {
                if self.is_cancelled() || *stream_cancel.borrow_and_update() {
                    bail!("hls stream cancelled");
                }
                let (version, url) = {
                    let state = lock(&self.manifest);
                    let url = state
                        .playlist
                        .init_url
                        .clone()
                        .context("hls manifest is missing its EXT-X-MAP url")?;
                    (state.version, url)
                };
                seen_version = version;

                let error = match await_cancellable(
                    self.source.segment(&url),
                    deadline,
                    stream_cancel,
                    None,
                )
                .await
                {
                    Wait::Ready(Ok(bytes)) => match validate_fmp4_init(&bytes) {
                        Ok(()) => return Ok(bytes),
                        Err(SegmentError::Permanent(error)) => return Err(error),
                        Err(SegmentError::Incomplete(error)) => error,
                    },
                    Wait::Ready(Err(error)) => error,
                    Wait::Cancelled => bail!("hls stream cancelled"),
                    Wait::TimedOut => {
                        return Err(timeout_error(
                            "timed out waiting for hls initialization segment",
                            last_error,
                        ));
                    }
                };
                log::debug!(
                    "hls: init segment attempt {} failed: {error:#}",
                    attempt + 1
                );
                last_error = Some(error);
                if attempt + 1 < self.config.attempts_per_round {
                    match sleep_cancellable(backoff, deadline, stream_cancel, None).await {
                        Wait::Ready(()) => {}
                        Wait::Cancelled => bail!("hls stream cancelled"),
                        Wait::TimedOut => {
                            return Err(timeout_error(
                                "timed out waiting for hls initialization segment",
                                last_error,
                            ));
                        }
                    }
                }
                backoff = next_backoff(backoff, self.config.max_backoff);
            }

            if round < self.config.max_renewals {
                match sleep_cancellable(backoff, deadline, stream_cancel, None).await {
                    Wait::Ready(()) => {}
                    Wait::Cancelled => bail!("hls stream cancelled"),
                    Wait::TimedOut => {
                        return Err(timeout_error(
                            "timed out waiting for hls initialization segment",
                            last_error,
                        ));
                    }
                }
                backoff = next_backoff(backoff, self.config.max_backoff);
                match self
                    .renew_manifest(seen_version, deadline, stream_cancel, None)
                    .await
                {
                    Ok(()) => {}
                    Err(RenewError::Cancelled) => bail!("hls stream cancelled"),
                    Err(RenewError::TimedOut) => {
                        return Err(timeout_error(
                            "timed out waiting for hls initialization segment",
                            last_error,
                        ));
                    }
                    Err(RenewError::Incompatible(error)) => return Err(error),
                    Err(RenewError::Source(error)) => {
                        log::debug!("hls: manifest renewal during init failed: {error:#}");
                        last_error = Some(error);
                    }
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| anyhow!("cannot fetch hls initialization segment"))
            .context("cannot fetch hls initialization segment"))
    }

    /// Fetches, validates, and caches media segment `index` with bounded retries and renewal.
    async fn fetch_segment(
        &self,
        index: usize,
        deadline: Instant,
        stream_cancel: &mut watch::Receiver<bool>,
        mut session_cancel: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Bytes> {
        let mut backoff = self.config.initial_backoff;
        let mut last_error: Option<anyhow::Error> = None;

        for round in 0..=self.config.max_renewals {
            let mut seen_version = 0;
            for attempt in 0..self.config.attempts_per_round.max(1) {
                if self.is_cancelled()
                    || *stream_cancel.borrow_and_update()
                    || session_cancel
                        .as_deref_mut()
                        .is_some_and(|cancel| *cancel.borrow_and_update())
                {
                    bail!("hls stream cancelled");
                }
                let (version, url, duration) = {
                    let state = lock(&self.manifest);
                    let segment = state
                        .playlist
                        .segments
                        .get(index)
                        .with_context(|| format!("hls segment {index} is out of range"))?;
                    (state.version, segment.url.clone(), segment.duration)
                };
                seen_version = version;

                let fetched = await_cancellable(
                    self.source.segment(&url),
                    deadline,
                    stream_cancel,
                    session_cancel.as_deref_mut(),
                )
                .await;
                let error = match fetched {
                    Wait::Ready(Ok(raw)) => {
                        match prepare_segment(self.format, raw, duration, &self.sample_sizes) {
                            Ok(prepared) => {
                                self.store_segment(index, prepared.clone());
                                return Ok(prepared);
                            }
                            Err(SegmentError::Permanent(error)) => return Err(error),
                            Err(SegmentError::Incomplete(error)) => error,
                        }
                    }
                    Wait::Ready(Err(error)) => error,
                    Wait::Cancelled => bail!("hls stream cancelled"),
                    Wait::TimedOut => {
                        return Err(timeout_error(
                            &format!("timed out waiting for hls segment {index}"),
                            last_error,
                        ));
                    }
                };
                log::debug!(
                    "hls: segment {index} attempt {} failed: {error:#}",
                    attempt + 1
                );
                last_error = Some(error);
                if attempt + 1 < self.config.attempts_per_round {
                    match sleep_cancellable(
                        backoff,
                        deadline,
                        stream_cancel,
                        session_cancel.as_deref_mut(),
                    )
                    .await
                    {
                        Wait::Ready(()) => {}
                        Wait::Cancelled => bail!("hls stream cancelled"),
                        Wait::TimedOut => {
                            return Err(timeout_error(
                                &format!("timed out waiting for hls segment {index}"),
                                last_error,
                            ));
                        }
                    }
                }
                backoff = next_backoff(backoff, self.config.max_backoff);
            }

            if round < self.config.max_renewals {
                match sleep_cancellable(
                    backoff,
                    deadline,
                    stream_cancel,
                    session_cancel.as_deref_mut(),
                )
                .await
                {
                    Wait::Ready(()) => {}
                    Wait::Cancelled => bail!("hls stream cancelled"),
                    Wait::TimedOut => {
                        return Err(timeout_error(
                            &format!("timed out waiting for hls segment {index}"),
                            last_error,
                        ));
                    }
                }
                backoff = next_backoff(backoff, self.config.max_backoff);
                match self
                    .renew_manifest(
                        seen_version,
                        deadline,
                        stream_cancel,
                        session_cancel.as_deref_mut(),
                    )
                    .await
                {
                    Ok(()) => {}
                    Err(RenewError::Cancelled) => bail!("hls stream cancelled"),
                    Err(RenewError::TimedOut) => {
                        return Err(timeout_error(
                            &format!("timed out waiting for hls segment {index}"),
                            last_error,
                        ));
                    }
                    Err(RenewError::Incompatible(error)) => return Err(error),
                    Err(RenewError::Source(error)) => {
                        log::debug!("hls: manifest renewal for segment {index} failed: {error:#}");
                        last_error = Some(error);
                    }
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| anyhow!("cannot fetch hls segment {index}"))
            .context(format!("cannot fetch hls segment {index}")))
    }

    /// Serializes manifest renewal, verifies compatible timing against the active playlist, and
    /// swaps in the refreshed URLs for all readers.
    async fn renew_manifest(
        &self,
        seen_version: u64,
        deadline: Instant,
        stream_cancel: &mut watch::Receiver<bool>,
        mut session_cancel: Option<&mut watch::Receiver<bool>>,
    ) -> std::result::Result<(), RenewError> {
        let _guard = match await_cancellable(
            self.renew_lock.lock(),
            deadline,
            stream_cancel,
            session_cancel.as_deref_mut(),
        )
        .await
        {
            Wait::Ready(guard) => guard,
            Wait::Cancelled => return Err(RenewError::Cancelled),
            Wait::TimedOut => return Err(RenewError::TimedOut),
        };

        if lock(&self.manifest).version > seen_version {
            return Ok(());
        }

        let manifest_res = match await_cancellable(
            fetch_manifest(self.source.as_ref()),
            deadline,
            stream_cancel,
            session_cancel.as_deref_mut(),
        )
        .await
        {
            Wait::Ready(result) => result,
            Wait::Cancelled => return Err(RenewError::Cancelled),
            Wait::TimedOut => return Err(RenewError::TimedOut),
        };

        let (base_url, text) = manifest_res.map_err(RenewError::Source)?;
        let fresh = match Playlist::parse(&base_url, &text) {
            Ok(playlist) => playlist,
            Err(PlaylistError::Incomplete(error)) => return Err(RenewError::Source(error)),
            Err(PlaylistError::Permanent(error)) => return Err(RenewError::Incompatible(error)),
        };
        self.timeline
            .ensure_compatible(&fresh)
            .map_err(RenewError::Incompatible)?;

        // The decoder and cached fragments still use the original map. A signed
        // URL can rotate without changing it, or keep serving a different map.
        if let Some(original) = &self.init_bytes {
            let url = fresh
                .init_url
                .as_ref()
                .context("missing renewed hls map")
                .map_err(RenewError::Incompatible)?;
            let bytes = match await_cancellable(
                self.source.segment(url),
                deadline,
                stream_cancel,
                session_cancel,
            )
            .await
            {
                Wait::Ready(result) => result.map_err(RenewError::Source)?,
                Wait::Cancelled => return Err(RenewError::Cancelled),
                Wait::TimedOut => return Err(RenewError::TimedOut),
            };
            if bytes != *original {
                return Err(match validate_fmp4_init(&bytes) {
                    Err(SegmentError::Incomplete(error)) => RenewError::Source(error),
                    Ok(()) | Err(SegmentError::Permanent(_)) => {
                        RenewError::Incompatible(anyhow!("hls initialization segment changed"))
                    }
                });
            }
        }

        let mut state = lock(&self.manifest);
        state.playlist = Arc::new(fresh);
        state.version = state.version.wrapping_add(1);
        log::info!(
            "hls: renewed manifest to version {} ({} segments)",
            state.version,
            state.playlist.segments.len()
        );
        Ok(())
    }

    fn check_open(&self, open_epoch: u64) -> Result<()> {
        if self.is_cancelled() {
            bail!("hls stream cancelled");
        }
        if self.interrupt_epoch() != open_epoch {
            bail!("hls seek interrupted");
        }
        Ok(())
    }

    /// Returns segment `index` from the cache or runs a cancellable on-demand fetch on the
    /// stream's tokio runtime.
    fn segment_blocking(self: &Arc<Self>, index: usize, open_epoch: u64) -> Result<Bytes> {
        self.check_open(open_epoch)?;
        if let Some(cached) = self.cached_segment(index) {
            return Ok(cached);
        }

        let deadline = Instant::now() + self.config.recovery_timeout;
        let pending = Arc::new(PendingFetch::new(deadline));
        self.register_waiter(Waiter::Fetch(Arc::downgrade(&pending)), open_epoch)?;

        let shared = self.clone();
        let notify = pending.clone();
        self.runtime.spawn(async move {
            let mut stream_cancel = shared.cancel_tx.subscribe();
            let mut fetch_cancel = notify.subscribe_cancel();
            let result = shared
                .fetch_segment(index, deadline, &mut stream_cancel, Some(&mut fetch_cancel))
                .await;
            notify.complete(result);
        });

        pending.wait()
    }

    /// Opens a fresh continuous decoder at `(index, offset)` and starts bounded prefetch from
    /// `index + 1`. A target in the missing tail of a segment shorter than its `#EXTINF`, which
    /// validation accepts within a tolerance, opens at the next segment instead, or answers
    /// `None` for the end of the stream when there is none.
    fn open_at(
        self: &Arc<Self>,
        index: usize,
        offset: Duration,
        open_epoch: u64,
    ) -> Result<Option<Opened>> {
        let first = self.segment_blocking(index, open_epoch)?;
        let has_more = index + 1 < self.segment_count();
        let session = match has_more {
            true => {
                let queue = Arc::new(SegmentQueue::new(
                    self.config.prefetch_ahead,
                    self.config.recovery_timeout,
                ));
                self.register_waiter(Waiter::Queue(Arc::downgrade(&queue)), open_epoch)?;
                Some(SessionGuard { queue })
            }
            false => None,
        };

        let queue = session.as_ref().map(|session| session.queue.clone());
        let (reader, streaming) = SegmentReader::new(self.init_bytes.clone(), first, queue);
        let mut decoder = build_decoder(self.format, reader)?;
        if self.channels != 0
            && (decoder.channels().get() != self.channels
                || decoder.sample_rate().get() != self.sample_rate)
        {
            bail!(
                "hls audio format changed from {}ch@{}Hz to {}ch@{}Hz",
                self.channels,
                self.sample_rate,
                decoder.channels().get(),
                decoder.sample_rate().get()
            );
        }

        self.check_open(open_epoch)?;
        // Limit the trim and first-sample check to the selected segment. A short segment
        // must never borrow audio from its successor to reach the requested time.
        let mut short = false;
        if !offset.is_zero() {
            let frames = (offset.as_secs_f64() * f64::from(self.sample_rate)).round() as u64;
            let skip_samples = frames.saturating_mul(u64::from(self.channels));
            for step in 0..skip_samples {
                if step % SKIP_CANCEL_STRIDE == 0 {
                    self.check_open(open_epoch)?;
                }
                if decoder.next().is_none() {
                    short = true;
                    break;
                }
            }
        }
        self.check_open(open_epoch)?;
        let first_sample = match short {
            true => None,
            false => decoder.next(),
        };
        let Some(first_sample) = first_sample else {
            self.check_open(open_epoch)?;
            ensure!(!offset.is_zero(), "hls audio ended before the seek target");
            drop((decoder, session));
            return match index + 1 < self.segment_count() {
                true => self.open_at(index + 1, Duration::ZERO, open_epoch),
                false => Ok(None),
            };
        };

        self.check_open(open_epoch)?;
        streaming.store(true, Ordering::Release);
        if let Some(session) = &session {
            spawn_prefetch(self.clone(), session.queue.clone(), index + 1);
        }
        Ok(Some((decoder, first_sample, session)))
    }
}

impl HlsDecoder {
    pub(crate) fn channels(&self) -> u16 {
        self.channels
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn interrupter(&self) -> Interrupter {
        Interrupter {
            shared: self.shared.clone(),
        }
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        self.interrupted || self.shared.interrupt_epoch() != self.epoch
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Seeks directly to `position` via the playlist's EXTINF timeline, opening a fresh
    /// continuous decoder at the target segment and trimming the intra-segment offset.
    pub(crate) fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.session = None;
        self.first = None;
        self.interrupted = false;
        self.error = None;
        if self.shared.is_cancelled() {
            self.decoder = None;
            return Err(seek_error(anyhow!("hls stream cancelled")));
        }

        let open_epoch = self.shared.interrupt_epoch();
        let Some((index, offset)) = self.shared.locate(position) else {
            self.decoder = None;
            self.epoch = open_epoch;
            return Ok(());
        };

        match self.shared.open_at(index, offset, open_epoch) {
            Ok(Some((decoder, first, session))) => {
                self.decoder = Some(decoder);
                self.first = Some(first);
                self.session = session;
                self.epoch = open_epoch;
                Ok(())
            }
            Ok(None) => {
                self.decoder = None;
                self.epoch = open_epoch;
                Ok(())
            }
            Err(error) => {
                self.decoder = None;
                self.epoch = open_epoch;
                if !self.shared.is_cancelled() {
                    match self.shared.interrupt_epoch() != open_epoch {
                        true => self.interrupted = true,
                        false => self.error = Some(format!("{error:#}")),
                    }
                }
                Err(seek_error(error))
            }
        }
    }

    /// Pulls up to `wanted` samples multiplied by `gain` onto `samples`.
    pub(crate) fn take(&mut self, wanted: usize, gain: f32, mut samples: Vec<f32>) -> Vec<f32> {
        if self.shared.is_cancelled() {
            self.decoder = None;
            self.first = None;
            self.session = None;
            return samples;
        }
        if self.shared.interrupt_epoch() != self.epoch {
            self.interrupted = true;
            self.decoder = None;
            self.first = None;
            self.session = None;
            return samples;
        }
        if wanted == 0 {
            return samples;
        }
        let Some(decoder) = &mut self.decoder else {
            return samples;
        };
        let before = samples.len();
        if let Some(first) = self.first.take() {
            samples.push(first * gain);
        }
        let remaining = wanted - (samples.len() - before);
        for sample in decoder.by_ref().take(remaining) {
            samples.push(sample * gain);
        }
        if samples.len() - before < wanted {
            if !self.shared.is_cancelled() {
                let interrupted = self.shared.interrupt_epoch() != self.epoch
                    || self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.queue.is_cancelled());
                if interrupted {
                    self.interrupted = true;
                } else if let Some(error) = self
                    .session
                    .as_ref()
                    .and_then(|session| session.queue.error())
                {
                    self.error = Some(error);
                }
            }
            self.decoder = None;
            self.first = None;
            self.session = None;
        }
        samples
    }
}

/// Empty successful responses are transport failures. A nonempty playlist
/// still has to pass the parser and cannot be retried past a format refusal.
async fn fetch_manifest(source: &dyn Source) -> Result<(Url, String)> {
    let (base, text) = source.manifest().await?;
    if text.trim().is_empty() {
        bail!("empty hls manifest");
    }
    Ok((base, text))
}

/// Fetches the initial playlist with bounded retries on transport and partial VOD responses,
/// immediately refusing explicit live, encrypted, or unsupported playlists.
async fn fetch_initial_playlist(source: &dyn Source, config: Config) -> Result<Playlist> {
    let deadline = Instant::now() + config.recovery_timeout;
    let mut backoff = config.initial_backoff;
    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 0..=config.initial_manifest_retries {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(timeout_error(
                "timed out waiting for hls manifest",
                last_error,
            ));
        };
        let error = match tokio::time::timeout(remaining, fetch_manifest(source)).await {
            Ok(Ok((base_url, text))) => match Playlist::parse(&base_url, &text) {
                Ok(playlist) => return Ok(playlist),
                Err(PlaylistError::Permanent(error)) => return Err(error),
                Err(PlaylistError::Incomplete(error)) => error,
            },
            Ok(Err(error)) => error,
            Err(_) => {
                return Err(timeout_error(
                    "timed out waiting for hls manifest",
                    last_error,
                ));
            }
        };
        log::debug!(
            "hls: initial manifest attempt {} failed: {error:#}",
            attempt + 1
        );
        last_error = Some(error);
        if attempt < config.initial_manifest_retries {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(timeout_error(
                    "timed out waiting for hls manifest",
                    last_error,
                ));
            };
            if backoff >= remaining {
                return Err(timeout_error(
                    "timed out waiting for hls manifest",
                    last_error,
                ));
            }
            tokio::time::sleep(backoff).await;
            backoff = next_backoff(backoff, config.max_backoff);
        }
    }

    Err(last_error
        .unwrap_or_else(|| anyhow!("cannot fetch hls manifest"))
        .context("cannot fetch hls manifest"))
}

/// Spawns the bounded prefetch task for one playback session starting at `start_index`.
fn spawn_prefetch(shared: Arc<Shared>, queue: Arc<SegmentQueue>, start_index: usize) {
    let runtime = shared.runtime.clone();
    runtime.spawn(async move {
        let mut stream_cancel = shared.cancel_tx.subscribe();
        let mut session_cancel = queue.subscribe_cancel();
        let segment_count = shared.segment_count();
        let mut next = start_index;

        while next < segment_count {
            if !queue
                .wait_for_space(&mut stream_cancel, &mut session_cancel)
                .await
            {
                return;
            }
            let segment = match shared.cached_segment(next) {
                Some(cached) => cached,
                None => {
                    let deadline = Instant::now() + shared.config.recovery_timeout;
                    queue.set_deadline(Some(deadline));
                    match shared
                        .fetch_segment(
                            next,
                            deadline,
                            &mut stream_cancel,
                            Some(&mut session_cancel),
                        )
                        .await
                    {
                        Ok(segment) => segment,
                        Err(error) => {
                            queue.set_deadline(None);
                            if !shared.is_cancelled() && !queue.is_cancelled() {
                                log::warn!("hls: cannot fetch segment {next}: {error:#}");
                                queue.finish_error(format!("{error:#}"));
                            }
                            return;
                        }
                    }
                }
            };
            if !queue.push(segment) {
                return;
            }
            next += 1;
        }
        queue.finish_eof();
    });
}

/// Builds a forward-only continuous `rodio::Decoder` over `reader` for `format`.
fn build_decoder(format: Format, reader: SegmentReader) -> Result<rodio::Decoder<'static, Media>> {
    let hint = match format {
        Format::Fmp4 => "mp4",
        Format::PackedMp3 => "mp3",
    };
    rodio::Decoder::builder()
        .with_symphonia_decoder::<Aac>()
        .with_data(Media::new(reader))
        .with_hint(hint)
        .with_seekable(false)
        .with_gapless(format == Format::Fmp4)
        .build()
        .context("cannot decode hls audio stream")
}

/// Awaits `future`, stopping immediately on cancellation or once `deadline` elapses.
async fn await_cancellable<F: Future>(
    future: F,
    deadline: Instant,
    stream_cancel: &mut watch::Receiver<bool>,
    mut session_cancel: Option<&mut watch::Receiver<bool>>,
) -> Wait<F::Output> {
    if *stream_cancel.borrow_and_update()
        || session_cancel
            .as_deref_mut()
            .is_some_and(|cancel| *cancel.borrow_and_update())
    {
        return Wait::Cancelled;
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Wait::TimedOut;
    };
    let timeout = tokio::time::sleep(remaining);
    match session_cancel {
        Some(session_cancel) => {
            tokio::select! {
                biased;
                _ = wait_cancelled(stream_cancel) => Wait::Cancelled,
                _ = wait_cancelled(session_cancel) => Wait::Cancelled,
                output = future => Wait::Ready(output),
                () = timeout => Wait::TimedOut,
            }
        }
        None => {
            tokio::select! {
                biased;
                _ = wait_cancelled(stream_cancel) => Wait::Cancelled,
                output = future => Wait::Ready(output),
                () = timeout => Wait::TimedOut,
            }
        }
    }
}

/// Sleeps for `delay`, stopping immediately on cancellation or if `deadline` would be exceeded.
async fn sleep_cancellable(
    delay: Duration,
    deadline: Instant,
    stream_cancel: &mut watch::Receiver<bool>,
    mut session_cancel: Option<&mut watch::Receiver<bool>>,
) -> Wait<()> {
    if *stream_cancel.borrow_and_update()
        || session_cancel
            .as_deref_mut()
            .is_some_and(|cancel| *cancel.borrow_and_update())
    {
        return Wait::Cancelled;
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Wait::TimedOut;
    };
    if delay.is_zero() {
        return Wait::Ready(());
    }
    if delay >= remaining {
        return Wait::TimedOut;
    }
    await_cancellable(
        tokio::time::sleep(delay),
        deadline,
        stream_cancel,
        session_cancel,
    )
    .await
}

fn timeout_error(message: &str, last_error: Option<anyhow::Error>) -> anyhow::Error {
    match last_error {
        Some(error) => error.context(message.to_owned()),
        None => anyhow!("{message}"),
    }
}

/// Resolves once `cancel` becomes `true` (or its sender closes).
async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

fn seek_error(error: anyhow::Error) -> SeekError {
    SeekError::Other(Arc::new(io::Error::other(format!("{error:#}"))))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Synthesizes `frame_count` silent MPEG-1 Layer III frames (44.1 kHz, stereo, 128 kbps,
    /// 417 bytes/frame, 1152 samples/frame ≈ 26.122 ms/frame) prefixed by an HLS ID3v2.4 tag.
    fn synthetic_mp3_segment(frame_count: usize, tag_seed: u8) -> Bytes {
        let mut out = Vec::with_capacity(20 + frame_count * 417);
        out.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x0a");
        out.extend_from_slice(&[tag_seed; 10]);
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(417, 0);
        for _ in 0..frame_count {
            out.extend_from_slice(&frame);
        }
        Bytes::from(out)
    }

    /// Builds a VOD playlist string for `count` segments of `seg_secs` seconds each tagged with
    /// `sig`.
    fn synthetic_mp3_playlist(count: usize, seg_secs: f64, sig: &str) -> String {
        let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n");
        for i in 0..count {
            text.push_str(&format!("#EXTINF:{seg_secs:.6},\nseg_{i}.mp3?sig={sig}\n"));
        }
        text.push_str("#EXT-X-ENDLIST\n");
        text
    }

    fn fast_config(cache_max_segments: usize, cache_max_bytes: usize, prefetch: usize) -> Config {
        Config {
            attempts_per_round: 2,
            max_renewals: 2,
            initial_manifest_retries: 1,
            initial_backoff: Duration::from_millis(2),
            max_backoff: Duration::from_millis(8),
            recovery_timeout: RECOVERY_TIMEOUT,
            cache_max_segments,
            cache_max_bytes,
            prefetch_ahead: prefetch,
        }
    }

    type ManifestFn = Box<dyn Fn(usize) -> Result<(Url, String)> + Send + Sync>;
    type SegmentFn = Box<dyn Fn(&Url) -> Result<Bytes> + Send + Sync>;

    /// In-memory mock HLS source recording every manifest and segment call.
    struct MockSource {
        base_url: Url,
        manifest_calls: AtomicUsize,
        segment_calls: Mutex<Vec<String>>,
        manifest_fn: ManifestFn,
        segment_fn: SegmentFn,
    }

    impl MockSource {
        fn fetched_paths(&self) -> Vec<String> {
            lock(&self.segment_calls).clone()
        }

        fn fetched_indices(&self) -> HashSet<usize> {
            lock(&self.segment_calls)
                .iter()
                .filter_map(|path| {
                    let file = path.rsplit('/').next()?;
                    let stem = file.strip_prefix("seg_")?.split('.').next()?;
                    stem.parse::<usize>().ok()
                })
                .collect()
        }

        fn manifest_count(&self) -> usize {
            self.manifest_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Source for MockSource {
        async fn manifest(&self) -> Result<(Url, String)> {
            let call = self.manifest_calls.fetch_add(1, Ordering::SeqCst);
            (self.manifest_fn)(call)
        }

        async fn segment(&self, url: &Url) -> Result<Bytes> {
            lock(&self.segment_calls).push(url.path().to_owned());
            let _ = &self.base_url;
            (self.segment_fn)(url)
        }
    }

    #[tokio::test]
    async fn empty_manifest_retries_but_never_exceeds_the_budget() {
        let base = Url::parse("https://cdn.test/playlist.m3u8").unwrap();
        let source = MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                let text = match call {
                    1 => synthetic_mp3_playlist(2, 4.0, "fresh"),
                    _ => "  \n".into(),
                };
                Ok((base.clone(), text))
            }),
            segment_fn: Box::new(|_| unreachable!()),
        };
        let config = fast_config(4, 1024, 1);
        assert!(fetch_initial_playlist(&source, config).await.is_ok());
        assert_eq!(source.manifest_count(), 2);
        assert!(fetch_initial_playlist(&source, config).await.is_err());
        assert_eq!(source.manifest_count(), 4);
    }

    fn parse_seg_index(url: &Url) -> Option<usize> {
        let file = url.path().rsplit('/').next()?;
        let stem = file.strip_prefix("seg_")?.split('.').next()?;
        stem.parse().ok()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeks_into_a_short_segment_tail_go_on_from_the_next_segment() {
        // 147 frames (exactly 3.840 s at 44.1 kHz) is within codec-padding tolerance of 4.0 s
        // EXTINF, so it loads cleanly. Seeking to 3.840 s (exact exhaustion) or 3.950 s (mid-skip)
        // never borrows from segment 1 to reach the target: it goes on from segment 1's start, and
        // in the last segment it ends the stream as playing through would.
        let base = Url::parse("https://cdn.test/truncated/playlist.m3u8").unwrap();
        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| {
                Ok((base.clone(), synthetic_mp3_playlist(2, 4.0, "v1")))
            }),
            segment_fn: Box::new(|_| Ok(synthetic_mp3_segment(147, 1))),
        });
        let stream = Stream::load(source).await.unwrap();
        tokio::task::spawn_blocking(move || {
            let drain = |decoded: &mut Decoded| {
                let mut samples = 0usize;
                loop {
                    let batch = decoded.take(4096, 1.0, Vec::new());
                    if batch.is_empty() {
                        break samples;
                    }
                    samples += batch.len();
                }
            };
            for (target, left) in [
                (Duration::from_millis(3_840), 147 * 1152 * 2),
                (Duration::from_millis(3_950), 147 * 1152 * 2),
                (Duration::from_millis(7_840), 0),
                (Duration::from_millis(7_950), 0),
            ] {
                let mut opened = stream.open_at(target).unwrap();
                assert_eq!(drain(&mut opened), left, "open_at({target:?})");
                assert!(opened.error().is_none());
                let mut seeked = stream.open().unwrap();
                seeked.try_seek(target).unwrap();
                assert_eq!(drain(&mut seeked), left, "try_seek({target:?})");
                assert!(seeked.error().is_none());
            }

            // Seeking one stereo frame (2 samples) before the end of the final segment confirms
            // and retains that first sample without losing it.
            let mut tail = stream.open_at(Duration::from_micros(7_839_977)).unwrap();
            assert!(tail.take(0, 1.0, Vec::new()).is_empty());
            let mut tail_samples = 0usize;
            loop {
                let batch = tail.take(16, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                tail_samples += batch.len();
            }
            assert_eq!(tail_samples, 2);
            assert!(tail.error().is_none());

            // Seeking one stereo frame before the end of segment 0 retains both samples and
            // continues decoding seamlessly into segment 1.
            let mut seam = stream.open_at(Duration::from_micros(3_839_977)).unwrap();
            assert_eq!(seam.take(1, 1.0, Vec::new()).len(), 1);
            assert_eq!(seam.take(1, 1.0, Vec::new()).len(), 1);
            let mut rest = 0usize;
            loop {
                let batch = seam.take(4096, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                rest += batch.len();
            }
            assert_eq!(rest, 147 * 1152 * 2);
            assert!(seam.error().is_none());

            // Explicit end-of-playlist seek stays valid and ends cleanly.
            let mut end = stream.open_at(stream.duration()).unwrap();
            assert!(end.take(16, 1.0, Vec::new()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_open_reuses_cached_first_segment_without_refetching() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 7);
        let base = Url::parse("https://cdn.test/reopen/playlist.m3u8").unwrap();
        let playlist = synthetic_mp3_playlist(2, seg_secs, "v1");

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| Ok((base.clone(), playlist.clone()))),
            segment_fn: Box::new(move |_| Ok(seg_bytes.clone())),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(4, 1024 * 1024, 1))
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let mut first = stream.open().unwrap();
            assert_eq!(first.take(2048, 1.0, Vec::new()).len(), 2048);
            drop(first);

            let mut second = stream.open().unwrap();
            assert_eq!(second.take(2048, 1.0, Vec::new()).len(), 2048);
        })
        .await
        .unwrap();

        let seg0_fetches = source
            .fetched_paths()
            .iter()
            .filter(|path| path.ends_with("/seg_0.mp3"))
            .count();
        assert_eq!(
            seg0_fetches, 1,
            "segment 0 should be served from cache on reopen"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn long_stream_direct_seek_bounds_prefetch_and_cache() {
        // 120 segments × ~4.0 s (~8 minutes), 153 MP3 frames ≈ 3.9967 s each.
        let segment_count = 120usize;
        let seg_secs = 153.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(153, 1);
        let base = Url::parse("https://cdn.test/long/playlist.m3u8").unwrap();
        let playlist = synthetic_mp3_playlist(segment_count, seg_secs, "v1");

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| Ok((base.clone(), playlist.clone()))),
            segment_fn: Box::new(move |_| Ok(seg_bytes.clone())),
        });

        let config = fast_config(6, 512 * 1024, 3);
        let stream = Stream::load_with_config(source.clone(), config)
            .await
            .unwrap();
        assert_eq!(source.fetched_indices(), HashSet::from([0]));
        assert!(
            stream
                .duration()
                .abs_diff(Duration::from_secs_f64(segment_count as f64 * seg_secs))
                < Duration::from_millis(5)
        );

        let stream_for_audio = stream.clone();
        let source_for_audio = source.clone();
        tokio::task::spawn_blocking(move || {
            let mut decoded = stream_for_audio.open().unwrap();
            assert_eq!(decoded.channels(), 2);
            assert_eq!(decoded.sample_rate(), 44_100);

            // Let bounded prefetch settle; it must stop at segment 3 (1 active + 3 prefetched).
            std::thread::sleep(Duration::from_millis(60));
            let initial = source_for_audio.fetched_indices();
            assert!(
                initial.iter().all(|&idx| idx <= 3),
                "prefetch ran past limit: {initial:?}"
            );

            // Seek directly deep into the track (segment 95 + 1.5 s).
            let target = Duration::from_secs_f64(95.0 * seg_secs + 1.5);
            decoded.try_seek(target).unwrap();
            let samples = decoded.take(4096, 1.0, Vec::new());
            assert_eq!(samples.len(), 4096);

            std::thread::sleep(Duration::from_millis(60));
            let after_seek = source_for_audio.fetched_indices();
            assert!(after_seek.contains(&95));
            for skipped in 5..95 {
                assert!(
                    !after_seek.contains(&skipped),
                    "seek downloaded skipped segment {skipped}"
                );
            }
            assert!(
                after_seek
                    .iter()
                    .all(|&idx| idx <= 4 || (95..=98).contains(&idx)),
                "unexpected segments fetched: {after_seek:?}"
            );

            // Re-seeking to cached segment 95 must hit cache with zero extra fetches for 95.
            let fetches_before = source_for_audio.fetched_paths().len();
            decoded
                .try_seek(Duration::from_secs_f64(95.0 * seg_secs + 0.5))
                .unwrap();
            let post_samples = decoded.take(2048, 1.0, Vec::new());
            assert_eq!(post_samples.len(), 2048);
            let fetched_95_count = source_for_audio
                .fetched_paths()
                .iter()
                .filter(|path| path.ends_with("/seg_95.mp3"))
                .count();
            assert_eq!(fetched_95_count, 1, "segment 95 should come from cache");
            let _ = fetches_before;

            // Force LRU eviction across 12 distinct segments and verify cache limits stay bounded.
            // Seek to the timestamps in the six-decimal EXTINF entries. Rounding
            // the exact frame duration after multiplication lands in the previous segment.
            let segment = Duration::from_micros((seg_secs * 1e6).round() as u64);
            for idx in 10..22 {
                decoded.try_seek(segment * idx).unwrap();
                let chunk = decoded.take(1024, 1.0, Vec::new());
                assert_eq!(chunk.len(), 1024);
            }
            let (cache_len, cache_bytes) = {
                let cache = lock(&stream_for_audio.shared.cache);
                (cache.len(), cache.bytes())
            };
            assert!(cache_len <= 6, "cache segment cap exceeded: {cache_len}");
            assert!(
                cache_bytes <= 512 * 1024,
                "cache byte cap exceeded: {cache_bytes}"
            );

            // Seeking at or past total duration ends cleanly.
            decoded
                .try_seek(stream_for_audio.duration() + Duration::from_secs(1))
                .unwrap();
            assert!(decoded.take(1024, 1.0, Vec::new()).is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_urls_trigger_manifest_renewal_and_recover_playback() {
        let seg_count = 4usize;
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 2);
        let base = Url::parse("https://cdn.test/renew/playlist.m3u8").unwrap();
        let active_sig = Arc::new(Mutex::new("v1".to_owned()));
        let sig_for_manifest = active_sig.clone();
        let sig_for_segment = active_sig.clone();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                let sig = match call {
                    0 => "v1",
                    _ => "v2",
                };
                *lock(&sig_for_manifest) = sig.to_owned();
                Ok((
                    base.clone(),
                    synthetic_mp3_playlist(seg_count, seg_secs, sig),
                ))
            }),
            segment_fn: Box::new(move |url| {
                let idx = parse_seg_index(url).unwrap();
                let query = url.query().unwrap_or_default();
                // Expire `v1` once playback reaches segment 2.
                if idx >= 2 && query == "sig=v1" {
                    bail!("403 signature expired");
                }
                if query != format!("sig={}", *lock(&sig_for_segment)) {
                    bail!("stale signature");
                }
                Ok(seg_bytes.clone())
            }),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(8, 1024 * 1024, 2))
            .await
            .unwrap();
        assert_eq!(source.manifest_count(), 1);

        let decoded_samples = tokio::task::spawn_blocking(move || {
            let mut decoded = stream.open().unwrap();
            let mut total = 0usize;
            loop {
                let batch = decoded.take(4096, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                total += batch.len();
            }
            total
        })
        .await
        .unwrap();

        assert_eq!(
            source.manifest_count(),
            2,
            "manifest should be renewed once when v1 expires"
        );
        // 4 segments × 20 frames × 1152 samples/frame × 2 channels = 184,320 samples (minus gapless trim).
        let expected = (seg_count * 20 * 1152 * 2) as f64;
        assert!(
            (decoded_samples as f64 - expected).abs() / expected < 0.05,
            "decoded {decoded_samples} samples, expected ~{expected}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn renewal_cannot_accumulate_drift_across_multiple_grants() {
        let base = Url::parse("https://cdn.test/timeline/playlist.m3u8").unwrap();
        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((
                    base.clone(),
                    synthetic_mp3_playlist(4, 4.0 - call as f64 * 0.001, "v"),
                ))
            }),
            segment_fn: Box::new(|_| Ok(synthetic_mp3_segment(153, 1))),
        });
        let stream = Stream::load(source).await.unwrap();
        let shared = stream.shared;
        let mut cancel = shared.cancel_tx.subscribe();
        let deadline = Instant::now() + RECOVERY_TIMEOUT;
        assert!(
            shared
                .renew_manifest(0, deadline, &mut cancel, None)
                .await
                .is_ok()
        );
        assert_eq!(
            shared.locate(Duration::from_secs(4)),
            Some((1, Duration::ZERO))
        );
        assert!(matches!(
            shared.renew_manifest(1, deadline, &mut cancel, None).await,
            Err(RenewError::Incompatible(_))
        ));
        assert_eq!(lock(&shared.manifest).version, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incompatible_renewed_manifest_is_refused_immediately() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 3);
        let base = Url::parse("https://cdn.test/incompat/playlist.m3u8").unwrap();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| match call {
                0 => Ok((base.clone(), synthetic_mp3_playlist(4, seg_secs, "v1"))),
                // Re-segmented into 6 segments: must be rejected immediately!
                _ => Ok((base.clone(), synthetic_mp3_playlist(6, seg_secs, "v2"))),
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => Ok(seg_bytes.clone()),
                _ => bail!("403 expired"),
            }),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(8, 1024 * 1024, 1))
            .await
            .unwrap();

        let seek_err = tokio::task::spawn_blocking(move || {
            stream.open_at(Duration::from_secs_f64(seg_secs * 2.5))
        })
        .await
        .unwrap();

        assert!(seek_err.is_err());
        assert_eq!(
            source.manifest_count(),
            2,
            "must not keep renewing after an incompatible manifest"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_segment_failure_stops_after_bounded_retries_and_renewals() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 4);
        let base = Url::parse("https://cdn.test/dead/playlist.m3u8").unwrap();
        let seg2_attempts = Arc::new(AtomicUsize::new(0));
        let attempts_counter = seg2_attempts.clone();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((
                    base.clone(),
                    synthetic_mp3_playlist(4, seg_secs, &format!("v{call}")),
                ))
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => Ok(seg_bytes.clone()),
                Some(2) => {
                    attempts_counter.fetch_add(1, Ordering::SeqCst);
                    bail!("502 bad gateway")
                }
                _ => Ok(seg_bytes.clone()),
            }),
        });

        let config = fast_config(8, 1024 * 1024, 1);
        let stream = Stream::load_with_config(source.clone(), config)
            .await
            .unwrap();

        let err = tokio::task::spawn_blocking(move || {
            let mut decoded = stream.open().unwrap();
            decoded.try_seek(Duration::from_secs_f64(seg_secs * 2.0 + 0.1))
        })
        .await
        .unwrap();

        assert!(err.is_err());
        assert_eq!(
            seg2_attempts.load(Ordering::SeqCst),
            (config.max_renewals + 1) * config.attempts_per_round
        );
        // 1 initial manifest + `max_renewals` renewals.
        assert_eq!(source.manifest_count(), 1 + config.max_renewals);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_aborts_pending_seek_backoff_and_future_opens_immediately() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 5);
        let base = Url::parse("https://cdn.test/cancel/playlist.m3u8").unwrap();
        let requested = Arc::new(tokio::sync::Notify::new());
        let seeking = requested.clone();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| {
                Ok((base.clone(), synthetic_mp3_playlist(4, seg_secs, "v1")))
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => Ok(seg_bytes.clone()),
                Some(2) => {
                    seeking.notify_one();
                    bail!("temporary outage")
                }
                _ => bail!("temporary outage"),
            }),
        });

        // Deliberately huge backoff to prove cancellation interrupts backoff sleep immediately.
        let config = Config {
            attempts_per_round: 2,
            max_renewals: 2,
            initial_manifest_retries: 0,
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
            recovery_timeout: RECOVERY_TIMEOUT,
            cache_max_segments: 8,
            cache_max_bytes: 1024 * 1024,
            prefetch_ahead: 1,
        };

        let stream = Stream::load_with_config(source, config).await.unwrap();
        let seek_stream = stream.clone();
        let seek = tokio::task::spawn_blocking(move || {
            let mut decoded = seek_stream.open().unwrap();
            // Stay clear of the boundary rounded to six decimals in the playlist.
            decoded.try_seek(Duration::from_secs_f64(seg_secs * 2.5))
        });
        let started = tokio::time::timeout(Duration::from_secs(5), requested.notified()).await;
        stream.cancel();
        started.expect("seek never requested the target segment");
        let result = tokio::time::timeout(Duration::from_secs(2), seek)
            .await
            .expect("cancel did not interrupt retry backoff")
            .unwrap();
        assert!(result.is_err());
        assert!(
            stream.open().is_err(),
            "open after cancel must fail promptly"
        );
    }

    /// Async mock source that can stall selected segments indefinitely until cancelled.
    struct StallingSource {
        base_url: Url,
        playlist: String,
        seg_bytes: Bytes,
        stalled_indices: HashSet<usize>,
        started: Mutex<HashMap<usize, watch::Sender<bool>>>,
        drop_guards: Mutex<HashMap<usize, tokio::sync::oneshot::Sender<()>>>,
        fetched: Mutex<Vec<usize>>,
    }

    impl StallingSource {
        fn fetch_count(&self, index: usize) -> usize {
            lock(&self.fetched)
                .iter()
                .filter(|&&seen| seen == index)
                .count()
        }
    }

    #[async_trait]
    impl Source for StallingSource {
        async fn manifest(&self) -> Result<(Url, String)> {
            Ok((self.base_url.clone(), self.playlist.clone()))
        }

        async fn segment(&self, url: &Url) -> Result<Bytes> {
            let idx = parse_seg_index(url).unwrap();
            lock(&self.fetched).push(idx);
            if let Some(started) = lock(&self.started).get(&idx) {
                let _ = started.send(true);
            }
            if self.stalled_indices.contains(&idx) {
                let _held = lock(&self.drop_guards).remove(&idx);
                std::future::pending::<()>().await;
            }
            Ok(self.seg_bytes.clone())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_read_and_rapid_seek_interrupt_immediately_while_keeping_cache_usable() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 6);
        let base = Url::parse("https://cdn.test/stalled/playlist.m3u8").unwrap();
        let (seg1_tx, mut seg1_rx) = watch::channel(false);
        let (seg5_tx, mut seg5_rx) = watch::channel(false);
        let (seg5_drop_tx, seg5_drop_rx) = tokio::sync::oneshot::channel();

        let source = Arc::new(StallingSource {
            base_url: base,
            playlist: synthetic_mp3_playlist(10, seg_secs, "v1"),
            seg_bytes,
            stalled_indices: HashSet::from([1, 5]),
            started: Mutex::new(HashMap::from([(1, seg1_tx), (5, seg5_tx)])),
            drop_guards: Mutex::new(HashMap::from([(5, seg5_drop_tx)])),
            fetched: Mutex::new(Vec::new()),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(6, 1024 * 1024, 2))
            .await
            .unwrap();
        assert_eq!(source.fetch_count(0), 1);

        // A task first polled after a second seek must not start its obsolete fetch.
        let deadline = Instant::now() + RECOVERY_TIMEOUT;
        let pending = PendingFetch::new(deadline);
        pending.cancel();
        let mut stream_cancel = stream.shared.cancel_tx.subscribe();
        let mut cancelled = pending.subscribe_cancel();
        let result = stream
            .shared
            .fetch_segment(4, deadline, &mut stream_cancel, Some(&mut cancelled))
            .await;
        assert!(result.is_err());
        assert_eq!(source.fetch_count(4), 0);

        // 1. Interrupt an active read blocked on stalled segment 1 without waiting 30s.
        let (interrupter_tx, interrupter_rx) = tokio::sync::oneshot::channel();
        let read_stream = stream.clone();
        let read_task = tokio::task::spawn_blocking(move || {
            let mut decoded = read_stream.open().unwrap();
            let interrupter = decoded.interrupter().unwrap();
            interrupter_tx.send(interrupter).ok();
            let started = Instant::now();
            // Request more samples than segment 0 holds so `take` blocks on segment 1.
            let _ = decoded.take(200_000, 1.0, Vec::new());
            (
                started.elapsed(),
                decoded.is_interrupted(),
                decoded.error().map(str::to_owned),
            )
        });

        let interrupter = interrupter_rx.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), wait_cancelled(&mut seg1_rx))
            .await
            .expect("prefetch should reach stalled segment 1");
        tokio::time::sleep(Duration::from_millis(40)).await;
        interrupter.interrupt();

        let (read_elapsed, interrupted, error) = read_task.await.unwrap();
        assert!(
            read_elapsed < Duration::from_secs(2),
            "stalled read waited too long: {read_elapsed:?}"
        );
        assert!(interrupted, "interrupted read must report is_interrupted");
        assert!(
            error.is_none(),
            "interrupted read must not record a terminal error: {error:?}"
        );

        // A seek can be superseded after the gate releases but before the decoder opens.
        let stale = interrupter.prepare_seek();
        interrupter.interrupt();
        assert!(stale.open(Duration::ZERO).is_err());

        // 2. Rapid seek: interrupt an in-flight on-demand fetch for stalled segment 5.
        let seek_stream = stream.clone();
        let seek_task = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let result = seek_stream.open_at(Duration::from_secs_f64(5.5 * seg_secs));
            (started.elapsed(), result.is_err())
        });

        tokio::time::timeout(Duration::from_secs(2), wait_cancelled(&mut seg5_rx))
            .await
            .expect("seek should start fetching stalled segment 5");
        interrupter.interrupt();

        let (seek_elapsed, seek_failed) = seek_task.await.unwrap();
        assert!(seek_failed, "interrupted seek open should fail promptly");
        assert!(
            seek_elapsed < Duration::from_secs(2),
            "interrupted seek waited too long: {seek_elapsed:?}"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), seg5_drop_rx)
                .await
                .expect("stalled segment 5 fetch task should abort")
                .is_err()
        );

        // 3. Stream and segment cache remain usable for the final target and cached segment 0.
        let target_stream = stream.clone();
        tokio::task::spawn_blocking(move || {
            let mut target = target_stream
                .open_at(7 * Duration::from_micros((seg_secs * 1e6).round() as u64))
                .unwrap();
            assert_eq!(target.take(4096, 1.0, Vec::new()).len(), 4096);
            assert!(!target.is_interrupted());
            assert!(target.error().is_none());
            drop(target);

            let mut cached = target_stream.open_at(Duration::ZERO).unwrap();
            assert_eq!(cached.take(2048, 1.0, Vec::new()).len(), 2048);
        })
        .await
        .unwrap();

        assert_eq!(
            source.fetch_count(0),
            1,
            "segment 0 must stay cached across seek interrupts"
        );
        stream.cancel();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exhausted_playback_retries_surface_terminal_error_on_decoded() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 8);
        let base = Url::parse("https://cdn.test/cutoff/playlist.m3u8").unwrap();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((
                    base.clone(),
                    synthetic_mp3_playlist(4, seg_secs, &format!("v{call}")),
                ))
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(1) => bail!("502 bad gateway"),
                _ => Ok(seg_bytes.clone()),
            }),
        });

        let stream = Stream::load_with_config(source, fast_config(8, 1024 * 1024, 1))
            .await
            .unwrap();

        tokio::task::spawn_blocking(move || {
            let mut decoded = stream.open().unwrap();
            let mut total = 0usize;
            loop {
                let batch = decoded.take(4096, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                total += batch.len();
            }

            assert!(total > 0, "segment 0 should decode before segment 1 fails");
            assert!(!decoded.is_interrupted());
            let err = decoded
                .error()
                .expect("exhausted playback retries must record a terminal error");
            assert!(
                err.contains("502 bad gateway"),
                "expected root failure in terminal error, got: {err}"
            );

            // Seek to the exact start of segment 2 using the manifest's rounded timestamps.
            decoded.try_seek(stream.duration() / 2).unwrap();
            assert!(decoded.error().is_none());
            assert_eq!(decoded.take(4096, 1.0, Vec::new()).len(), 4096);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_refuses_encrypted_live_and_mpeg_ts_without_retrying() {
        let base = Url::parse("https://cdn.test/bad/playlist.m3u8").unwrap();
        for playlist in [
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4.0,\nseg_0.mp3\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4.0,\nseg_0.mp3\n",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nvar.m3u8\n#EXT-X-ENDLIST\n",
        ] {
            let base = base.clone();
            let text = playlist.to_owned();
            let source = Arc::new(MockSource {
                base_url: base.clone(),
                manifest_calls: AtomicUsize::new(0),
                segment_calls: Mutex::new(Vec::new()),
                manifest_fn: Box::new(move |_| Ok((base.clone(), text.clone()))),
                segment_fn: Box::new(|_| Ok(Bytes::new())),
            });
            assert!(
                Stream::load_with_config(source.clone(), fast_config(4, 1024 * 1024, 1))
                    .await
                    .is_err()
            );
            assert_eq!(source.manifest_count(), 1);
            assert!(source.fetched_paths().is_empty());
        }

        // MPEG-TS bytes served under a VOD playlist must be refused.
        let mut ts = vec![0u8; 188 * 3];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        let ts_bytes = Bytes::from(ts);
        let ts_base = base.clone();
        let source = Arc::new(MockSource {
            base_url: ts_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| {
                Ok((ts_base.clone(), synthetic_mp3_playlist(2, 4.0, "v1")))
            }),
            segment_fn: Box::new(move |_| Ok(ts_bytes.clone())),
        });
        assert!(
            Stream::load_with_config(source.clone(), fast_config(4, 1024 * 1024, 1))
                .await
                .is_err()
        );
        assert_eq!(
            source.fetched_paths().len(),
            1,
            "permanent MPEG-TS refusal must not retry"
        );
        assert_eq!(source.manifest_count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn packed_mp3_retries_short_responses_with_a_bounded_budget() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 9);
        let base = Url::parse("https://cdn.test/transient/playlist.m3u8").unwrap();

        // Transient empty and truncated packed MP3 responses recover within bounded retries.
        let seg0_calls = Arc::new(AtomicUsize::new(0));
        let seg0_counter = seg0_calls.clone();
        let seg1_calls = Arc::new(AtomicUsize::new(0));
        let seg1_counter = seg1_calls.clone();
        let good_seg = seg_bytes.clone();
        let mp3_base = base.clone();
        let source = Arc::new(MockSource {
            base_url: mp3_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((
                    mp3_base.clone(),
                    synthetic_mp3_playlist(2, seg_secs, &format!("v{call}")),
                ))
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => match seg0_counter.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(Bytes::new()),
                    1 => Ok(good_seg.slice(..25)),
                    _ => Ok(good_seg.clone()),
                },
                Some(1) => match seg1_counter.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(good_seg.slice(..12)),
                    _ => Ok(good_seg.clone()),
                },
                _ => Ok(good_seg.clone()),
            }),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(4, 1024 * 1024, 1))
            .await
            .unwrap();
        assert_eq!(seg0_calls.load(Ordering::SeqCst), 3);
        assert_eq!(source.manifest_count(), 2);

        let mut cancel = stream.shared.cancel_tx.subscribe();
        assert!(
            stream
                .shared
                .fetch_segment(1, Instant::now() + RECOVERY_TIMEOUT, &mut cancel, None)
                .await
                .is_ok()
        );
        assert_eq!(seg1_calls.load(Ordering::SeqCst), 2);

        // Permanently empty media segment stops at the configured retry/renewal bound.
        let empty_calls = Arc::new(AtomicUsize::new(0));
        let empty_counter = empty_calls.clone();
        let empty_base = base.clone();
        let empty_source = Arc::new(MockSource {
            base_url: empty_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((
                    empty_base.clone(),
                    synthetic_mp3_playlist(2, seg_secs, &format!("v{call}")),
                ))
            }),
            segment_fn: Box::new(move |_| {
                empty_counter.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::new())
            }),
        });
        let config = fast_config(4, 1024 * 1024, 1);
        assert!(
            Stream::load_with_config(empty_source.clone(), config)
                .await
                .is_err()
        );
        assert_eq!(
            empty_calls.load(Ordering::SeqCst),
            (config.max_renewals + 1) * config.attempts_per_round
        );
        assert_eq!(empty_source.manifest_count(), 1 + config.max_renewals);
    }

    #[tokio::test]
    async fn fmp4_retries_incomplete_bodies_and_rejects_encryption_immediately() {
        let config = fast_config(4, 1024 * 1024, 1);
        let mp4_box = |kind: &[u8; 4], body: &[u8]| {
            let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        let ftyp = mp4_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5");
        let moov = mp4_box(b"moov", &mp4_box(b"mvhd", &[0u8; 20]));
        let mut init_raw = ftyp.clone();
        init_raw.extend_from_slice(&moov);
        let valid_init = Bytes::from(init_raw);
        let mut tfhd_body = 0x00_0010u32.to_be_bytes().to_vec();
        tfhd_body.extend_from_slice(&1u32.to_be_bytes());
        tfhd_body.extend_from_slice(&16u32.to_be_bytes());
        let mut trun_body = 0u32.to_be_bytes().to_vec();
        trun_body.extend_from_slice(&2u32.to_be_bytes());
        let mut traf_body = mp4_box(b"tfhd", &tfhd_body);
        traf_body.extend_from_slice(&mp4_box(b"trun", &trun_body));
        let moof = mp4_box(b"moof", &mp4_box(b"traf", &traf_body));
        let mdat = mp4_box(b"mdat", &[0u8; 32]);
        let mut media_raw = moof.clone();
        media_raw.extend_from_slice(&mdat);
        let valid_media = Bytes::from(media_raw);

        let fmp4_base = Url::parse("https://cdn.test/fmp4-transient/playlist.m3u8").unwrap();
        let fmp4_playlist = |sig: &str| {
            format!(
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4?sig={sig}\"\n#EXTINF:4.0,\nseg_0.m4s?sig={sig}\n#EXT-X-ENDLIST\n"
            )
        };
        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_counter = init_calls.clone();
        let seg_calls = Arc::new(AtomicUsize::new(0));
        let seg_counter = seg_calls.clone();
        let init_ok = valid_init.clone();
        let media_ok = valid_media.clone();
        let fmp4_source = Arc::new(MockSource {
            base_url: fmp4_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| {
                Ok((fmp4_base.clone(), fmp4_playlist(&format!("v{call}"))))
            }),
            segment_fn: Box::new(move |url| {
                if url.path().ends_with("/init.mp4") {
                    match init_counter.fetch_add(1, Ordering::SeqCst) {
                        0 => Ok(Bytes::new()),
                        1 => Ok(init_ok.slice(..ftyp.len())),
                        3 => Ok(Bytes::new()),
                        _ => Ok(init_ok.clone()),
                    }
                } else {
                    match seg_counter.fetch_add(1, Ordering::SeqCst) {
                        0 => Ok(media_ok.slice(..moof.len() + 4)),
                        _ => Ok(media_ok.clone()),
                    }
                }
            }),
        });

        let playlist = Playlist::parse(&fmp4_source.base_url, &fmp4_playlist("v0")).unwrap();
        let mut shared = Shared::new(fmp4_source.clone(), config, playlist);
        let mut cancel_rx = shared.cancel_tx.subscribe();
        let deadline = Instant::now() + RECOVERY_TIMEOUT;
        let fetched_init = shared
            .fetch_init_segment(deadline, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(fetched_init, valid_init);
        shared.init_bytes = Some(fetched_init);
        assert_eq!(init_calls.load(Ordering::SeqCst), 3);
        assert_eq!(fmp4_source.manifest_count(), 1);

        let fetched_media = shared
            .fetch_segment(0, deadline, &mut cancel_rx, None)
            .await
            .unwrap();
        assert_eq!(fetched_media, valid_media);
        assert_eq!(seg_calls.load(Ordering::SeqCst), 2);

        // The next init response is empty. Leave the current grant installed
        // until a subsequent response matches the original initialization.
        let version = lock(&shared.manifest).version;
        assert!(matches!(
            shared
                .renew_manifest(version, deadline, &mut cancel_rx, None)
                .await,
            Err(RenewError::Source(_))
        ));
        assert_eq!(lock(&shared.manifest).version, version);
        assert!(
            shared
                .renew_manifest(version, deadline, &mut cancel_rx, None)
                .await
                .is_ok()
        );
        assert_eq!(lock(&shared.manifest).version, version + 1);

        // Encrypted fMP4 init stays terminal on attempt 1 without retries or renewals.
        let mut enc_init = mp4_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5");
        enc_init.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"pssh", &[0u8; 16])));
        let enc_bytes = Bytes::from(enc_init);
        let enc_base = Url::parse("https://cdn.test/fmp4-enc/playlist.m3u8").unwrap();
        let enc_source = Arc::new(MockSource {
            base_url: enc_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| Ok((enc_base.clone(), fmp4_playlist("v0")))),
            segment_fn: Box::new(move |_| Ok(enc_bytes.clone())),
        });
        assert!(
            Stream::load_with_config(enc_source.clone(), config)
                .await
                .is_err()
        );
        assert_eq!(enc_source.manifest_count(), 1);
        assert_eq!(enc_source.fetched_paths().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn renewal_rejects_media_sequence_shift_before_installation() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 10);
        let base = Url::parse("https://cdn.test/seq-shift/playlist.m3u8").unwrap();

        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| match call {
                0 => Ok((base.clone(), synthetic_mp3_playlist(4, seg_secs, "v1"))),
                _ => Ok((
                    base.clone(),
                    format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:1\n\
                         #EXTINF:{seg_secs:.6},\nseg_0.mp3?sig=v2\n\
                         #EXTINF:{seg_secs:.6},\nseg_1.mp3?sig=v2\n\
                         #EXTINF:{seg_secs:.6},\nseg_2.mp3?sig=v2\n\
                         #EXTINF:{seg_secs:.6},\nseg_3.mp3?sig=v2\n\
                         #EXT-X-ENDLIST\n"
                    ),
                )),
            }),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => Ok(seg_bytes.clone()),
                _ => bail!("403 expired"),
            }),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(8, 1024 * 1024, 1))
            .await
            .unwrap();
        let original_url = lock(&stream.shared.manifest).playlist.segments[2]
            .url
            .clone();

        let mut cancel = stream.shared.cancel_tx.subscribe();
        assert!(matches!(
            stream
                .shared
                .renew_manifest(0, Instant::now() + RECOVERY_TIMEOUT, &mut cancel, None)
                .await,
            Err(RenewError::Incompatible(_))
        ));
        let state = lock(&stream.shared.manifest);
        assert_eq!(state.version, 0, "shifted manifest must not be installed");
        assert_eq!(state.playlist.segments[2].url, original_url);
        assert_eq!(source.manifest_count(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_vod_manifest_retries_on_load_and_renewal_while_live_refuses() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 11);
        let base = Url::parse("https://cdn.test/partial-vod/playlist.m3u8").unwrap();
        let partial_vod = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:{seg_secs:.6},\nseg_0.mp3?sig=v1\n"
        );
        let partial_untyped = format!("#EXTM3U\n#EXTINF:{seg_secs:.6},\nseg_0.mp3?sig=v2\n");

        let seg_ok = seg_bytes.clone();
        let source_base = base.clone();
        let source = Arc::new(MockSource {
            base_url: source_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |call| match call {
                // Attempt 0 during load: truncated VOD missing ENDLIST -> retry.
                0 => Ok((source_base.clone(), partial_vod.clone())),
                // Attempt 1 during load: complete VOD manifest.
                1 => Ok((
                    source_base.clone(),
                    synthetic_mp3_playlist(2, seg_secs, "v1"),
                )),
                // Attempt 2 during renewal: truncated manifest missing ENDLIST -> retryable.
                2 => Ok((source_base.clone(), partial_untyped.clone())),
                // Attempt 3 during renewal: complete renewed manifest.
                _ => Ok((
                    source_base.clone(),
                    synthetic_mp3_playlist(2, seg_secs, "v2"),
                )),
            }),
            segment_fn: Box::new(move |url| match (parse_seg_index(url), url.query()) {
                (Some(0), Some("sig=v1")) => Ok(seg_ok.clone()),
                (Some(1), Some("sig=v2")) => Ok(seg_ok.clone()),
                _ => bail!("403 expired"),
            }),
        });

        let stream = Stream::load_with_config(source.clone(), fast_config(4, 1024 * 1024, 1))
            .await
            .unwrap();
        assert_eq!(source.manifest_count(), 2);

        let mut cancel = stream.shared.cancel_tx.subscribe();
        assert!(
            stream
                .shared
                .fetch_segment(1, Instant::now() + RECOVERY_TIMEOUT, &mut cancel, None)
                .await
                .is_ok()
        );
        assert_eq!(source.manifest_count(), 4);

        // Explicit live EVENT without ENDLIST is refused immediately on both load and renewal.
        let event_base = base.clone();
        let event_source = Arc::new(MockSource {
            base_url: event_base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| {
                Ok((
                    event_base.clone(),
                    format!(
                        "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:{seg_secs:.6},\nseg_0.mp3\n"
                    ),
                ))
            }),
            segment_fn: Box::new(|_| Ok(Bytes::new())),
        });
        assert!(
            Stream::load_with_config(event_source.clone(), fast_config(4, 1024 * 1024, 1))
                .await
                .is_err()
        );
        assert_eq!(event_source.manifest_count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn truncated_extinf_and_untyped_missing_endlist_retry_within_budget() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 15);
        let base = Url::parse("https://cdn.test/partial-retry/playlist.m3u8").unwrap();
        let config = fast_config(4, 1024 * 1024, 1);

        // Both a VOD manifest cut inside its final `#EXTINF:` and an untyped manifest missing
        // `#EXT-X-ENDLIST` recover when a bounded retry returns the complete manifest.
        for partial in [
            format!(
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{seg_secs:.6},\nseg_0.mp3?sig=v1\n#EXTINF:"
            ),
            format!("#EXTM3U\n#EXTINF:{seg_secs:.6},\nseg_0.mp3?sig=v1\n"),
        ] {
            let source_base = base.clone();
            let seg_ok = seg_bytes.clone();
            let source = Arc::new(MockSource {
                base_url: source_base.clone(),
                manifest_calls: AtomicUsize::new(0),
                segment_calls: Mutex::new(Vec::new()),
                manifest_fn: Box::new(move |call| match call {
                    0 => Ok((source_base.clone(), partial.clone())),
                    _ => Ok((
                        source_base.clone(),
                        synthetic_mp3_playlist(2, seg_secs, "v1"),
                    )),
                }),
                segment_fn: Box::new(move |_| Ok(seg_ok.clone())),
            });
            let stream = Stream::load_with_config(source.clone(), config)
                .await
                .unwrap();
            assert_eq!(source.manifest_count(), 2);
            assert_eq!(stream.shared.segment_count(), 2);
        }

        // If every retry stays incomplete or untyped without `#EXT-X-ENDLIST`, loading fails at
        // the configured retry budget without fetching or playing any segment.
        for incomplete in [
            format!(
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{seg_secs:.6},\nseg_0.mp3\n#EXTINF:"
            ),
            format!("#EXTM3U\n#EXTINF:{seg_secs:.6},\nseg_0.mp3\n"),
        ] {
            let source_base = base.clone();
            let source = Arc::new(MockSource {
                base_url: source_base.clone(),
                manifest_calls: AtomicUsize::new(0),
                segment_calls: Mutex::new(Vec::new()),
                manifest_fn: Box::new(move |_| Ok((source_base.clone(), incomplete.clone()))),
                segment_fn: Box::new(|_| Ok(Bytes::new())),
            });
            assert!(
                Stream::load_with_config(source.clone(), config)
                    .await
                    .is_err()
            );
            assert_eq!(source.manifest_count(), 1 + config.initial_manifest_retries);
            assert!(source.fetched_paths().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn packed_mp3_whole_frame_truncation_retries_and_preserves_short_tails() {
        let full_seg = synthetic_mp3_segment(153, 12);
        let truncated_whole_frames = synthetic_mp3_segment(40, 12);
        let short_tail = synthetic_mp3_segment(2, 13);
        let base = Url::parse("https://cdn.test/mp3-dur/playlist.m3u8").unwrap();
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:4.000000,\nseg_0.mp3?sig=v1\n\
             #EXTINF:0.100000,\nseg_1.mp3?sig=v1\n\
             #EXT-X-ENDLIST\n"
            .to_owned();

        let seg0_calls = Arc::new(AtomicUsize::new(0));
        let seg0_counter = seg0_calls.clone();
        let seg1_calls = Arc::new(AtomicUsize::new(0));
        let seg1_counter = seg1_calls.clone();
        let source = Arc::new(MockSource {
            base_url: base.clone(),
            manifest_calls: AtomicUsize::new(0),
            segment_calls: Mutex::new(Vec::new()),
            manifest_fn: Box::new(move |_| Ok((base.clone(), playlist.clone()))),
            segment_fn: Box::new(move |url| match parse_seg_index(url) {
                Some(0) => match seg0_counter.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(truncated_whole_frames.clone()),
                    _ => Ok(full_seg.clone()),
                },
                Some(1) => {
                    seg1_counter.fetch_add(1, Ordering::SeqCst);
                    Ok(short_tail.clone())
                }
                _ => bail!("unexpected segment"),
            }),
        });

        let stream = Stream::load_with_config(source, fast_config(4, 1024 * 1024, 1))
            .await
            .unwrap();
        assert_eq!(
            seg0_calls.load(Ordering::SeqCst),
            2,
            "whole-frame truncated segment 0 must retry instead of caching short prefix"
        );

        // Short final tail segment passes on the first attempt without spurious retries.
        let mut cancel = stream.shared.cancel_tx.subscribe();
        assert!(
            stream
                .shared
                .fetch_segment(1, Instant::now() + RECOVERY_TIMEOUT, &mut cancel, None)
                .await
                .is_ok()
        );
        assert_eq!(seg1_calls.load(Ordering::SeqCst), 1);

        // Seeking into the second half of segment 0 succeeds against the cached full payload
        // and continues through the cached short tail without refetching segment 1.
        let seek_stream = stream.clone();
        tokio::task::spawn_blocking(move || {
            let mut decoded = seek_stream.open_at(Duration::from_millis(2_500)).unwrap();
            let mut total = 0usize;
            loop {
                let batch = decoded.take(4096, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                total += batch.len();
            }
            assert!(total > 4096);
            assert!(decoded.error().is_none());
        })
        .await
        .unwrap();
        assert_eq!(seg1_calls.load(Ordering::SeqCst), 1);
    }

    /// Async mock source with configurable per-call delays for stale-URL renewal and timeout tests.
    struct DelayedRenewalSource {
        base_url: Url,
        seg_secs: f64,
        seg_bytes: Bytes,
        stale_delay: Duration,
        renew_delay: Duration,
        stall_index: Option<usize>,
        manifest_calls: AtomicUsize,
    }

    #[async_trait]
    impl Source for DelayedRenewalSource {
        async fn manifest(&self) -> Result<(Url, String)> {
            let call = self.manifest_calls.fetch_add(1, Ordering::SeqCst);
            if call > 0 {
                tokio::time::sleep(self.renew_delay).await;
            }
            let sig = match call {
                0 => "v1",
                _ => "v2",
            };
            Ok((
                self.base_url.clone(),
                synthetic_mp3_playlist(3, self.seg_secs, sig),
            ))
        }

        async fn segment(&self, url: &Url) -> Result<Bytes> {
            let idx = parse_seg_index(url).unwrap();
            if self.stall_index == Some(idx) {
                std::future::pending::<()>().await;
            }
            if idx >= 1 && url.query() == Some("sig=v1") {
                tokio::time::sleep(self.stale_delay).await;
                bail!("503 stale url");
            }
            Ok(self.seg_bytes.clone())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_recovery_deadline_allows_slow_renewal_and_bounds_stalls() {
        let seg_secs = 20.0 * 1152.0 / 44_100.0;
        let seg_bytes = synthetic_mp3_segment(20, 14);
        let base = Url::parse("https://cdn.test/deadline/playlist.m3u8").unwrap();

        // 1. Two slow stale-URL failures + slow renewal finish within `recovery_timeout` and
        //    deliver seamlessly to the blocked reader.
        let slow_source = Arc::new(DelayedRenewalSource {
            base_url: base.clone(),
            seg_secs,
            seg_bytes: seg_bytes.clone(),
            stale_delay: Duration::from_millis(45),
            renew_delay: Duration::from_millis(60),
            stall_index: None,
            manifest_calls: AtomicUsize::new(0),
        });
        let mut config = fast_config(4, 1024 * 1024, 1);
        config.recovery_timeout = Duration::from_millis(500);

        let stream = Stream::load_with_config(slow_source.clone(), config)
            .await
            .unwrap();
        let (total, interrupted, error) = tokio::task::spawn_blocking(move || {
            let mut decoded = stream.open().unwrap();
            let mut total = 0usize;
            loop {
                let batch = decoded.take(4096, 1.0, Vec::new());
                if batch.is_empty() {
                    break;
                }
                total += batch.len();
            }
            (
                total,
                decoded.is_interrupted(),
                decoded.error().map(str::to_owned),
            )
        })
        .await
        .unwrap();
        assert!(!interrupted);
        assert!(error.is_none(), "expected renewal recovery, got: {error:?}");
        assert_eq!(slow_source.manifest_calls.load(Ordering::SeqCst), 2);
        let expected = (3 * 20 * 1152 * 2) as f64;
        assert!((total as f64 - expected).abs() / expected < 0.05);

        // 2. A permanently stalled segment hits the shared recovery deadline promptly on both
        //    continuous playback and on-demand seeks.
        let stalled_source = Arc::new(DelayedRenewalSource {
            base_url: base,
            seg_secs,
            seg_bytes,
            stale_delay: Duration::ZERO,
            renew_delay: Duration::ZERO,
            stall_index: Some(1),
            manifest_calls: AtomicUsize::new(0),
        });
        let mut tight = fast_config(4, 1024 * 1024, 1);
        tight.recovery_timeout = Duration::from_millis(90);

        let stream = Stream::load_with_config(stalled_source, tight)
            .await
            .unwrap();
        let seek_stream = stream.clone();
        let (elapsed, interrupted, error, seek_err) = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let mut decoded = stream.open().unwrap();
            let _ = decoded.take(200_000, 1.0, Vec::new());
            let elapsed = started.elapsed();
            let interrupted = decoded.is_interrupted();
            let error = decoded.error().map(str::to_owned);
            let seek_err = seek_stream.open_at(Duration::from_secs_f64(seg_secs * 1.5));
            (elapsed, interrupted, error, seek_err.is_err())
        })
        .await
        .unwrap();
        assert!(
            elapsed < Duration::from_secs(2),
            "stalled read exceeded shared recovery bound: {elapsed:?}"
        );
        assert!(!interrupted);
        assert!(
            error.as_deref().is_some_and(|e| e.contains("timed out")),
            "expected timeout error, got: {error:?}"
        );
        assert!(seek_err, "stalled on-demand seek must also time out");
    }

    /// Serves an in-memory map of files produced locally by `ffmpeg` without touching disk during
    /// playback.
    struct MemoryFixtureSource {
        base_url: Url,
        playlist_text: String,
        files: HashMap<String, Bytes>,
        fetched: Mutex<Vec<String>>,
        expire_before_renew: Option<usize>,
        manifest_calls: AtomicUsize,
    }

    impl MemoryFixtureSource {
        fn from_dir(dir: &Path, playlist_file: &str, expire_at_index: Option<usize>) -> Self {
            let playlist_text = std::fs::read_to_string(dir.join(playlist_file)).unwrap();
            let mut files = HashMap::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name != playlist_file {
                    let bytes = Bytes::from(std::fs::read(entry.path()).unwrap());
                    files.insert(name, bytes);
                }
            }
            Self {
                base_url: Url::parse("https://fixture.local/hls/playlist.m3u8").unwrap(),
                playlist_text,
                files,
                fetched: Mutex::new(Vec::new()),
                expire_before_renew: expire_at_index,
                manifest_calls: AtomicUsize::new(0),
            }
        }

        fn fetched_names(&self) -> Vec<String> {
            lock(&self.fetched).clone()
        }
    }

    #[async_trait]
    impl Source for MemoryFixtureSource {
        async fn manifest(&self) -> Result<(Url, String)> {
            let call = self.manifest_calls.fetch_add(1, Ordering::SeqCst);
            let tagged = self
                .playlist_text
                .lines()
                .map(|line| {
                    let trimmed = line.trim();
                    if trimmed.starts_with("#EXT-X-MAP:") {
                        trimmed.replace("init.mp4", &format!("init.mp4?sig=v{call}"))
                    } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        format!("{trimmed}?sig=v{call}")
                    } else {
                        trimmed.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok((self.base_url.clone(), tagged))
        }

        async fn segment(&self, url: &Url) -> Result<Bytes> {
            let name = url
                .path()
                .rsplit('/')
                .next()
                .context("missing file name")?
                .to_owned();
            lock(&self.fetched).push(name.clone());
            if let Some(expire_idx) = self.expire_before_renew
                && url.query() == Some("sig=v0")
                && name
                    .strip_prefix("seg_")
                    .and_then(|rest| rest.split('.').next())
                    .and_then(|num| num.parse::<usize>().ok())
                    .is_some_and(|idx| idx >= expire_idx)
            {
                bail!("403 expired fixture url");
            }
            url.query()
                .and_then(|query| self.files.get(&format!("{name}?{query}")))
                .or_else(|| self.files.get(&name))
                .cloned()
                .with_context(|| format!("missing fixture file {name}"))
        }
    }

    fn has_encoder(name: &str) -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .is_ok_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|line| line.split_whitespace().nth(1) == Some(name))
            })
    }

    /// Computes Goertzel power at `target_hz` on mono-summed interleaved stereo samples.
    fn goertzel_power(samples: &[f32], channels: usize, sample_rate: u32, target_hz: f64) -> f64 {
        let omega = 2.0 * std::f64::consts::PI * target_hz / f64::from(sample_rate);
        let coeff = 2.0 * omega.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for frame in samples.chunks_exact(channels) {
            let mono = f64::from(frame[0]);
            let s0 = mono + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        s1 * s1 + s2 * s2 - coeff * s1 * s2
    }

    /// Identifies which candidate tone in `candidates` dominates `samples`.
    fn dominant_tone(
        samples: &[f32],
        channels: usize,
        sample_rate: u32,
        candidates: &[f64],
    ) -> f64 {
        candidates
            .iter()
            .copied()
            .max_by(|a, b| {
                let pa = goertzel_power(samples, channels, sample_rate, *a);
                let pb = goertzel_power(samples, channels, sample_rate, *b);
                pa.total_cmp(&pb)
            })
            .unwrap()
    }

    /// Generates a 48-second stereo WAV with four distinct 12-second sine bands
    /// (300, 600, 900, 1200 Hz) so seeks can be verified by frequency.
    fn generate_multitone_wav(dir: &Path) -> std::path::PathBuf {
        let wav = dir.join("tones.wav");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=300:sample_rate=44100:duration=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=600:sample_rate=44100:duration=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=900:sample_rate=44100:duration=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1200:sample_rate=44100:duration=12",
                "-filter_complex",
                "[0:a][1:a][2:a][3:a]concat=n=4:v=0:a=1[a]",
                "-map",
                "[a]",
                "-ac",
                "2",
                "-ar",
                "44100",
            ])
            .arg(&wav)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed generating tones.wav");
        wav
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ffmpeg_fmp4_aac_continuous_decode_seek_and_renewal() {
        if !has_encoder("aac") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = generate_multitone_wav(dir.path());
        let hls_dir = dir.path().join("fmp4");
        std::fs::create_dir_all(&hls_dir).unwrap();
        let status = Command::new("ffmpeg")
            .current_dir(&hls_dir)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&wav)
            .args([
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-f",
                "hls",
                "-hls_time",
                "4",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_segment_filename",
                "seg_%03d.m4s",
                "playlist.m3u8",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed generating fMP4 AAC HLS");

        let mut fixture = MemoryFixtureSource::from_dir(&hls_dir, "playlist.m3u8", Some(10));
        fixture
            .files
            .insert("init.mp4?sig=v2".into(), Bytes::from_static(b"changed map"));
        let source = Arc::new(fixture);
        let load_start = Instant::now();
        let stream = Stream::load_with_config(source.clone(), fast_config(6, 4 * 1024 * 1024, 3))
            .await
            .unwrap();
        let load_ms = load_start.elapsed().as_millis();
        assert!(
            stream.duration().abs_diff(Duration::from_secs(48)) < Duration::from_millis(200),
            "unexpected fMP4 duration: {:?}",
            stream.duration()
        );
        assert_eq!(source.fetched_names(), vec!["init.mp4", "seg_000.m4s"]);

        let tones = [300.0, 600.0, 900.0, 1200.0];
        let stream_audio = stream.clone();
        let source_audio = source.clone();
        let (seek_ms, continuous_zero_run, tail_secs) = tokio::task::spawn_blocking(move || {
            let mut decoded = stream_audio.open().unwrap();
            let channels = usize::from(decoded.channels());
            let rate = decoded.sample_rate();
            assert_eq!((channels, rate), (2, 44_100));

            // Decode across segment 0 -> 1 boundary (5 seconds) and verify seam continuity.
            let five_secs = 5 * rate as usize * channels;
            let head = decoded.take(five_secs, 1.0, Vec::with_capacity(five_secs));
            assert_eq!(head.len(), five_secs);
            assert_eq!(
                dominant_tone(
                    &head[rate as usize * channels..2 * rate as usize * channels],
                    channels,
                    rate,
                    &tones
                ),
                300.0
            );
            let seam = 4 * rate as usize * channels;
            let window =
                &head[seam - rate as usize * channels / 5..seam + rate as usize * channels / 5];
            let longest_zero_run = window
                .split(|sample| sample.abs() > 1e-4)
                .map(<[f32]>::len)
                .max()
                .unwrap_or(0);
            assert!(
                longest_zero_run < channels * 64,
                "silence gap of {longest_zero_run} samples at fMP4 segment seam"
            );

            // Seek directly to 38 s (1200 Hz band, segment 9 + 2 s); triggers renewal at seg 10.
            let seek_start = Instant::now();
            decoded.try_seek(Duration::from_secs(38)).unwrap();
            let seek_ms = seek_start.elapsed().as_millis();

            let mut tail = Vec::new();
            loop {
                let before = tail.len();
                tail = decoded.take(8192, 1.0, tail);
                if tail.len() == before {
                    break;
                }
            }
            let half_sec = rate as usize * channels / 2;
            assert_eq!(
                dominant_tone(&tail[..half_sec], channels, rate, &tones),
                1200.0
            );
            let tail_secs = tail.len() as f64 / (rate as f64 * channels as f64);
            assert!(
                (tail_secs - 10.0).abs() < 0.25,
                "expected ~10 s remaining after seek to 38 s, got {tail_secs:.3} s"
            );

            // Middle segments (e.g. seg_005, seg_006, seg_007) were skipped during direct seek.
            let names: HashSet<String> = source_audio.fetched_names().into_iter().collect();
            assert!(!names.contains("seg_005.m4s"));
            assert!(!names.contains("seg_006.m4s"));
            assert!(!names.contains("seg_007.m4s"));

            // Seek backward to 26 s (900 Hz band).
            decoded.try_seek(Duration::from_secs(26)).unwrap();
            let mid = decoded.take(half_sec, 1.0, Vec::with_capacity(half_sec));
            assert_eq!(dominant_tone(&mid, channels, rate, &tones), 900.0);

            (seek_ms, longest_zero_run, tail_secs)
        })
        .await
        .unwrap();

        assert_eq!(
            source.manifest_calls.load(Ordering::SeqCst),
            2,
            "expired seg_010 should have renewed the fMP4 manifest once"
        );
        assert_eq!(
            source
                .fetched_names()
                .iter()
                .filter(|name| *name == "init.mp4")
                .count(),
            2
        );

        // The second renewal changes the map but keeps the timeline.
        let mut cancel = stream.shared.cancel_tx.subscribe();
        assert!(matches!(
            stream
                .shared
                .renew_manifest(1, Instant::now() + RECOVERY_TIMEOUT, &mut cancel, None)
                .await,
            Err(RenewError::Incompatible(_))
        ));
        assert_eq!(lock(&stream.shared.manifest).version, 1);
        eprintln!(
            "hls measurement [fMP4 AAC]: load={load_ms}ms seek={seek_ms}ms seam_zero_run={continuous_zero_run} tail={tail_secs:.3}s"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ffmpeg_packed_mp3_continuous_decode_seek_and_mpeg_ts_refusal() {
        if !has_encoder("libmp3lame") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = generate_multitone_wav(dir.path());
        let mp3_dir = dir.path().join("mp3");
        std::fs::create_dir_all(&mp3_dir).unwrap();
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&wav)
            .args([
                "-c:a",
                "libmp3lame",
                "-b:a",
                "128k",
                "-f",
                "segment",
                "-segment_time",
                "4",
                "-segment_list_type",
                "m3u8",
                "-segment_format",
                "mp3",
                "-segment_list",
            ])
            .arg(mp3_dir.join("playlist.m3u8"))
            .arg(mp3_dir.join("seg_%03d.mp3"))
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed generating packed MP3 HLS");

        let source = Arc::new(MemoryFixtureSource::from_dir(
            &mp3_dir,
            "playlist.m3u8",
            None,
        ));
        let load_start = Instant::now();
        let stream = Stream::load_with_config(source.clone(), fast_config(6, 4 * 1024 * 1024, 3))
            .await
            .unwrap();
        let load_ms = load_start.elapsed().as_millis();
        assert_eq!(source.fetched_names(), vec!["seg_000.mp3"]);

        let tones = [300.0, 600.0, 900.0, 1200.0];
        let stream_audio = stream.clone();
        let source_audio = source.clone();
        let (seek_ms, seam_zero_run, tail_secs) = tokio::task::spawn_blocking(move || {
            let mut decoded = stream_audio.open().unwrap();
            let channels = usize::from(decoded.channels());
            let rate = decoded.sample_rate();
            assert_eq!((channels, rate), (2, 44_100));

            let five_secs = 5 * rate as usize * channels;
            let head = decoded.take(five_secs, 1.0, Vec::with_capacity(five_secs));
            assert_eq!(head.len(), five_secs);
            assert_eq!(
                dominant_tone(
                    &head[rate as usize * channels..2 * rate as usize * channels],
                    channels,
                    rate,
                    &tones
                ),
                300.0
            );
            let seam = 4 * rate as usize * channels;
            let window =
                &head[seam - rate as usize * channels / 5..seam + rate as usize * channels / 5];
            let longest_zero_run = window
                .split(|sample| sample.abs() > 1e-4)
                .map(<[f32]>::len)
                .max()
                .unwrap_or(0);
            assert!(
                longest_zero_run < channels * 64,
                "silence gap of {longest_zero_run} samples at MP3 segment seam"
            );

            // Direct seek to 38 s (1200 Hz band).
            let seek_start = Instant::now();
            decoded.try_seek(Duration::from_secs(38)).unwrap();
            let seek_ms = seek_start.elapsed().as_millis();

            let mut tail = Vec::new();
            loop {
                let before = tail.len();
                tail = decoded.take(8192, 1.0, tail);
                if tail.len() == before {
                    break;
                }
            }
            let half_sec = rate as usize * channels / 2;
            assert_eq!(
                dominant_tone(&tail[..half_sec], channels, rate, &tones),
                1200.0
            );
            let tail_secs = tail.len() as f64 / (rate as f64 * channels as f64);
            assert!(
                (tail_secs - 10.0).abs() < 0.3,
                "expected ~10 s remaining after MP3 seek to 38 s, got {tail_secs:.3} s"
            );

            let names: HashSet<String> = source_audio.fetched_names().into_iter().collect();
            assert!(!names.contains("seg_005.mp3"));
            assert!(!names.contains("seg_006.mp3"));
            assert!(!names.contains("seg_007.mp3"));

            // Seek to 14 s (600 Hz band).
            decoded.try_seek(Duration::from_secs(14)).unwrap();
            let mid = decoded.take(half_sec, 1.0, Vec::with_capacity(half_sec));
            assert_eq!(dominant_tone(&mid, channels, rate, &tones), 600.0);

            (seek_ms, longest_zero_run, tail_secs)
        })
        .await
        .unwrap();

        eprintln!(
            "hls measurement [packed MP3]: load={load_ms}ms seek={seek_ms}ms seam_zero_run={seam_zero_run} tail={tail_secs:.3}s"
        );

        // The separate transport-stream fixture also needs the AAC encoder.
        if !has_encoder("aac") {
            return;
        }
        // Also verify real ffmpeg MPEG-TS HLS is refused cleanly.
        let ts_dir = dir.path().join("ts");
        std::fs::create_dir_all(&ts_dir).unwrap();
        let ts_status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&wav)
            .args([
                "-t",
                "6",
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_time",
                "3",
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                "mpegts",
                "-hls_segment_filename",
            ])
            .arg(ts_dir.join("seg_%03d.ts"))
            .arg(ts_dir.join("playlist.m3u8"))
            .status()
            .unwrap();
        assert!(ts_status.success());

        let ts_source = Arc::new(MemoryFixtureSource::from_dir(
            &ts_dir,
            "playlist.m3u8",
            None,
        ));
        assert!(
            Stream::load_with_config(ts_source, fast_config(4, 1024 * 1024, 1))
                .await
                .is_err(),
            "MPEG-TS HLS must be refused"
        );
    }
}
