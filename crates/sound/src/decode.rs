//! The decoders the engine's audio thread pulls samples from.
//!
//! Generic code is compiled in the crate that names its types, at that crate's optimisation
//! level. Providers live in crates built without the sound path's optimisations, so a decoder over
//! a provider's own reader type would decode every sample in an unoptimised loop. [`Media`] puts
//! any reader behind one type instead, and [`Decoded`] holds the decoder over it, so the decoder
//! and the loop that drains it are compiled here, whoever opened them.

use std::io::{self, IoSliceMut, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Result, bail, ensure};

use rodio::Source;
use rodio::decoder::DecoderBuilder;
use rodio::source::SeekError;

use crate::aac::Aac;
use crate::audio::Trimmed;
use crate::hls::HlsDecoder;
use crate::opus::Opus;
use crate::stream::{ReadCancel, Reader, Stream};
use crate::{hls, ranged};

/// Wakes a decoder blocked on network data without discarding a reusable load.
#[derive(Clone)]
pub enum Interrupter {
    Hls(hls::Interrupter),
    Progressive(Arc<Progressive>),
    Placed(Arc<Placed>),
}

/// The generation captured while the engine still owns the seek command lock.
pub enum PreparedSeek {
    Hls(hls::PreparedSeek),
    Progressive(Arc<Progressive>, Arc<ReadCancel>),
    Placed(Arc<Placed>, Arc<ReadCancel>),
}

/// One plain file and its optional byte-range index. All reopens share the spool.
pub struct Progressive {
    name: &'static str,
    duration: Duration,
    stream: Stream,
    file: Option<Arc<ranged::File>>,
    cancel: Mutex<Arc<ReadCancel>>,
}

/// A provider's own way of placing a decoder in a stream, such as splicing the file's header
/// onto the segment that holds the position. It is handed the stream to read, an `open` that
/// builds the decoder over one reader, and where to start, and answers the decoder with what to
/// trim from its front and how much to keep after that.
type Place = dyn Fn(&Stream, &mut dyn FnMut(Reader) -> Option<Decoder>, Duration) -> Option<Placement>
    + Send
    + Sync;

/// The decoder [`Place`] opened, what to skip from its front, and how much to keep after that.
pub type Placement = (Decoder, Duration, Option<Duration>);

/// The decoder every provider's reader ends up behind.
pub type Decoder = rodio::Decoder<'static, Media>;

/// A stream whose decoder the provider places itself. Every open reads through a cancellation
/// of its own, so a stop, seek or load interrupts a read blocked on the network, and a read that
/// fails ends the decoder with that error rather than as if the track were over.
pub struct Placed {
    name: &'static str,
    stream: Stream,
    place: Box<Place>,
    cancel: Mutex<Arc<ReadCancel>>,
}

/// A reader can fail while the decoder still has buffered samples to play.
type ReadError = Arc<OnceLock<String>>;

/// Wraps a progressive stream reader to retain I/O errors that `rodio` turns into EOF.
struct TrackedReader {
    reader: Reader,
    cancel: Arc<ReadCancel>,
    error: ReadError,
}

impl Progressive {
    pub fn new(
        name: &'static str,
        duration: Duration,
        stream: Stream,
        file: Option<Arc<ranged::File>>,
    ) -> Self {
        Self {
            name,
            duration,
            stream,
            file,
            cancel: Mutex::default(),
        }
    }

    pub async fn finished(&self) {
        self.stream.finished().await;
    }

    /// A failed preload must be fetched again before it can play in full.
    pub fn spoiled(&self) -> bool {
        self.stream.failed().is_some()
    }

    #[cfg(test)]
    pub(crate) fn current_cancel(&self) -> Arc<ReadCancel> {
        self.cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn open(self: Arc<Self>, at: Duration, cancel: Arc<ReadCancel>) -> Result<Decoded> {
        ensure!(!cancel.cancelled(), "progressive seek interrupted");
        let mut stream = self.stream.clone();
        stream.cancel = Some(cancel.clone());
        if !self.duration.is_zero() && at >= self.duration {
            if let Some(reason) = stream.failed() {
                bail!("{reason}");
            }
            let error = ReadError::default();
            let tracked = TrackedReader {
                reader: stream.reader(),
                cancel: cancel.clone(),
                error: error.clone(),
            };
            let Some(decoder) = ranged::forward(self.name, tracked) else {
                ensure!(!cancel.cancelled(), "progressive seek interrupted");
                bail!(
                    "{}",
                    error
                        .get()
                        .map_or("cannot open progressive audio", String::as_str)
                );
            };
            ensure!(!cancel.cancelled(), "progressive seek interrupted");
            if let Some(reason) = error.get().cloned().or_else(|| stream.failed()) {
                bail!("{reason}");
            }
            return Ok(Decoded {
                inner: Inner::Trimmed(Trimmed::new(decoder, Duration::ZERO, Some(Duration::ZERO))),
                progressive: Some(ProgressiveState {
                    handle: Interrupter::Progressive(self),
                    cancel,
                    reader_error: error,
                    error: None,
                }),
            });
        }
        // A range probe can be discarded and retried. Only the last reader
        // opened by the selected path owns the decoder's terminal error.
        let mut error = ReadError::default();
        let mut open = |reader| {
            error = ReadError::default();
            let tracked = TrackedReader {
                reader,
                cancel: cancel.clone(),
                error: error.clone(),
            };
            ranged::forward(self.name, tracked)
        };
        let entered = self
            .file
            .as_ref()
            .and_then(|file| file.enter(&stream, self.duration, at, &mut open));
        let (decoder, skip) = match entered {
            Some((decoder, start)) => (decoder, at.saturating_sub(start)),
            None => {
                ensure!(!cancel.cancelled(), "progressive seek interrupted");
                let Some(decoder) = open(stream.reader()) else {
                    ensure!(!cancel.cancelled(), "progressive seek interrupted");
                    bail!(
                        "{}",
                        error
                            .get()
                            .map_or("cannot open progressive audio", String::as_str)
                    );
                };
                (decoder, at)
            }
        };
        let mut trimmed = Trimmed::new(decoder, skip, None);
        let reached = trimmed.prime(|| cancel.cancelled());
        ensure!(!cancel.cancelled(), "progressive seek interrupted");
        if reached.is_none() {
            if let Some(reason) = error.get() {
                bail!("{reason}");
            }
            bail!("progressive audio ended before the seek target");
        }
        Ok(Decoded {
            inner: Inner::Trimmed(trimmed),
            progressive: Some(ProgressiveState {
                handle: Interrupter::Progressive(self),
                cancel,
                reader_error: error,
                error: None,
            }),
        })
    }
}

impl Placed {
    pub fn new(
        name: &'static str,
        stream: Stream,
        place: impl Fn(
            &Stream,
            &mut dyn FnMut(Reader) -> Option<Decoder>,
            Duration,
        ) -> Option<Placement>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            name,
            stream,
            place: Box::new(place),
            cancel: Mutex::default(),
        }
    }

    fn open(self: Arc<Self>, at: Duration, cancel: Arc<ReadCancel>) -> Result<Decoded> {
        ensure!(!cancel.cancelled(), "{} open interrupted", self.name);
        let mut stream = self.stream.clone();
        stream.cancel = Some(cancel.clone());
        // As in Progressive::open, a discarded probe's reader must not own the decoder's error.
        let mut error = ReadError::default();
        let mut open = |reader| {
            error = ReadError::default();
            let tracked = TrackedReader {
                reader,
                cancel: cancel.clone(),
                error: error.clone(),
            };
            ranged::forward(self.name, tracked)
        };
        let placed = (self.place)(&stream, &mut open, at);
        ensure!(!cancel.cancelled(), "{} open interrupted", self.name);
        let Some((decoder, skip, take)) = placed else {
            match error.get() {
                Some(reason) => bail!("{reason}"),
                None => bail!("cannot open {} audio", self.name),
            }
        };
        Ok(Decoded {
            inner: Inner::Trimmed(Trimmed::new(decoder, skip, take)),
            progressive: Some(ProgressiveState {
                handle: Interrupter::Placed(self),
                cancel,
                reader_error: error,
                error: None,
            }),
        })
    }
}

impl Read for TrackedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.reader.read(buf) {
            // An I/O error makes the decoder discard its buffered frames. Let it
            // drain them as at EOF, then surface the failure through Decoded::error.
            Err(error)
                if !self.cancel.cancelled() && error.kind() != io::ErrorKind::Interrupted =>
            {
                self.error.get_or_init(|| error.to_string());
                Ok(0)
            }
            result => result,
        }
    }
}

impl Seek for TrackedReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.reader.seek(pos)
    }
}

impl Interrupter {
    pub fn interrupt(&self) {
        match self {
            Self::Hls(handle) => handle.interrupt(),
            Self::Progressive(file) => retire(&file.cancel),
            Self::Placed(placed) => retire(&placed.cancel),
        }
    }

    pub fn prepare_seek(&self) -> PreparedSeek {
        match self {
            Self::Hls(handle) => PreparedSeek::Hls(handle.prepare_seek()),
            Self::Progressive(file) => {
                PreparedSeek::Progressive(file.clone(), current(&file.cancel))
            }
            Self::Placed(placed) => PreparedSeek::Placed(placed.clone(), current(&placed.cancel)),
        }
    }
}

impl PreparedSeek {
    pub fn open(self, at: Duration) -> Result<Decoded> {
        match self {
            Self::Hls(seek) => seek.open(at),
            Self::Progressive(file, cancel) => file.open(at, cancel),
            Self::Placed(placed, cancel) => placed.open(at, cancel),
        }
    }
}

/// A provider's reader, put behind one type so the decoder over it is the same type for every
/// provider. Every read and seek goes straight through to the reader.
pub struct Media(Box<dyn Readable>);

/// What a decoder reads from.
trait Readable: Read + Seek + Send + Sync {}

impl<T: Read + Seek + Send + Sync> Readable for T {}

impl Media {
    pub fn new(reader: impl Read + Seek + Send + Sync + 'static) -> Self {
        Self(Box::new(reader))
    }
}

impl Read for Media {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        self.0.read_vectored(bufs)
    }

    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        self.0.read_to_end(buf)
    }

    fn read_to_string(&mut self, buf: &mut String) -> io::Result<usize> {
        self.0.read_to_string(buf)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact(buf)
    }
}

impl Seek for Media {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        self.0.stream_position()
    }

    fn seek_relative(&mut self, offset: i64) -> io::Result<()> {
        self.0.seek_relative(offset)
    }
}

/// A rodio decoder builder with Musicat's own AAC and Opus decoders in place of the ones rodio
/// brings. Every track a provider decodes is opened through it.
pub fn builder() -> DecoderBuilder<Media> {
    rodio::Decoder::builder()
        .with_symphonia_decoder::<Aac>()
        .with_symphonia_decoder::<Opus>()
}

/// A track's decoder as the engine plays it: every sample the decoder yields, or the part of
/// them an MP4 edit list says should be heard.
pub struct Decoded {
    inner: Inner,
    progressive: Option<ProgressiveState>,
}

/// Per-decoder state for a progressive or placed stream: the handle that reopens it, its
/// cancellation token, active reader error slot, and latched terminal playback error.
struct ProgressiveState {
    handle: Interrupter,
    cancel: Arc<ReadCancel>,
    reader_error: ReadError,
    error: Option<String>,
}

enum Inner {
    Whole(Decoder),
    Trimmed(Trimmed<Decoder>),
    Hls(Box<HlsDecoder>),
}

impl Decoded {
    /// Every sample `decoder` yields.
    pub fn new(decoder: Decoder) -> Self {
        Self {
            inner: Inner::Whole(decoder),
            progressive: None,
        }
    }

    /// The samples of `decoder` from `skip` on, and only the `take` that follow when it is
    /// given, as [`Trimmed`] cuts them.
    pub fn trimmed(decoder: Decoder, skip: Duration, take: Option<Duration>) -> Self {
        Self {
            inner: Inner::Trimmed(Trimmed::new(decoder, skip, take)),
            progressive: None,
        }
    }

    /// An incremental VOD HLS decoder that seeks directly via `#EXTINF` timestamps.
    pub(crate) fn hls(decoder: HlsDecoder) -> Self {
        Self {
            inner: Inner::Hls(Box::new(decoder)),
            progressive: None,
        }
    }

    pub fn channels(&self) -> u16 {
        match &self.inner {
            Inner::Whole(decoder) => decoder.channels().get(),
            Inner::Trimmed(trimmed) => trimmed.channels().get(),
            Inner::Hls(hls) => hls.channels(),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match &self.inner {
            Inner::Whole(decoder) => decoder.sample_rate().get(),
            Inner::Trimmed(trimmed) => trimmed.sample_rate().get(),
            Inner::Hls(hls) => hls.sample_rate(),
        }
    }

    pub fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        match &mut self.inner {
            Inner::Whole(decoder) => decoder.try_seek(position),
            Inner::Trimmed(trimmed) => trimmed.try_seek(position),
            Inner::Hls(hls) => hls.try_seek(position),
        }
    }

    /// A handle that interrupts blocking reads or seeks on this decoder from another thread, when
    /// the decoder can block on incremental network fetches.
    pub fn interrupter(&self) -> Option<Interrupter> {
        match &self.inner {
            Inner::Whole(_) | Inner::Trimmed(_) => {
                self.progressive.as_ref().map(|state| state.handle.clone())
            }
            Inner::Hls(hls) => Some(Interrupter::Hls(hls.interrupter())),
        }
    }

    /// Whether decoding stopped because an [`Interrupter`] interrupted an active read or seek.
    pub fn is_interrupted(&self) -> bool {
        match &self.inner {
            Inner::Whole(_) | Inner::Trimmed(_) => self
                .progressive
                .as_ref()
                .is_some_and(|state| state.cancel.cancelled()),
            Inner::Hls(hls) => hls.is_interrupted(),
        }
    }

    /// The terminal playback error that stopped this decoder early, if any.
    pub fn error(&self) -> Option<&str> {
        match &self.inner {
            Inner::Whole(_) | Inner::Trimmed(_) => self
                .progressive
                .as_ref()
                .filter(|state| !state.cancel.cancelled())
                .and_then(|state| state.error.as_deref()),
            Inner::Hls(hls) => hls.error(),
        }
    }

    /// Pulls up to `wanted` samples onto the end of `samples`, each multiplied by `gain`, and
    /// hands the buffer back. Fewer than `wanted` means the track ended, was interrupted by an
    /// [`Interrupter`], or stopped with [`Decoded::error`].
    pub fn take(&mut self, wanted: usize, gain: f32, samples: Vec<f32>) -> Vec<f32> {
        let before = samples.len();
        let samples = match &mut self.inner {
            Inner::Whole(decoder) => fill(decoder, wanted, gain, samples),
            Inner::Trimmed(trimmed) => fill(trimmed, wanted, gain, samples),
            Inner::Hls(hls) => return hls.take(wanted, gain, samples),
        };
        if samples.len() - before < wanted
            && let Some(state) = &mut self.progressive
            && !state.cancel.cancelled()
            && state.error.is_none()
        {
            state.error = state.reader_error.get().cloned();
        }
        samples
    }
}

/// Cancels the reads of the decoder open on `slot` and leaves a fresh cancellation for the next.
fn retire(slot: &Mutex<Arc<ReadCancel>>) {
    std::mem::take(&mut *slot.lock().unwrap_or_else(PoisonError::into_inner)).cancel();
}

/// The cancellation the next open on `slot` reads through.
fn current(slot: &Mutex<Arc<ReadCancel>>) -> Arc<ReadCancel> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// [`Decoded::take`] for one kind of source.
fn fill(source: &mut impl Source, wanted: usize, gain: f32, mut samples: Vec<f32>) -> Vec<f32> {
    for sample in source.by_ref().take(wanted) {
        samples.push(sample * gain);
    }
    samples
}
