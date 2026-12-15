//! Downloads of one file from a byte part way into it, which is what lets a seek past the
//! progressive download start reading at its target instead of waiting for the download to get
//! there.
//!
//! [`Resuming`] is one ranged download that asks again from the first missing byte when the
//! connection drops, and never splices two different files together. [`Reach`] is what a loaded
//! track keeps to serve a seek: it reads the main [`Stream`] when that has the byte or is close
//! to it, reuses the last download a seek started when that one covers it, and otherwise starts
//! a new one there, seeded with the file's head so a decoder opens over it as over the whole
//! file. A provider that knows the byte of a position calls [`Reach::exact`]. One that only knows
//! how long the track is and where its header ends describes the file as a [`Span`] and calls
//! [`Reach::enter`], which guesses a byte from the time and lets the decoder read forward to the
//! target.
//!
//! [`File`] puts those together for a plain audio file. It tells FLAC, Ogg and constant-bitrate
//! MP3 apart by their first bytes and enters each the way its frames allow. An MP3 frame carries
//! no time, so only a file whose Info tag and frames show a constant bitrate is entered, at a
//! frame a walk of the download's headers found or, past the download, the frame the bitrate
//! arithmetic places, and any other MP3 counts samples from the top. [`ogg`] holds
//! Ogg header parsing and [`mp3`] MPEG Layer III headers, sync and the constant-bitrate layout.

pub mod mp3;
pub mod ogg;

use std::cell::Cell;
use std::io::{Read, Seek};
use std::iter;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT_RANGES, HeaderMap, RANGE};

use crate::aac::Aac;
use crate::decode::Media;
use crate::stream::{self, Body, Plain, Reader, Spool, Stream};

/// How long one thing keeps being asked for, with the wait between asks doubling from
/// `FIRST_WAIT` up to `LONGEST_WAIT`. A track can be a hundred or so requests, so one that fails
/// now and then is ordinary, and a connection that drops for half a minute comes back to the
/// same track.
const RETRY_WINDOW: Duration = Duration::from_secs(45);
const FIRST_WAIT: Duration = Duration::from_millis(500);
const LONGEST_WAIT: Duration = Duration::from_secs(8);
/// How many bytes a download has to bring after a failure before the next failure gets a fresh
/// [`RETRY_WINDOW`], so a server that answers every request with a byte or two cannot keep a
/// download asking for ever.
const PROGRESS: u64 = 64 * 1024;

/// How long a media request may take to connect, and how long it may wait between two reads.
/// Both sit well under the patience of a reader waiting at the end of the download, so a stalled
/// request is asked again while that reader still waits.
const MEDIA_CONNECT: Duration = Duration::from_secs(5);
const MEDIA_STALL: Duration = Duration::from_secs(8);

/// How many fresh urls one download asks for once the one it holds is refused. A refusal that
/// outlasts them is not an expired url.
const RENEWALS: u32 = 3;

/// How far before a seek's target a file is entered, one lead per try. The file's bytes only
/// roughly follow its time, so the decoder enters short of the target and reads forward to land
/// on it exactly, and a try that overshot is made again from further back.
const LEADS: [Duration; 2] = [Duration::from_secs(15), Duration::from_secs(60)];

/// How far past what a download has received a seek may enter and still wait for it, rather
/// than start another download there. It is a few seconds of lossless audio, which any
/// connection that streams it brings in about as fast as a new request would.
const NEARBY: u64 = 2 * 1024 * 1024;

/// How much of the main download one step of an MP3 frame walk reads under the download's lock.
const WALK_CHUNK: usize = 256 * 1024;

/// Finds where a file's header ends in what has arrived of it, which is what a decoder entered
/// part way needs in front of the frames. It answers `None` while too little has arrived to say
/// and `Some(None)` when the file is not in its format.
pub type Finder = fn(&Spool) -> Option<Option<usize>>;

/// Builds the request and the body for a download that starts at a byte of the file. The byte
/// has already been rounded down to the reach's alignment.
type Start<B> = dyn Fn(u64) -> (Address, B) + Send + Sync;

/// Asks the provider for a fresh url once the one a download holds is refused, as a signed url
/// that has expired is.
#[async_trait]
pub trait Renew: Send + Sync {
    /// A fresh url for the same file, and headers that replace the download's own of the same
    /// name, for a server that expects a url to be asked for the way the client that got it
    /// asks.
    async fn url(&self) -> Result<(String, HeaderMap)>;
}

/// Where one file is fetched from, and how every request for it is made.
#[derive(Clone)]
pub struct Address {
    /// The subsystem the download logs as, such as `"tidal"`.
    name: &'static str,
    http: reqwest::Client,
    url: String,
    /// Sent with every request, such as the `Authorization` a server needs whose urls hold no
    /// credentials of their own.
    headers: HeaderMap,
    /// Swaps in a fresh url when the server refuses the one held. Without it a refusal is final.
    renew: Option<Arc<dyn Renew>>,
    /// How many more times `renew` may be asked.
    renewals: u32,
    /// The most one request asks for, for a server that throttles long ranges. Each request
    /// then names its end and the next picks up where it stopped.
    cap: Option<u64>,
}

/// One file downloaded from byte `from` on, read as one response and asked for again from the
/// first missing byte when the connection drops. A request past the first byte has to be
/// answered with exactly the rest of the same file, so two files are never spliced together.
pub struct Resuming {
    address: Address,
    /// The byte of the file this download starts at. It is past zero for a download a seek
    /// started.
    from: u64,
    /// The response being read. `None` before the first request and between a drop or the end
    /// of a capped range and the request that carries on.
    response: Option<reqwest::Response>,
    /// How many bytes have been handed on, which is where the next request starts.
    received: u64,
    /// The byte the response being read was asked to stop before, when requests are capped.
    until: Option<u64>,
    /// How many bytes this download carries, when the server said.
    total: Option<u64>,
    /// The whole file's length, which every answer has to match once it is known. A ranged
    /// answer that does not say it never unsets it.
    size: Option<u64>,
    /// The waits since the last failure that was followed by [`PROGRESS`], shared by every
    /// request and response until then.
    retry: Option<Backoff>,
    /// How many bytes have arrived since the last failure.
    progress: u64,
}

/// What a loaded track keeps so a seek past its download can start another download of the
/// same file at the target, and the last one it started. Shared between the load task and the
/// audio thread that opens decoders.
pub struct Reach<B> {
    /// The subsystem the downloads log as.
    name: &'static str,
    /// The track, for the log.
    /// The runtime the downloads run on, which the audio thread enters to start one.
    runtime: tokio::runtime::Handle,
    start: Box<Start<B>>,
    /// What a new download's first byte is rounded down to a multiple of, for a body that can
    /// only start on a block boundary.
    align: u64,
    /// How far past what a download has received a seek may enter and still wait for it.
    nearby: u64,
    /// The download the last seek past the main one started. It is only replaced once a decoder
    /// over the next one has opened, so the decoder still playing never loses it.
    ahead: Mutex<Option<Ahead<B>>>,
}

/// A download a seek started at its target, running to the end of the track beside the main
/// one: the file's first `head` bytes, then the file from byte `from` on.
struct Ahead<B> {
    stream: Stream<B>,
    head: usize,
    from: u64,
}

/// A file format a seek can enter part way, told apart by the file's first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Flac,
    Ogg,
    /// A constant-bitrate MP3, entered at the frame its layout places.
    Mp3(mp3::Layout),
}

/// A plain audio file a seek can enter part way: its format, and the reach that fetches it from
/// a byte. Shared between the load task and the audio thread that opens decoders.
pub struct File<B = Plain> {
    kind: Kind,
    reach: Reach<B>,
    /// The frames of an MP3 a walk over the main download has found, grown by every seek that
    /// needs it to reach further.
    frames: Mutex<mp3::Index>,
}

/// A decoder [`File::enter`] opened part way into a file.
pub struct Entry<D> {
    pub decoder: D,
    /// Where in the track the decoder's first sample is.
    pub start: Duration,
    /// Where a decoder from the top would stop, when that is before this one runs out.
    pub end: Option<Duration>,
}

/// What placing a time in a file by its bytes goes on: how long the track runs, how long the
/// file is, and where its header ends and the frames begin.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub length: Duration,
    pub size: u64,
    pub head: usize,
}

/// The waits between asks for one thing, and when the asking stops.
pub struct Backoff {
    /// The subsystem the waits log as.
    name: &'static str,
    /// The first ask, on tokio's clock so a test can run the window out.
    since: tokio::time::Instant,
    wait: Duration,
}

/// Why a media request failed, which decides what is tried next.
pub enum Failure {
    /// The url was refused or has gone, which a fresh url may cure.
    Expired(anyhow::Error),
    /// The connection or the server failed, which waiting may cure.
    Passing(anyhow::Error),
    /// Asking again would get the same answer.
    Final(anyhow::Error),
}

impl Address {
    pub fn new(name: &'static str, http: reqwest::Client, url: String) -> Self {
        Self {
            name,
            http,
            url,
            headers: HeaderMap::new(),
            renew: None,
            renewals: RENEWALS,
            cap: None,
        }
    }

    /// Sends `headers` with every request. reqwest drops an `Authorization` header on a
    /// redirect to another host, so credentials stay with the server they are for.
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers.extend(headers);
        self
    }

    /// Asks `renew` for a fresh url whenever the server answers 403 or 410, a few times at most.
    pub fn renewed(mut self, renew: Arc<dyn Renew>) -> Self {
        self.renew = Some(renew);
        self
    }

    /// Asks for at most `bytes` per request and chains the requests. The server then has to
    /// state the file's full size, or the download fails rather than guess where the file ends.
    pub fn capped(mut self, bytes: u64) -> Self {
        self.cap = Some(bytes.max(1));
        self
    }
}

impl Resuming {
    /// A download of the file from byte `from` on, which makes its first request when it is
    /// first read.
    pub fn new(address: Address, from: u64) -> Self {
        Self {
            address,
            from,
            response: None,
            received: 0,
            until: None,
            total: None,
            size: None,
            retry: None,
            progress: 0,
        }
    }

    /// A download of the whole file, with its first request made, so its length is known before
    /// it is handed to a [`Stream`]. A failed first request is asked again the way a dropped
    /// connection is.
    pub async fn open(address: Address) -> Result<Self> {
        let name = address.name;
        let mut file = Self::new(address, 0);
        file.connect()
            .await
            .with_context(|| format!("cannot stream the {name} track"))?;
        Ok(file)
    }

    /// How many bytes this download carries, once the first response said.
    pub fn total(&self) -> Option<u64> {
        self.total
    }

    /// Opens a response from the first byte not yet received. A failed connection or server is
    /// asked again with a growing wait, and a refused url is renewed first. The first response
    /// says how long the download and the file are.
    async fn connect(&mut self) -> Result<()> {
        let name = self.address.name;
        loop {
            match self.request().await {
                Ok((response, ranged, until)) => {
                    if self.received == 0 {
                        let answered = match ranged {
                            true => content_range(&response).and_then(|(_, size)| size),
                            false => response.content_length(),
                        };
                        self.size = answered.or(self.size);
                        // A server may answer a range with less than the rest of the file, which
                        // is then asked for again from where it stopped rather than taken as the
                        // end of the track. `request` takes a range only once the size is known.
                        self.total = match ranged {
                            true => self.size.map(|size| size.saturating_sub(self.from)),
                            false => response.content_length(),
                        };
                    }
                    self.until = until;
                    self.response = Some(response);
                    return Ok(());
                }
                Err(Failure::Expired(error)) => {
                    let Some(renew) = &self.address.renew else {
                        return Err(error);
                    };
                    if self.address.renewals == 0 {
                        return Err(error.context(format!("{name} keeps refusing the url")));
                    }
                    self.address.renewals -= 1;
                    log::info!("{name}: refreshing an expired url");
                    let (url, headers) = renew.url().await?;
                    self.address.url = url;
                    self.address.headers.extend(headers);
                }
                Err(Failure::Passing(error)) => self.failed(error).await?,
                Err(Failure::Final(error)) => return Err(error),
            }
        }
    }

    /// Waits before asking again after `error`, or hands it back once the asks since the last
    /// real progress have used up their [`RETRY_WINDOW`].
    async fn failed(&mut self, error: anyhow::Error) -> Result<()> {
        self.progress = 0;
        let name = self.address.name;
        self.retry
            .get_or_insert_with(|| Backoff::new(name))
            .wait(error)
            .await
    }

    /// One request from the first byte not yet received. It answers the response, whether it
    /// was asked for a range, and the byte a capped request was asked to stop before.
    async fn request(&self) -> Result<(reqwest::Response, bool, Option<u64>), Failure> {
        let name = self.address.name;
        let at = self.from + self.received;
        let until = self.address.cap.map(|cap| {
            let end = at.saturating_add(cap);
            self.size.map_or(end, |size| end.min(size))
        });
        let mut request = self
            .address
            .http
            .get(&self.address.url)
            .headers(self.address.headers.clone());
        let Some(range) = range(at, until) else {
            let response = Failure::check(request.send().await?, name)?;
            if response.status() == StatusCode::PARTIAL_CONTENT {
                return Err(Failure::Final(anyhow!(
                    "unexpected partial {name} response without a range request"
                )));
            }
            return Ok((response, false, None));
        };
        request = request.header(RANGE, range);
        let response = Failure::check(request.send().await?, name)?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(Failure::Final(match at {
                0 => anyhow!("the {name} file server does not answer ranges"),
                _ => anyhow!("the {name} file server cannot start a download part way"),
            }));
        }
        // A range whose end nobody knows cannot be told from one cut short, so the file's size
        // has to come from this answer or one before it, and an answer that names another size
        // is another file.
        let answered = content_range(&response);
        if answered.is_some_and(|(_, size)| size.is_none()) && self.size.is_none() {
            return Err(Failure::Final(anyhow!(
                "the {name} file server does not say how long the file is"
            )));
        }
        let lines_up = answered.is_some_and(|(start, size)| {
            start == at && (size.is_none() || self.size.is_none() || size == self.size)
        });
        match lines_up {
            true => Ok((response, true, until)),
            false => Err(Failure::Final(anyhow!(
                "the {name} file server answered somewhere other than byte {at}"
            ))),
        }
    }
}

impl stream::Source for Resuming {
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let name = self.address.name;
        loop {
            if self.total.is_some_and(|total| self.received >= total) {
                self.response = None;
                return Ok(None);
            }
            let Some(response) = &mut self.response else {
                self.connect()
                    .await
                    .with_context(|| format!("cannot resume the {name} track"))?;
                continue;
            };
            let error = match response.chunk().await {
                Ok(Some(mut chunk)) => {
                    // Bytes past the end of the file are no part of it.
                    if let Some(total) = self.total {
                        chunk.truncate(chunk.len().min((total - self.received) as usize));
                    }
                    self.received += chunk.len() as u64;
                    self.progress += chunk.len() as u64;
                    if self.progress >= PROGRESS {
                        self.retry = None;
                    }
                    return Ok(Some(chunk));
                }
                // A response the server ends is the end of the download only once the bytes
                // reach the known total. Short of it, or of the capped range, it is asked again.
                Ok(None) => match (self.total, self.until) {
                    (_, Some(until)) if self.from + self.received >= until => {
                        self.response = None;
                        continue;
                    }
                    (Some(total), _) => {
                        anyhow!(
                            "the {name} file ended {} bytes early",
                            total - self.received
                        )
                    }
                    // Only a whole-file response that never said its length gets here.
                    (None, _) => return Ok(None),
                },
                Err(error) => error.without_url().into(),
            };
            self.response = None;
            self.failed(error)
                .await
                .with_context(|| format!("cannot stream the {name} track"))?;
        }
    }
}

impl<B: Body> Reach<B> {
    /// A reach whose downloads `start` builds from a byte. It has to be made on
    /// the tokio runtime, which is where its downloads later run.
    pub fn new(
        name: &'static str,
        start: impl Fn(u64) -> (Address, B) + Send + Sync + 'static,
    ) -> Self {
        Self {
            name,
            runtime: tokio::runtime::Handle::current(),
            start: Box::new(start),
            align: 1,
            nearby: NEARBY,
            ahead: Mutex::new(None),
        }
    }

    /// Waits for a download that is less than `bytes` short of a seek's target rather than
    /// starting another, in place of the `NEARBY` default, for a stream whose bytes hold more
    /// time than lossless audio does.
    pub fn nearby(mut self, bytes: u64) -> Self {
        self.nearby = bytes;
        self
    }

    /// Starts every new download on a multiple of `align` bytes, for a body that decrypts the
    /// file in blocks counted from its start. A reader still lands on the byte it asked for.
    pub fn aligned(mut self, align: u64) -> Self {
        self.align = align.max(1);
        self
    }

    /// Opens a decoder with `open` over the file's first `head` bytes followed by the file from
    /// byte `from`. It reads `main` when that has the byte or is close to it, the last download
    /// a seek started when that one is and has not broken, and otherwise a new download from
    /// there, which is kept once `open` succeeds.
    pub fn exact<D>(
        &self,
        main: &Stream<B>,
        head: usize,
        from: u64,
        open: impl FnOnce(Reader<B>) -> Option<D>,
    ) -> Option<D> {
        let (stream, at, started) = self.locate(main, head, from)?;
        let decoder = open(stream.spliced(head, at))?;
        if let Some(ahead) = started {
            *lock(&self.ahead) = Some(ahead);
        }
        Some(decoder)
    }

    /// The download that holds byte `from` or soon will, where that byte sits in its spool, and
    /// that download again when one had to be started for it.
    fn locate(
        &self,
        main: &Stream<B>,
        head: usize,
        from: u64,
    ) -> Option<(Stream<B>, usize, Option<Ahead<B>>)> {
        if main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
            return None;
        }
        if self.covers(main, from) {
            return Some((main.clone(), usize::try_from(from).ok()?, None));
        }
        if main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
            return None;
        }
        let mut held = lock(&self.ahead).clone();
        if let Some(ahead) = &mut held {
            ahead.stream.cancel = main.cancel.clone();
        }
        if let Some(Ahead {
            stream,
            head,
            from: start,
        }) = held
            && start <= from
            && stream.failed().is_none()
            && let Ok(into) = usize::try_from(from - start)
            && self.covers(&stream, (head + into) as u64)
        {
            return Some((stream, head + into, None));
        }
        if main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
            return None;
        }
        let bytes = main.with(|_, spool| spool.bytes(0..head))?.ok()?;
        let start = from - from % self.align;
        let into = usize::try_from(from - start).ok()?;
        let (address, body) = (self.start)(start);
        let mut file = Resuming::new(address, start);
        file.size = main.total().filter(|_| !main.done());
        let mut stream = {
            let _entered = self.runtime.enter();
            Stream::seeded(&bytes, file, None, body)
        };
        stream.cancel = main.cancel.clone();
        log::info!("{}: fetching from byte {start} to reach a seek", self.name,);
        let ahead = Ahead {
            stream: stream.clone(),
            head,
            from: start,
        };
        Some((stream, head + into, Some(ahead)))
    }

    /// Whether spool byte `at` of `stream` has arrived. A download still running and less than
    /// `nearby` short is waited for, and one that breaks, stalls or ends before it gets there
    /// does not cover the byte.
    fn covers(&self, stream: &Stream<B>, at: u64) -> bool {
        let arrived = stream.arrived() as u64;
        if at < arrived || at >= arrived + self.nearby {
            return at < arrived;
        }
        let reached = stream.awaiting(|_, spool, _| (spool.len() as u64 > at).then_some(()));
        reached.is_some()
    }

    /// Opens a decoder with `open` over the file's first `head` bytes followed by the frame that
    /// `sync` finds in the `window` bytes from byte `from`, for a format a decoder cannot be
    /// relied on to find its way into. It waits for the window as a read would, and gives up
    /// when `sync` finds nothing there, the window never arrives, or `open` fails, leaving no
    /// download it started behind.
    pub(crate) fn synced<D>(
        &self,
        main: &Stream<B>,
        head: usize,
        from: u64,
        window: usize,
        sync: impl Fn(&[u8]) -> Option<usize>,
        open: impl FnOnce(Reader<B>) -> Option<D>,
    ) -> Option<D> {
        let (stream, at, started) = self.locate(main, head, from)?;
        let wanted = at.checked_add(window)?;
        let found = stream.awaiting(|body, spool, complete| {
            let end = body.limit(spool, complete).min(wanted);
            if end < wanted && !complete {
                return None;
            }
            if end <= at || body.ready(spool, at..end).is_err() {
                return Some(None);
            }
            Some(spool.view(at..end).ok().and_then(|bytes| sync(&bytes)))
        });
        let Some(found) = found.flatten() else {
            log::debug!(
                "playback: no frame where expected at byte {from} of the {} track",
                self.name
            );
            return None;
        };
        let decoder = open(stream.spliced(head, at + found))?;
        if let Some(ahead) = started {
            *lock(&self.ahead) = Some(ahead);
        }
        Some(decoder)
    }

    /// Opens a decoder with `open` a little before `at` in a file that is still arriving and
    /// moves it to `at`, for a format whose frames say where they are in the track. Where to
    /// enter is guessed from the time, so a try that lands past `at` or fails to open is made
    /// again from further back, and the last try reads forward from the top of `main`. A `main`
    /// that broke gets a try from where it broke before that, since no decoder over it reads on
    /// past there.
    pub fn enter<D: rodio::Source>(
        &self,
        main: &Stream<B>,
        span: Span,
        at: Duration,
        mut open: impl FnMut(Reader<B>) -> Option<D>,
    ) -> Option<D> {
        let guesses = LEADS.iter().map(|lead| span.byte(at.saturating_sub(*lead)));
        let broke = iter::once_with(|| main.failed().map(|_| main.arrived() as u64)).flatten();
        let mut tries = guesses.chain(broke).chain([span.head as u64]);
        let entered = tries.find_map(|from| {
            if main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
                return None;
            }
            self.exact(main, span.head, from, |reader| {
                let mut decoder = open(reader)?;
                let seek = decoder.try_seek(at).inspect_err(|_| {
                    log::debug!(
                        "playback: entering the {} track at byte {from} missed {}s",
                        self.name,
                        at.as_secs()
                    )
                });
                seek.ok().map(|()| decoder)
            })
        });
        if entered.is_none() && !main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
            log::warn!(
                "playback: cannot reach {}s in the {} track",
                at.as_secs(),
                self.name,
            );
        }
        entered
    }
}

impl<B> Clone for Ahead<B> {
    fn clone(&self) -> Self {
        Self {
            stream: self.stream.clone(),
            head: self.head,
            from: self.from,
        }
    }
}

impl Kind {
    /// The format a file is in, from its first bytes in `spool`. `None` for a file in none of
    /// these formats, one with fewer than four bytes in, or an MP3 whose start does not show a
    /// constant bitrate (see [`mp3::Layout::read`]).
    pub fn detect(spool: &Spool) -> Option<Self> {
        let mut magic = [0u8; 4];
        spool.read_at(0, &mut magic).ok()?;
        match &magic {
            b"fLaC" => Some(Self::Flac),
            b"OggS" => Some(Self::Ogg),
            _ => mp3::Layout::read(spool).map(Self::Mp3),
        }
    }
}

impl<B: Body> File<B> {
    /// The file `main` is downloading, when its first bytes are in a format a seek can enter
    /// part way, with `reach` fitted to that format.
    pub fn detect(main: &Stream<B>, reach: Reach<B>) -> Option<Arc<Self>> {
        let kind = main.with(|_, spool| Kind::detect(spool)).flatten()?;
        log::debug!("{}: can seek ahead as {kind:?}", reach.name);
        let frames = match &kind {
            Kind::Mp3(layout) => mp3::Index::new(layout),
            Kind::Flac | Kind::Ogg => mp3::Index::default(),
        };
        Some(Arc::new(Self {
            kind,
            reach,
            frames: Mutex::new(frames),
        }))
    }

    /// Opens a decoder with `open` at `at` in a track of `length` that `main` is downloading,
    /// and says where it starts. FLAC and Ogg frames carry their time, so the decoder lands on
    /// `at` exactly. A constant-bitrate MP3 is entered a few frames before `at`, and the caller
    /// decodes forward from the start it is told. Where `main` holds that frame, a walk of the
    /// frame headers from the top places it exactly. Past the download it is placed by the
    /// bitrate arithmetic and checked only where it lands, which assumes, as the Info tag says,
    /// that no frame between the end of the walk and the target changes bitrate: a file whose
    /// changes cancel out in bytes would start whole frames away from `at`.
    ///
    /// `None` leaves the caller to open the file the way it would without a reach, as it does
    /// for a seek to the top, for FLAC and Ogg in a track already whole, and for an MP3 whose
    /// frame is not where its layout says.
    pub fn enter<D: rodio::Source>(
        &self,
        main: &Stream<B>,
        length: Duration,
        at: Duration,
        open: impl FnMut(Reader<B>) -> Option<D>,
    ) -> Option<Entry<D>> {
        let finder = match self.kind {
            Kind::Flac => flac_head,
            Kind::Ogg => ogg::head,
            // A decoder from the top of a whole MP3 still decodes every frame up to `at`, so
            // a seek into a track already downloaded is entered as well.
            Kind::Mp3(layout) => {
                let frame = layout.entry(at)?;
                // The frames from the entry to the target feed the decoder's reservoir, so the
                // walk and the landing check both read on to the target.
                let through = frame + layout.lead();
                if !self.trusts(main, &layout, frame, through) {
                    return None;
                }
                let contradicted = Cell::new(false);
                let land = |bytes: &[u8]| match layout.land(bytes, frame, through) {
                    mp3::Landing::At(at) => Some(at),
                    mp3::Landing::Contradicts => {
                        contradicted.set(true);
                        None
                    }
                    mp3::Landing::Short => None,
                };
                let from = layout.byte(frame) - 1;
                let window = layout.window(frame, through);
                let decoder = self
                    .reach
                    .synced(main, layout.head, from, window, land, open);
                if contradicted.get() {
                    log::info!(
                        "playback: the {} track is not constant bitrate, so seeks decode from the top",
                        self.reach.name
                    );
                    lock(&self.frames).contradict();
                }
                return Some(Entry {
                    decoder: decoder?,
                    start: layout.time(frame),
                    end: layout.end(),
                });
            }
        };
        if !ahead(main, at) {
            return None;
        }
        let span = Span::measure(main, length, finder)?;
        let decoder = self.reach.enter(main, span, at, open)?;
        Some(Entry {
            decoder,
            start: at,
            end: None,
        })
    }
}

impl<B: Body> File<B> {
    /// Whether a seek may enter frame `frame` of the MP3 laid out as `layout` by its arithmetic,
    /// after walking the frames the main download holds as far as frame `through`, a chunk at a
    /// time so the download is never held up for long.
    fn trusts(&self, main: &Stream<B>, layout: &mp3::Layout, frame: u64, through: u64) -> bool {
        let mut index = lock(&self.frames);
        while let Some(start) = index.resume(through) {
            // A newer seek has taken over; the walk so far is kept for the next one.
            if main.cancel.as_ref().is_some_and(|c| c.cancelled()) {
                break;
            }
            let complete = main.done();
            let walked = main.with(|body, spool| {
                let end = body.limit(spool, complete).min(start as usize + WALK_CHUNK);
                if end < start as usize + 4 || body.ready(spool, start as usize..end).is_err() {
                    return false;
                }
                let Ok(bytes) = spool.view(start as usize..end) else {
                    return false;
                };
                index.walk(layout, &bytes, start, through + 1);
                true
            });
            if walked != Some(true) || index.resume(through) == Some(start) {
                break;
            }
        }
        index.trusts(layout, frame)
    }
}

impl Span {
    /// The span of a file that `main` is downloading, once it knows the file's size and
    /// `finder` has found where its header ends. This waits for the header, bounded by the
    /// patience of a read. `None` for a track of no known length or a file not in the format.
    pub fn measure<B: Body>(main: &Stream<B>, length: Duration, finder: Finder) -> Option<Self> {
        if length.is_zero() {
            return None;
        }
        let size = main.total()?;
        let head = main.awaiting(|_, spool, _| finder(spool)).flatten()?;
        Some(Self { length, size, head })
    }

    /// The byte `at` falls on if the frames spread evenly over the file after its header.
    pub fn byte(&self, at: Duration) -> u64 {
        let frames = self.size.saturating_sub(self.head as u64) as f64;
        let share = at.as_secs_f64() / self.length.as_secs_f64();
        self.head as u64 + (frames * share.clamp(0.0, 1.0)) as u64
    }
}

impl Backoff {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            since: tokio::time::Instant::now(),
            wait: FIRST_WAIT,
        }
    }

    /// Waits before the next ask, or hands `error` back once `RETRY_WINDOW` has passed since
    /// the first one.
    pub async fn wait(&mut self, error: anyhow::Error) -> Result<()> {
        if self.since.elapsed() >= RETRY_WINDOW {
            return Err(error);
        }
        log::debug!("{}: asking again in {:?}", self.name, self.wait);
        tokio::time::sleep(self.wait).await;
        self.wait = (self.wait * 2).min(LONGEST_WAIT);
        Ok(())
    }
}

impl Failure {
    /// Sorts a response by its status, passing a successful one through. `name` is the
    /// subsystem the error names.
    pub fn check(response: reqwest::Response, name: &str) -> Result<reqwest::Response, Self> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let error = anyhow!("the {name} media server answered {status}");
        Err(match status {
            StatusCode::FORBIDDEN | StatusCode::GONE => Self::Expired(error),
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => Self::Passing(error),
            status if status.is_server_error() => Self::Passing(error),
            _ => Self::Final(error),
        })
    }
}

impl From<reqwest::Error> for Failure {
    /// A request that could not be built fails the same way every time. Anything else went
    /// wrong on the way and may not again. The url is dropped, since it is often signed and the
    /// error ends up in the log.
    fn from(error: reqwest::Error) -> Self {
        let lasting = error.is_builder();
        let error = error.without_url().into();
        match lasting {
            true => Self::Final(error),
            false => Self::Passing(error),
        }
    }
}

/// An http client for media bytes, which gives up on a stalled request sooner than an api
/// client would, so a download asks again while its reader still waits. It asks for the bytes as
/// stored, so ranges and lengths always count the file itself. `fallback` stands in when it
/// cannot be built.
pub fn media(name: &str, fallback: impl FnOnce() -> reqwest::Client) -> reqwest::Client {
    let built = reqwest::Client::builder()
        .no_gzip()
        .connect_timeout(MEDIA_CONNECT)
        .read_timeout(MEDIA_STALL)
        .build();
    built.unwrap_or_else(|error| {
        log::warn!("{name}: cannot build the media client, streaming through another: {error}");
        fallback()
    })
}

/// Whether a seek to `at` in the track `main` is downloading may start a download of its own,
/// which it may unless it goes to the top or the track is already whole.
pub fn ahead<B: Body>(main: &Stream<B>, at: Duration) -> bool {
    !at.is_zero() && !(main.done() && main.failed().is_none())
}

/// A decoder over `data` that only reads forward and is not told the length, so opening it part
/// way into a file reads no further than the first frame. Only the source name is logged on failure.
pub fn forward<R>(name: &str, data: R) -> Option<rodio::Decoder<'static, Media>>
where
    R: Read + Seek + Send + Sync + 'static,
{
    rodio::Decoder::builder()
        .with_symphonia_decoder::<Aac>()
        .with_data(Media::new(data))
        .with_seekable(false)
        .build()
        .inspect_err(|_| log::warn!("playback: cannot decode the {name} track"))
        .ok()
}

/// Whether `response` says how long the file is and that its server answers byte ranges, which
/// a download started part way into the file needs.
pub fn ranges(response: &reqwest::Response) -> bool {
    response.content_length().is_some()
        && response
            .headers()
            .get_all(ACCEPT_RANGES)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|unit| unit.trim().eq_ignore_ascii_case("bytes"))
}

/// Where a FLAC file's metadata ends, once enough of it has arrived to say. `Some(None)` when
/// the file does not start the way FLAC does.
pub fn flac_head(spool: &Spool) -> Option<Option<usize>> {
    let mut marker = [0u8; 4];
    spool.read_at(0, &mut marker).ok()?;
    if &marker != b"fLaC" {
        return Some(None);
    }
    let mut at = 4usize;
    loop {
        let mut block = [0u8; 4];
        spool.read_at(at, &mut block).ok()?;
        at += 4 + u32::from_be_bytes([0, block[1], block[2], block[3]]) as usize;
        if block[0] & 0x80 != 0 {
            return (at <= spool.len()).then_some(Some(at));
        }
    }
}

/// The `Range` header for a request from byte `at`, stopping before `until` when that is set.
/// `None` for an uncapped request from the first byte, which asks for the plain file.
fn range(at: u64, until: Option<u64>) -> Option<String> {
    match until {
        Some(until) => Some(format!("bytes={at}-{}", until.saturating_sub(1).max(at))),
        None if at > 0 => Some(format!("bytes={at}-")),
        None => None,
    }
}

/// The first byte and the full length a response's `Content-Range` header names.
fn content_range(response: &reqwest::Response) -> Option<(u64, Option<u64>)> {
    let value = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    parse_content_range(value)
}

/// The first byte and the full length a `Content-Range` value names. The length is `None` when
/// the server left it as `*`.
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, total.trim().parse().ok()))
}

/// Locks a mutex whose guarded value is still sound after a panic elsewhere.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A spool in memory holding `bytes`, for the format tests.
#[cfg(test)]
fn spool(bytes: &[u8]) -> Spool {
    let mut spool = Spool::in_memory(None);
    spool.append(bytes).unwrap();
    spool
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Instant;

    /// A FLAC header with one 34-byte STREAMINFO block and a last 4-byte padding block.
    fn flac() -> Vec<u8> {
        let mut file = b"fLaC".to_vec();
        file.extend([0x00, 0, 0, 34]);
        file.extend([0u8; 34]);
        file.extend([0x81, 0, 0, 4]);
        file.extend([0u8; 4]);
        file.extend([0xff, 0xf8, 0x69, 0x08]);
        file
    }

    #[test]
    fn a_content_range_names_its_start_and_the_file_size() {
        assert_eq!(
            parse_content_range("bytes 100-199/1000"),
            Some((100, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 100-199/*"), Some((100, None)));
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn a_capped_request_names_its_last_byte() {
        assert_eq!(range(0, None), None, "the plain file");
        assert_eq!(range(500, None).as_deref(), Some("bytes=500-"));
        assert_eq!(range(0, Some(100)).as_deref(), Some("bytes=0-99"));
        assert_eq!(range(500, Some(600)).as_deref(), Some("bytes=500-599"));
    }

    #[test]
    fn a_flac_head_ends_after_the_last_metadata_block() {
        let file = flac();
        assert_eq!(flac_head(&spool(&file)), Some(Some(50)));
        assert_eq!(flac_head(&spool(&file[..20])), None, "still arriving");
        assert_eq!(flac_head(&spool(b"OggS\0\0\0\0")), Some(None));
    }

    #[test]
    fn a_kind_is_told_by_the_first_bytes() {
        assert_eq!(Kind::detect(&spool(&flac())), Some(Kind::Flac));
        assert_eq!(Kind::detect(&spool(b"OggS\0\x02")), Some(Kind::Ogg));
        assert_eq!(Kind::detect(&spool(b"ID3\x04\0\0")), None);
        assert_eq!(Kind::detect(&spool(&[0xff, 0xfb, 0x90, 0x00])), None);
        assert_eq!(Kind::detect(&spool(b"\0\0\0\x20ftypM4A ")), None);
        assert_eq!(Kind::detect(&spool(b"fLa")), None, "too short to tell");
    }

    #[test]
    fn a_span_places_time_evenly_after_the_header() {
        let span = Span {
            length: Duration::from_secs(100),
            size: 1100,
            head: 100,
        };
        assert_eq!(span.byte(Duration::ZERO), 100);
        assert_eq!(span.byte(Duration::from_secs(50)), 600);
        assert_eq!(
            span.byte(Duration::from_secs(500)),
            1100,
            "clamped to the end"
        );
    }

    /// Minimal valid FLAC stream header for fixed 4096-sample, 44.1 kHz, 16-bit stereo frames.
    fn flac_stream_header(total_samples: u64) -> Vec<u8> {
        let mut head = b"fLaC".to_vec();
        head.extend([0x80, 0x00, 0x00, 34]);
        head.extend(4096u16.to_be_bytes());
        head.extend(4096u16.to_be_bytes());
        head.extend([0u8; 6]);
        let packed =
            (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (total_samples & 0xf_ffff_ffff);
        head.extend(packed.to_be_bytes());
        head.extend([0u8; 16]);
        head
    }

    /// Valid constant-silence 4096-sample, 44.1 kHz, 16-bit stereo FLAC frame `number`.
    fn flac_silence_frame(number: u32) -> Vec<u8> {
        use symphonia::core::checksum::{Crc8Ccitt, Crc16Ansi};
        use symphonia::core::io::Monitor as _;

        let mut frame = vec![0xff, 0xf8, 0xc9, 0x18];
        if number < 0x80 {
            frame.push(number as u8);
        } else {
            assert!(number < 0x800);
            frame.push(0xc0 | (number >> 6) as u8);
            frame.push(0x80 | (number & 0x3f) as u8);
        }
        let mut crc8 = Crc8Ccitt::new(0);
        crc8.process_buf_bytes(&frame);
        frame.push(crc8.crc());
        // Two independent 16-bit constant-zero subframes.
        frame.extend([0u8; 6]);
        let mut crc16 = Crc16Ansi::new(0);
        crc16.process_buf_bytes(&frame);
        frame.extend(crc16.crc().to_be_bytes());
        frame
    }

    /// Silent MPEG-1 Layer III frames at 44.1 kHz stereo.
    fn mp3_frames(header: [u8; 4], length: usize, count: usize) -> Vec<u8> {
        let mut frame = header.to_vec();
        frame.resize(length, 0);
        frame.repeat(count)
    }

    /// A Xing or Info header frame carrying a 100-entry seek table over `bytes`.
    fn mp3_toc_frame(kind: &[u8; 4], frames: u32, bytes: u32, toc: &[u8; 100]) -> Vec<u8> {
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(4 + 32, 0);
        frame.extend(kind);
        frame.extend(0x07u32.to_be_bytes());
        frame.extend(frames.to_be_bytes());
        frame.extend(bytes.to_be_bytes());
        frame.extend_from_slice(toc);
        frame.resize(417, 0);
        frame
    }

    #[test]
    fn long_vbr_without_seek_table_uses_cancellable_sample_counting() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let half_frames = 100usize;
        let duration = Duration::from_secs_f64((half_frames * 2) as f64 * 1152.0 / 44_100.0);
        let first_half = mp3_frames([0xff, 0xfb, 0x50, 0x00], 208, half_frames);
        let second_half = mp3_frames([0xff, 0xfb, 0xb0, 0x00], 626, half_frames);
        let total_len = (first_half.len() + second_half.len()) as u64;

        let range_starts = Arc::new(AtomicUsize::new(0));
        let download = Stream::manual(Plain, Some(total_len));
        download.push(&first_half);
        let file = {
            let _entered = runtime.enter();
            let starts = range_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&download, reach)
        };
        assert!(file.is_none());

        let progressive = Arc::new(Progressive::new("test", duration, download.clone(), file));
        let cancel = progressive.current_cancel();
        let handle = Interrupter::Progressive(progressive);
        let seek = handle.prepare_seek();
        let opener = std::thread::spawn(move || seek.open(duration / 2));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        download.push(&second_half);
        download.finish_test(None);

        let mut decoder = opener.join().unwrap().unwrap();
        assert_eq!(range_starts.load(Ordering::SeqCst), 0);
        let mut drained = 0usize;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        // True midpoint leaves ~100 frames (~230,400 samples); a linear byte guess would jump
        // into the 192 kbps half and leave only ~67 frames (~154,000 samples).
        assert!(
            (215_000..235_000).contains(&drained),
            "unexpected remaining sample count: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(decoder.error().is_none());

        // Seeking past what has arrived counts samples cancellably without starting a range fetch.
        let cancel_starts = Arc::new(AtomicUsize::new(0));
        let stalled = Stream::manual(Plain, Some(total_len));
        stalled.push(&first_half);
        let stalled_file = {
            let _entered = runtime.enter();
            let starts = cancel_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&stalled, reach)
        };
        assert!(stalled_file.is_none());
        let stalled_progressive =
            Arc::new(Progressive::new("test", duration, stalled, stalled_file));
        let cancel = stalled_progressive.current_cancel();
        let stalled_handle = Interrupter::Progressive(stalled_progressive);
        let seek = stalled_handle.prepare_seek();
        let blocked = std::thread::spawn(move || seek.open(Duration::from_secs(4)));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        stalled_handle.interrupt();
        assert!(blocked.join().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(cancel_starts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn quantized_xing_toc_uses_sample_counting_on_partial_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let slow_frames = 50usize;
        let fast_frames = 250usize;
        let total_frames = slow_frames + fast_frames;
        let duration = Duration::from_secs_f64(total_frames as f64 * 1152.0 / 44_100.0);
        let total_bytes = (417 + slow_frames * 104 + fast_frames * 1044) as u64;

        // Standard 1/256-quantized Xing TOC for a 32 kbps intro followed by 320 kbps audio:
        // consecutive percent entries quantize to the same bucket in the slow section.
        let mut toc = [0u8; 100];
        for (percent, entry) in toc.iter_mut().enumerate() {
            let frame_idx = percent * total_frames / 100;
            let offset = 417
                + frame_idx.min(slow_frames) * 104
                + frame_idx.saturating_sub(slow_frames) * 1044;
            *entry = ((offset as u64 * 256) / total_bytes).min(255) as u8;
        }
        assert!(toc.is_sorted() && toc[99] > toc[0]);
        assert_eq!(toc[13], toc[14]);
        assert_eq!(toc[14], toc[15]);

        let mut prefix = mp3_toc_frame(b"Xing", total_frames as u32, total_bytes as u32, &toc);
        prefix.extend(mp3_frames([0xff, 0xfb, 0x10, 0x00], 104, 20));
        let mut rest = mp3_frames([0xff, 0xfb, 0x10, 0x00], 104, slow_frames - 20);
        rest.extend(mp3_frames([0xff, 0xfb, 0xe0, 0x00], 1044, fast_frames));
        assert_eq!((prefix.len() + rest.len()) as u64, total_bytes);

        let seek_at = duration * 13 / 100;
        let range_starts = Arc::new(AtomicUsize::new(0));
        let download = Stream::manual(Plain, Some(total_bytes));
        download.push(&prefix);
        let file = {
            let _entered = runtime.enter();
            let starts = range_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&download, reach)
        };
        assert!(file.is_none());

        let progressive = Arc::new(Progressive::new("test", duration, download.clone(), file));
        let cancel = progressive.current_cancel();
        let handle = Interrupter::Progressive(progressive);
        let seek = handle.prepare_seek();
        let opener = std::thread::spawn(move || seek.open(seek_at));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        download.push(&rest);
        download.finish_test(None);

        let mut decoder = opener.join().unwrap().unwrap();
        assert_eq!(range_starts.load(Ordering::SeqCst), 0);
        let mut drained = 0usize;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        // Seeking to 13% skips 39 frames, leaving ~261 frames (~601,344 samples).
        assert!(
            (585_000..606_000).contains(&drained),
            "unexpected remaining sample count: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(decoder.error().is_none());

        // A stalled partial Xing stream still cancels promptly without starting a range fetch.
        let cancel_starts = Arc::new(AtomicUsize::new(0));
        let stalled = Stream::manual(Plain, Some(total_bytes));
        stalled.push(&prefix);
        let stalled_file = {
            let _entered = runtime.enter();
            let starts = cancel_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&stalled, reach)
        };
        assert!(stalled_file.is_none());
        let stalled_progressive =
            Arc::new(Progressive::new("test", duration, stalled, stalled_file));
        let cancel = stalled_progressive.current_cancel();
        let stalled_handle = Interrupter::Progressive(stalled_progressive);
        let seek = stalled_handle.prepare_seek();
        let blocked = std::thread::spawn(move || seek.open(seek_at));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        stalled_handle.interrupt();
        assert!(blocked.join().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(cancel_starts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn misleading_monotonic_info_toc_uses_sample_counting_on_partial_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let prefix_frames = 50usize;
        let total_frames = 400usize;
        let duration = Duration::from_secs_f64(total_frames as f64 * 1152.0 / 44_100.0);
        let total_bytes = ((total_frames + 1) * 417) as u64;

        // Structurally valid, strictly monotonic Info TOC whose 50% entry points 75% into the
        // constant-bitrate file (100 frames past the true midpoint).
        let mut toc = [0u8; 100];
        for (percent, entry) in toc.iter_mut().enumerate() {
            *entry = match percent < 50 {
                true => (percent * 192 / 50) as u8,
                false => (192 + (percent - 50) * 64 / 50) as u8,
            };
        }
        assert!(toc.is_sorted() && toc[99] > toc[0]);
        assert_eq!(toc[50], 192);

        let mut prefix = mp3_toc_frame(b"Info", total_frames as u32, total_bytes as u32, &toc);
        prefix.extend(mp3_frames([0xff, 0xfb, 0x90, 0x00], 417, prefix_frames));
        assert!(prefix.len() > 16 * 1024);
        let rest = mp3_frames([0xff, 0xfb, 0x90, 0x00], 417, total_frames - prefix_frames);
        assert_eq!((prefix.len() + rest.len()) as u64, total_bytes);

        let range_starts = Arc::new(AtomicUsize::new(0));
        let download = Stream::manual(Plain, Some(total_bytes));
        download.push(&prefix);
        let file = {
            let _entered = runtime.enter();
            let starts = range_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&download, reach)
        };
        assert!(file.is_none());

        let progressive = Arc::new(Progressive::new("test", duration, download.clone(), file));
        let cancel = progressive.current_cancel();
        let handle = Interrupter::Progressive(progressive);
        let seek = handle.prepare_seek();
        let opener = std::thread::spawn(move || seek.open(duration / 2));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        download.push(&rest);
        download.finish_test(None);

        let mut decoder = opener.join().unwrap().unwrap();
        assert_eq!(range_starts.load(Ordering::SeqCst), 0);
        let mut drained = 0usize;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        // True midpoint leaves ~200 frames (~460,800 samples); trusting the misleading Info TOC
        // would jump 75% into the file and leave only ~100 frames (~230,400 samples).
        assert!(
            (445_000..465_000).contains(&drained),
            "unexpected remaining sample count: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(decoder.error().is_none());
    }

    #[test]
    fn ranged_read_disconnect_reaches_decoded_error_for_active_reader() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let total_frames = 441u32;
        let total_samples = u64::from(total_frames) * 4096;
        let duration = Duration::from_secs_f64(total_samples as f64 / 44_100.0);
        let header = flac_stream_header(total_samples);
        let total_bytes = header.len() as u64
            + (0..total_frames)
                .map(|number| flac_silence_frame(number).len() as u64)
                .sum::<u64>();
        let mut head = header.clone();
        head.extend(flac_silence_frame(0));
        head.extend(flac_silence_frame(1));
        let mut ahead_bytes = header;
        for number in 105..=370 {
            ahead_bytes.extend(flac_silence_frame(number));
        }
        let seek_at = Duration::from_secs(25);

        // 1. Active ranged reader disconnects while main completes cleanly.
        let main = Stream::manual(Plain, Some(total_bytes));
        main.push(&head);
        let span = Span::measure(&main, duration, flac_head).unwrap();
        let from = span.byte(seek_at.saturating_sub(LEADS[0]));
        let ahead = Stream::manual(Plain, None);
        ahead.push(&ahead_bytes);
        let file = {
            let _entered = runtime.enter();
            let reach = Reach::new("test", move |_| {
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            *lock(&reach.ahead) = Some(Ahead {
                stream: ahead.clone(),
                head: span.head,
                from,
            });
            File::detect(&main, reach).unwrap()
        };
        let handle = Interrupter::Progressive(Arc::new(Progressive::new(
            "test",
            duration,
            main.clone(),
            Some(file),
        )));
        let mut decoder = handle.prepare_seek().open(seek_at).unwrap();
        let first = decoder.take(4096, 1.0, Vec::new());
        assert_eq!(first.len(), 4096);
        assert!(decoder.error().is_none());

        main.finish_test(None);
        ahead.finish_test(Some("ranged peer reset".to_owned()));

        let mut drained = first.len();
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        assert!(
            drained > 600_000,
            "valid ranged samples must drain: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(
            decoder
                .error()
                .is_some_and(|reason| reason.contains("ranged peer reset")),
            "expected ranged disconnect error, got: {:?}",
            decoder.error()
        );

        // 2. Active ranged reader finishes cleanly even after main fails.
        let broken_main = Stream::manual(Plain, Some(total_bytes));
        broken_main.push(&head);
        let healthy_ahead = Stream::manual(Plain, None);
        healthy_ahead.push(&ahead_bytes);
        let file = {
            let _entered = runtime.enter();
            let reach = Reach::new("test", move |_| {
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            *lock(&reach.ahead) = Some(Ahead {
                stream: healthy_ahead.clone(),
                head: span.head,
                from,
            });
            File::detect(&broken_main, reach).unwrap()
        };
        let handle = Interrupter::Progressive(Arc::new(Progressive::new(
            "test",
            duration,
            broken_main.clone(),
            Some(file),
        )));
        let mut decoder = handle.prepare_seek().open(seek_at).unwrap();
        broken_main.finish_test(Some("main connection dropped".to_owned()));
        healthy_ahead.finish_test(None);

        let mut drained = 0usize;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        assert!(
            drained > 600_000,
            "healthy ranged samples must drain: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(
            decoder.error().is_none(),
            "healthy active ranged reader must not inherit main failure: {:?}",
            decoder.error()
        );
    }

    /// Drains `decoder` and says how many samples it gave.
    fn drain(mut decoder: crate::decode::Decoded) -> usize {
        let mut drained = 0;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                assert!(!decoder.is_interrupted());
                assert!(decoder.error().is_none());
                return drained;
            }
            drained += batch.len();
        }
    }

    /// How many samples a decoder counting from the top of the whole `file` gives after `at`.
    fn counted(file: &[u8], duration: Duration, at: Duration) -> usize {
        use crate::decode::{Interrupter, Progressive};

        let whole = Stream::manual(Plain, Some(file.len() as u64));
        whole.push(file);
        whole.finish_test(None);
        let progressive = Arc::new(Progressive::new("test", duration, whole, None));
        drain(
            Interrupter::Progressive(progressive)
                .prepare_seek()
                .open(at)
                .unwrap(),
        )
    }

    /// A reach whose downloads would go nowhere, counting how many it starts.
    fn counting_reach(runtime: &tokio::runtime::Runtime) -> (Reach<Plain>, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let _entered = runtime.enter();
        let counter = starts.clone();
        let reach = Reach::new("test", move |_| {
            counter.fetch_add(1, AtomicOrdering::SeqCst);
            (
                Address::new(
                    "test",
                    reqwest::Client::new(),
                    "http://127.0.0.1:1/unused".to_owned(),
                ),
                Plain,
            )
        })
        .nearby(1024);
        (reach, starts)
    }

    #[test]
    fn a_constant_mp3_is_entered_past_its_download_at_the_exact_frame() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = 2000;
        let (file, starts) = mp3::tests::cbr(count, 300, 0);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let Some(Kind::Mp3(layout)) = Kind::detect(&spool(&file)) else {
            panic!("a constant file is entered");
        };
        let at = layout.time(1500) + Duration::from_millis(10);
        let from = layout.byte(layout.entry(at).unwrap()) - 1;

        // The main download has 60 frames; the one the seek needs is already running.
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file[..starts[60]]);
        let ahead = seeded_ahead(&file, layout.head, from);
        let (reach, range_starts) = counting_reach(&runtime);
        *lock(&reach.ahead) = Some(Ahead {
            stream: ahead,
            head: layout.head,
            from,
        });
        let progressive = Arc::new(Progressive::new(
            "test",
            duration,
            main.clone(),
            File::detect(&main, reach),
        ));
        let entered = drain(
            Interrupter::Progressive(progressive)
                .prepare_seek()
                .open(at)
                .unwrap(),
        );
        assert_eq!(range_starts.load(AtomicOrdering::SeqCst), 0);
        assert!(!main.done(), "the main download was not waited for");
        let expected = counted(&file, duration, at);
        assert!(
            entered.abs_diff(expected) <= 2,
            "entered {entered}, counted {expected}"
        );
    }

    #[test]
    fn a_constant_mp3_already_downloaded_is_entered_and_ends_where_the_top_does() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = 800;
        let (mut file, _) = mp3::tests::cbr(count, 0, 0);
        // A decoder from the top drops the encoder's delay and padding. One entered part way
        // drops the same delay from where it enters, and is cut where the padding starts.
        mp3::tests::lame(&mut file, 0, 576, 1000);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file);
        main.finish_test(None);
        let (reach, range_starts) = counting_reach(&runtime);
        let file_reach = File::detect(&main, reach).unwrap();
        assert!(
            file_reach
                .enter(&main, duration, Duration::from_millis(20), |reader| {
                    forward("test", reader)
                })
                .is_none(),
            "a seek to the first frames decodes from the top"
        );
        let progressive = Arc::new(Progressive::new("test", duration, main, Some(file_reach)));
        for at in [
            Duration::from_millis(123),
            Duration::from_secs_f64(11.37),
            duration - Duration::from_millis(200),
        ] {
            let entered = drain(
                Interrupter::Progressive(progressive.clone())
                    .prepare_seek()
                    .open(at)
                    .unwrap(),
            );
            let expected = counted(&file, duration, at);
            assert!(
                entered.abs_diff(expected) <= 2,
                "at {at:?}: entered {entered}, counted {expected}"
            );
        }
        assert_eq!(range_starts.load(AtomicOrdering::SeqCst), 0);

        // Past where the padding is cut, about 48 ms before the end, there is nothing left to
        // play, even though the entered decoder still holds padding until about 25 ms before it.
        let past = Interrupter::Progressive(progressive)
            .prepare_seek()
            .open(duration - Duration::from_millis(35));
        assert!(past.is_err());
    }

    #[test]
    fn an_mp3_whose_bitrate_changes_is_entered_only_where_its_frames_were_walked() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = 1200;
        let (file, starts) = mp3::tests::cbr(count, 0, 0);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let at = Duration::from_secs(25);
        // Every frame from 700 on, past what the layout checks, is at 192 kbit/s, which the
        // Info tag did not own up to.
        let mut file = file[..starts[700]].to_vec();
        file.extend(mp3_frames([0xff, 0xfb, 0xb0, 0x00], 626, count - 700));

        // Downloaded as far as frame 750, the walk finds the arithmetic wrong and the seek
        // past it counts from the top.
        let partial = Stream::manual(Plain, Some(file.len() as u64));
        partial.push(&file[..starts[700] + 50 * 626]);
        let (reach, range_starts) = counting_reach(&runtime);
        let partial_reach = File::detect(&partial, reach).unwrap();
        assert!(
            partial_reach
                .enter(&partial, duration, at, |reader| forward("test", reader))
                .is_none()
        );
        assert_eq!(range_starts.load(AtomicOrdering::SeqCst), 0);

        // Downloaded whole, the walk places every frame, so the seek is exact.
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file);
        main.finish_test(None);
        let (reach, _) = counting_reach(&runtime);
        let progressive = Arc::new(Progressive::new(
            "test",
            duration,
            main.clone(),
            File::detect(&main, reach),
        ));
        let entered = drain(
            Interrupter::Progressive(progressive)
                .prepare_seek()
                .open(at)
                .unwrap(),
        );
        assert_eq!(entered, counted(&file, duration, at));
    }

    /// The balanced file that defeats any check made only around a seek's target: at 48 kHz,
    /// with two 128 kbit/s frames swapped for one at 256 kbit/s past what the layout checks,
    /// and one 128 kbit/s frame swapped for two at 64 kbit/s past `at`. Its frame and byte
    /// totals stay exact, and every frame between the swaps starts where the arithmetic puts
    /// it, one frame later in the track than the arithmetic says.
    #[test]
    fn a_balanced_bitrate_change_is_exact_downloaded_and_a_frame_early_past_the_download() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = 1200;
        let mut file = vec![0xff, 0xfb, 0x94, 0x00];
        file.resize(4 + 32, 0);
        file.extend(b"Info");
        file.extend(0x03u32.to_be_bytes());
        file.extend((count as u32).to_be_bytes());
        file.extend(((count + 1) as u32 * 384).to_be_bytes());
        file.resize(384, 0);
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 600));
        let swapped = file.len();
        file.extend(mp3_frames([0xff, 0xfb, 0xd4, 0x00], 768, 1));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 397));
        file.extend(mp3_frames([0xff, 0xfb, 0x54, 0x00], 192, 2));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 200));
        assert_eq!(file.len(), (count + 1) * 384);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 48_000.0);
        let Some(Kind::Mp3(layout)) = Kind::detect(&spool(&file)) else {
            panic!("the file passes for constant");
        };
        let at = layout.time(900) + Duration::from_millis(10);
        let expected = counted(&file, duration, at);

        // Downloaded, the walk places the entry frame exactly.
        let whole = Stream::manual(Plain, Some(file.len() as u64));
        whole.push(&file);
        whole.finish_test(None);
        let (reach, _) = counting_reach(&runtime);
        let progressive = Arc::new(Progressive::new(
            "test",
            duration,
            whole.clone(),
            File::detect(&whole, reach),
        ));
        let entered = drain(
            Interrupter::Progressive(progressive)
                .prepare_seek()
                .open(at)
                .unwrap(),
        );
        assert!(
            entered.abs_diff(expected) <= 2,
            "entered {entered}, counted {expected}"
        );

        // Past the download nothing shows the swap, so the seek takes the Info tag at its word
        // and starts one 1152-sample frame early.
        let from = layout.byte(layout.entry(at).unwrap()) - 1;
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file[..swapped]);
        let (reach, _) = counting_reach(&runtime);
        *lock(&reach.ahead) = Some(Ahead {
            stream: seeded_ahead(&file, layout.head, from),
            head: layout.head,
            from,
        });
        let progressive = Arc::new(Progressive::new(
            "test",
            duration,
            main.clone(),
            File::detect(&main, reach),
        ));
        let entered = drain(
            Interrupter::Progressive(progressive)
                .prepare_seek()
                .open(at)
                .unwrap(),
        );
        assert!(
            entered.abs_diff(expected + 2 * 1152) <= 2,
            "entered {entered}, counted {expected}"
        );
    }

    /// A finished download of `file`'s first `head` bytes and then the file from byte `from`,
    /// as a seek past the main download starts one.
    fn seeded_ahead(file: &[u8], head: usize, from: u64) -> Stream<Plain> {
        let ahead = Stream::manual(Plain, None);
        ahead.push(&file[..head]);
        ahead.push(&file[from as usize..]);
        ahead.finish_test(None);
        ahead
    }

    /// An Info header frame without a seek table carrying `frames` and `bytes`.
    fn info_frame_without_toc(frames: u32, bytes: u32) -> Vec<u8> {
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(4 + 32, 0);
        frame.extend(b"Info");
        frame.extend(0x03u32.to_be_bytes());
        frame.extend(frames.to_be_bytes());
        frame.extend(bytes.to_be_bytes());
        frame.resize(417, 0);
        frame
    }

    #[test]
    fn info_header_without_toc_with_late_bitrate_change_counts_samples() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let prefix_frames = 50usize;
        let each_half = 150usize;
        let total_frames = prefix_frames + each_half * 2;
        let duration = Duration::from_secs_f64(total_frames as f64 * 1152.0 / 44_100.0);
        let prefix_audio = mp3_frames([0xff, 0xfb, 0x90, 0x00], 417, prefix_frames);
        let slow_half = mp3_frames([0xff, 0xfb, 0x50, 0x00], 208, each_half);
        let fast_half = mp3_frames([0xff, 0xfb, 0xb0, 0x00], 626, each_half);
        let total_bytes = (417 + prefix_audio.len() + slow_half.len() + fast_half.len()) as u64;

        let mut prefix = info_frame_without_toc(total_frames as u32, total_bytes as u32);
        prefix.extend(&prefix_audio);
        assert!(prefix.len() > 16 * 1024);

        let range_starts = Arc::new(AtomicUsize::new(0));
        let download = Stream::manual(Plain, Some(total_bytes));
        download.push(&prefix);
        let file = {
            let _entered = runtime.enter();
            let starts = range_starts.clone();
            let reach = Reach::new("test", move |_| {
                starts.fetch_add(1, Ordering::SeqCst);
                (
                    Address::new(
                        "test",
                        reqwest::Client::new(),
                        "http://127.0.0.1:1/unused".to_owned(),
                    ),
                    Plain,
                )
            })
            .nearby(1024);
            File::detect(&download, reach)
        };
        assert!(file.is_none());

        let progressive = Arc::new(Progressive::new("test", duration, download.clone(), file));
        let cancel = progressive.current_cancel();
        let handle = Interrupter::Progressive(progressive);
        let seek = handle.prepare_seek();
        let opener = std::thread::spawn(move || seek.open(duration / 2));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        download.push(&slow_half);
        download.push(&fast_half);
        download.finish_test(None);

        let mut decoder = opener.join().unwrap().unwrap();
        assert_eq!(range_starts.load(Ordering::SeqCst), 0);
        let mut drained = 0usize;
        loop {
            let batch = decoder.take(4096, 1.0, Vec::new());
            if batch.is_empty() {
                break;
            }
            drained += batch.len();
        }
        // True midpoint leaves ~175 frames (~403,200 samples); a linear byte shortcut over the
        // constant 128 kbit/s prefix would jump into the 192 kbit/s tail and leave ~117 frames
        // (~270,000 samples).
        assert!(
            (385_000..408_000).contains(&drained),
            "unexpected remaining sample count: {drained}"
        );
        assert!(!decoder.is_interrupted());
        assert!(decoder.error().is_none());
    }

    #[test]
    fn a_range_that_breaks_before_the_target_falls_back_to_the_main_download() {
        use crate::decode::{Interrupter, Progressive};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let count = 2000;
        let (file, starts) = mp3::tests::cbr(count, 0, 0);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let Some(Kind::Mp3(layout)) = Kind::detect(&spool(&file)) else {
            panic!("a constant file is entered");
        };
        let at = layout.time(1500) + Duration::from_millis(10);
        let entry = layout.entry(at).unwrap();
        let from = layout.byte(entry) - 1;

        // The range brings two frames, enough to open a decoder but three frames short of the
        // target, and then breaks for good.
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file[..starts[60]]);
        let ahead = Stream::manual(Plain, None);
        ahead.push(&file[..layout.head]);
        ahead.push(&file[from as usize..starts[entry as usize + 2]]);
        let (reach, range_starts) = counting_reach(&runtime);
        *lock(&reach.ahead) = Some(Ahead {
            stream: ahead.clone(),
            head: layout.head,
            from,
        });
        let progressive = Arc::new(Progressive::new(
            "test",
            duration,
            main.clone(),
            File::detect(&main, reach),
        ));
        let cancel = progressive.current_cancel();
        let seek = Interrupter::Progressive(progressive).prepare_seek();
        let opener = std::thread::spawn(move || seek.open(at));
        let started = Instant::now();
        while !cancel.is_waiting() {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        ahead.finish_test(Some("ranged peer reset".to_owned()));
        main.push(&file[starts[60]..]);
        main.finish_test(None);
        let entered = drain(opener.join().unwrap().unwrap());
        assert_eq!(range_starts.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(entered, counted(&file, duration, at));
    }

    #[test]
    fn a_change_of_bitrate_stops_every_later_seek_entering_part_way() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // At 48 kHz, 128 kbit/s and then at frame 700 four frames at 32 kbit/s, one at 128 and
        // three at 256, whose bytes add up so every frame after them is where the arithmetic
        // puts it. Frame 704 can reach back into frame 700 for its main data, which the three
        // frames before it do not hold.
        let count = 1200;
        let mut file = vec![0xff, 0xfb, 0x94, 0x00];
        file.resize(4 + 32, 0);
        file.extend(b"Info");
        file.extend(0x03u32.to_be_bytes());
        file.extend((count as u32).to_be_bytes());
        file.extend(((count + 1) as u32 * 384).to_be_bytes());
        file.resize(384, 0);
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 700));
        file.extend(mp3_frames([0xff, 0xfb, 0x14, 0x00], 96, 4));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 1));
        file.extend(mp3_frames([0xff, 0xfb, 0xd4, 0x00], 768, 3));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 492));
        assert_eq!(file.len(), (count + 1) * 384);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 48_000.0);
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file);
        main.finish_test(None);
        let Some(Kind::Mp3(layout)) = Kind::detect(&spool(&file)) else {
            panic!("the file passes for constant");
        };
        let open = |reader| forward("test", reader);
        let early = layout.time(100) + Duration::from_millis(10);

        let (reach, _) = counting_reach(&runtime);
        let fresh = File::detect(&main, reach).unwrap();
        assert!(fresh.enter(&main, duration, early, open).is_some());

        let (reach, _) = counting_reach(&runtime);
        let file_reach = File::detect(&main, reach).unwrap();
        let at = layout.time(704) + Duration::from_millis(10);
        assert_eq!(layout.entry(at), Some(701));
        assert!(file_reach.enter(&main, duration, at, open).is_none());
        assert!(
            file_reach.enter(&main, duration, early, open).is_none(),
            "nothing in the file is taken as constant any more"
        );
    }

    #[test]
    fn a_frame_a_seek_lands_on_that_is_not_the_layouts_stops_every_later_seek() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // At 48 kHz, 128 kbit/s with one frame at 256 at frame 1200, which pushes every frame
        // after it a frame along, and two at 64 at frame 1500, which bring them back.
        let count = 1800;
        let mut file = vec![0xff, 0xfb, 0x94, 0x00];
        file.resize(4 + 32, 0);
        file.extend(b"Info");
        file.extend(0x03u32.to_be_bytes());
        file.extend((count as u32).to_be_bytes());
        file.extend(((count + 1) as u32 * 384).to_be_bytes());
        file.resize(384, 0);
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 1200));
        file.extend(mp3_frames([0xff, 0xfb, 0xd4, 0x00], 768, 1));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 299));
        file.extend(mp3_frames([0xff, 0xfb, 0x54, 0x00], 192, 2));
        file.extend(mp3_frames([0xff, 0xfb, 0x94, 0x00], 384, 298));
        assert_eq!(file.len(), (count + 1) * 384);
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 48_000.0);
        let Some(Kind::Mp3(layout)) = Kind::detect(&spool(&file)) else {
            panic!("the file passes for constant");
        };
        let open = |reader| forward("test", reader);
        let swapped = layout.time(1203) + Duration::from_millis(10);
        assert_eq!(layout.entry(swapped), Some(1200));
        let shifted = layout.time(1450) + Duration::from_millis(10);

        // The main download holds the first 700 frames, and one range runs from the swapped
        // frame to the end. A frame a frame along looks like the layout's, so the second seek
        // alone would enter a frame early.
        let main = Stream::manual(Plain, Some(file.len() as u64));
        main.push(&file[..701 * 384]);
        let from = layout.byte(1200) - 1;
        let seeded = |reach: &Reach<Plain>| {
            *lock(&reach.ahead) = Some(Ahead {
                stream: seeded_ahead(&file, layout.head, from),
                head: layout.head,
                from,
            });
        };

        let (reach, _) = counting_reach(&runtime);
        seeded(&reach);
        let alone = File::detect(&main, reach).unwrap();
        assert!(
            alone.enter(&main, duration, shifted, open).is_some(),
            "nothing it reads shows the shift"
        );

        let (reach, _) = counting_reach(&runtime);
        seeded(&reach);
        let landed = File::detect(&main, reach).unwrap();
        assert!(landed.enter(&main, duration, swapped, open).is_none());
        assert!(
            landed.enter(&main, duration, shifted, open).is_none(),
            "the swapped frame shows the file is not constant"
        );
        assert!(
            landed
                .enter(&main, duration, layout.time(300), open)
                .is_none(),
            "not even where the main download walked"
        );
    }

    /// How a test server answers a range request for byte `start` of a file of `size` bytes:
    /// the `Content-Range` it names, and the bytes it sends from `start`.
    type Answer = fn(usize, usize) -> (String, std::ops::Range<usize>);

    /// Serves `file` on a local port, answering every range request as `answer` says, and
    /// counts the requests.
    async fn serve(file: Vec<u8>, answer: Answer) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/track", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                counter.fetch_add(1, AtomicOrdering::SeqCst);
                let request = String::from_utf8_lossy(&request).to_lowercase();
                let start: usize = request
                    .split("range: bytes=")
                    .nth(1)
                    .and_then(|range| range.split('-').next())
                    .and_then(|start| start.parse().ok())
                    .unwrap();
                let (range, sent) = answer(start, file.len());
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: {range}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    sent.len(),
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(&file[sent]).await.unwrap();
                socket.shutdown().await.ok();
            }
        });
        (url, requests)
    }

    /// Every byte `download` brings, or the error it ends with.
    async fn download_all(download: &mut Resuming) -> Result<Vec<u8>> {
        use crate::stream::Source as _;

        let mut received = Vec::new();
        while let Some(chunk) = download.chunk().await? {
            received.extend_from_slice(&chunk);
        }
        Ok(received)
    }

    /// A file whose bytes each say where they are, nearly.
    fn numbered(size: u32) -> Vec<u8> {
        (0..size).map(|byte| (byte % 251) as u8).collect()
    }

    #[tokio::test]
    async fn a_short_range_is_asked_again_for_the_rest() {
        let file = numbered(5000);
        // The first answer stops 100 bytes in, as a short 206 does.
        let (url, _) = serve(file.clone(), |start, size| {
            let end = match start {
                1000 => 1100,
                _ => size,
            };
            (format!("bytes {start}-{}/{size}", end - 1), start..end)
        })
        .await;
        let address = Address::new("test", reqwest::Client::new(), url);
        let mut download = Resuming::new(address, 1000);
        assert_eq!(download_all(&mut download).await.unwrap(), file[1000..]);
    }

    #[tokio::test]
    async fn a_range_that_hides_the_size_never_unsets_it_or_ends_the_file_early() {
        let file = numbered(5000);
        // The first answer names no size and stops 100 bytes in.
        let (url, _) = serve(file.clone(), |start, size| match start {
            1000 => ("bytes 1000-1099/*".into(), 1000..1100),
            _ => (format!("bytes {start}-{}/{size}", size - 1), start..size),
        })
        .await;
        let address = Address::new("test", reqwest::Client::new(), url.clone());
        let mut download = Resuming::new(address, 1000);
        download.size = Some(5000);
        assert_eq!(download_all(&mut download).await.unwrap(), file[1000..]);

        // With no size known from before, there is no telling where the file ends.
        let address = Address::new("test", reqwest::Client::new(), url);
        let mut download = Resuming::new(address, 1000);
        assert!(download_all(&mut download).await.is_err());

        // Bytes sent past the size the server named are not taken as the file's.
        let (url, _) = serve(numbered(5200), |start, _| {
            (format!("bytes {start}-4999/5000"), start..5200)
        })
        .await;
        let address = Address::new("test", reqwest::Client::new(), url);
        let mut download = Resuming::new(address, 1000);
        assert_eq!(download_all(&mut download).await.unwrap(), file[1000..]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_range_answered_a_byte_at_a_time_runs_out_its_retries() {
        // Every answer names the rest of the file and sends one byte of it.
        let (url, requests) = serve(numbered(5000), |start, size| {
            (
                format!("bytes {start}-{}/{size}", size - 1),
                start..start + 1,
            )
        })
        .await;
        let address = Address::new("test", reqwest::Client::new(), url);
        let mut download = Resuming::new(address, 1000);
        let ended = tokio::time::timeout(Duration::from_secs(600), download_all(&mut download))
            .await
            .expect("the download gives up within its retry window");
        assert!(ended.is_err());
        let asked = requests.load(AtomicOrdering::SeqCst);
        assert!(asked <= 12, "asked {asked} times");
    }

    #[tokio::test]
    async fn dropping_unprimed_stream_cancels_retrying_source_backoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::sync::oneshot;

        struct DropSignal(Option<oneshot::Sender<()>>);

        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        struct Retrying {
            first: Option<Bytes>,
            attempts: Arc<AtomicUsize>,
            entered_wait: Option<oneshot::Sender<()>>,
            wait_aborted: Option<oneshot::Sender<()>>,
            _source_dropped: DropSignal,
        }

        impl stream::Source for Retrying {
            async fn chunk(&mut self) -> Result<Option<Bytes>> {
                if let Some(first) = self.first.take() {
                    return Ok(Some(first));
                }
                let mut backoff = Backoff::new("test");
                let _aborted = DropSignal(self.wait_aborted.take());
                loop {
                    self.attempts.fetch_add(1, Ordering::SeqCst);
                    if let Some(tx) = self.entered_wait.take() {
                        let _ = tx.send(());
                    }
                    backoff.wait(anyhow!("connection reset")).await?;
                }
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (aborted_tx, aborted_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let source = Retrying {
            first: Some(Bytes::from_static(b"head")),
            attempts: attempts.clone(),
            entered_wait: Some(entered_tx),
            wait_aborted: Some(aborted_tx),
            _source_dropped: DropSignal(Some(dropped_tx)),
        };
        let stream = Stream::pulling(source, Some(stream::PREROLL as u64 * 2), Plain);
        let mut weak = stream.downgrade();
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stream.primed())
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(2), aborted_rx)
            .await
            .expect("dropping unprimed stream must cancel in-flight Backoff::wait")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("dropping unprimed stream must drop retrying source")
            .unwrap();
        assert!(
            !tokio::time::timeout(Duration::from_secs(2), weak.finished())
                .await
                .unwrap()
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
