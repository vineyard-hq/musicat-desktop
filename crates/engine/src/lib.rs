//! One playback engine, for every provider whose tracks are a file to decode.
//!
//! Two threads share the work: a tokio thread fetches, and one audio thread decodes and feeds
//! [`sound::sink::Paced`]. Neither the audio callback nor the runtime ever waits on the network,
//! so a track starts as soon as its first seconds are in. The engine owns everything that is the
//! same whoever the provider is: the queue of commands, the preload, the gapless join, where a
//! position is reported from, and what a lost output device does.
//!
//! A provider supplies [`Fetch`] to load a track and open its decoder. Local reads a file
//! from disk, YouTube requests byte ranges and SoundCloud opens incremental HLS or
//! progressive audio.
//!
//! Loudness normalisation lives here too. A provider only reports how loud a track is, and the
//! engine decides what gain that earns.

use std::marker::PhantomData;
use std::mem::DropGuard;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use async_trait::async_trait;
use futures::future::BoxFuture;
use music::vault::Shelf;
use music::{
    Ask, AudioEvidence, EncodedAudio, Encoding, Fraction, Normalisation, PlayRequest,
    PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory, Player, Releases, TrackId,
    TrackSignal, Tuning,
};
use sound::audio::{Chain, Volume};
use sound::decode::{Decoded, Interrupter, PreparedSeek};
use sound::sink::{Cue, Hush, Paced, packet, watch_for_output};
use sound::spectrum::Spectrum;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

/// Names the cache entry a track is kept under at an ask, see [`Fetch::variant`].
type VariantOf = Arc<dyn Fn(Ask) -> Option<String> + Send + Sync>;
/// Names the cache entry a kept copy belongs under by its facts, see [`Fetch::kept_variant`].
type KeptVariant = Arc<dyn Fn(&[u8]) -> Option<String> + Send + Sync>;

/// How often a download reports how far it has got.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// How many frames the decoder hands over at a time. Small enough that a skip is heard at once,
/// large enough that the queue is not rebuilt for every few samples.
const CHUNK: usize = 4096;
/// The common loudness target in LUFS.
const TARGET_LUFS: f32 = -14.0;
/// The level ReplayGain 2.0 measures its gain against, in LUFS.
const REPLAYGAIN_LUFS: f32 = -18.0;
/// The most normalisation may raise a track, about 12 dB, whatever headroom its peak claims.
const BOOST_CAP: f32 = 4.0;

/// How loud a track is, as its source measured it. The engine compares this with
/// `TARGET_LUFS` to decide the track's gain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Loudness {
    /// Integrated loudness in LUFS.
    pub lufs: f32,
    /// The peak as a fraction of full scale, sample or true peak. Without one a quiet track is
    /// never raised, since nothing says how far it can go before it clips.
    pub peak: Option<f32>,
}

impl Loudness {
    /// Read the ReplayGain adjustment in dB and peak from file tags.
    pub fn replay_gain(gain_db: f32, peak: Option<f32>) -> Self {
        Self {
            lufs: REPLAYGAIN_LUFS - gain_db,
            peak: peak.filter(|peak| *peak > 0.0),
        }
    }
}

/// What the engine needs from a provider, and all it needs.
///
/// `load` runs on the engine's tokio runtime; `open` runs on the audio thread, where it must
/// not wait on anything but bytes already arriving.
#[async_trait]
pub trait Fetch: Send + Sync + 'static {
    /// What a fetch produced. It is cloned to queue a track behind the one playing and to keep
    /// it for the load that follows, so it should be a handle to a download rather than the
    /// bytes themselves.
    type Loaded: Clone + Send + 'static;

    /// What to call this engine's threads.
    fn name(&self) -> &'static str;

    /// Where this provider keeps tracks, when it keeps any. A provider with a shelf can download
    /// a track without playing it.
    fn shelf(&self) -> Option<&Shelf> {
        None
    }

    /// Whether a track on the shelf plays with no network. A provider that has to license every
    /// play says no, and its downloads only save the fetch.
    fn plays_offline(&self) -> bool {
        true
    }

    /// What a track fetched at `ask` is cached under, when a whole cached copy plays with no
    /// network the way a download does. The default keeps the cache out of offline play.
    fn variant(&self, _ask: Ask) -> Option<String> {
        None
    }

    /// Every variant a cached copy of a track may be kept under, so a track the provider no
    /// longer serves leaves none behind. The default names none.
    fn variants(&self) -> Vec<String> {
        Vec::new()
    }

    /// Whether this engine can fall back to another cached quality when loading offline.
    fn any_cached_quality(&self) -> bool {
        false
    }

    /// What a kept copy with `facts` is cached under, the way [`variant`](Self::variant) names
    /// the copy a fetch makes. A removed download is then moved to the cache rather than
    /// deleted. The default deletes it.
    fn kept_variant(&self, _facts: &[u8]) -> Option<String> {
        None
    }

    /// Fetches a track at `ask`: enough of it to start decoding, not all of it.
    async fn load(&self, id: &TrackId, ask: Ask) -> Result<Self::Loaded>;

    /// How long the track is, when the fetch learned it. The engine announces it so a seek bar
    /// has something to draw before the decoder knows.
    fn length(&self, _loaded: &Self::Loaded) -> Option<Duration> {
        None
    }

    /// How loud the track is, when its source measured it. The engine turns this into the
    /// track's gain when normalisation is on.
    fn loudness(&self, _loaded: &Self::Loaded) -> Option<Loudness> {
        None
    }

    /// How the track is encoded, when the fetch learned it. The signal path shows it.
    fn encoding(&self, _loaded: &Self::Loaded) -> Option<Encoding> {
        None
    }

    /// The encoded file the track decodes from, exactly as opened, for a lyrics report to name
    /// the recording heard. It must be cheap, since the audio thread asks as it opens a track,
    /// and must not keep the download alive. The default names none, and the engine then
    /// offers no evidence for the track.
    fn encoded(&self, _loaded: &Self::Loaded) -> Option<EncodedAudio> {
        None
    }

    /// Whether a failed load means the listener has to sign in. The engine reports that as
    /// gated rather than as the track being unavailable.
    fn gated(&self, _error: &anyhow::Error) -> bool {
        false
    }

    /// Whether a failed load means the provider refuses the network the app connects from. The
    /// engine reports that as blocked, since every other track would fail the same way.
    fn blocked(&self, _error: &anyhow::Error) -> bool {
        false
    }

    /// What to call the file of a plain download of track `id`, such as its artist and title.
    /// `None` names it after a hash of the id. Only a provider whose shelf keeps plain files
    /// is asked.
    async fn label(&self, _id: &TrackId) -> Option<String> {
        None
    }

    /// Resolves once the whole track has arrived, or its download has ended some other way.
    /// The engine reports it so the next track can be fetched without taking bandwidth from
    /// this one. The default answers at once, which suits a track that is already on disk.
    async fn downloaded(&self, _loaded: &Self::Loaded) {}

    /// Gives up on whatever the track still waits for once the engine stops watching it, which
    /// it does as it stops the track or after the track ended. A decoder blocked on that wait
    /// then returns, so the audio thread can take the stop. The default has nothing to give up.
    fn abandon(&self, _loaded: &Self::Loaded) {}

    /// Whether a track fetched ahead broke before it played and can no longer play in full. The
    /// engine then drops it and fetches the track again when it is wanted, so a failure surfaces
    /// as that load's error instead of a track that ends early. The default never spoils.
    fn spoiled(&self, _loaded: &Self::Loaded) -> bool {
        false
    }

    /// How much of the track has arrived, from 0 to 1, when the fetch can tell. A download shows
    /// it as it goes.
    fn progress(&self, _loaded: &Self::Loaded) -> Option<f32> {
        None
    }

    /// A handle for cancelling an initial decoder open that can block on a resume point.
    fn interrupter(&self, _loaded: &Self::Loaded) -> Option<Interrupter> {
        None
    }

    /// Whether [`interrupter`](Self::interrupter) hands back a handle for this fetch's tracks,
    /// which lets a newer seek interrupt an older one. A fetch that gives one answers true.
    fn interrupts(&self) -> bool {
        false
    }

    /// Opens a decoder placed at `at`. `None` means the track cannot be played, which the
    /// engine reports as unavailable.
    fn open(&self, id: &TrackId, loaded: &Self::Loaded, at: Duration) -> Option<Decoded>;

    /// Opens a decoder as near `at` as the download allows and says where it really starts,
    /// which is where the engine reports the position from. The default is [`open`](Self::open)
    /// exactly at `at`. A provider that may have to start earlier than asked overrides this.
    fn open_near(
        &self,
        id: &TrackId,
        loaded: &Self::Loaded,
        at: Duration,
    ) -> Option<(Decoded, Duration)> {
        self.open(id, loaded, at).map(|source| (source, at))
    }

    /// Whether a seek opens a second decoder at the target rather than moving the running one.
    ///
    /// A fragmented stream has no index for a decoder to jump around in: asking one to seek
    /// leaves it producing nothing, which looks exactly like a track that ended.
    fn reopen_to_seek(&self) -> bool {
        false
    }
}

/// A playback factory that starts an engine over a fetch `build` makes for each start. A
/// provider's fetch only reads the vault from the config, since the rest reaches the engine.
pub fn factory<F: Fetch>(
    build: impl Fn(&PlaybackConfig) -> F + Send + Sync + 'static,
) -> Arc<dyn PlaybackFactory> {
    Arc::new(Built(build, PhantomData))
}

/// Starts an engine for `fetch`. The pair it hands back is what a `PlaybackFactory` returns.
pub fn start<F: Fetch>(
    fetch: F,
    config: PlaybackConfig,
) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
    let (commands, command_rx) = unbounded_channel();
    let (events, event_rx) = unbounded_channel();
    let spectrum = Spectrum::new();
    let engine_spectrum = spectrum.clone();
    let name = fetch.name();
    let shelf = fetch.shelf().cloned();
    let offline = fetch.plays_offline();
    let ask = Mutex::new(config.tuning.ask);
    let fetch = Arc::new(fetch);
    let variant: VariantOf = {
        let fetch = fetch.clone();
        Arc::new(move |ask| fetch.variant(ask))
    };
    let kept_variant: KeptVariant = {
        let fetch = fetch.clone();
        Arc::new(move |facts| fetch.kept_variant(facts))
    };
    let variants = fetch.variants();
    let any_cached_quality = fetch.any_cached_quality();
    let interrupts = fetch.interrupts();
    let (cue, written) = Cue::new();
    let heard = Heard::default();
    let sound = Sound {
        cue: cue.clone(),
        written,
        heard: heard.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name(format!("{name}-playback"))
        .spawn(move || run(fetch, config, command_rx, events, engine_spectrum, sound));
    if let Err(error) = spawned {
        log::error!("playback: cannot spawn the {name} engine thread: {error}");
    }
    (
        Box::new(Handle {
            commands,
            spectrum,
            shelf,
            offline,
            ask,
            variant,
            kept_variant,
            variants,
            any_cached_quality,
            interrupts,
            heard,
            cue,
        }),
        Box::new(Events(event_rx)),
    )
}

/// The factory [`factory`] returns. The marker names the fetch type the builder makes.
struct Built<B, F>(B, PhantomData<fn() -> F>);

impl<B, F> PlaybackFactory for Built<B, F>
where
    B: Fn(&PlaybackConfig) -> F + Send + Sync,
    F: Fetch,
{
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        start((self.0)(&config), config)
    }
}

enum Command {
    Load {
        request: PlayRequest,
        id: TrackId,
        at: Option<Duration>,
        play: bool,
        seamless: bool,
    },
    Preload {
        id: TrackId,
        segue: bool,
    },
    /// Take back the gapless join lined up behind the current track. A join the decoder has
    /// already crossed but nobody has heard yet is withdrawn too, so the current track ends
    /// plainly at its last sample.
    Unline,
    /// Drop what was fetched or is fetching ahead and the join lined up behind the current
    /// track, so nothing more of it downloads. The current track plays on.
    Unfetch,
    Play,
    Pause,
    /// Drop the track and its fetch, so nothing more of it downloads.
    Stop,
    Seek(Duration),
    Gain(f32),
    /// Take new settings. A changed ask drops what was fetched ahead at the old one.
    Retune(Tuning),
    /// Fetch a whole track into the downloads without playing it, and say how that went.
    Download {
        id: TrackId,
        progress: Fraction,
        done: oneshot::Sender<Result<()>>,
    },
    /// Rewrite these downloads as plain files where they are still sealed, and say when that is
    /// done.
    Unseal {
        ids: Vec<TrackId>,
        done: oneshot::Sender<()>,
    },
}

/// What the audio thread is told to do. Everything that touches the network has happened by the
/// time one of these is sent.
enum Job<F: Fetch> {
    /// Decode this track from `at`, dropping whatever was playing.
    Play {
        active: Active,
        loaded: F::Loaded,
        at: Duration,
        playing: bool,
        seq: u64,
    },
    /// Line this track up behind the current one, for a gapless join.
    Queue {
        active: Active,
        loaded: F::Loaded,
    },
    /// Drop the track `Queue` lined up, so the current one ends with nothing after it.
    Unqueue,
    /// Drop whatever is decoding and hold the output silent. A load sends this before it waits
    /// on the fetch, so the track being replaced cannot be heard again whatever happens next.
    Stop,
    /// Resume playback, optionally adopting a newly issued request for an already-loaded track.
    /// `transport` numbers a play the listener asked for, which a later pause or play
    /// supersedes; a resume without one is the engine's own.
    Resume {
        adopt: Option<(LoadId, PlayRequest)>,
        transport: Option<u64>,
    },
    /// Pause playback. `transport` numbers it, so a later play or pause supersedes it.
    Pause {
        transport: Option<u64>,
    },
    /// Move within the track being decoded. The bytes are already arriving, so this is local.
    Seek {
        position: Duration,
        seq: u64,
    },
    Gain(f32),
    /// Turn normalisation on or off, for the track decoding now and every one after it.
    Normalise(bool),
}

struct Handle {
    commands: UnboundedSender<Command>,
    spectrum: Spectrum,
    /// Where the provider keeps tracks, which says what is downloaded without asking the
    /// engine thread.
    shelf: Option<Shelf>,
    /// Whether what is on the shelf plays with no network, as [`Fetch::plays_offline`] said.
    offline: bool,
    /// What tracks are fetched at, as last retuned, which picks the cached copy a track would
    /// play from.
    ask: Mutex<Ask>,
    variant: VariantOf,
    kept_variant: KeptVariant,
    /// Every variant a cached copy may be kept under, as [`Fetch::variants`] named them.
    variants: Vec<String>,
    any_cached_quality: bool,
    /// Whether a seek interrupts an older one, as [`Fetch::interrupts`] said.
    interrupts: bool,
    /// The track being heard, shared with the audio thread, read for lyrics evidence.
    heard: Heard,
    /// What the output has drawn, which places the heard track's position.
    cue: Cue,
}

/// The output's side of an engine, made with its handle so the handle can read where the sound
/// is without asking the engine thread.
struct Sound {
    cue: Cue,
    written: UnboundedReceiver<u32>,
    heard: Heard,
}

impl Player for Handle {
    fn load(&self, track_id: &TrackId, at: Duration, seamless: bool) -> Result<PlayRequest> {
        let request = PlayRequest::fresh();
        self.commands
            .send(Command::Load {
                request,
                id: track_id.clone(),
                at: (!at.is_zero()).then_some(at),
                play: true,
                seamless,
            })
            .context("cannot reach the playback engine")?;
        Ok(request)
    }

    fn load_paused_at(&self, track_id: &TrackId, at: Duration) -> Result<PlayRequest> {
        let request = PlayRequest::fresh();
        self.commands
            .send(Command::Load {
                request,
                id: track_id.clone(),
                at: Some(at),
                play: false,
                seamless: false,
            })
            .context("cannot reach the playback engine")?;
        Ok(request)
    }

    fn preload(&self, track_id: &TrackId, segue: bool) -> Result<()> {
        self.commands
            .send(Command::Preload {
                id: track_id.clone(),
                segue,
            })
            .context("cannot reach the playback engine")
    }

    fn unline(&self) {
        self.commands.send(Command::Unline).ok();
    }

    fn unfetch(&self) {
        self.commands.send(Command::Unfetch).ok();
    }

    fn play(&self) {
        self.commands.send(Command::Play).ok();
    }

    fn pause(&self) {
        self.commands.send(Command::Pause).ok();
    }

    fn stop(&self) {
        self.commands.send(Command::Stop).ok();
    }

    fn seek(&self, position: Duration) {
        self.commands.send(Command::Seek(position)).ok();
    }

    fn set_gain(&self, gain: f32) {
        self.commands.send(Command::Gain(gain)).ok();
    }

    fn interrupts_seeks(&self) -> bool {
        self.interrupts
    }

    fn retune(&self, tuning: Tuning) -> bool {
        *self.ask.lock().unwrap_or_else(PoisonError::into_inner) = tuning.ask;
        self.commands.send(Command::Retune(tuning)).is_ok()
    }

    fn spectrum(&self) -> Option<Spectrum> {
        Some(self.spectrum.clone())
    }

    fn audio_evidence(&self, track_id: &TrackId, request: PlayRequest) -> Option<AudioEvidence> {
        self.heard.evidence(&self.cue, track_id, request)
    }

    fn download(&self, track_id: &TrackId, progress: Fraction) -> BoxFuture<'static, Result<()>> {
        let (done, answer) = oneshot::channel();
        let sent = match self.shelf {
            Some(_) => self
                .commands
                .send(Command::Download {
                    id: track_id.clone(),
                    progress,
                    done,
                })
                .context("cannot reach the playback engine"),
            None => Err(anyhow!("this provider cannot download")),
        };
        Box::pin(async move {
            sent?;
            answer.await.context("the playback engine stopped")?
        })
    }

    fn downloaded(&self, track_id: &TrackId) -> bool {
        self.shelf
            .as_ref()
            .is_some_and(|shelf| shelf.holds(&track_id.to_string()))
    }

    fn releases(&self) -> Option<Arc<dyn Releases>> {
        let releaser = self.releaser()?;
        Some(Arc::new(releaser))
    }

    fn unseal(&self, track_ids: Vec<TrackId>) -> BoxFuture<'static, ()> {
        let (done, answer) = oneshot::channel();
        if self.shelf.as_ref().is_some_and(Shelf::keeps_plain) {
            self.commands
                .send(Command::Unseal {
                    ids: track_ids,
                    done,
                })
                .ok();
        }
        Box::pin(async move {
            answer.await.ok();
        })
    }

    /// A download or a complete cached copy the provider can use plays offline.
    fn plays_offline(&self, track_id: &TrackId) -> bool {
        let Some(shelf) = self.shelf.as_ref().filter(|_| self.offline) else {
            return false;
        };
        let id = track_id.to_string();
        if shelf.may_hold(&id) {
            return true;
        }
        if self.any_cached_quality {
            return self
                .variants
                .iter()
                .any(|variant| shelf.caches(&id, variant));
        }
        let ask = *self.ask.lock().unwrap_or_else(PoisonError::into_inner);
        (self.variant)(ask).is_some_and(|variant| shelf.caches(&id, &variant))
    }

    /// Removes the download of a track. For a provider whose cached copies play offline, the
    /// bytes move to the cache instead, off this thread, since that rewrites the whole track.
    fn discard(&self, track_id: &TrackId) {
        if let Some(releaser) = self.releaser() {
            releaser.discard(track_id);
        }
    }

    /// Removes the download of a track no longer served and its cached copies at every
    /// variant the provider caches under.
    fn revoke(&self, track_id: &TrackId) {
        let Some(shelf) = self.shelf.clone() else {
            return;
        };
        shelf.revoke(&track_id.to_string(), &self.variants);
    }
}

impl Handle {
    /// What removes this engine's downloads at the fetch settings it has now, `None` when the
    /// provider keeps nothing.
    fn releaser(&self) -> Option<Releaser> {
        let shelf = self.shelf.clone()?;
        let ask = *self.ask.lock().unwrap_or_else(PoisonError::into_inner);
        Some(Releaser {
            shelf,
            demotes: (self.variant)(ask).is_some(),
            kept_variant: self.kept_variant.clone(),
        })
    }
}

/// Checks and removes downloads off the engine's handle, so a release pass can run on a
/// blocking thread.
struct Releaser {
    shelf: Shelf,
    /// Whether a removed download moves to the cache, for a provider whose cached copies play
    /// offline at the settings the releaser was made with.
    demotes: bool,
    kept_variant: KeptVariant,
}

impl Releases for Releaser {
    fn present(&self, track_id: &TrackId) -> Result<bool> {
        self.shelf.download_present(&track_id.to_string())
    }

    fn discard(&self, track_id: &TrackId) {
        let id = track_id.to_string();
        if !self.demotes {
            return self.shelf.discard(&id);
        }
        // asked for here, so a download asked for next keeps the file and a sign-out since
        // takes the move's copy away
        let Some(demotion) = self.shelf.demotion(&id) else {
            return;
        };
        let shelf = self.shelf.clone();
        let kept_variant = self.kept_variant.clone();
        let moving = std::thread::Builder::new()
            .name("vault-demote".into())
            .spawn(move || shelf.demote(demotion, |facts| kept_variant(facts)));
        if let Err(error) = moving {
            log::warn!("playback: cannot move a download to the cache: {error}");
        }
    }
}

struct Events(UnboundedReceiver<PlaybackEvent>);

#[async_trait]
impl PlaybackEvents for Events {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        self.0.recv().await
    }
}

/// Cancels a fetch or download watch when the engine stops waiting for it.
type AbortOnDrop = DropGuard<tokio::task::AbortHandle, fn(tokio::task::AbortHandle)>;

/// Owns the next track's load and cancels it when it is replaced or the engine ends.
struct Preload {
    id: TrackId,
    request: u64,
    segue: bool,
    _task: AbortOnDrop,
}

impl Preload {
    /// Reuses a pending load of the same track and remembers a later request to queue it.
    /// The sequence must be shared by every preload in an engine.
    fn request(
        slot: &mut Option<Self>,
        sequence: &mut u64,
        id: TrackId,
        segue: bool,
        start: impl FnOnce(u64) -> tokio::task::AbortHandle,
    ) {
        if let Some(pending) = slot.as_mut().filter(|pending| pending.id == id) {
            pending.segue |= segue;
            return;
        }
        *slot = None;
        *sequence += 1;
        *slot = Some(Self {
            id,
            request: *sequence,
            segue,
            _task: abort_on_drop(start(*sequence)),
        });
    }

    /// Accepts only the active request's completion, even if an older request used the same id.
    fn finish(slot: &mut Option<Self>, request: u64) -> Option<bool> {
        let pending = slot.take_if(|pending| pending.request == request)?;
        Some(pending.segue)
    }
}

/// Wraps a task's abort handle so the task is cancelled when the guard is dropped.
fn abort_on_drop(handle: tokio::task::AbortHandle) -> AbortOnDrop {
    DropGuard::new(handle, |handle| handle.abort())
}

/// What the fetch of one track came back with, and whether anything still wants it.
struct Fetched<F: Fetch> {
    epoch: u64,
    id: TrackId,
    preload: Option<u64>,
    result: Result<F::Loaded>,
}

/// Identifies one play or gapless-join load of a track, so stale joins or failures from an
/// earlier load of the same track id never affect its replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoadId(u64);

/// Allocates monotonically increasing [`LoadId`] values within one engine loop.
#[derive(Default)]
struct LoadIds(u64);

impl LoadIds {
    /// Returns a fresh load identity distinct from every earlier load in this engine.
    fn next(&mut self) -> LoadId {
        self.0 += 1;
        LoadId(self.0)
    }
}

/// One loaded track slot identified by its engine load identity, track id and play request.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Active {
    load: LoadId,
    id: TrackId,
    request: PlayRequest,
}

impl Active {
    /// Whether `other` refers to the same engine load, even if a seamless load updated its request.
    fn same_load(&self, other: &Self) -> bool {
        self.load == other.load && self.id == other.id
    }
}

/// Whether two optional active slots refer to the same engine load.
fn same_active(left: Option<&Active>, right: Option<&Active>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.same_load(right),
        (None, None) => true,
        _ => false,
    }
}

/// Why opening a decoder for a track failed.
#[derive(Debug)]
enum OpenError {
    /// The provider returned no decoder.
    Unavailable,
    /// A prepared open failed with an explicit cause, such as a segment timeout.
    Failed(anyhow::Error),
}

impl OpenError {
    /// Whether this failure reads as a network or segment fetch timeout.
    fn timed_out(&self) -> bool {
        match self {
            Self::Unavailable => false,
            Self::Failed(error) => music::trouble::timed_out(&format!("{error:#}")),
        }
    }
}

/// Coordinates seek and stop commands on the engine thread with blocking decoder reads and
/// reopens on the audio thread, so a seek interrupts an in-flight read immediately without
/// cancelling the target it is moving to.
#[derive(Clone, Default)]
struct SeekGate(Arc<Mutex<SeekState>>);

#[derive(Default)]
struct SeekState {
    issued: u64,
    interrupter: Option<Interrupter>,
}

/// A provider opens a fresh track. A seek on an interruptible decoder must use the
/// generation captured before a newer command can supersede it.
enum Opening {
    Provider(Duration),
    Seek(Duration, PreparedSeek),
}

impl SeekGate {
    /// Bumps the sequence, enqueues the job from `make`, and interrupts any blocking read or
    /// older seek on the audio thread while holding the gate lock. Returns the job's sequence.
    fn issue<F: Fetch>(
        &self,
        cue: &Cue,
        jobs: &std::sync::mpsc::Sender<Job<F>>,
        make: impl FnOnce(u64) -> Job<F>,
    ) -> u64 {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.issued += 1;
        let seq = state.issued;
        let job = make(seq);
        if matches!(job, Job::Stop | Job::Seek { .. }) {
            cue.clear();
        }
        jobs.send(job).ok();
        if let Some(interrupter) = &state.interrupter {
            interrupter.interrupt();
        }
        seq
    }

    /// Arm only the generation this job opened. An older decoder must never rearm a cue
    /// between the next command clearing it and the audio thread receiving that command.
    fn arm(&self, seq: u64, cue: &Cue, playing: bool) {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.issued == seq {
            cue.arm();
            if !playing {
                cue.ready_while_paused();
            }
        }
    }

    /// Register the heard track and prepare its seek in the same critical section.
    fn prepare(&self, seq: u64, at: Duration, interrupter: Option<Interrupter>) -> Option<Opening> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.issued != seq {
            return None;
        }
        state.interrupter = interrupter;
        Some(match &state.interrupter {
            Some(handle) => Opening::Seek(at, handle.prepare_seek()),
            None => Opening::Provider(at),
        })
    }

    /// Commits a terminal open or seek failure only while `seq` is still the latest issued
    /// command, serialized with [`issue`](Self::issue). Clears the active interrupter and runs
    /// `commit` under the gate lock so a newer seek cannot land between checking ownership and
    /// discarding the decoder.
    fn commit_failure(&self, seq: u64, commit: impl FnOnce()) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.issued != seq {
            return false;
        }
        state.interrupter = None;
        commit();
        true
    }

    /// Runs `acknowledge` only while no seek or stop has cleared `cue`, serialized with
    /// [`issue`](Self::issue). It is handed the sequence of the last command issued, so a
    /// command with a later one is known to have come after it.
    fn acknowledge_if_ready(&self, cue: &Cue, acknowledge: impl FnOnce(u64)) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cue.cleared() {
            return false;
        }
        acknowledge(state.issued);
        true
    }

    /// Opens a gapless follower at its start through `open`, with the gate holding the
    /// follower's `interrupter` from before the open begins, so a stop, load or seek issued while
    /// an open blocks on the network interrupts the follower rather than the track that ended. A
    /// follower that such a command overtook, before or during its open, goes back in `queued` to
    /// wait for it, since a seek reopens the track it follows and keeps it lined up behind.
    fn open_follower<L: Clone, P>(
        &self,
        cue: &Cue,
        interrupter: Option<Interrupter>,
        (active, loaded): (&Active, L),
        queued: &mut Option<(Active, L)>,
        open: impl FnOnce(Opening, L) -> Result<P, OpenError>,
    ) -> Option<P> {
        let (opening, issued) = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if cue.cleared() {
                *queued = Some((active.clone(), loaded));
                return None;
            }
            state.interrupter = interrupter;
            let opening = match &state.interrupter {
                Some(handle) => Opening::Seek(Duration::ZERO, handle.prepare_seek()),
                None => Opening::Provider(Duration::ZERO),
            };
            (opening, state.issued)
        };
        match open(opening, loaded.clone()) {
            Ok(opened) => Some(opened),
            Err(_) => {
                if self.superseded(issued) {
                    *queued = Some((active.clone(), loaded));
                }
                None
            }
        }
    }

    /// Waits for any in-flight [`issue`](Self::issue) to finish interrupting, then reports
    /// whether a newer seek or stop has already superseded `seq`.
    fn superseded(&self, seq: u64) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.issued != seq
    }

    /// Installs or clears the active decoder's interrupter.
    fn set(&self, interrupter: Option<Interrupter>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .interrupter = interrupter;
    }
}

/// What the audio thread did when a track ran out or failed: which load ended, which load, if any,
/// it went on to decode from the queue, and whether a terminal failure should be reported. It is
/// sent once the last of an ended track has been heard, since until then a seek still moves within
/// that track. The engine follows this rather than the queue it handed over, because a queued track
/// can arrive after the end it was meant for, or fail to open.
struct Joined {
    ended: Active,
    next: Option<(Active, Option<Duration>)>,
    /// Present when `ended` stopped with a terminal error; carries whether it timed out.
    failure: Option<bool>,
    /// The sequence of the last command the seek gate had issued when the audio thread claimed
    /// this end. A seek with a later one was issued after the claim, so it moved `next`.
    claimed: u64,
}

/// Moves `current` on to what the audio thread is decoding, as long as the load it reports ending
/// is still the engine's current one. A load since then has already moved on.
///
/// Returns the settled load's request, preserving any newer request adopted seamlessly before this
/// join arrived, and carries that request onto a gapless successor until a fresh load issues.
fn settle(current: &mut Option<Active>, join: Joined) -> Option<PlayRequest> {
    let settled = current
        .as_ref()
        .filter(|active| active.same_load(&join.ended))?
        .request;
    *current = join.next.map(|(mut active, _)| {
        active.request = settled;
        active
    });
    Some(settled)
}

/// A short clip can finish before the engine wakes. Its first write was sent before
/// the join on a separate channel, so publish that start before settling the end.
fn flush_first_write(
    held: &mut Option<u32>,
    written: &mut UnboundedReceiver<u32>,
    cue: &Cue,
    announcing: &mut Option<PlaybackEvent>,
    events: &UnboundedSender<PlaybackEvent>,
) {
    let held = held.take();
    for generation in held
        .into_iter()
        .chain(std::iter::from_fn(|| written.try_recv().ok()))
    {
        if generation == cue.generation()
            && let Some(event) = announcing.take()
        {
            events.send(event).ok();
        }
    }
}

/// Where a seek moved the track that follows `join`, when the listener issued it after the audio
/// thread claimed the end. `sought` is the sequence of the seek whose position `announcing` still
/// holds, as a `Seeked` or as the moved start of the track that ended. The seek gate orders the claim and the seek, and a seek that comes after the claim
/// lands on whatever is sounding by then, which is the track that followed.
fn crossed_seek(
    announcing: Option<&PlaybackEvent>,
    sought: Option<u64>,
    join: &Joined,
) -> Option<Duration> {
    match announcing {
        Some(
            PlaybackEvent::Seeked { at, .. }
            | PlaybackEvent::Playing { at, .. }
            | PlaybackEvent::Paused { at, .. },
        ) if join.failure.is_none()
            && join.next.is_some()
            && sought.is_some_and(|seq| seq > join.claimed) =>
        {
            Some(*at)
        }
        _ => None,
    }
}

/// Applies an audio-thread join or failure to the engine's active load, ignoring stale reports from
/// an earlier load even when its replacement shares the same track id. `crossed` is where a seek
/// that crossed the join moved the track that follows, which then starts there once its audio is
/// heard rather than from its beginning.
fn apply_join(
    current: &mut Option<Active>,
    segued: &mut Option<Active>,
    announcing: &mut Option<PlaybackEvent>,
    events: &UnboundedSender<PlaybackEvent>,
    join: Joined,
    crossed: Option<Duration>,
) {
    let ended = join.ended.id.clone();
    let duration = join.next.as_ref().and_then(|(_, length)| *length);
    let failure = join.failure;
    let Some(request) = settle(current, join) else {
        return;
    };
    // A segue that reached the audio thread after the end was heard never
    // joined, so a seamless load of it has to start it rather than resume.
    if same_active(current.as_ref(), segued.as_ref()) {
        if let Some(next) = segued.as_mut() {
            next.request = request;
        }
    } else {
        *segued = None;
    }
    *announcing = None;
    if let Some(timed_out) = failure {
        events
            .send(PlaybackEvent::Unavailable {
                id: Some(ended),
                request,
                timed_out,
            })
            .ok();
        return;
    }
    // Publish the handoff as one ordered sequence after accepting the load.
    events
        .send(PlaybackEvent::Ended {
            id: Some(ended),
            request,
        })
        .ok();
    if let Some(next) = current {
        announce_length(events, &next.id, duration);
        let start = PlaybackEvent::Playing {
            id: Some(next.id.clone()),
            request: next.request,
            at: crossed.unwrap_or_default(),
        };
        match crossed {
            Some(_) => *announcing = Some(start),
            None => {
                events.send(start).ok();
            }
        }
    }
}

fn run<F: Fetch>(
    fetch: Arc<F>,
    config: PlaybackConfig,
    commands: UnboundedReceiver<Command>,
    events: UnboundedSender<PlaybackEvent>,
    spectrum: Spectrum,
    sound: Sound,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::error!("playback: cannot build the engine runtime: {error}");
            return;
        }
    };
    runtime.block_on(engine_loop(
        fetch, config, commands, events, spectrum, sound,
    ));
}

async fn engine_loop<F: Fetch>(
    fetch: Arc<F>,
    config: PlaybackConfig,
    commands: UnboundedReceiver<Command>,
    events: UnboundedSender<PlaybackEvent>,
    spectrum: Spectrum,
    sound: Sound,
) {
    let Sound {
        cue,
        written,
        heard,
    } = sound;
    let (changed, gone) = unbounded_channel();
    let heard_audio = heard.clone();
    let seek_gate = SeekGate::default();
    let audio_seek_gate = seek_gate.clone();
    let hush = Arc::new(OnceLock::new());
    let audio_hush = hush.clone();
    let chain = Chain {
        volume: Volume::new(config.gain),
        equalizer: config.equalizer.clone(),
        spectrum,
        meter: config.meter.clone(),
        analyzer: config.analyzer.clone(),
    };
    let (jobs, job_rx) = channel::<Job<F>>();
    let (joins, joined) = unbounded_channel::<Joined>();

    let audio_cue = cue.clone();
    let audio_events = events.clone();
    let audio_fetch = fetch.clone();
    let interval = config.position_interval;
    let normalisation = config.tuning.normalisation;
    let spawned = std::thread::Builder::new()
        .name(format!("{}-audio", fetch.name()))
        .spawn(move || {
            sound::output::raise_decoder_priority();
            audio_loop(
                audio_fetch,
                job_rx,
                audio_cue,
                chain,
                changed,
                joins,
                audio_events,
                interval,
                normalisation,
                heard_audio,
                audio_seek_gate,
                audio_hush,
            )
        });
    if let Err(error) = spawned {
        log::error!("playback: cannot spawn the audio thread: {error}");
        return;
    }

    let audio = AudioLink {
        cue,
        written,
        gone,
        heard,
        seek_gate,
        hush,
        jobs,
        joined,
    };
    dispatch(fetch, config.tuning, commands, events, audio).await;
}

/// The command loop's side of the audio thread. Readiness comes from the cue,
/// independently of when a provider finishes fetching the recording.
struct AudioLink<F: Fetch> {
    cue: Cue,
    written: UnboundedReceiver<u32>,
    gone: UnboundedReceiver<()>,
    heard: Heard,
    seek_gate: SeekGate,
    /// Pauses the output at once, set by the audio thread once its output is open.
    hush: Arc<OnceLock<Hush>>,
    jobs: std::sync::mpsc::Sender<Job<F>>,
    joined: UnboundedReceiver<Joined>,
}

async fn dispatch<F: Fetch>(
    fetch: Arc<F>,
    tuning: Tuning,
    mut commands: UnboundedReceiver<Command>,
    events: UnboundedSender<PlaybackEvent>,
    audio: AudioLink<F>,
) {
    let AudioLink {
        cue,
        mut written,
        mut gone,
        heard,
        seek_gate,
        hush,
        jobs,
        mut joined,
    } = audio;
    // what the next admitted write means, held until the audio actually reaches the output
    let mut announcing: Option<PlaybackEvent> = None;
    let mut ask = tuning.ask;
    let mut normalise = tuning.normalisation;
    let mut epoch = 0u64;
    let mut load_ids = LoadIds::default();
    let mut inflight: Option<AbortOnDrop> = None;
    let mut ahead: Option<(TrackId, F::Loaded)> = None;
    let mut preloading: Option<Preload> = None;
    let mut preload_sequence = 0u64;
    // the track the audio thread is decoding, as far as the engine knows: set by a load, then
    // moved on by the audio thread's own word when a track runs out
    let mut current: Option<Active> = None;
    // handed to the audio thread for a gapless join, so a later seamless load knows it started
    let mut segued: Option<Active> = None;
    // A segue that arrived before the track it follows had even started decoding. Its `Queue`
    // has to wait for that track's `Play`, which clears whatever was queued behind the last
    // one, or the join is dropped before it can happen.
    let mut waiting: Option<(Active, F::Loaded)> = None;
    // whether the listener wants sound. A play or pause during a fetch has to survive it, or
    // pressing play while a track loads would be forgotten by the time it arrives.
    let mut wanted = false;
    // where the track being fetched will open. A seek while it loads moves this rather than the
    // decoder, since the decoder for it does not exist yet.
    let mut hold = Duration::ZERO;
    // the sequence of the last seek sent to the audio thread, which tells a seek that crossed a
    // gapless join from one the track that ended took before it ended
    let mut sought: Option<u64> = None;
    // a first write read while a join was already waiting, published once that join settles
    let mut held: Option<u32> = None;
    // Whether `current` is a track a join moved onto that no load has taken over yet. The app
    // has not heard of that join, so a segue it asks for still means the track it thinks is
    // playing: lined up behind this one, it would make a seamless load of it resume a track
    // that is only queued while this one sounds on.
    let mut unloaded = false;
    let (fetched, mut arrivals) = unbounded_channel::<Fetched<F>>();
    // the wait on the current track's download, so the state hears when all of it is in
    let mut watching = None;
    let (downloads, mut downloaded) = unbounded_channel::<Active>();

    loop {
        // A join comes first. The app answers the end it reports with a load, and that load has
        // to find the engine already moved on, or it resumes a join that never happened.
        tokio::select! {
            biased;
            join = joined.recv() => {
                // The audio thread has ended. One that lost its output tells `gone` before it
                // returns, but joins are read first, so the closed `joined` is seen before
                // `gone`. Without reading `gone` here the engine would end without telling the
                // state to rebuild it, and playback would stay silent.
                let Some(join) = join else {
                    if gone.try_recv().is_ok() {
                        // a first write the audio thread sent before it ended has been heard,
                        // so the mark says where playback stands, not the seek it settles
                        flush_first_write(&mut held, &mut written, &cue, &mut announcing, &events);
                        events.send(PlaybackEvent::OutputChanged { heard: lost_position(announcing.as_ref(), &heard, &cue) }).ok();
                        return;
                    }
                    break;
                };
                let before = current.clone();
                // A join heard while a load is fetching comes from the decoder that load stopped.
                if inflight.is_none() {
                    // A seek that crossed the join belongs to the track that follows, so its
                    // first audio is announced after the end, as that track's start.
                    let crossed = crossed_seek(announcing.as_ref(), sought, &join);
                    if crossed.is_none() {
                        flush_first_write(&mut held, &mut written, &cue, &mut announcing, &events);
                    }
                    apply_join(&mut current, &mut segued, &mut announcing, &events, join, crossed);
                    // a join that moved the engine on has settled whatever seek came before it
                    if !same_active(current.as_ref(), before.as_ref()) {
                        sought = None;
                        unloaded = current.is_some();
                        // a segue still fetching was asked for behind the track that ended
                        if unloaded && let Some(pending) = preloading.as_mut() {
                            pending.segue = false;
                        }
                    }
                    if crossed.is_some() {
                        // a pause that came after the seek starts the next track paused
                        if !wanted {
                            announcing = announcing.map(paused_now);
                        }
                        flush_first_write(&mut held, &mut written, &cue, &mut announcing, &events);
                    }
                }
                if !same_active(current.as_ref(), before.as_ref()) {
                    watch_ahead(&fetch, &current, &mut ahead, &downloads, &mut watching);
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Load { id, at, play, seamless, request: issued } => {
                        sought = None;
                        unloaded = false;
                        let joined = segued.as_ref().is_some_and(|active| active.id == id);
                        // Only an engine that is still sounding can be carried on from. A
                        // silenced one holds a track paused where it stopped, and resuming it
                        // would play that track instead of this one. A join lined up while the
                        // current track is still being fetched never happened, since nothing
                        // is decoding yet, so that load starts the joined track afresh.
                        if seamless
                            && wanted
                            && at.is_none()
                            && inflight.is_none()
                            && (current.as_ref().is_some_and(|active| active.id == id) || joined)
                        {
                            // already decoding, either still or through a gapless join
                            // the join the audio thread reported already moved the watch on
                            if joined {
                                let before = current.clone();
                                current = segued.take();
                                if !same_active(current.as_ref(), before.as_ref()) {
                                    watch_ahead(&fetch, &current, &mut ahead, &downloads, &mut watching);
                                }
                            }
                            announcing = None;
                            if let Some(active) = current.as_mut() {
                                active.request = issued;
                                if let Some(next) = segued.as_mut() {
                                    next.request = issued;
                                }
                                if let Some((next, _)) = waiting.as_mut() {
                                    next.request = issued;
                                }
                                jobs.send(Job::Resume {
                                    adopt: Some((active.load, issued)),
                                    transport: None,
                                })
                                .ok();
                            }
                            continue;
                        }
                        segued = None;
                        waiting = None;
                        epoch += 1;
                        preloading = None;
                        inflight = None;
                        // The audio thread is still decoding the track this replaces. Clearing
                        // the queue only silences what is in it; without this the old decoder
                        // keeps running, and anything that arms the cue before the fetch lands
                        // puts it back on the output. A pause or play still queued was for that
                        // track, and the new one starts as the load says.
                        if let Some(hush) = hush.get() {
                            hush.forget();
                        }
                        seek_gate.issue(&cue, &jobs, |_| Job::Stop);
                        watching = None;
                        let active = Active {
                            load: load_ids.next(),
                            id: id.clone(),
                            request: issued,
                        };
                        current = Some(active.clone());
                        let position = at.unwrap_or_default();
                        hold = position;
                        wanted = play;
                        events.send(PlaybackEvent::Loading {
                            request: issued,
                            id: Some(id.clone()),
                            at: position,
                        }).ok();
                        announcing = Some(match play {
                            true => PlaybackEvent::Playing {
                                id: Some(id.clone()),
                                request: issued,
                                at: position,
                            },
                            false => PlaybackEvent::Paused {
                                id: Some(id.clone()),
                                request: issued,
                                at: position,
                            },
                        });

                        discard_spoiled(fetch.as_ref(), &mut ahead);
                        let held = ahead
                            .take_if(|(cached, _)| *cached == id)
                            .map(|(_, loaded)| loaded);
                        match held {
                            // Fetched already, so this starts on the next read.
                            Some(loaded) => {
                                announce_length(&events, &id, fetch.length(&loaded));
                                watching = Some(watch(&fetch, &active, &loaded, &downloads));
                                seek_gate.issue(&cue, &jobs, |seq| Job::Play {
                                    active,
                                    loaded,
                                    at: position,
                                    playing: wanted,
                                    seq,
                                });
                                queue_segue(&jobs, &mut waiting);
                            }
                            None => {
                                ahead = None;
                                inflight = Some(abort_on_drop(spawn(&fetch, id, ask, epoch, None, &fetched)));
                            }
                        }
                    }
                    Command::Preload { id, segue } => {
                        let segue = segue && !unloaded;
                        let Some(current_active) = current.as_ref() else {
                            continue;
                        };
                        if current_active.id == id {
                            continue;
                        }
                        let current_request = current_active.request;
                        discard_spoiled(fetch.as_ref(), &mut ahead);
                        let held = ahead
                            .as_ref()
                            .filter(|(cached, _)| *cached == id)
                            .map(|(_, loaded)| loaded.clone());
                        match held {
                            // Fetched already, as the next track is once the current one is
                            // all in. A segue only has to line it up.
                            Some(loaded) => {
                                preloading = None;
                                if !segue || segued.as_ref().is_some_and(|active| active.id == id) {
                                    continue;
                                }
                                let active = Active {
                                    load: load_ids.next(),
                                    id,
                                    request: current_request,
                                };
                                segued = Some(active.clone());
                                match inflight.is_some() {
                                    true => waiting = Some((active, loaded)),
                                    false => {
                                        jobs.send(Job::Queue { active, loaded }).ok();
                                    }
                                }
                            }
                            None => {
                                Preload::request(&mut preloading, &mut preload_sequence, id.clone(), segue, |request| {
                                    spawn(&fetch, id, ask, epoch, Some(request), &fetched)
                                });
                            }
                        }
                    }
                    Command::Unline => {
                        segued = None;
                        waiting = None;
                        if let Some(pending) = preloading.as_mut() {
                            pending.segue = false;
                        }
                        jobs.send(Job::Unqueue).ok();
                    }
                    Command::Unfetch => {
                        segued = None;
                        waiting = None;
                        preloading = None;
                        // A join already crossed leaves the current track there until its watch
                        // takes it. The audio thread withdraws that follower while its end is
                        // still unheard, and only a follower already heard plays on.
                        ahead.take_if(|(id, _)| {
                            current.as_ref().is_none_or(|active| active.id != *id)
                        });
                        jobs.send(Job::Unqueue).ok();
                    }
                    Command::Play => {
                        wanted = true;
                        announcing = announcing.map(playing_now);
                        // A pause the audio thread has not taken yet is undone here too, so
                        // what is queued plays even while the decoder waits on the network.
                        let transport = hush.get().map(Hush::lift);
                        jobs.send(Job::Resume { adopt: None, transport }).ok();
                    }
                    Command::Pause => {
                        wanted = false;
                        announcing = announcing.map(paused_now);
                        // The output stops now rather than when the audio thread takes the job,
                        // which may be blocked in a read for as long as the network is down.
                        // That thread still announces the pause, from where the output stopped,
                        // unless a later play or pause has superseded it by then.
                        let transport = hush.get().map(Hush::hush);
                        jobs.send(Job::Pause { transport }).ok();
                    }
                    Command::Stop => {
                        sought = None;
                        unloaded = false;
                        segued = None;
                        waiting = None;
                        epoch += 1;
                        preloading = None;
                        inflight = None;
                        // what was fetched ahead goes with the track, or its download runs on
                        ahead = None;
                        wanted = false;
                        announcing = None;
                        if let Some(hush) = hush.get() {
                            hush.forget();
                        }
                        seek_gate.issue(&cue, &jobs, |_| Job::Stop);
                        watching = None;
                        current = None;
                    }
                    Command::Seek(position) => {
                        let Some(active) = current.as_ref() else {
                            continue;
                        };
                        // Nothing is decoding this track while its fetch is out, so there is
                        // nothing to move: what a seek changes is where it will open. Sending
                        // the audio thread a seek here would land on the track this load
                        // replaced, which is the one that still holds a decoder.
                        if inflight.is_some() {
                            hold = position;
                            announcing = announcing.map(|event| moved(event, position));
                            continue;
                        }
                        // A seek while the first decoder is opening still owes the app its
                        // start announcement, paused or playing. Otherwise the UI would stay in
                        // Loading.
                        announcing = Some(match announcing.take() {
                            Some(
                                start @ (PlaybackEvent::Playing { .. }
                                | PlaybackEvent::Paused { .. }),
                            ) => moved(start, position),
                            _ => PlaybackEvent::Seeked {
                                id: Some(active.id.clone()),
                                request: active.request,
                                at: position,
                            },
                        });
                        sought = Some(seek_gate.issue(&cue, &jobs, |seq| Job::Seek { position, seq }));
                    }
                    Command::Gain(level) => {
                        jobs.send(Job::Gain(level)).ok();
                    }
                    Command::Retune(tuning) => {
                        if tuning.normalisation != normalise {
                            normalise = tuning.normalisation;
                            jobs.send(Job::Normalise(normalise)).ok();
                        }
                        // The app reloads the current track at the new ask. What was fetched,
                        // is fetching or is lined up is at the old one, so it goes, and a fetch
                        // still out cannot report a failure for the track being reloaded.
                        if tuning.ask != ask {
                            ask = tuning.ask;
                            epoch += 1;
                            inflight = None;
                            ahead = None;
                            preloading = None;
                            segued = None;
                            waiting = None;
                            jobs.send(Job::Unqueue).ok();
                        }
                    }
                    Command::Download { id, progress, done } => {
                        let fetch = fetch.clone();
                        tokio::spawn(async move {
                            done.send(download(&*fetch, &id, ask, &progress).await).ok();
                        });
                    }
                    Command::Unseal { ids, done } => {
                        let fetch = fetch.clone();
                        tokio::spawn(async move {
                            unseal(&*fetch, ids).await;
                            done.send(()).ok();
                        });
                    }
                }
            }
            arrival = arrivals.recv() => {
                let Some(Fetched { epoch: at, id, preload, result }) = arrival else { break };
                if at != epoch {
                    continue;
                }
                let current_load = preload.is_none()
                    && inflight.is_some()
                    && current.as_ref().is_some_and(|active| active.id == id);
                if current_load {
                    drop(inflight.take().map(DropGuard::dismiss));
                }
                let segue = match current_load {
                    true => false,
                    false => {
                        let Some(requested_segue) = preload.and_then(|request| Preload::finish(&mut preloading, request)) else {
                            continue;
                        };
                        requested_segue
                    }
                };
                let loaded = match result {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        log::warn!("playback: cannot load {}: {}", logged(&id), music::trouble::log_category(&error));
                        if current_load {
                            let Some(active) = current.as_ref() else {
                                continue;
                            };
                            announcing = None;
                            let plan = error.downcast_ref::<music::Unsubscribed>().copied();
                            let refusal = match plan {
                                Some(plan) => PlaybackEvent::Unsubscribed { upgrade: plan.upgrade },
                                _ if error.is::<music::Throttled>() => PlaybackEvent::Throttled { id: Some(id) },
                                _ if fetch.gated(&error) => PlaybackEvent::Gated,
                                _ if fetch.blocked(&error) => PlaybackEvent::Blocked,
                                _ => PlaybackEvent::Unavailable {
                                    request: active.request,
                                    id: Some(id),
                                    timed_out: music::trouble::timed_out(&format!("{error:#}")),
                                },
                            };
                            events.send(refusal).ok();
                        }
                        continue;
                    }
                };
                if current_load {
                    let Some(active) = current.as_ref() else { continue };
                    announce_length(&events, &id, fetch.length(&loaded));
                    watching = Some(watch(&fetch, active, &loaded, &downloads));
                    let active = active.clone();
                    seek_gate.issue(&cue, &jobs, |seq| Job::Play {
                        active,
                        loaded,
                        at: hold,
                        playing: wanted,
                        seq,
                    });
                    queue_segue(&jobs, &mut waiting);
                    continue;
                }
                if segue
                    && !unloaded
                    && let Some(current_active) = current.as_ref()
                {
                    let active = Active {
                        load: load_ids.next(),
                        id: id.clone(),
                        request: current_active.request,
                    };
                    segued = Some(active.clone());
                    let held = (active, loaded.clone());
                    match inflight.is_some() {
                        // The track this follows has not started decoding yet, and its `Play`
                        // will clear the queue. Hold the join back until then.
                        true => waiting = Some(held),
                        false => {
                            let (active, loaded) = held;
                            jobs.send(Job::Queue { active, loaded }).ok();
                        }
                    }
                }
                ahead = Some((id, loaded));
            }
            heard = written.recv() => {
                let Some(generation) = heard else { break };
                // The audio thread sends a join before any write that comes after it, so a join
                // waiting here settles first: a seek that crossed it belongs to the next track.
                if !joined.is_empty() {
                    held = Some(generation);
                    continue;
                }
                if generation == cue.generation() && let Some(event) = announcing.take() {
                    events.send(event).ok();
                }
            }
            done = downloaded.recv() => {
                let Some(active) = done else { break };
                if same_active(current.as_ref(), Some(&active)) {
                    events.send(PlaybackEvent::Downloaded { id: Some(active.id) }).ok();
                }
            }
            lost = gone.recv() => {
                if lost.is_some() {
                    // a first write that came in as the loss did has been heard, unless a join
                    // still waiting claims it for the track that follows
                    if joined.is_empty() {
                        flush_first_write(&mut held, &mut written, &cue, &mut announcing, &events);
                    }
                    events.send(PlaybackEvent::OutputChanged { heard: lost_position(announcing.as_ref(), &heard, &cue) }).ok();
                }
                return;
            }
        }
    }
}

/// Where playback stood when the output was lost, for the rebuild to reload: where a seek or
/// load not yet heard asked to go, as the announcement still owed for it says, and otherwise what
/// the output last drew. A seek clears the count of what was drawn before the audio thread moves
/// the heard mark, so until then the mark would put the reload back where the old decoder began.
fn lost_position(
    announcing: Option<&PlaybackEvent>,
    heard: &Heard,
    cue: &Cue,
) -> Option<(TrackId, Duration)> {
    match announcing {
        Some(
            PlaybackEvent::Playing {
                id: Some(id), at, ..
            }
            | PlaybackEvent::Paused {
                id: Some(id), at, ..
            }
            | PlaybackEvent::Seeked {
                id: Some(id), at, ..
            },
        ) => Some((id.clone(), *at)),
        _ => heard.position(cue),
    }
}

/// The same announcement, but as a start. A play pressed while the track is still loading has
/// to change what its first audio will be reported as.
fn playing_now(event: PlaybackEvent) -> PlaybackEvent {
    match event {
        PlaybackEvent::Paused { id, request, at } => PlaybackEvent::Playing { id, request, at },
        held => held,
    }
}

fn paused_now(event: PlaybackEvent) -> PlaybackEvent {
    match event {
        PlaybackEvent::Playing { id, request, at } => PlaybackEvent::Paused { id, request, at },
        held => held,
    }
}

/// The same announcement, at another position. A seek before the track has started decoding
/// moves where it will open, and must leave a paused start paused.
fn moved(event: PlaybackEvent, to: Duration) -> PlaybackEvent {
    match event {
        PlaybackEvent::Playing { id, request, .. } => PlaybackEvent::Playing {
            id,
            request,
            at: to,
        },
        PlaybackEvent::Paused { id, request, .. } => PlaybackEvent::Paused {
            id,
            request,
            at: to,
        },
        PlaybackEvent::Seeked { id, request, .. } => PlaybackEvent::Seeked {
            id,
            request,
            at: to,
        },
        held => held,
    }
}

fn announce_length(
    events: &UnboundedSender<PlaybackEvent>,
    id: &TrackId,
    duration: Option<Duration>,
) {
    if let Some(duration) = duration {
        events
            .send(PlaybackEvent::Length {
                id: Some(id.clone()),
                duration,
            })
            .ok();
    }
}

/// Describe the source without disclosing listening history or local filenames.
fn logged(id: &TrackId) -> &'static str {
    match id {
        TrackId::Local(_) => "a local track",
        TrackId::Station(_) => "a radio station",
        TrackId::Outside(_) => "an outside track",
        TrackId::Provider(_) => "a provider track",
    }
}

/// Waits on the download of `active` and reports it on `downloads` once all of it is in. The
/// handle is aborted when the track stops being current, so a skipped track is not held open, and
/// the fetch then abandons it.
fn watch<F: Fetch>(
    fetch: &Arc<F>,
    active: &Active,
    loaded: &F::Loaded,
    downloads: &UnboundedSender<Active>,
) -> AbortOnDrop {
    let (fetch, active, loaded, downloads) = (
        fetch.clone(),
        active.clone(),
        loaded.clone(),
        downloads.clone(),
    );
    let abandoned = DropGuard::new((fetch.clone(), loaded.clone()), |(fetch, loaded)| {
        fetch.abandon(&loaded)
    });
    let task = tokio::spawn(async move {
        let _abandoned = abandoned;
        fetch.downloaded(&loaded).await;
        downloads.send(active).ok();
    });
    abort_on_drop(task.abort_handle())
}

/// After a gapless join, takes the current track's fetch from `ahead` and starts its download
/// watch. If the matching fetch is absent, the state falls back to preloading near the end.
fn watch_ahead<F: Fetch>(
    fetch: &Arc<F>,
    current: &Option<Active>,
    ahead: &mut Option<(TrackId, F::Loaded)>,
    downloads: &UnboundedSender<Active>,
    watching: &mut Option<AbortOnDrop>,
) {
    drop(watching.take());
    *watching = current.as_ref().and_then(|active| {
        ahead
            .take_if(|(id, _)| *id == active.id)
            .map(|(_, loaded)| watch(fetch, active, &loaded, downloads))
    });
}

/// Drops the track fetched ahead when it broke since it arrived, so the next load or preload of
/// it fetches it again.
fn discard_spoiled<F: Fetch>(fetch: &F, ahead: &mut Option<(TrackId, F::Loaded)>) {
    if let Some((id, _)) = ahead.take_if(|(_, loaded)| fetch.spoiled(loaded)) {
        log::debug!(
            "playback: dropping {}, it broke while fetched ahead",
            logged(&id)
        );
    }
}

/// Hands the audio thread a join that was waiting for the track it follows to start.
fn queue_segue<F: Fetch>(
    jobs: &std::sync::mpsc::Sender<Job<F>>,
    waiting: &mut Option<(Active, F::Loaded)>,
) {
    if let Some((active, loaded)) = waiting.take() {
        jobs.send(Job::Queue { active, loaded }).ok();
    }
}

/// Runs a cancellable provider load and tags its completion with its epoch and preload request.
fn spawn<F: Fetch>(
    fetch: &Arc<F>,
    id: TrackId,
    ask: Ask,
    epoch: u64,
    preload: Option<u64>,
    fetched: &UnboundedSender<Fetched<F>>,
) -> tokio::task::AbortHandle {
    let fetch = fetch.clone();
    let fetched = fetched.clone();
    tokio::spawn(async move {
        let result = fetch.load(&id, ask).await;
        fetched
            .send(Fetched {
                epoch,
                id,
                preload,
                result,
            })
            .ok();
    })
    .abort_handle()
}

/// The track the audio thread is decoding, and where its samples land in real time.
struct Playing<F: Fetch> {
    /// Which load of the track this decoder belongs to.
    load: LoadId,

    /// The track's id, as the provider knows it and the engine's events report it.
    id: TrackId,

    /// The play request this track reports events under.
    request: PlayRequest,

    /// Kept so a seek can open a second decoder over the same download.
    loaded: F::Loaded,

    /// The decoder. `Paced` resamples what it decodes to the device's rate.
    source: Decoded,

    /// The number of channels the source has.
    channels: u16,

    /// The source's rate, which its packets are written at.
    rate: u32,

    /// Where in the track decoding started: the open, or the last seek.
    base: Duration,

    /// Samples queued before this track's first one. On a gapless join the one before it is
    /// still being heard, so its own position only starts once the count passes this. The end
    /// of that one may still be in the resampler then, so this counts what it will add too.
    offset: u64,

    /// The track's normalisation gain, applied to every sample as it is decoded. Each track
    /// carries its own, so a gapless join changes it on the first sample of the next one.
    gain: f32,

    /// The encoded file this decoder reads, as [`Fetch::encoded`] named it.
    audio: Option<EncodedAudio>,

    /// Whether this is a gapless follower still reporting under the request of the track it
    /// follows, until a load of its own adopts it. Its sound is not that request's, so it offers
    /// no lyrics evidence meanwhile. Playback itself never looks at this.
    awaiting: bool,

    /// Whether a load took this decoder over without opening it, and its sound is still to be
    /// reported again. That waits until a play or a pause is acknowledged for it, so a load
    /// that replaced this decoder meanwhile hears nothing of it.
    unreported: bool,
}

/// What one read from the active decoder produced.
#[derive(Debug, PartialEq)]
enum Read {
    Samples(Vec<f32>),
    Finished(Option<String>),
    Interrupted,
}

impl Read {
    /// The decoder retains its terminal error. Pass all decoded samples to the
    /// normal output path first, then surface the error on the next empty pull.
    fn classify(samples: Vec<f32>, interrupted: bool, error: Option<&str>) -> Self {
        match (interrupted, samples.is_empty()) {
            (true, _) => Self::Interrupted,
            (false, false) => Self::Samples(samples),
            (false, true) => Self::Finished(error.map(str::to_owned)),
        }
    }
}

impl<F: Fetch> Playing<F> {
    /// Opens a decoder for one track and reports what it decodes to as a `Signal` event, or
    /// returns the reason it could not be opened.
    fn open(
        fetch: &F,
        active: &Active,
        loaded: F::Loaded,
        opening: Opening,
        offset: u64,
        normalise: bool,
        events: &UnboundedSender<PlaybackEvent>,
    ) -> Result<Self, OpenError> {
        let (source, base) = match opening {
            Opening::Provider(at) => fetch
                .open_near(&active.id, &loaded, at)
                .ok_or(OpenError::Unavailable)?,
            Opening::Seek(at, seek) => (seek.open(at).map_err(OpenError::Failed)?, at),
        };
        let gain = normalisation(normalise, fetch.loudness(&loaded));
        let audio = fetch.encoded(&loaded);
        let (channels, rate) = (source.channels(), source.sample_rate());
        let playing = Self {
            load: active.load,
            id: active.id.clone(),
            request: active.request,
            channels,
            rate,
            loaded,
            source,
            base,
            offset,
            gain,
            audio,
            awaiting: false,
            unreported: false,
        };
        playing.announce(fetch, normalise, events);
        Ok(playing)
    }

    /// Marks this decoder as a gapless follower opened under the request of the track ahead,
    /// which answers no evidence until a load of its own adopts it.
    fn following(mut self) -> Self {
        self.awaiting = true;
        self
    }

    /// Returns this decoder's active slot identity and request.
    fn active(&self) -> Active {
        Active {
            load: self.load,
            id: self.id.clone(),
            request: self.request,
        }
    }

    /// Reports this decoder's sound again when a load took it over since it last did, and only
    /// then. A load answered by a decoder already open opens nothing, so this is all the app
    /// hears of the sound of a track carried on, and what puts back a report it dropped. Call
    /// it where a play or a pause is acknowledged under the seek gate: a load that replaced
    /// this decoder has cleared the cue by then, and nothing is acknowledged.
    fn report_adoption(
        &mut self,
        fetch: &F,
        normalise: bool,
        events: &UnboundedSender<PlaybackEvent>,
    ) {
        if std::mem::take(&mut self.unreported) {
            self.announce(fetch, normalise, events);
        }
    }

    /// Reports what this track decodes to and the gain it plays at as a `Signal` event.
    fn announce(&self, fetch: &F, normalise: bool, events: &UnboundedSender<PlaybackEvent>) {
        let track = TrackSignal {
            encoding: fetch.encoding(&self.loaded),
            rate: self.rate,
            channels: self.channels,
            normalisation: match normalise {
                true => Normalisation::Gain(20. * self.gain.log10()),
                false => Normalisation::Off,
            },
            direct: false,
        };
        events
            .send(PlaybackEvent::Signal {
                id: self.id.clone(),
                track,
            })
            .ok();
    }

    /// Where this track's sound is read from, given `rate`, the device's, which is what the queue
    /// counts samples at.
    fn mark(&self, rate: u32) -> Mark {
        Mark {
            load: self.load,
            id: self.id.clone(),
            request: self.request,
            channels: self.channels,
            rate,
            base: self.base,
            offset: self.offset,
            audio: self.audio.clone(),
            awaiting: self.awaiting,
        }
    }

    /// How many samples `frames` frames of this track hold, across every channel.
    fn samples(&self, frames: usize) -> usize {
        frames * usize::from(self.channels).max(1)
    }

    /// Pulls up to `frames` frames out of the decoder into `samples`, which starts empty.
    fn take(&mut self, frames: usize, samples: Vec<f32>) -> Read {
        let wanted = self.samples(frames);
        let samples = self.source.take(wanted, self.gain, samples);
        Read::classify(samples, self.source.is_interrupted(), self.source.error())
    }
}

/// The track being heard, which is not always the one being decoded: at the end of a track the
/// decoder has moved on, or stopped, while the queue still holds the last seconds of it.
#[derive(Clone)]
struct Mark {
    load: LoadId,
    id: TrackId,
    request: PlayRequest,
    channels: u16,
    rate: u32,
    base: Duration,
    offset: u64,
    /// The encoded file of the track heard, when its fetch named one.
    audio: Option<EncodedAudio>,
    /// Whether the track heard is a gapless follower whose request is still borrowed from the
    /// track ahead, as [`Playing::awaiting`] says.
    awaiting: bool,
}

impl Mark {
    /// Where the sound is: what the output has drawn from this track, from where it started.
    fn at(&self, cue: &Cue) -> Duration {
        let mine = cue.played().saturating_sub(self.offset);
        let frames = mine / u64::from(self.channels).max(1);
        self.base + Duration::from_secs_f64(frames as f64 / f64::from(self.rate).max(1.0))
    }
}

/// The mark of the track being heard, shared between the audio thread, which moves it, and the
/// engine loop, which reads it when the output is lost to say where playback stood.
#[derive(Clone, Default)]
struct Heard(Arc<Mutex<Option<Mark>>>);

impl Heard {
    fn set(&self, mark: Option<Mark>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = mark;
    }

    fn get(&self) -> Option<Mark> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Updates the play request of the currently heard track when it matches `load`.
    fn adopt(&self, load: LoadId, request: PlayRequest) -> bool {
        let mut mark = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(heard) = mark.as_mut().filter(|heard| heard.load == load) {
            heard.request = request;
            heard.awaiting = false;
            return true;
        }
        false
    }

    /// The track being heard and how far into it, from what the output has drawn.
    fn position(&self, cue: &Cue) -> Option<(TrackId, Duration)> {
        let mark = self.get()?;
        Some((mark.id.clone(), mark.at(cue)))
    }

    /// Evidence of the file being heard and where, only while the sound reaching the output is
    /// `id` played under `request`. A clear means a seek, stop or load has not been heard yet,
    /// so nothing is answered until the output settles, and a clear while reading is refused.
    /// A gapless follower still under the request of the track ahead answers nothing until a
    /// load of its own adopts it. The read never waits on the audio thread: a mark being moved
    /// right now answers `None`, as a clear would.
    fn evidence(&self, cue: &Cue, id: &TrackId, request: PlayRequest) -> Option<AudioEvidence> {
        let generation = cue.generation();
        let mark = {
            let guard = match self.0.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            };
            guard
                .as_ref()
                .filter(|mark| &mark.id == id && mark.request == request && !mark.awaiting)?
                .clone()
        };
        let audio = mark.audio.as_ref()?;
        if cue.cleared() {
            return None;
        }
        let at = mark.at(cue);
        (cue.generation() == generation && !cue.cleared()).then(|| audio.heard_at(at))
    }
}

/// A track whose last sample is queued but not yet heard. The events for the join wait for it,
/// so one track's end and the next one's start land together, on the sample, and a late read
/// failure waits until all good samples already queued have played out. The ended track's
/// download is kept so a seek before then can reopen it.
struct Join<F: Fetch> {
    ended: Active,
    loaded: F::Loaded,
    interrupter: Option<Interrupter>,
    next: Option<(Active, Option<Duration>)>,
    at: u64,
    /// Present when `ended` stopped with a terminal read error; carries whether it timed out.
    failure: Option<bool>,
    /// Whether `ended` was a gapless follower no load had adopted yet, which a seek back into
    /// it keeps, as [`Playing::awaiting`] says.
    awaiting: bool,
}

impl<F: Fetch> Join<F> {
    /// Whether a late `Job::Queue` can open and follow this draining track on the sample.
    fn accepts_late_queue(&self, current_empty: bool, written: u64) -> bool {
        current_empty && self.next.is_none() && self.failure.is_none() && written == self.at
    }
}

/// Decodes and writes until told otherwise. Every wait here is on the queue draining or on a
/// command, never on the network: the bytes are already arriving in the background.
#[allow(clippy::too_many_arguments)]
fn audio_loop<F: Fetch>(
    fetch: Arc<F>,
    jobs: Receiver<Job<F>>,
    cue: Cue,
    chain: Chain,
    changed: UnboundedSender<()>,
    joins: UnboundedSender<Joined>,
    events: UnboundedSender<PlaybackEvent>,
    interval: Duration,
    mut normalise: bool,
    heard: Heard,
    seek_gate: SeekGate,
    hush: Arc<OnceLock<Hush>>,
) {
    let mut paced = match Paced::open(cue.clone(), chain, changed.clone()) {
        Ok(paced) => paced,
        Err(error) => {
            // Nothing can be decoded without an output, so the thread only holds its channels
            // until the engine is dropped. Returning would close `joins` and end the engine, and
            // the watch below ends with the engine before its first try, so playback would stay
            // silent. A device that would not open once usually opens on the watch's next try.
            log::error!("playback: cannot open audio output: {error:#}");
            watch_for_output(changed);
            while jobs.recv().is_ok() {}
            return;
        }
    };

    hush.set(paced.hush()).ok();

    let mut current: Option<Playing<F>> = None;
    // An interrupted first open has no decoder to seek yet. Keep its load until the
    // replacement seek arrives, without fetching the recording a second time.
    let mut pending_start: Option<(Active, F::Loaded, bool)> = None;
    // A play or pause that overtakes an open or replacement seek still needs its normal
    // acknowledgement once the new decoder is ready, before new samples go to the output.
    let mut pending_control = None;
    let mut written = 0u64;
    let mut joining: Option<Join<F>> = None;
    let mut queued: Option<(Active, F::Loaded)> = None;
    let mut playing = false;
    let mut reported_at = Instant::now();
    // The job found behind a run of seeks, which goes next.
    let mut stashed: Option<Job<F>> = None;

    loop {
        // anything but decoding means waiting for work rather than spinning: no
        // track, a paused one, or a full queue. A restored track sits paused
        // with an empty queue, which the old condition mistook for decoding.
        let idle = current.is_none()
            || !playing
            || paced.full()
            || current
                .as_ref()
                .is_some_and(|held| held.source.is_interrupted());
        let has_track = current.is_some() || joining.is_some();
        let deferred = ready_control(&mut pending_control, has_track, &cue);
        let job = match (deferred.or_else(|| stashed.take()), idle) {
            (Some(job), _) => Some(job),
            (None, false) => match jobs.try_recv() {
                Ok(job) => Some(job),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            },
            (None, true) => {
                let rate = current
                    .as_ref()
                    .map_or_else(|| paced.rate(), |held| held.rate);
                let report_in = interval.saturating_sub(reported_at.elapsed());
                let waited = match idle_wait(playing, joining.is_some(), rate, report_in) {
                    Some(timeout) => jobs.recv_timeout(timeout),
                    None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                match waited {
                    Ok(job) => Some(job),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        };
        let job = job.map(|job| match job {
            Job::Seek { position, seq } => {
                let (position, seq) = latest_seek(&jobs, position, seq, &mut stashed);
                match pending_start.take() {
                    Some((active, loaded, playing)) => Job::Play {
                        active,
                        loaded,
                        at: position,
                        playing,
                        seq,
                    },
                    None => Job::Seek { position, seq },
                }
            }
            other => other,
        });

        // held under the transport's lock, so a pause cannot slip in before the failure is out
        let failed = paced.unless_held(|| {
            settle_failed_join(
                &mut joining,
                cue.played(),
                false,
                &cue,
                &seek_gate,
                &heard,
                &joins,
            )
        });
        if failed == Some(true) {
            pending_control = None;
            queued = None;
            written = 0;
            playing = false;
            paced.pause();
        } else if let Some((
            Join {
                ended, next, at, ..
            },
            claimed,
        )) = take_clean_join(&mut joining, cue.played(), &cue, &seek_gate)
        {
            let follows = next.is_some();
            joins
                .send(Joined {
                    ended,
                    next,
                    failure: None,
                    claimed,
                })
                .ok();
            heard.set(current.as_ref().map(|held| held.mark(paced.rate())));
            match follows {
                true => {
                    if let Some(following) = &current {
                        paced.follow_rate(following.rate);
                    }
                }
                false => {
                    playing = false;
                    if written > at {
                        cue.clear();
                        paced.pause();
                    }
                }
            }
        }

        // reported from the sound, so it keeps moving while the last seconds play out
        if playing
            && reported_at.elapsed() >= interval
            && !cue.cleared()
            && let Some(mark) = heard.get()
        {
            reported_at = Instant::now();
            events
                .send(PlaybackEvent::Position {
                    id: Some(mark.id.clone()),
                    request: mark.request,
                    at: mark.at(&cue),
                })
                .ok();
        }

        if let Some(job) = job {
            match job {
                Job::Play {
                    active,
                    loaded,
                    at,
                    playing: start,
                    seq,
                } => {
                    joining = None;
                    written = 0;
                    let Some(opening) = seek_gate.prepare(seq, at, fetch.interrupter(&loaded))
                    else {
                        pending_start = Some((active, loaded, start));
                        continue;
                    };
                    let opened = Playing::open(
                        fetch.as_ref(),
                        &active,
                        loaded.clone(),
                        opening,
                        0,
                        normalise,
                        &events,
                    );
                    match opened {
                        Ok(opened) => {
                            if seek_gate.superseded(seq) {
                                current = None;
                                pending_start = Some((active, loaded, start));
                                continue;
                            }
                            seek_gate.set(opened.source.interrupter());
                            heard.set(Some(opened.mark(paced.rate())));
                            paced.follow_rate(opened.rate);
                            current = Some(opened);
                            playing = start;
                            match playing {
                                true if paced.play().is_err() => return,
                                true => {}
                                false => paced.pause(),
                            }
                            // the next write is the new track, so it is the one worth reporting
                            seek_gate.arm(seq, &cue, playing);
                        }
                        Err(error) => {
                            let committed = seek_gate.commit_failure(seq, || {
                                heard.set(None);
                                joins
                                    .send(Joined {
                                        ended: active.clone(),
                                        next: None,
                                        failure: Some(error.timed_out()),
                                        claimed: seq,
                                    })
                                    .ok();
                            });
                            if !committed {
                                current = None;
                                pending_start = Some((active, loaded, start));
                                continue;
                            }
                            log_open_failure("open", &active.id, &error);
                            current = None;
                            pending_control = None;
                            queued = None;
                            playing = false;
                            paced.pause();
                        }
                    }
                }
                // The decoder already crossed onto this track, which an unline that came too
                // late to stop the join can line up a second time.
                Job::Queue { active, .. }
                    if current.as_ref().is_some_and(|held| held.id == active.id) => {}
                // The decoder ran out with nothing behind it while the end is still queued, as
                // after a seek into the last seconds. The track lined up late still follows it on
                // the sample, since the join has not been heard yet.
                Job::Queue { mut active, loaded } => match &mut joining {
                    Some(join)
                        if join.accepts_late_queue(current.is_none(), written)
                            && !fetch.spoiled(&loaded) =>
                    {
                        let duration = fetch.length(&loaded);
                        active.request = join.ended.request;
                        current = seek_gate.open_follower(
                            &cue,
                            fetch.interrupter(&loaded),
                            (&active, loaded),
                            &mut queued,
                            |opening, loaded| {
                                Playing::open(
                                    fetch.as_ref(),
                                    &active,
                                    loaded,
                                    opening,
                                    written,
                                    normalise,
                                    &events,
                                )
                                .map(Playing::following)
                            },
                        );
                        seek_gate.set(current.as_ref().and_then(|held| held.source.interrupter()));
                        if current.is_some() {
                            join.next = Some((active, duration));
                        }
                    }
                    _ => {
                        if let Some(held) = &current {
                            active.request = held.request;
                        } else if let Some(join) = &joining {
                            active.request = join.ended.request;
                        }
                        queued = Some((active, loaded));
                    }
                },
                Job::Unqueue => {
                    queued = None;
                    if withdraw_follower(
                        &mut joining,
                        current.as_ref().map(|held| held.load),
                        &mut written,
                        || paced.flush() as u64,
                    ) {
                        current = None;
                        seek_gate.set(None);
                    }
                }
                Job::Stop => {
                    pending_start = None;
                    pending_control = None;
                    current = None;
                    seek_gate.set(None);
                    queued = None;
                    joining = None;
                    heard.set(None);
                    written = 0;
                    playing = false;
                    paced.pause();
                }
                Job::Resume { adopt, transport } => {
                    if let Some(target) = adopt
                        && !adopt_request(
                            target,
                            &mut current,
                            &mut pending_start,
                            &mut joining,
                            &mut queued,
                            &heard,
                        )
                    {
                        continue;
                    }
                    let has_track = current.is_some() || joining.is_some();
                    if defer_control(pending_start.is_some(), has_track, &cue) {
                        pending_control = Some(Job::Resume { adopt, transport });
                        continue;
                    }
                    // A track whose decoder is done still has its end queued, which a pause in
                    // its last seconds holds, so it plays on until the join is heard. A play the
                    // listener has since paused or played again is left to that command.
                    if has_track {
                        let played = paced.play_for(transport, playing, || {
                            acknowledge_resume(adopt, &heard, &cue, &seek_gate, &events, || {
                                if let Some(held) = current.as_mut() {
                                    held.report_adoption(fetch.as_ref(), normalise, &events);
                                }
                            })
                        });
                        match played {
                            Err(_) => return,
                            Ok(None) => continue,
                            Ok(Some(false)) => {
                                pending_control = Some(Job::Resume { adopt, transport });
                                continue;
                            }
                            Ok(Some(true)) => {}
                        }
                    }
                    playing = has_track;
                }
                Job::Pause { transport } => {
                    let has_track = current.is_some() || joining.is_some();
                    if defer_control(pending_start.is_some(), has_track, &cue) {
                        pending_control = Some(Job::Pause { transport });
                        continue;
                    }
                    // The position is read under the same lock a newer play or pause takes, so
                    // a pause that is still current announces where the output stopped.
                    let paused = paced.pause_for(transport, || {
                        !has_track
                            || seek_gate.acknowledge_if_ready(&cue, |_| {
                                // a pause that overtook the play an adoption sent stands in
                                // for it, so the decoder taken over is not left unreported
                                if let Some(held) = current.as_mut() {
                                    held.report_adoption(fetch.as_ref(), normalise, &events);
                                }
                                if let Some(mark) = heard.get() {
                                    events
                                        .send(PlaybackEvent::Paused {
                                            id: Some(mark.id.clone()),
                                            request: mark.request,
                                            at: mark.at(&cue),
                                        })
                                        .ok();
                                    cue.ready_while_paused();
                                }
                            })
                    });
                    match paused {
                        None => continue,
                        Some(false) => {
                            pending_control = Some(Job::Pause { transport });
                            continue;
                        }
                        Some(true) => playing = false,
                    }
                }
                Job::Seek { position, seq } if joining.is_some() => {
                    // The decoder has run past the end of the track still being heard, onto the
                    // one queued behind it or onto nothing. The seek is in the heard track, so
                    // that track reopens and the next one goes back in the queue.
                    let Some(join) = joining.take() else { continue };
                    let Some(opening) = seek_gate.prepare(seq, position, join.interrupter.clone())
                    else {
                        joining = Some(join);
                        continue;
                    };
                    if let Some(next) = current.take() {
                        queued = Some((next.active(), next.loaded));
                    }
                    match Playing::open(
                        fetch.as_ref(),
                        &join.ended,
                        join.loaded.clone(),
                        opening,
                        0,
                        normalise,
                        &events,
                    ) {
                        Ok(mut opened) => {
                            opened.awaiting = join.awaiting;
                            seek_gate.set(opened.source.interrupter());
                            current = Some(opened);
                            if seek_gate.superseded(seq) {
                                continue;
                            }
                            written = 0;
                            heard.set(current.as_ref().map(|held| held.mark(paced.rate())));
                            seek_gate.arm(seq, &cue, playing);
                        }
                        Err(error) => {
                            let committed = seek_gate.commit_failure(seq, || {
                                heard.set(None);
                                joins
                                    .send(Joined {
                                        ended: join.ended.clone(),
                                        next: None,
                                        failure: Some(error.timed_out()),
                                        claimed: seq,
                                    })
                                    .ok();
                            });
                            if !committed {
                                joining = Some(join);
                                continue;
                            }
                            log_open_failure("seek", &join.ended.id, &error);
                            pending_control = None;
                            queued = None;
                            written = 0;
                            playing = false;
                            paced.pause();
                            continue;
                        }
                    }
                }
                Job::Seek { position, seq } => {
                    let Some(held) = &mut current else { continue };
                    let Some(opening) = seek_gate.prepare(seq, position, held.source.interrupter())
                    else {
                        continue;
                    };
                    match fetch.reopen_to_seek() {
                        // A second decoder over the same download. Whatever is lined up behind
                        // this track is still what follows it; only the end it was waiting for
                        // has moved.
                        true => {
                            let active = held.active();
                            let loaded = held.loaded.clone();
                            match Playing::open(
                                fetch.as_ref(),
                                &active,
                                loaded,
                                opening,
                                0,
                                normalise,
                                &events,
                            ) {
                                Ok(mut fresh) => {
                                    // a second decoder of the same load keeps its standing
                                    fresh.awaiting = held.awaiting;
                                    seek_gate.set(fresh.source.interrupter());
                                    current = Some(fresh);
                                }
                                // The seek has already cleared the queue, so the old decoder
                                // would go on unheard. The app moves on as from a failed load.
                                Err(error) => {
                                    let committed = seek_gate.commit_failure(seq, || {
                                        heard.set(None);
                                        joins
                                            .send(Joined {
                                                ended: active.clone(),
                                                next: None,
                                                failure: Some(error.timed_out()),
                                                claimed: seq,
                                            })
                                            .ok();
                                    });
                                    if !committed {
                                        continue;
                                    }
                                    log_open_failure("seek", &active.id, &error);
                                    current = None;
                                    pending_control = None;
                                    queued = None;
                                    joining = None;
                                    written = 0;
                                    playing = false;
                                    paced.pause();
                                    continue;
                                }
                            }
                        }
                        false => {
                            if held.source.try_seek(position).is_err() {
                                if seek_gate.superseded(seq) {
                                    continue;
                                }
                                log::warn!("playback: cannot seek {}", logged(&held.id));
                            }
                            held.base = position;
                            held.offset = 0;
                        }
                    }
                    if seek_gate.superseded(seq) {
                        continue;
                    }
                    joining = None;
                    written = 0;
                    heard.set(current.as_ref().map(|held| held.mark(paced.rate())));
                    seek_gate.arm(seq, &cue, playing);
                }
                Job::Gain(level) => paced.set_volume(level),
                Job::Normalise(on) => {
                    normalise = on;
                    if let Some(held) = &mut current {
                        held.gain = normalisation(on, fetch.loudness(&held.loaded));
                        held.announce(fetch.as_ref(), on, &events);
                    }
                }
            }
            continue;
        }

        let Some(held) = &mut current else { continue };
        if idle {
            continue;
        }

        let buffer = paced.buffer(held.samples(CHUNK));
        let samples = match held.take(CHUNK, buffer) {
            Read::Samples(samples) => samples,
            // A seek or stop interrupted this read; keep `current` intact and wait for its job
            // rather than treating the interrupted read as the end of the track.
            Read::Interrupted => continue,
            Read::Finished(error) => {
                if cue.cleared() {
                    continue;
                }
                if let Some(reason) = &error {
                    log::warn!(
                        "playback: {} stopped early: {}",
                        logged(&held.id),
                        music::trouble::log_category(reason)
                    );
                    if let Some(join) = &mut joining {
                        // This was the preloaded follower. Keep the heard track's
                        // original boundary and let the next load retry the follower.
                        join.next = None;
                        if written < join.at {
                            written += paced.flush() as u64;
                            join.at = join.at.min(written);
                        }
                        current = None;
                        seek_gate.set(None);
                        continue;
                    }
                }
                // the decoder is done, but its last samples are still queued
                let Some(Playing {
                    load,
                    id: ended,
                    request,
                    loaded,
                    source,
                    awaiting,
                    ..
                }) = current.take()
                else {
                    continue;
                };
                let interrupter = source.interrupter();
                // A queued track that broke would only play the part it holds, so the track ahead
                // ends without a join and the load that follows fetches it again.
                // Keep the follow-up available if a seek rescues the failing track.
                let next = match error {
                    None => queued.take().filter(|(_, loaded)| !fetch.spoiled(loaded)),
                    Some(_) => None,
                };
                let next = next.and_then(|(mut active, loaded)| {
                    active.request = request;
                    let duration = fetch.length(&loaded);
                    current = seek_gate.open_follower(
                        &cue,
                        fetch.interrupter(&loaded),
                        (&active, loaded),
                        &mut queued,
                        |opening, loaded| {
                            Playing::open(
                                fetch.as_ref(),
                                &active,
                                loaded,
                                opening,
                                0,
                                normalise,
                                &events,
                            )
                            .map(Playing::following)
                        },
                    );
                    current.as_ref().map(|_| (active, duration))
                });
                seek_gate.set(current.as_ref().and_then(|held| held.source.interrupter()));
                // A track that follows is written straight in behind this one, so the resampler
                // carries on across the join, as one signal at the same format or a new span at
                // another, and says where it lands. With nothing to follow, what it holds is let out
                // so the end is heard, and then what the limiter holds, which waits for the same.
                let at = match &mut current {
                    Some(following) => {
                        following.offset = written + paced.held_back() as u64;
                        following.offset
                    }
                    None => {
                        written += (paced.flush() + paced.release()) as u64;
                        written
                    }
                };
                // both events wait for the queue to reach here, so the join lands on the sample
                joining = Some(Join {
                    ended: Active {
                        load,
                        id: ended,
                        request,
                    },
                    loaded,
                    interrupter,
                    next,
                    at,
                    failure: error.as_deref().map(music::trouble::timed_out),
                    awaiting,
                });
                continue;
            }
        };

        let Some(chunk) = packet(samples, held.channels, held.rate) else {
            continue;
        };
        match paced.write(chunk) {
            Ok(queued) => written += queued as u64,
            Err(_) => return,
        }
    }
}

/// Takes back the follower a join crossed onto before the end of the track ahead is heard, as
/// when the app unlines it. Its first samples are already queued behind that end and cannot be
/// taken out, so the join becomes a plain end: the claim clears what was written past it, as it
/// does for a follower whose read failed. The end may still sit in the resampler, which only the
/// follower's writes would have let out, so `flush` lets it out and the mark moves to where it
/// lands. Returns whether `decoding`, the follower's decoder, has to be dropped.
fn withdraw_follower<F: Fetch>(
    joining: &mut Option<Join<F>>,
    decoding: Option<LoadId>,
    written: &mut u64,
    flush: impl FnOnce() -> u64,
) -> bool {
    let Some(join) = joining.as_mut() else {
        return false;
    };
    if join.next.as_ref().map(|(next, _)| next.load) != decoding || decoding.is_none() {
        return false;
    }
    join.next = None;
    if *written < join.at {
        *written += flush();
        join.at = join.at.min(*written);
    }
    true
}

/// Claim a clean end under the command lock, with the sequence of the last command issued before
/// the claim. A seek that cleared the cue first still needs the draining decoder so it can reopen
/// that track. One issued after the claim moves whatever follows it.
fn take_clean_join<F: Fetch>(
    joining: &mut Option<Join<F>>,
    played: u64,
    cue: &Cue,
    gate: &SeekGate,
) -> Option<(Join<F>, u64)> {
    let join = joining.as_ref()?;
    if join.failure.is_some() || played < join.at {
        return None;
    }
    let mut finished = None;
    gate.acknowledge_if_ready(cue, |claimed| {
        finished = joining.take().map(|join| (join, claimed));
    });
    finished
}

/// Settles a failed [`Join`] once `played` reaches its sample mark, serialized with `seek_gate`.
/// While `held`, because the listener's latest command was a pause, the failure waits for them to
/// play again, so a pause never turns into a skip. Returns `true` when the terminal failure was
/// reported and `joining` cleared.
fn settle_failed_join<F: Fetch>(
    joining: &mut Option<Join<F>>,
    played: u64,
    held: bool,
    cue: &Cue,
    seek_gate: &SeekGate,
    heard: &Heard,
    joins: &UnboundedSender<Joined>,
) -> bool {
    let Some(join) = joining.as_ref() else {
        return false;
    };
    let Some(timed_out) = join.failure else {
        return false;
    };
    if held || cue.cleared() || played < join.at {
        return false;
    }
    let ended = join.ended.clone();
    if !seek_gate.acknowledge_if_ready(cue, |claimed| {
        cue.clear();
        heard.set(None);
        joins
            .send(Joined {
                ended,
                next: None,
                failure: Some(timed_out),
                claimed,
            })
            .ok();
    }) {
        return false;
    }
    *joining = None;
    true
}

/// Updates the play request on every audio-thread slot belonging to `load` and its queued gapless
/// successor. Returns whether `load` is still active on the audio thread.
///
/// A decoder that `load` takes over as its own, under a request it did not have yet, is marked
/// as still to report its sound, which [`Playing::report_adoption`] does once the play this
/// adoption came with is acknowledged. The same adoption run again marks nothing.
fn adopt_request<F: Fetch>(
    (load, request): (LoadId, PlayRequest),
    current: &mut Option<Playing<F>>,
    pending_start: &mut Option<(Active, F::Loaded, bool)>,
    joining: &mut Option<Join<F>>,
    queued: &mut Option<(Active, F::Loaded)>,
    heard: &Heard,
) -> bool {
    let mut matched = heard.adopt(load, request);
    if let Some((active, _, _)) = pending_start
        .as_mut()
        .filter(|(active, _, _)| active.load == load)
    {
        active.request = request;
        matched = true;
    }
    if let Some(held) = current.as_mut().filter(|held| held.load == load) {
        held.unreported |= held.request != request;
        held.request = request;
        held.awaiting = false;
        if let Some((next, _)) = queued.as_mut() {
            next.request = request;
        }
        matched = true;
    }
    if let Some(join) = joining.as_mut() {
        if join.ended.load == load {
            join.ended.request = request;
            join.awaiting = false;
            // the follower carries the request on, but it is still not a load of its own
            if let Some((next, _)) = join.next.as_mut() {
                next.request = request;
                if let Some(held) = current.as_mut().filter(|held| held.load == next.load) {
                    held.request = request;
                }
            }
            if let Some((next, _)) = queued.as_mut() {
                next.request = request;
            }
            matched = true;
        } else if let Some((next, _)) = join.next.as_mut().filter(|(next, _)| next.load == load) {
            next.request = request;
            matched = true;
        }
    }
    matched
}

/// Emits a `Playing` acknowledgement for the heard track while `cue` is ready, suppressing any
/// mismatch when a seamless load targets a specific `LoadId`. `report` runs first, under the
/// same hold of the seek gate, for what must only be said of a resume that goes ahead: a load,
/// stop or seek issued meanwhile has cleared the cue, and then neither is said.
fn acknowledge_resume(
    adopt: Option<(LoadId, PlayRequest)>,
    heard: &Heard,
    cue: &Cue,
    seek_gate: &SeekGate,
    events: &UnboundedSender<PlaybackEvent>,
    report: impl FnOnce(),
) -> bool {
    seek_gate.acknowledge_if_ready(cue, |_| {
        report();
        if let Some(mark) = heard.get()
            && adopt.is_none_or(|(load, _)| mark.load == load)
        {
            events
                .send(PlaybackEvent::Playing {
                    id: Some(mark.id.clone()),
                    request: mark.request,
                    at: mark.at(cue),
                })
                .ok();
        }
    })
}

/// Whether a transport change (`Resume` or `Pause`) must wait for an in-flight open or seek to
/// arm `cue` before acknowledging the new state.
fn defer_control(pending_start: bool, has_track: bool, cue: &Cue) -> bool {
    pending_start || (has_track && cue.cleared())
}

/// Releases a deferred transport change once a track is active and `cue` is no longer cleared.
fn ready_control<F: Fetch>(
    pending_control: &mut Option<Job<F>>,
    has_track: bool,
    cue: &Cue,
) -> Option<Job<F>> {
    match has_track && !cue.cleared() {
        true => pending_control.take(),
        false => None,
    }
}

/// Logs an audio-thread open or seek failure without exposing a radio station's stream address.
fn log_open_failure(action: &str, id: &TrackId, error: &OpenError) {
    match error {
        OpenError::Unavailable => log::warn!("playback: cannot {action} {}", logged(id)),
        OpenError::Failed(error) => {
            log::warn!(
                "playback: cannot {action} {}: {}",
                logged(id),
                music::trouble::log_category(error)
            );
        }
    }
}

/// How long an idle audio thread waits for a job, or `None` to wait however long the next one
/// takes. A pending join keeps the short poll even paused, as the output can take a few samples
/// after a pause and the join's events land on the sample, and a full queue while playing frees a
/// place once per chunk at `rate` Hz with the next position report due in `report_in`.
fn idle_wait(playing: bool, joining: bool, rate: u32, report_in: Duration) -> Option<Duration> {
    let chunk = Duration::from_secs_f64(CHUNK as f64 / f64::from(rate.max(1)));
    match (playing, joining) {
        (_, true) => Some(Paced::poll()),
        (false, false) => None,
        (true, false) => Some(report_in.min(chunk).max(Paced::poll())),
    }
}

/// The position and sequence of the last seek queued straight behind one to `position`, so a
/// run of seeks opens one decoder rather than one each. A reopen can take most of a second, and
/// seeks asked for meanwhile would otherwise play out one by one after the listener stopped. The
/// first job that is not a seek goes into `stashed`, to run next.
fn latest_seek<F: Fetch>(
    jobs: &Receiver<Job<F>>,
    mut position: Duration,
    mut seq: u64,
    stashed: &mut Option<Job<F>>,
) -> (Duration, u64) {
    let mut merged = 0usize;
    while let Ok(job) = jobs.try_recv() {
        match job {
            Job::Seek {
                position: later,
                seq: later_seq,
            } => {
                position = later;
                seq = later_seq;
                merged += 1;
            }
            other => {
                *stashed = Some(other);
                break;
            }
        }
    }
    if merged > 0 {
        log::debug!("playback: merged {merged} queued seek(s) into one to {position:?}");
    }
    (position, seq)
}

/// The gain a track plays at: unity with normalisation off or no loudness known, and otherwise
/// whatever brings it to `TARGET_LUFS`. A loud track is always turned down. A quiet one is
/// raised only as far as its peak leaves room for, so normalising never clips a track that
/// did not clip already.
fn normalisation(enabled: bool, loudness: Option<Loudness>) -> f32 {
    let Some(loudness) = loudness.filter(|_| enabled) else {
        return 1.0;
    };
    let wanted = 10f32.powf((TARGET_LUFS - loudness.lufs) / 20.0);
    let headroom = loudness
        .peak
        .map_or(1.0, |peak| (1.0 / peak).clamp(1.0, BOOST_CAP));
    wanted.min(headroom)
}

/// Fetches all of track `id` into the downloads, the way a play would fetch it, and holds on to
/// it until the last byte is in. A track already downloaded costs nothing.
async fn download<F: Fetch>(fetch: &F, id: &TrackId, ask: Ask, progress: &Fraction) -> Result<()> {
    let shelf = fetch.shelf().context("this provider keeps nothing")?;
    // the shelf files a track under the text of its id
    let kept = id.to_string();
    shelf.settle().await;
    // a removal of this download still moving it into the cache leaves it in place now
    if shelf.claim(&kept) {
        return Ok(());
    }
    let label = match shelf.keeps_plain() {
        true => fetch.label(id).await,
        false => None,
    };
    shelf.want(&kept, label);
    let fetched = async {
        let loaded = fetch.load(id, ask).await?;
        let arrived = fetch.downloaded(&loaded);
        tokio::pin!(arrived);
        let mut ticks = tokio::time::interval(PROGRESS_EVERY);
        loop {
            tokio::select! {
                () = &mut arrived => break,
                _ = ticks.tick() => {
                    if let Some(fraction) = fetch.progress(&loaded) {
                        progress.set(fraction);
                    }
                }
            }
        }
        progress.set(1.0);
        anyhow::Ok(())
    }
    .await;
    shelf.unwant(&kept);
    fetched?;
    ensure!(shelf.holds(&kept), "the download of {id} did not finish");
    Ok(())
}

/// Rewrites downloads `ids` that are still sealed as plain files, one at a time on a blocking
/// thread. A track that fails is logged and left as it was.
async fn unseal<F: Fetch>(fetch: &F, ids: Vec<TrackId>) {
    let Some(shelf) = fetch.shelf() else {
        return;
    };
    shelf.settle().await;
    for id in ids {
        let kept = id.to_string();
        if !shelf.sealed_download(&kept) {
            continue;
        }
        let label = fetch.label(&id).await;
        let worker = shelf.clone();
        let rewritten = tokio::task::spawn_blocking(move || worker.unseal(&kept, label))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|rewritten| rewritten);
        if let Err(error) = rewritten {
            log::warn!(
                "playback: cannot rewrite a {} download: {}",
                fetch.name(),
                music::trouble::log_category(&error)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// How long every clip of [`Clips`] plays. The decoder runs about 2.4 s ahead of the
    /// output at 44.1 kHz, so a shorter clip ends before the join into it is heard.
    const CLIP: Duration = Duration::from_secs(4);
    /// How long a test waits for the engine before it fails.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// Every fetch of [`Clips`] in order, with the flag that spoils it.
    type Loads = Mutex<Vec<(TrackId, Arc<AtomicBool>)>>;

    /// A fetch whose tracks are silent clips, each numbered by which fetch of its track made it. A test can
    /// spoil the last load of a track before the gapless join.
    #[derive(Clone, Default)]
    struct Clips {
        loads: Arc<Loads>,
        opened: Arc<Mutex<Vec<(TrackId, usize)>>>,
    }

    #[derive(Clone)]
    struct Clip {
        load: usize,
        spoiled: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Fetch for Clips {
        type Loaded = Clip;

        fn name(&self) -> &'static str {
            "clips"
        }

        async fn load(&self, id: &TrackId, _ask: Ask) -> Result<Clip> {
            let spoiled = Arc::new(AtomicBool::new(false));
            let mut loads = self.loads.lock().unwrap();
            loads.push((id.clone(), spoiled.clone()));
            let load = loads.iter().filter(|(loaded, _)| loaded == id).count();
            Ok(Clip { load, spoiled })
        }

        fn spoiled(&self, clip: &Clip) -> bool {
            clip.spoiled.load(Ordering::SeqCst)
        }

        fn open(&self, id: &TrackId, clip: &Clip, _at: Duration) -> Option<Decoded> {
            self.opened.lock().unwrap().push((id.clone(), clip.load));
            let media = sound::decode::Media::new(std::io::Cursor::new(silence(CLIP)));
            let decoder = rodio::Decoder::builder().with_data(media).build().ok()?;
            Some(Decoded::new(decoder))
        }
    }

    impl Clips {
        /// How many times track `id` was fetched.
        fn loads_of(&self, id: &TrackId) -> usize {
            let loads = self.loads.lock().unwrap();
            loads.iter().filter(|(loaded, _)| loaded == id).count()
        }

        /// Which loads of track `id` the audio thread opened, in order.
        fn opened_of(&self, id: &TrackId) -> Vec<usize> {
            let opened = self.opened.lock().unwrap();
            opened
                .iter()
                .filter(|(loaded, _)| loaded == id)
                .map(|(_, load)| *load)
                .collect()
        }

        /// Breaks the last load of track `id`.
        fn spoil(&self, id: &TrackId) {
            let loads = self.loads.lock().unwrap();
            let (_, spoiled) = loads.iter().rev().find(|(loaded, _)| loaded == id).unwrap();
            spoiled.store(true, Ordering::SeqCst);
        }

        /// Waits until track `id` was fetched `count` times, and a moment more for the engine
        /// to take in the last fetch.
        async fn fetched(&self, id: &TrackId, count: usize) {
            eventually("the engine never fetched the track", || {
                self.loads_of(id) >= count
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until `done` holds, and fails with `failure` when it never does.
    async fn eventually(failure: &str, done: impl Fn() -> bool) {
        let waited = tokio::time::timeout(PATIENCE, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        waited.await.expect(failure);
    }

    /// A mono 16-bit WAV file of silence that lasts `length`.
    fn silence(length: Duration) -> Vec<u8> {
        const RATE: u32 = 44_100;
        let data = (RATE as f32 * length.as_secs_f32()) as u32 * 2;
        let mut wav = Vec::with_capacity(44 + data as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.resize(44 + data as usize, 0);
        wav
    }

    fn config() -> PlaybackConfig {
        PlaybackConfig {
            tuning: Tuning::default(),
            position_interval: Duration::from_millis(100),
            gain: 1.0,
            equalizer: sound::equalizer::EqualizerWriter::new(
                false,
                false,
                sound::equalizer::Curve::bands(&[]),
            )
            .reader(),
            meter: Default::default(),
            analyzer: Default::default(),
            vault: None,
        }
    }

    /// Reads events until one matches `wanted`.
    async fn until(
        events: &mut Box<dyn PlaybackEvents>,
        wanted: impl Fn(&PlaybackEvent) -> bool,
    ) -> PlaybackEvent {
        let waited = tokio::time::timeout(PATIENCE, async {
            loop {
                let event = events.next().await.expect("the engine ended");
                if wanted(&event) {
                    return event;
                }
            }
        });
        waited.await.expect("the engine never sent the event")
    }

    /// A preload that broke after it was fetched is fetched again when the track is loaded.
    #[tokio::test]
    async fn a_spoiled_preload_is_fetched_again_on_load() {
        let fetch = Clips::default();
        let (player, _events) = start(fetch.clone(), config());
        let (one, two) = (TrackId::from("one"), TrackId::from("two"));
        player.load_paused_at(&one, Duration::ZERO).unwrap();
        player.preload(&two, false).unwrap();
        fetch.fetched(&two, 1).await;
        fetch.spoil(&two);
        player.load(&two, Duration::ZERO, false).unwrap();
        eventually("the broken fetch was not fetched again", || {
            fetch.loads_of(&two) == 2
        })
        .await;
    }

    /// What was fetched ahead is dropped by an unfetch, so asking for it again fetches it anew,
    /// while the current track stays loaded.
    #[tokio::test]
    async fn an_unfetch_drops_what_was_fetched_ahead() {
        let fetch = Clips::default();
        let (player, _events) = start(fetch.clone(), config());
        let (one, two) = (TrackId::from("one"), TrackId::from("two"));
        player.load_paused_at(&one, Duration::ZERO).unwrap();
        player.preload(&two, false).unwrap();
        fetch.fetched(&two, 1).await;
        player.unfetch();
        player.preload(&two, false).unwrap();
        fetch.fetched(&two, 2).await;
        assert_eq!(
            fetch.loads_of(&one),
            1,
            "the current track was fetched again"
        );
    }

    /// A track lined up for a gapless join that broke before the join is not joined. The track
    /// ahead ends, and the load that follows fetches it again.
    #[tokio::test]
    #[ignore = "needs an audio output"]
    async fn a_spoiled_segue_is_not_joined() {
        let fetch = Clips::default();
        let (player, mut events) = start(fetch.clone(), config());
        let (one, two) = (TrackId::from("one"), TrackId::from("two"));
        let request = player.load_paused_at(&one, Duration::ZERO).unwrap();
        player.preload(&two, true).unwrap();
        fetch.fetched(&two, 1).await;
        fetch.spoil(&two);
        player.play();
        until(
            &mut events,
            |event| matches!(event, PlaybackEvent::Ended { id, request: ended } if id.as_ref() == Some(&one) && *ended == request),
        )
        .await;
        player.load(&two, Duration::ZERO, true).unwrap();
        eventually("the engine never opened the track", || {
            !fetch.opened_of(&two).is_empty()
        })
        .await;
        assert_eq!(fetch.opened_of(&two), vec![2], "the broken fetch played");
    }

    /// Keeps a resource alive until a pending provider load is cancelled.
    fn pending_load() -> (tokio::task::AbortHandle, tokio::sync::oneshot::Receiver<()>) {
        let (held, dropped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        (task.abort_handle(), dropped)
    }

    #[tokio::test]
    async fn superseded_preloads_release_their_pending_resources() {
        let (first, dropped) = pending_load();
        let mut slot = None;
        let mut sequence = 0;
        Preload::request(
            &mut slot,
            &mut sequence,
            TrackId::from("one"),
            false,
            |_| first,
        );
        let (next, next_dropped) = pending_load();
        Preload::request(
            &mut slot,
            &mut sequence,
            TrackId::from("two"),
            false,
            |_| next,
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), dropped)
                .await
                .unwrap()
                .is_err()
        );
        drop(slot);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), next_dropped)
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_segue_request_reuses_the_pending_preload() {
        let (task, dropped) = pending_load();
        let mut slot = None;
        let mut sequence = 0;
        Preload::request(
            &mut slot,
            &mut sequence,
            TrackId::from("one"),
            false,
            |_| task,
        );
        Preload::request(&mut slot, &mut sequence, TrackId::from("one"), true, |_| {
            panic!("load restarted")
        });
        assert!(slot.as_ref().unwrap().segue);
        drop(slot);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), dropped)
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn stale_same_track_completions_preserve_the_replacement_preload() {
        let mut slot = None;
        let mut sequence = 0;
        let (first, _) = pending_load();
        Preload::request(&mut slot, &mut sequence, TrackId::from("a"), false, |_| {
            first
        });
        let stale = slot.as_ref().unwrap().request;
        let (second, _) = pending_load();
        Preload::request(&mut slot, &mut sequence, TrackId::from("b"), false, |_| {
            second
        });
        let (replacement, mut dropped) = pending_load();
        Preload::request(&mut slot, &mut sequence, TrackId::from("a"), true, |_| {
            replacement
        });
        let active = slot.as_ref().unwrap().request;
        assert_ne!(active, stale);
        assert_eq!(Preload::finish(&mut slot, stale), None);
        assert_eq!(slot.as_ref().unwrap().request, active);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut dropped)
                .await
                .is_err()
        );
        assert_eq!(Preload::finish(&mut slot, active), Some(true));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), dropped)
                .await
                .unwrap()
                .is_err()
        );
    }

    fn measured(lufs: f32, peak: Option<f32>) -> Option<Loudness> {
        Some(Loudness { lufs, peak })
    }

    #[test]
    fn normalisation_attenuates_loud_tracks() {
        let factor = normalisation(true, measured(TARGET_LUFS + 6.0, None));
        assert!(factor < 0.51 && factor > 0.49);
    }

    #[test]
    fn normalisation_boosts_only_into_headroom() {
        assert_eq!(normalisation(true, measured(TARGET_LUFS - 3.0, None)), 1.0);
        assert_eq!(
            normalisation(true, measured(TARGET_LUFS - 12.0, Some(0.5))),
            2.0
        );
        assert_eq!(normalisation(false, measured(TARGET_LUFS + 6.0, None)), 1.0);
        assert_eq!(normalisation(true, None), 1.0);
    }

    fn active(load: u64, id: &str, request: PlayRequest) -> Active {
        Active {
            load: LoadId(load),
            id: TrackId::from(id),
            request,
        }
    }

    #[test]
    fn a_join_moves_the_engines_current_track_on() {
        let request = PlayRequest::fresh();
        let mut current = Some(active(1, "one", request));
        assert_eq!(
            settle(
                &mut current,
                Joined {
                    ended: active(1, "one", request),
                    next: Some((active(2, "two", request), None)),
                    failure: None,
                    claimed: 0,
                },
            ),
            Some(request)
        );
        assert_eq!(current, Some(active(2, "two", request)));
    }

    /// A load since the join has already moved on, so a late report must not undo it.
    #[test]
    fn a_join_for_a_track_that_is_no_longer_current_is_ignored() {
        let old = PlayRequest::fresh();
        let replacement = PlayRequest::fresh();
        let mut current = Some(active(3, "three", replacement));
        assert_eq!(
            settle(
                &mut current,
                Joined {
                    ended: active(1, "one", old),
                    next: Some((active(2, "two", old), None)),
                    failure: None,
                    claimed: 0,
                },
            ),
            None
        );
        assert_eq!(current, Some(active(3, "three", replacement)));
    }

    #[test]
    fn a_track_that_ends_with_nothing_queued_leaves_no_current() {
        let request = PlayRequest::fresh();
        let mut current = Some(active(1, "one", request));
        assert_eq!(
            settle(
                &mut current,
                Joined {
                    ended: active(1, "one", request),
                    next: None,
                    failure: None,
                    claimed: 0,
                },
            ),
            Some(request)
        );
        assert_eq!(current, None);
    }

    #[test]
    fn a_short_clip_starts_before_it_ends_even_when_both_events_are_ready() {
        let (events, mut rx) = unbounded_channel();
        let (cue, mut written) = Cue::new();
        let request = PlayRequest::fresh();
        let mut current = Some(active(1, "clip", request));
        let id = Some(TrackId::from("clip"));
        let mut announcing = Some(PlaybackEvent::Playing {
            id: id.clone(),
            request,
            at: Duration::ZERO,
        });
        cue.arm();
        cue.ready_while_paused();
        cue.clear();
        flush_first_write(&mut None, &mut written, &cue, &mut announcing, &events);
        assert!(rx.try_recv().is_err());
        cue.arm();
        cue.ready_while_paused();
        flush_first_write(&mut None, &mut written, &cue, &mut announcing, &events);
        apply_join(
            &mut current,
            &mut None,
            &mut announcing,
            &events,
            Joined {
                ended: active(1, "clip", request),
                next: None,
                failure: None,
                claimed: 0,
            },
            None,
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            PlaybackEvent::Playing {
                id: id.clone(),
                request,
                at: Duration::ZERO
            }
        );
        assert_eq!(rx.try_recv().unwrap(), PlaybackEvent::Ended { id, request });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn replay_ignores_a_stale_end_and_announces_the_accepted_join_in_order() {
        let (events, mut rx) = unbounded_channel();
        let stale = PlayRequest::fresh();
        let request = PlayRequest::fresh();
        let mut current = Some(active(2, "same", request));
        let mut segued = Some(active(3, "next", request));
        for (load, ended_request) in [(1, stale), (2, request)] {
            apply_join(
                &mut current,
                &mut segued,
                &mut None,
                &events,
                Joined {
                    ended: active(load, "same", ended_request),
                    next: Some((active(3, "next", ended_request), None)),
                    failure: None,
                    claimed: 0,
                },
                None,
            );
            if load == 1 {
                assert!(rx.try_recv().is_err());
                assert_eq!(current, Some(active(2, "same", request)));
            }
        }
        assert_eq!(
            rx.try_recv().unwrap(),
            PlaybackEvent::Ended {
                id: Some(TrackId::from("same")),
                request
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            PlaybackEvent::Playing {
                id: Some(TrackId::from("next")),
                request,
                at: Duration::ZERO
            }
        );
    }

    /// A late read failure from an older load of the same track id must neither clear the
    /// replacement load nor leak an `Unavailable` event for it.
    #[test]
    fn stale_same_track_failure_does_not_clear_replacement_load() {
        let (events, mut event_rx) = unbounded_channel();
        let stale = PlayRequest::fresh();
        let replacement = PlayRequest::fresh();
        let mut current = Some(active(2, "same", replacement));
        let mut segued = Some(active(3, "next", replacement));
        let mut announcing = Some(PlaybackEvent::Playing {
            id: Some(TrackId::from("same")),
            request: replacement,
            at: Duration::ZERO,
        });

        apply_join(
            &mut current,
            &mut segued,
            &mut announcing,
            &events,
            Joined {
                ended: active(1, "same", stale),
                next: None,
                failure: Some(true),
                claimed: 0,
            },
            None,
        );
        assert_eq!(current, Some(active(2, "same", replacement)));
        assert_eq!(segued, Some(active(3, "next", replacement)));
        assert!(announcing.is_some());
        assert!(event_rx.try_recv().is_err());

        apply_join(
            &mut current,
            &mut segued,
            &mut announcing,
            &events,
            Joined {
                ended: active(2, "same", replacement),
                next: None,
                failure: Some(true),
                claimed: 0,
            },
            None,
        );
        assert_eq!(current, None);
        assert_eq!(segued, None);
        assert!(announcing.is_none());
        assert!(matches!(
            event_rx.try_recv(),
            Ok(PlaybackEvent::Unavailable {
                id: Some(id),
                timed_out: true,
                request,
            }) if id.provider() == Some("same") && request == replacement
        ));
    }

    /// A failed seek must serialize its sequence check and failure cleanup with seek issuance so a
    /// replacement seek arriving in between is never discarded.
    #[test]
    fn commit_failure_serializes_with_replacement_seeks() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        let (jobs, rx) = channel::<Job<Clips>>();

        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(20),
            seq,
        });
        let Job::Seek { seq: old_seq, .. } = rx.try_recv().unwrap() else {
            panic!("expected first seek job");
        };
        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(5),
            seq,
        });
        let Job::Seek { seq: new_seq, .. } = rx.try_recv().unwrap() else {
            panic!("expected replacement seek job");
        };

        let mut discarded = false;
        assert!(!gate.commit_failure(old_seq, || discarded = true));
        assert!(!discarded);

        assert!(gate.commit_failure(new_seq, || {
            assert!(matches!(
                gate.0.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            discarded = true;
        }));
        assert!(discarded);
    }

    /// A queued `Resume` before a replacement seek must not acknowledge the old decoder's position
    /// (even when it matches the new target, such as `0:00`) until the replacement generation arms.
    #[test]
    fn resume_acknowledgement_defers_until_replacement_seek_arms() {
        let gate = SeekGate::default();
        let (cue, mut ready) = Cue::new();
        let (jobs, rx) = channel::<Job<Clips>>();

        // Track opened paused at 0:00, then seeked to an uncached position.
        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(120),
            seq,
        });
        let Job::Seek { seq: first_seq, .. } = rx.try_recv().unwrap() else {
            panic!("expected first seek job");
        };

        // Play arrives while the seek is in flight, followed by a seek back to 0:00.
        jobs.send(Job::Resume {
            adopt: None,
            transport: None,
        })
        .unwrap();
        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::ZERO,
            seq,
        });

        assert!(matches!(rx.try_recv(), Ok(Job::Resume { adopt: None, .. })));
        assert!(defer_control(false, true, &cue));
        let mut emitted = false;
        assert!(!gate.acknowledge_if_ready(&cue, |_| emitted = true));
        assert!(!emitted);
        let mut pending_control = Some(Job::<Clips>::Resume {
            adopt: None,
            transport: None,
        });

        // Neither the superseded seek nor an unarmed cue may release the deferred resume.
        gate.arm(first_seq, &cue, false);
        assert!(ready_control(&mut pending_control, true, &cue).is_none());

        let Job::Seek {
            position,
            seq: replacement_seq,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected replacement seek job");
        };
        assert_eq!(position, Duration::ZERO);
        gate.arm(replacement_seq, &cue, false);
        assert_eq!(ready.try_recv().unwrap(), cue.generation());

        assert!(matches!(
            ready_control(&mut pending_control, true, &cue),
            Some(Job::Resume { adopt: None, .. })
        ));
        assert!(gate.acknowledge_if_ready(&cue, |_| emitted = true));
        assert!(emitted);

        // A cleared cue with no active or pending track must not stash a stray control.
        gate.issue(&cue, &jobs, |_| Job::Stop);
        assert!(!defer_control(false, false, &cue));
    }

    /// Prepared HLS open errors keep their timeout classification instead of collapsing to generic
    /// unavailability.
    #[test]
    fn open_error_preserves_timeout_classification() {
        assert!(!OpenError::Unavailable.timed_out());
        assert!(OpenError::Failed(anyhow!("timed out waiting for hls segment fetch")).timed_out());
        assert!(
            OpenError::Failed(anyhow!("segment request failed").context("operation timed out"))
                .timed_out()
        );
        assert!(!OpenError::Failed(anyhow!("hls seek interrupted")).timed_out());
        assert!(!OpenError::Failed(anyhow!("http 500 internal server error")).timed_out());
    }

    /// Where the sound is, counted from what the output has played rather than from a clock.
    #[test]
    fn a_mark_reads_the_position_from_the_samples_heard() {
        let mark = Mark {
            load: LoadId(1),
            id: TrackId::from("one"),
            request: PlayRequest::fresh(),
            channels: 2,
            rate: 44_100,
            base: Duration::from_secs(10),
            offset: 0,
            audio: None,
            awaiting: false,
        };
        let (cue, _written) = Cue::new();
        cue.arm();
        assert_eq!(mark.at(&cue), Duration::from_secs(10));
    }

    /// A whole file handed out in one chunk.
    struct Whole(Option<bytes::Bytes>);

    impl sound::stream::Source for Whole {
        async fn chunk(&mut self) -> Result<Option<bytes::Bytes>> {
            Ok(self.0.take())
        }
    }

    /// Evidence names only the track the output is drawing, under the request it is heard as,
    /// and nothing while a clear waits to be heard or for a fetch that names no file.
    #[tokio::test]
    async fn evidence_answers_only_for_the_track_and_request_heard() {
        let bytes = bytes::Bytes::from_static(b"encoded audio");
        let stream = sound::stream::Stream::pulling(
            Whole(Some(bytes.clone())),
            Some(bytes.len() as u64),
            sound::stream::Plain,
        );
        stream.finished().await;
        let (one, two) = (TrackId::from("one"), TrackId::from("two"));
        let (first, second) = (PlayRequest::fresh(), PlayRequest::fresh());
        let mark = |audio| Mark {
            load: LoadId(1),
            id: one.clone(),
            request: first,
            channels: 1,
            rate: 1_000,
            base: Duration::from_secs(10),
            offset: 0,
            audio,
            awaiting: false,
        };
        let (cue, _written) = Cue::new();
        let heard = Heard::default();
        assert!(heard.evidence(&cue, &one, first).is_none());

        heard.set(Some(mark(None)));
        cue.arm();
        assert!(heard.evidence(&cue, &one, first).is_none());

        heard.set(Some(mark(Some(EncodedAudio::stream(&stream)))));
        let evidence = heard.evidence(&cue, &one, first).expect("heard evidence");
        assert_eq!(evidence.position(), Duration::from_secs(10));
        assert!(evidence.version().is_some());
        assert_eq!(evidence.version(), evidence.version());
        assert!(heard.evidence(&cue, &two, first).is_none());
        assert!(heard.evidence(&cue, &one, second).is_none());

        // a seamless load of the same song, as repeat-one makes, is heard under its new request
        assert!(heard.adopt(LoadId(1), second));
        assert!(heard.evidence(&cue, &one, first).is_none());
        assert!(heard.evidence(&cue, &one, second).is_some());

        cue.clear();
        assert!(heard.evidence(&cue, &one, second).is_none());
        cue.arm();
        assert!(heard.evidence(&cue, &one, second).is_some());

        // evidence keeps no download alive once playback lets go of it
        heard.set(None);
        drop(stream);
        assert!(evidence.version().is_none());
    }

    /// On repeat-one the gapless follower is the same song under the request of the play that
    /// just ended. It answers no evidence for that request, nor for any other, until a load of
    /// its own adopts it, and a read that finds the mark being moved answers nothing at once.
    #[tokio::test]
    async fn a_repeated_song_offers_no_evidence_until_its_own_load_adopts_it() {
        let bytes = bytes::Bytes::from_static(b"encoded audio");
        let stream = sound::stream::Stream::pulling(
            Whole(Some(bytes.clone())),
            Some(bytes.len() as u64),
            sound::stream::Plain,
        );
        stream.finished().await;
        let one = TrackId::from("one");
        let (ended, repeat) = (PlayRequest::fresh(), PlayRequest::fresh());
        let (cue, _written) = Cue::new();
        cue.arm();
        let heard = Heard::default();
        heard.set(Some(Mark {
            load: LoadId(2),
            id: one.clone(),
            request: ended,
            channels: 1,
            rate: 1_000,
            base: Duration::ZERO,
            offset: 0,
            audio: Some(EncodedAudio::stream(&stream)),
            awaiting: true,
        }));
        assert!(heard.evidence(&cue, &one, ended).is_none());
        assert!(heard.evidence(&cue, &one, repeat).is_none());

        // adopting the play that ended leaves the follower borrowing
        assert!(!heard.adopt(LoadId(1), repeat));
        assert!(heard.evidence(&cue, &one, ended).is_none());

        assert!(heard.adopt(LoadId(2), repeat));
        assert!(heard.evidence(&cue, &one, ended).is_none());
        assert!(heard.evidence(&cue, &one, repeat).is_some());

        // the audio thread moving the mark is never waited on
        let busy = heard.0.lock().unwrap();
        assert!(heard.evidence(&cue, &one, repeat).is_none());
        drop(busy);
        assert!(heard.evidence(&cue, &one, repeat).is_some());
    }

    /// Only an adoption of the follower's own load ends its wait. One aimed at the track it
    /// follows carries the request on to it, as playback always has, but keeps it waiting, and
    /// a track opened by a load of its own never waits at all.
    #[test]
    fn only_the_followers_own_load_ends_its_wait_for_adoption() {
        let fetch = Clips::default();
        let (events, _event_rx) = unbounded_channel();
        let heard = Heard::default();
        let (ended, carried, adopted) = (
            PlayRequest::fresh(),
            PlayRequest::fresh(),
            PlayRequest::fresh(),
        );
        let clip = || Clip {
            load: 1,
            spoiled: Arc::new(AtomicBool::new(false)),
        };
        let open = |active: &Active| {
            Playing::open(
                &fetch,
                active,
                clip(),
                Opening::Provider(Duration::ZERO),
                0,
                false,
                &events,
            )
            .unwrap()
        };
        assert!(!open(&active(1, "one", ended)).awaiting);

        let follower = open(&active(2, "one", ended)).following();
        assert!(follower.mark(44_100).awaiting);
        let mut current = Some(follower);
        let mut pending_start = None;
        let mut joining = Some(test_join(
            active(1, "one", ended),
            Some((active(2, "one", ended), None)),
            4096,
            None,
        ));
        let mut queued = None;

        assert!(adopt_request(
            (LoadId(1), carried),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        let held = current.as_ref().unwrap();
        assert_eq!(held.request, carried);
        assert!(held.awaiting);

        // the join is heard, and the follower's mark still waits
        heard.set(current.as_ref().map(|held| held.mark(44_100)));
        joining = None;
        assert!(heard.get().unwrap().awaiting);

        assert!(adopt_request(
            (LoadId(2), adopted),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        let held = current.as_ref().unwrap();
        assert_eq!(held.request, adopted);
        assert!(!held.awaiting);
        let mark = heard.get().unwrap();
        assert_eq!(mark.request, adopted);
        assert!(!mark.awaiting);
    }

    /// An output lost before a seek or a load is heard reloads where it asked to go, not where
    /// the old decoder began, which is all the heard mark gives once the seek cleared the count.
    /// Once the seek is heard, or with nothing owed, the mark says where playback stands.
    #[test]
    fn a_lost_output_reloads_at_a_seek_not_yet_heard() {
        let one = || TrackId::from("one");
        let request = PlayRequest::fresh();
        let mark = |base| Mark {
            load: LoadId(1),
            id: one(),
            request,
            channels: 2,
            rate: 48_000,
            base,
            offset: 0,
            audio: None,
            awaiting: false,
        };
        let (cue, mut written) = Cue::new();
        let heard = Heard::default();
        heard.set(Some(mark(Duration::from_secs(10))));
        assert_eq!(
            lost_position(None, &heard, &cue),
            Some((one(), Duration::from_secs(10)))
        );

        cue.clear();
        let sought = PlaybackEvent::Seeked {
            id: Some(one()),
            request,
            at: Duration::from_secs(90),
        };
        assert_eq!(
            lost_position(Some(&sought), &heard, &cue),
            Some((one(), Duration::from_secs(90)))
        );
        // a second seek before the first is heard moves the announcement it still owes
        let again = moved(sought, Duration::from_secs(120));
        assert_eq!(
            lost_position(Some(&again), &heard, &cue),
            Some((one(), Duration::from_secs(120)))
        );
        // heard: the audio thread moved the mark and the announcement went out
        heard.set(Some(mark(Duration::from_secs(120))));
        assert_eq!(
            lost_position(None, &heard, &cue),
            Some((one(), Duration::from_secs(120)))
        );

        // a first write still queued when the audio thread ends settles the seek before the loss
        let gate = SeekGate::default();
        let (jobs, _rx) = channel::<Job<Clips>>();
        let seq = gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(150),
            seq,
        });
        // the decoder landed just short of the target, which the mark knows and the seek does not
        heard.set(Some(mark(Duration::from_secs(149))));
        gate.arm(seq, &cue, false);
        let (events, mut sent) = unbounded_channel();
        let mut announcing = Some(moved(again, Duration::from_secs(150)));
        flush_first_write(&mut None, &mut written, &cue, &mut announcing, &events);
        assert!(announcing.is_none());
        assert!(matches!(sent.try_recv(), Ok(PlaybackEvent::Seeked { .. })));
        assert_eq!(
            lost_position(announcing.as_ref(), &heard, &cue),
            Some((one(), Duration::from_secs(149)))
        );

        let start = PlaybackEvent::Paused {
            id: Some(TrackId::from("two")),
            request,
            at: Duration::from_secs(30),
        };
        assert_eq!(
            lost_position(Some(&start), &heard, &cue),
            Some((TrackId::from("two"), Duration::from_secs(30)))
        );
    }

    #[test]
    fn seek_gate_merges_and_supersedes_rapid_seeks() {
        let gate = SeekGate::default();
        let (cue, mut ready) = Cue::new();
        let (jobs, rx) = channel::<Job<Clips>>();
        for secs in [10, 20, 30] {
            let position = Duration::from_secs(secs);
            gate.issue(&cue, &jobs, |seq| Job::Seek { position, seq });
        }
        let Job::Seek { position, seq } = rx.try_recv().unwrap() else {
            panic!("expected seek job");
        };
        assert!(gate.superseded(seq));
        let mut stashed = None;
        let (merged_pos, merged_seq) = latest_seek(&rx, position, seq, &mut stashed);
        assert_eq!(merged_pos, Duration::from_secs(30));
        assert!(!gate.superseded(merged_seq));
        assert!(stashed.is_none());

        gate.arm(seq, &cue, false);
        assert!(cue.cleared());
        gate.arm(merged_seq, &cue, false);
        assert_eq!(ready.try_recv().unwrap(), cue.generation());
        gate.issue(&cue, &jobs, |_| Job::Stop);
        assert!(gate.superseded(merged_seq));
    }

    fn test_join(
        ended: Active,
        next: Option<(Active, Option<Duration>)>,
        at: u64,
        failure: Option<bool>,
    ) -> Join<Clips> {
        Join {
            ended,
            loaded: Clip {
                load: 1,
                spoiled: Arc::new(AtomicBool::new(false)),
            },
            interrupter: None,
            next,
            at,
            failure,
            awaiting: false,
        }
    }

    #[test]
    fn terminal_error_follows_the_last_decoded_samples_unless_interrupted() {
        let error = Some("hls segment failed");
        assert_eq!(
            Read::classify(vec![0.25], false, error),
            Read::Samples(vec![0.25])
        );
        assert_eq!(
            Read::classify(Vec::new(), false, error),
            Read::Finished(error.map(str::to_owned))
        );
        assert_eq!(Read::classify(vec![0.25], true, error), Read::Interrupted);
    }

    /// A late read failure drains all already queued audio and its valid suffix before reporting
    /// `Unavailable`, without emitting `Ended` or starting a queued follow-up track.
    #[test]
    fn failed_join_waits_for_queued_samples_then_reports_unavailable_without_ended() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        cue.arm();
        let request = PlayRequest::fresh();
        let heard = Heard::default();
        heard.set(Some(Mark {
            load: LoadId(1),
            id: TrackId::from("one"),
            request,
            channels: 2,
            rate: 44_100,
            base: Duration::ZERO,
            offset: 0,
            audio: None,
            awaiting: false,
        }));
        let (joins, mut join_rx) = unbounded_channel();
        let (events, mut event_rx) = unbounded_channel();
        let mut joining = Some(test_join(active(1, "one", request), None, 4096, Some(true)));

        assert!(!settle_failed_join(
            &mut joining,
            4095,
            false,
            &cue,
            &gate,
            &heard,
            &joins
        ));
        assert!(joining.is_some());
        assert!(!cue.cleared());
        assert!(heard.get().is_some());
        assert!(join_rx.try_recv().is_err());

        // a listener who paused hears the failure only once they play again
        assert!(!settle_failed_join(
            &mut joining,
            4096,
            true,
            &cue,
            &gate,
            &heard,
            &joins
        ));
        assert!(joining.is_some());
        assert!(join_rx.try_recv().is_err());

        assert!(settle_failed_join(
            &mut joining,
            4096,
            false,
            &cue,
            &gate,
            &heard,
            &joins
        ));
        assert!(joining.is_none());
        assert!(cue.cleared());
        assert!(heard.get().is_none());

        let settled = join_rx.try_recv().expect("expected terminal failure join");
        assert_eq!(settled.ended, active(1, "one", request));
        assert_eq!(settled.next, None);
        assert_eq!(settled.failure, Some(true));

        let mut current = Some(active(1, "one", request));
        let mut segued = Some(active(2, "two", request));
        let mut announcing = Some(PlaybackEvent::Playing {
            id: Some(TrackId::from("one")),
            request,
            at: Duration::ZERO,
        });
        apply_join(
            &mut current,
            &mut segued,
            &mut announcing,
            &events,
            settled,
            None,
        );
        assert_eq!(current, None);
        assert_eq!(segued, None);
        assert!(announcing.is_none());
        assert!(matches!(
            event_rx.try_recv(),
            Ok(PlaybackEvent::Unavailable {
                id: Some(id),
                request: reported,
                timed_out: true,
            }) if id.provider() == Some("one") && reported == request
        ));
        assert!(event_rx.try_recv().is_err());
    }

    /// An unline that lands after the decoder crossed onto the follower, but before the end of
    /// the track ahead is heard, turns the join into a plain end: the follower's decoder goes and
    /// the claim reports no next track, so nothing of it is announced or kept playing. Once the
    /// join is claimed the follower is the track being heard and an unline leaves it alone.
    #[test]
    fn an_unline_withdraws_a_follower_crossed_but_not_heard() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        cue.arm();
        let request = PlayRequest::fresh();
        let follower = active(2, "two", request);
        let next = || Some((follower.clone(), None));
        let mut joining = Some(test_join(active(1, "one", request), next(), 4096, None));
        // the follower already wrote past the end, so nothing is left to let out
        let mut written = 6000;
        let unflushed = || panic!("nothing is held back");

        // only the decoder of the follower the join names is dropped
        assert!(!withdraw_follower(
            &mut joining,
            None,
            &mut written,
            unflushed
        ));
        assert!(!withdraw_follower(
            &mut joining,
            Some(LoadId(3)),
            &mut written,
            unflushed
        ));
        assert!(joining.as_ref().is_some_and(|join| join.next.is_some()));

        assert!(withdraw_follower(
            &mut joining,
            Some(follower.load),
            &mut written,
            unflushed
        ));
        assert_eq!(written, 6000);
        assert!(take_clean_join(&mut joining, 4095, &cue, &gate).is_none());
        let (join, _) = take_clean_join(&mut joining, 4096, &cue, &gate).expect("a plain end");
        assert!(join.next.is_none());
        assert_eq!(join.ended.id, TrackId::from("one"));

        // claimed, the follower is what plays, and there is no join left to withdraw it from
        let mut joining = Some(test_join(active(1, "one", request), next(), 4096, None));
        let (join, _) = take_clean_join(&mut joining, 4096, &cue, &gate).expect("a join");
        assert!(join.next.is_some());
        assert!(!withdraw_follower(
            &mut joining,
            Some(follower.load),
            &mut written,
            unflushed
        ));
    }

    /// A follower withdrawn before any of it was written leaves the end of the track ahead in the
    /// resampler, which its writes would have let out. The withdrawal lets it out and moves the
    /// mark to where it landed, so the end is still heard and claimed.
    #[test]
    fn a_withdrawn_follower_lets_out_the_end_it_held_back() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        cue.arm();
        let request = PlayRequest::fresh();
        let follower = active(2, "two", request);
        // 4000 written, the mark counted 96 more the resampler held back
        let mut joining = Some(test_join(
            active(1, "one", request),
            Some((follower.clone(), None)),
            4096,
            None,
        ));
        let mut written = 4000;
        assert!(withdraw_follower(
            &mut joining,
            Some(follower.load),
            &mut written,
            || 90
        ));
        assert_eq!(written, 4090);
        assert_eq!(joining.as_ref().map(|join| join.at), Some(4090));
        assert!(take_clean_join(&mut joining, 4089, &cue, &gate).is_none());
        let (join, _) = take_clean_join(&mut joining, 4090, &cue, &gate).expect("a plain end");
        assert!(join.next.is_none());
    }

    #[test]
    fn a_seek_can_claim_a_drained_track_before_its_clean_end() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        let (jobs, _rx) = channel::<Job<Clips>>();
        cue.arm();
        let request = PlayRequest::fresh();
        let mut joining = Some(test_join(active(1, "one", request), None, 4096, None));
        assert!(take_clean_join(&mut joining, 4095, &cue, &gate).is_none());
        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::ZERO,
            seq,
        });
        assert!(take_clean_join(&mut joining, 4096, &cue, &gate).is_none());
        assert!(joining.is_some());
        cue.arm();
        assert!(take_clean_join(&mut joining, 4096, &cue, &gate).is_some());
        assert!(joining.is_none());
    }

    /// A newer seek or stop that clears `cue` while a failed track is draining keeps `joining`
    /// intact for reopening instead of reporting `Unavailable`.
    #[test]
    fn failed_join_respects_newer_seek_and_stop() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        let (jobs, _rx) = channel::<Job<Clips>>();
        let (joins, mut join_rx) = unbounded_channel();
        let request = PlayRequest::fresh();
        let heard = Heard::default();
        heard.set(Some(Mark {
            load: LoadId(1),
            id: TrackId::from("one"),
            request,
            channels: 2,
            rate: 44_100,
            base: Duration::ZERO,
            offset: 0,
            audio: None,
            awaiting: false,
        }));
        cue.arm();
        let mut joining = Some(test_join(
            active(1, "one", request),
            None,
            4096,
            Some(false),
        ));

        gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(10),
            seq,
        });
        assert!(!settle_failed_join(
            &mut joining,
            4096,
            false,
            &cue,
            &gate,
            &heard,
            &joins
        ));
        assert!(joining.is_some());
        assert!(heard.get().is_some());
        assert!(join_rx.try_recv().is_err());

        cue.arm();
        gate.issue(&cue, &jobs, |_| Job::Stop);
        assert!(!settle_failed_join(
            &mut joining,
            4096,
            false,
            &cue,
            &gate,
            &heard,
            &joins
        ));
        assert!(join_rx.try_recv().is_err());
    }

    /// A late `Job::Queue` may attach only to a clean draining end, never to a failed drain or
    /// after an aborted follow-up track has already written samples.
    #[test]
    fn late_queue_is_accepted_only_for_clean_draining_end() {
        let request = PlayRequest::fresh();
        let clean = test_join(active(1, "one", request), None, 1000, None);
        assert!(clean.accepts_late_queue(true, 1000));
        assert!(!clean.accepts_late_queue(false, 1000));
        assert!(!clean.accepts_late_queue(true, 1500));

        let failed = test_join(active(1, "one", request), None, 1000, Some(true));
        assert!(!failed.accepts_late_queue(true, 1000));

        let joined = test_join(
            active(1, "one", request),
            Some((active(2, "two", request), None)),
            1000,
            None,
        );
        assert!(!joined.accepts_late_queue(true, 1000));
    }

    #[test]
    fn announcement_transitions_preserve_the_issuing_request() {
        let id = Some(TrackId::from("same"));
        let request = PlayRequest::fresh();
        let start = PlaybackEvent::Playing {
            id: id.clone(),
            request,
            at: Duration::from_secs(2),
        };
        let paused = paused_now(start.clone());
        assert_eq!(
            paused,
            PlaybackEvent::Paused {
                id: id.clone(),
                request,
                at: Duration::from_secs(2),
            }
        );
        assert_eq!(playing_now(paused.clone()), start);
        assert_eq!(
            moved(start, Duration::from_secs(9)),
            PlaybackEvent::Playing {
                id: id.clone(),
                request,
                at: Duration::from_secs(9),
            }
        );
        assert_eq!(
            moved(paused, Duration::from_secs(11)),
            PlaybackEvent::Paused {
                id: id.clone(),
                request,
                at: Duration::from_secs(11),
            }
        );
        assert_eq!(
            moved(
                PlaybackEvent::Seeked {
                    id: id.clone(),
                    request,
                    at: Duration::from_secs(3),
                },
                Duration::from_secs(15),
            ),
            PlaybackEvent::Seeked {
                id,
                request,
                at: Duration::from_secs(15),
            }
        );
    }

    /// A follower that opened behind another track, with the channel its events go out on and
    /// the report of its sound that its open sent.
    struct Followed {
        follower: Playing<Clips>,
        events: UnboundedSender<PlaybackEvent>,
        event_rx: UnboundedReceiver<PlaybackEvent>,
        opened: PlaybackEvent,
    }

    /// Track two opened as the follower of track one, under that track's request.
    fn opened_follower(fetch: &Clips) -> Followed {
        let (events, mut event_rx) = unbounded_channel();
        let ended = PlayRequest::fresh();
        let clip = Clip {
            load: 1,
            spoiled: Arc::new(AtomicBool::new(false)),
        };
        let follower = Playing::open(
            fetch,
            &active(2, "two", ended),
            clip,
            Opening::Provider(Duration::ZERO),
            0,
            false,
            &events,
        )
        .unwrap()
        .following();
        let opened = event_rx.try_recv().unwrap();
        let two = TrackId::from("two");
        assert!(
            matches!(&opened, PlaybackEvent::Signal { id, .. } if *id == two),
            "{opened:?}"
        );
        Followed {
            follower,
            events,
            event_rx,
            opened,
        }
    }

    /// The signals among the events sent so far, in order.
    fn signals_sent(events: &mut UnboundedReceiver<PlaybackEvent>) -> Vec<PlaybackEvent> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| matches!(event, PlaybackEvent::Signal { .. }))
            .collect()
    }

    /// A load answered by a decoder that is already open, as after a gapless handoff, opens
    /// nothing, so the play that adoption came with reports the track's sound as it is
    /// acknowledged: once, as the open did, and not again at the next play. An adoption aimed
    /// at the track ahead, or at a load that is gone, leaves nothing to report.
    #[test]
    fn a_load_that_adopts_an_open_decoder_reports_its_sound_once() {
        let fetch = Clips::default();
        let Followed {
            follower,
            events,
            mut event_rx,
            opened,
        } = opened_follower(&fetch);
        let ended = follower.request;
        let (cue, _written) = Cue::new();
        cue.arm();
        let gate = SeekGate::default();
        let heard = Heard::default();
        let (carried, adopted) = (PlayRequest::fresh(), PlayRequest::fresh());
        let mut current = Some(follower);
        let mut pending_start = None;
        let mut joining = Some(test_join(
            active(1, "one", ended),
            Some((active(2, "two", ended), None)),
            4096,
            None,
        ));
        let mut queued = None;
        // the play acknowledged as the audio loop does it, with what it reports under the gate
        let resume = |adopt, current: &mut Option<Playing<Clips>>| {
            acknowledge_resume(adopt, &heard, &cue, &gate, &events, || {
                if let Some(held) = current.as_mut() {
                    held.report_adoption(&fetch, false, &events);
                }
            })
        };

        // the track ahead is loaded seamlessly: its request is carried on, and nothing is new
        let ahead = (LoadId(1), carried);
        assert!(adopt_request(
            ahead,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(resume(Some(ahead), &mut current));
        assert!(signals_sent(&mut event_rx).is_empty());

        // the join is heard, and the load of the follower itself takes its decoder over
        heard.set(current.as_ref().map(|held| held.mark(44_100)));
        joining = None;
        let own = (LoadId(2), adopted);
        assert!(adopt_request(
            own,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        // adopting says nothing by itself: the play it came with does, once it goes ahead
        assert!(signals_sent(&mut event_rx).is_empty());
        assert!(resume(Some(own), &mut current));
        assert_eq!(signals_sent(&mut event_rx), [opened]);

        // the same job run again, and a later play, have nothing left to report
        assert!(adopt_request(
            own,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(resume(Some(own), &mut current));
        assert!(resume(None, &mut current));
        assert!(signals_sent(&mut event_rx).is_empty());

        // a load that is no longer on the audio thread adopts nothing
        assert!(!adopt_request(
            (LoadId(7), PlayRequest::fresh()),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(resume(None, &mut current));
        assert!(signals_sent(&mut event_rx).is_empty());
    }

    /// The play an adoption came with is overtaken by a load that replaces the track: that load
    /// clears the cue and queues a stop before it says it is loading. The play still reaches
    /// the audio thread first, with the old decoder in hand, and must say nothing of its sound,
    /// or the old figures would stand for the track being loaded anew.
    #[test]
    fn an_adoption_a_replacement_load_overtook_reports_nothing() {
        let fetch = Clips::default();
        let Followed {
            follower,
            events,
            mut event_rx,
            ..
        } = opened_follower(&fetch);
        let (cue, _written) = Cue::new();
        cue.arm();
        let gate = SeekGate::default();
        let heard = Heard::default();
        heard.set(Some(follower.mark(44_100)));
        let mut current = Some(follower);
        let (mut pending_start, mut joining, mut queued) = (None, None, None);
        let own = (LoadId(2), PlayRequest::fresh());
        let (jobs, job_rx) = channel::<Job<Clips>>();

        // the engine loop, as its load does: the stop first, which clears the cue
        gate.issue(&cue, &jobs, |_| Job::Stop);

        // the audio thread takes the play that was queued before the stop
        assert!(adopt_request(
            own,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(defer_control(false, true, &cue));
        let acknowledged = acknowledge_resume(Some(own), &heard, &cue, &gate, &events, || {
            if let Some(held) = current.as_mut() {
                held.report_adoption(&fetch, false, &events);
            }
        });
        assert!(!acknowledged);
        assert!(event_rx.try_recv().is_err());

        // then the stop, which drops the decoder with what it had left to say
        assert!(matches!(job_rx.try_recv(), Ok(Job::Stop)));
        drop(current);
        assert!(event_rx.try_recv().is_err());
    }

    /// A seek issued while the adopting play waits clears the cue too, but keeps the track. The
    /// play is put off, says nothing meanwhile, and reports once when it goes ahead after the
    /// seek has armed the cue.
    #[test]
    fn an_adoption_put_off_by_a_seek_reports_once_it_goes_ahead() {
        let fetch = Clips::default();
        let Followed {
            follower,
            events,
            mut event_rx,
            opened,
        } = opened_follower(&fetch);
        let (cue, _written) = Cue::new();
        cue.arm();
        let gate = SeekGate::default();
        let heard = Heard::default();
        heard.set(Some(follower.mark(44_100)));
        let mut current = Some(follower);
        let (mut pending_start, mut joining, mut queued) = (None, None, None);
        let own = (LoadId(2), PlayRequest::fresh());
        let (jobs, _job_rx) = channel::<Job<Clips>>();
        let resume = |current: &mut Option<Playing<Clips>>| {
            acknowledge_resume(Some(own), &heard, &cue, &gate, &events, || {
                if let Some(held) = current.as_mut() {
                    held.report_adoption(&fetch, false, &events);
                }
            })
        };

        let seq = gate.issue(&cue, &jobs, |seq| Job::Seek {
            position: Duration::from_secs(30),
            seq,
        });
        assert!(adopt_request(
            own,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(defer_control(false, true, &cue));
        assert!(!resume(&mut current));
        assert!(signals_sent(&mut event_rx).is_empty());

        // the seek lands and arms the cue, and the play put off is run again
        gate.arm(seq, &cue, false);
        assert!(!defer_control(false, true, &cue));
        assert!(adopt_request(
            own,
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert!(resume(&mut current));
        assert_eq!(signals_sent(&mut event_rx), [opened]);
        assert!(resume(&mut current));
        assert!(signals_sent(&mut event_rx).is_empty());
    }

    /// A seamless load after a gapless handoff adopts the newly issued request on the audio thread
    /// and its queued successor, while ignoring stale loads that are no longer active.
    #[test]
    fn seamless_adoption_updates_active_audio_slots_and_acknowledges_fresh_request() {
        let fetch = Clips::default();
        let (events, mut event_rx) = unbounded_channel();
        let (cue, _written) = Cue::new();
        cue.arm();
        let gate = SeekGate::default();
        let heard = Heard::default();

        let old = PlayRequest::fresh();
        let fresh = PlayRequest::fresh();
        let newest = PlayRequest::fresh();
        let clip = || Clip {
            load: 1,
            spoiled: Arc::new(AtomicBool::new(false)),
        };

        let two = active(2, "two", old);
        let opened = Playing::open(
            &fetch,
            &two,
            clip(),
            Opening::Provider(Duration::ZERO),
            0,
            false,
            &events,
        )
        .unwrap();
        assert!(matches!(
            event_rx.try_recv(),
            Ok(PlaybackEvent::Signal { .. })
        ));
        heard.set(Some(opened.mark(44_100)));
        let mut current = Some(opened);
        let mut pending_start = None;
        let mut joining = None;
        let mut queued = Some((active(3, "three", old), clip()));

        // A stale adoption targeting an earlier load leaves the active track untouched.
        assert!(!adopt_request(
            (LoadId(1), old),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert_eq!(current.as_ref().unwrap().request, old);
        assert_eq!(heard.get().unwrap().request, old);
        assert_eq!(queued.as_ref().unwrap().0.request, old);

        // Adopting the seamless load's fresh request updates the playing decoder, heard mark and
        // queued gapless successor, and acknowledges Playing under that fresh request.
        assert!(adopt_request(
            (LoadId(2), fresh),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert_eq!(current.as_ref().unwrap().request, fresh);
        assert_eq!(heard.get().unwrap().request, fresh);
        assert_eq!(queued.as_ref().unwrap().0.request, fresh);
        assert!(acknowledge_resume(
            Some((LoadId(2), fresh)),
            &heard,
            &cue,
            &gate,
            &events,
            || {},
        ));
        assert_eq!(
            event_rx.try_recv().unwrap(),
            PlaybackEvent::Playing {
                id: Some(TrackId::from("two")),
                request: fresh,
                at: Duration::ZERO,
            }
        );

        // If the adopted track is already draining into a gapless successor, adopting a new
        // request updates the draining track, its heard mark and the opened successor together.
        let three = active(3, "three", fresh);
        let opened_three = Playing::open(
            &fetch,
            &three,
            clip(),
            Opening::Provider(Duration::ZERO),
            0,
            false,
            &events,
        )
        .unwrap();
        assert!(matches!(
            event_rx.try_recv(),
            Ok(PlaybackEvent::Signal { .. })
        ));
        current = Some(opened_three);
        joining = Some(test_join(
            active(2, "two", fresh),
            Some((three, None)),
            4096,
            None,
        ));
        queued = None;
        assert!(adopt_request(
            (LoadId(2), newest),
            &mut current,
            &mut pending_start,
            &mut joining,
            &mut queued,
            &heard,
        ));
        assert_eq!(heard.get().unwrap().request, newest);
        assert_eq!(joining.as_ref().unwrap().ended.request, newest);
        assert_eq!(
            joining.as_ref().unwrap().next.as_ref().unwrap().0.request,
            newest
        );
        assert_eq!(current.as_ref().unwrap().request, newest);
        assert!(acknowledge_resume(
            Some((LoadId(2), newest)),
            &heard,
            &cue,
            &gate,
            &events,
            || {},
        ));
        assert_eq!(
            event_rx.try_recv().unwrap(),
            PlaybackEvent::Playing {
                id: Some(TrackId::from("two")),
                request: newest,
                at: Duration::ZERO,
            }
        );

        // If the audio thread already sent Joined before seeing the seamless adoption, engine-side
        // settlement still matches by LoadId and emits Ended and the successor's Playing with the
        // adopted request.
        let mut engine_current = Some(active(2, "two", fresh));
        let mut engine_segued = Some(active(3, "three", fresh));
        apply_join(
            &mut engine_current,
            &mut engine_segued,
            &mut None,
            &events,
            Joined {
                ended: active(2, "two", old),
                next: Some((active(3, "three", old), None)),
                failure: None,
                claimed: 0,
            },
            None,
        );
        assert_eq!(engine_current, Some(active(3, "three", fresh)));
        assert_eq!(engine_segued, Some(active(3, "three", fresh)));
        assert_eq!(
            event_rx.try_recv().unwrap(),
            PlaybackEvent::Ended {
                id: Some(TrackId::from("two")),
                request: fresh,
            }
        );
        assert_eq!(
            event_rx.try_recv().unwrap(),
            PlaybackEvent::Playing {
                id: Some(TrackId::from("three")),
                request: fresh,
                at: Duration::ZERO,
            }
        );
    }

    /// One scripted load gate: signals when the load starts, then waits for release.
    type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    /// A fetch whose loads wait on scripted oneshot gates, so a test can replace a track while its
    /// first fetch is still in flight without needing an audio output device.
    #[derive(Clone, Default)]
    struct GatedFetch {
        gates: Arc<Mutex<std::collections::VecDeque<Gate>>>,
    }

    #[async_trait]
    impl Fetch for GatedFetch {
        type Loaded = ();

        fn name(&self) -> &'static str {
            "gated"
        }

        async fn load(&self, _id: &TrackId, _ask: Ask) -> Result<()> {
            let next = self.gates.lock().unwrap().pop_front();
            if let Some((started, release)) = next {
                let _ = started.send(());
                let _ = release.await;
            }
            Ok(())
        }

        fn open(&self, _id: &TrackId, _loaded: &(), _at: Duration) -> Option<Decoded> {
            unreachable!("the test drives decoder readiness directly")
        }
    }

    #[tokio::test]
    async fn same_track_replay_tags_paused_load_and_inflight_seek_with_replacement_request() {
        let fetch = GatedFetch::default();
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (first_release_tx, first_release_rx) = oneshot::channel();
        let (second_started_tx, second_started_rx) = oneshot::channel();
        let (second_release_tx, second_release_rx) = oneshot::channel();
        {
            let mut gates = fetch.gates.lock().unwrap();
            gates.push_back((first_started_tx, first_release_rx));
            gates.push_back((second_started_tx, second_release_rx));
        }

        let (commands, command_rx) = unbounded_channel();
        let (events_tx, event_rx) = unbounded_channel();
        let mut events: Box<dyn PlaybackEvents> = Box::new(Events(event_rx));
        let (cue, written) = Cue::new();
        let (jobs, job_rx) = channel();
        let (_joins, joined) = unbounded_channel();
        let (_changed, gone) = unbounded_channel();
        let seek_gate = SeekGate::default();
        let audio = AudioLink {
            cue: cue.clone(),
            written,
            gone,
            heard: Heard::default(),
            seek_gate: seek_gate.clone(),
            hush: Arc::default(),
            jobs,
            joined,
        };
        tokio::spawn(dispatch(
            Arc::new(fetch),
            config().tuning,
            command_rx,
            events_tx,
            audio,
        ));
        let same = TrackId::from("same");
        let load_paused = |at| {
            let request = PlayRequest::fresh();
            commands
                .send(Command::Load {
                    request,
                    id: same.clone(),
                    at: Some(at),
                    play: false,
                    seamless: false,
                })
                .unwrap();
            request
        };
        let first = load_paused(Duration::ZERO);
        assert_eq!(
            until(&mut events, |event| {
                matches!(event, PlaybackEvent::Loading { .. })
            })
            .await,
            PlaybackEvent::Loading {
                id: Some(same.clone()),
                request: first,
                at: Duration::ZERO,
            }
        );
        tokio::time::timeout(PATIENCE, first_started_rx)
            .await
            .unwrap()
            .unwrap();

        let second = load_paused(Duration::from_secs(5));
        assert_ne!(first, second);
        commands
            .send(Command::Seek(Duration::from_secs(12)))
            .unwrap();
        assert_eq!(
            until(&mut events, |event| {
                matches!(event, PlaybackEvent::Loading { .. })
            })
            .await,
            PlaybackEvent::Loading {
                id: Some(same.clone()),
                request: second,
                at: Duration::from_secs(5),
            }
        );
        tokio::time::timeout(PATIENCE, second_started_rx)
            .await
            .unwrap()
            .unwrap();

        let _ = first_release_tx.send(());
        let _ = second_release_tx.send(());

        // Hold the decoder at the real job boundary, without opening a sound card.
        let seq = tokio::time::timeout(PATIENCE, async {
            loop {
                match job_rx.try_recv() {
                    Ok(Job::Play {
                        active,
                        at,
                        playing,
                        seq,
                        ..
                    }) => {
                        assert_eq!(active.request, second);
                        assert_eq!(at, Duration::from_secs(12));
                        assert!(!playing);
                        break seq;
                    }
                    Err(TryRecvError::Disconnected) => panic!("engine stopped"),
                    _ => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .unwrap();
        // The single-thread runtime has yielded after dispatching Play. Any
        // premature pause acknowledgement would already be in the event queue.
        use futures::FutureExt as _;
        assert!(
            until(&mut events, |event| matches!(
                event,
                PlaybackEvent::Paused { .. }
            ))
            .now_or_never()
            .is_none()
        );
        seek_gate.arm(seq, &cue, false);

        let settled = until(&mut events, |event| {
            matches!(
                event,
                PlaybackEvent::Playing { .. }
                    | PlaybackEvent::Paused { .. }
                    | PlaybackEvent::Seeked { .. }
                    | PlaybackEvent::Ended { .. }
                    | PlaybackEvent::Unavailable { .. }
            )
        })
        .await;
        assert_eq!(
            settled,
            PlaybackEvent::Paused {
                id: Some(same),
                request: second,
                at: Duration::from_secs(12),
            }
        );
    }

    /// A seek while a paused restore's decoder is still opening must still settle the app on
    /// Paused, at the new position, rather than leave it in Loading behind a bare Seeked.
    #[tokio::test]
    async fn a_seek_while_a_paused_load_opens_still_announces_the_pause() {
        let fetch = GatedFetch::default();
        let (commands, command_rx) = unbounded_channel();
        let (events_tx, event_rx) = unbounded_channel();
        let mut events: Box<dyn PlaybackEvents> = Box::new(Events(event_rx));
        let (cue, written) = Cue::new();
        let (jobs, job_rx) = channel();
        let (_joins, joined) = unbounded_channel();
        let (_changed, gone) = unbounded_channel();
        let seek_gate = SeekGate::default();
        let audio = AudioLink {
            cue: cue.clone(),
            written,
            gone,
            heard: Heard::default(),
            seek_gate: seek_gate.clone(),
            hush: Arc::default(),
            jobs,
            joined,
        };
        tokio::spawn(dispatch(
            Arc::new(fetch),
            config().tuning,
            command_rx,
            events_tx,
            audio,
        ));
        let id = TrackId::from("restored");
        let request = PlayRequest::fresh();
        commands
            .send(Command::Load {
                request,
                id: id.clone(),
                at: Some(Duration::from_secs(5)),
                play: false,
                seamless: false,
            })
            .unwrap();

        // Wait until the fetch is in and the decoder is opening, then seek before it is ready.
        let mut sent_seek = false;
        let seq = tokio::time::timeout(PATIENCE, async {
            loop {
                match job_rx.try_recv() {
                    Ok(Job::Play { .. }) if !sent_seek => {
                        commands
                            .send(Command::Seek(Duration::from_secs(12)))
                            .unwrap();
                        sent_seek = true;
                    }
                    Ok(Job::Seek { seq, .. }) => break seq,
                    Err(TryRecvError::Disconnected) => panic!("engine stopped"),
                    _ => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .unwrap();
        seek_gate.arm(seq, &cue, false);

        let settled = until(&mut events, |event| {
            matches!(
                event,
                PlaybackEvent::Playing { .. }
                    | PlaybackEvent::Paused { .. }
                    | PlaybackEvent::Seeked { .. }
            )
        })
        .await;
        assert_eq!(
            settled,
            PlaybackEvent::Paused {
                id: Some(id),
                request,
                at: Duration::from_secs(12),
            }
        );
    }

    /// A seek the listener issues after the audio thread claimed a gapless join, but before the
    /// engine read that join, lands on the track that follows. The engine must announce that
    /// track starting where the seek put it, after the end, rather than a seek in the track that
    /// ended followed by the next one from its start.
    #[tokio::test]
    async fn a_seek_that_crosses_a_gapless_join_starts_the_next_track_where_it_landed() {
        seek_across_a_join(true, false).await;
    }

    /// A pause the listener makes after such a seek, but before the engine reads the join,
    /// starts the next track paused at the seek position.
    #[tokio::test]
    async fn a_pause_after_a_seek_that_crosses_a_join_starts_the_next_track_paused() {
        seek_across_a_join(true, true).await;
    }

    /// The same crossing while the first track's own start is still waiting to be announced, as
    /// for a short track, must not announce that start at the seek position.
    #[tokio::test]
    async fn a_seek_that_crosses_a_join_before_the_first_start_is_announced_moves_the_next_track() {
        seek_across_a_join(false, false).await;
    }

    /// Loads a track, seeks after the audio thread claimed its end, then reads the join and the
    /// seek's first audio together. `started` says whether the first track's start was announced
    /// before the seek, and `paused` whether the listener paused after it.
    async fn seek_across_a_join(started: bool, paused: bool) {
        let (commands, command_rx) = unbounded_channel();
        let (events_tx, event_rx) = unbounded_channel();
        let mut events: Box<dyn PlaybackEvents> = Box::new(Events(event_rx));
        let (cue, written) = Cue::new();
        let (jobs, job_rx) = channel();
        let (joins, joined) = unbounded_channel();
        let (_changed, gone) = unbounded_channel();
        let seek_gate = SeekGate::default();
        let audio = AudioLink {
            cue: cue.clone(),
            written,
            gone,
            heard: Heard::default(),
            seek_gate: seek_gate.clone(),
            hush: Arc::default(),
            jobs,
            joined,
        };
        tokio::spawn(dispatch(
            Arc::new(GatedFetch::default()),
            config().tuning,
            command_rx,
            events_tx,
            audio,
        ));
        let (first, next) = (TrackId::from("first"), TrackId::from("next"));
        let request = PlayRequest::fresh();
        commands
            .send(Command::Load {
                request,
                id: first.clone(),
                at: None,
                play: true,
                seamless: false,
            })
            .unwrap();
        let job_rx = &job_rx;
        let job = |wanted: fn(&Job<GatedFetch>) -> bool| {
            tokio::time::timeout(PATIENCE, async move {
                loop {
                    match job_rx.try_recv() {
                        Ok(job) if wanted(&job) => break job,
                        Err(TryRecvError::Disconnected) => panic!("engine stopped"),
                        _ => tokio::task::yield_now().await,
                    }
                }
            })
        };
        let Job::Play {
            active, seq: play, ..
        } = job(|job| matches!(job, Job::Play { .. })).await.unwrap()
        else {
            unreachable!()
        };
        if started {
            seek_gate.arm(play, &cue, false);
            until(&mut events, |event| {
                matches!(event, PlaybackEvent::Playing { .. })
            })
            .await;
        }

        // The audio thread claims the end under the gate before the seek is issued, and the
        // engine handles the seek before it reads that join.
        commands
            .send(Command::Seek(Duration::from_secs(90)))
            .unwrap();
        let Job::Seek { seq: seek, .. } = job(|job| matches!(job, Job::Seek { .. })).await.unwrap()
        else {
            unreachable!()
        };
        if paused {
            commands.send(Command::Pause).unwrap();
            job(|job| matches!(job, Job::Pause { .. })).await.unwrap();
        }
        let following = Active {
            load: LoadId(99),
            id: next.clone(),
            request,
        };
        joins
            .send(Joined {
                ended: active,
                next: Some((following, None)),
                failure: None,
                claimed: play,
            })
            .unwrap();
        // The seek moved the track that followed, and its first audio is already out.
        seek_gate.arm(seek, &cue, false);

        let mut seen = Vec::new();
        while !matches!(
            seen.last(),
            Some(PlaybackEvent::Playing { .. } | PlaybackEvent::Paused { .. })
        ) {
            let event = until(&mut events, |event| {
                matches!(
                    event,
                    PlaybackEvent::Playing { .. }
                        | PlaybackEvent::Paused { .. }
                        | PlaybackEvent::Seeked { .. }
                        | PlaybackEvent::Ended { .. }
                )
            })
            .await;
            seen.push(event);
        }
        assert_eq!(
            seen,
            [
                PlaybackEvent::Ended {
                    id: Some(first),
                    request,
                },
                match paused {
                    true => PlaybackEvent::Paused {
                        id: Some(next),
                        request,
                        at: Duration::from_secs(90),
                    },
                    false => PlaybackEvent::Playing {
                        id: Some(next),
                        request,
                        at: Duration::from_secs(90),
                    },
                },
            ]
        );
    }

    /// A body that never arrives, so a decoder opened over it blocks until it is interrupted.
    struct Stalled;

    impl sound::stream::Source for Stalled {
        async fn chunk(&mut self) -> Result<Option<bytes::Bytes>> {
            std::future::pending().await
        }
    }

    /// A stop issued while a gapless follower's decoder is blocked opening interrupts that open,
    /// and the follower goes back in the queue, rather than the stop interrupting the track that
    /// ended and leaving the audio thread waiting on the network.
    #[tokio::test]
    async fn a_stop_interrupts_a_follower_blocked_opening() {
        let gate = SeekGate::default();
        let (cue, _written) = Cue::new();
        let (jobs, _job_rx) = channel::<Job<GatedFetch>>();
        let download = sound::stream::Stream::pulling(Stalled, None, sound::stream::Plain);
        let follower = Interrupter::Progressive(Arc::new(sound::decode::Progressive::new(
            "test",
            Duration::from_secs(10),
            download,
            None,
        )));
        let (opening_tx, opening_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let opener = gate.clone();
        let cue_audio = cue.clone();
        std::thread::spawn(move || {
            let active = active(2, "next", PlayRequest::fresh());
            let mut queued = None;
            let opened = opener.open_follower(
                &cue_audio,
                Some(follower),
                (&active, ()),
                &mut queued,
                |opening, ()| {
                    opening_tx.send(()).ok();
                    match opening {
                        Opening::Seek(at, prepared) => prepared.open(at).map_err(OpenError::Failed),
                        Opening::Provider(_) => Err(OpenError::Unavailable),
                    }
                },
            );
            done_tx
                .send((opened.is_some(), queued.map(|(active, ())| active.id)))
                .ok();
        });
        opening_rx.recv_timeout(PATIENCE).unwrap();
        // Nothing reaches the follower's open, so one still out after this long is blocked in
        // its read, and the stop has to wake it there rather than be caught by the first check.
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(200)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        gate.issue(&cue, &jobs, |_| Job::Stop);
        let (opened, queued) = done_rx
            .recv_timeout(PATIENCE)
            .expect("the follower's open was never interrupted");
        assert!(!opened);
        assert_eq!(queued, Some(TrackId::from("next")));
    }
    /// A pause while the audio thread is blocked in a read, so it never takes the job, still
    /// stops the output at once, and the engine announces nothing of its own: the audio thread
    /// announces the pause once it is free, from where the output stopped. A play before then
    /// lets what is queued play on.
    #[tokio::test]
    async fn a_pause_stops_the_output_while_the_audio_thread_is_blocked() {
        let (commands, command_rx) = unbounded_channel();
        let (events_tx, mut event_rx) = unbounded_channel();
        let (cue, written) = Cue::new();
        let (jobs, job_rx) = channel::<Job<GatedFetch>>();
        let (_joins, joined) = unbounded_channel();
        let (_changed, gone) = unbounded_channel();
        let hush = Hush::detached();
        let audio = AudioLink {
            cue,
            written,
            gone,
            heard: Heard::default(),
            seek_gate: SeekGate::default(),
            hush: Arc::new(OnceLock::from(hush.clone())),
            jobs,
            joined,
        };
        tokio::spawn(dispatch(
            Arc::new(GatedFetch::default()),
            config().tuning,
            command_rx,
            events_tx,
            audio,
        ));
        let job_rx = &job_rx;
        let next_job = || {
            tokio::time::timeout(PATIENCE, async move {
                loop {
                    match job_rx.try_recv() {
                        Ok(job) => break job,
                        Err(TryRecvError::Disconnected) => panic!("engine stopped"),
                        Err(TryRecvError::Empty) => tokio::task::yield_now().await,
                    }
                }
            })
        };

        commands.send(Command::Pause).unwrap();
        assert!(matches!(next_job().await.unwrap(), Job::Pause { .. }));
        assert!(hush.paused());
        assert!(event_rx.try_recv().is_err());

        commands.send(Command::Play).unwrap();
        assert!(matches!(
            next_job().await.unwrap(),
            Job::Resume { adopt: None, .. }
        ));
        assert!(!hush.paused());
    }
}
