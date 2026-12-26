use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use futures::stream::{self, StreamExt as _};
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, SharedString, Task, WeakEntity};
use logic::live::ListenMode;
use logic::queue::Order;
use logic::smart::Standing;
use logic::station::{self, unheard};
use music::connect::{self, Command, Repeat, Shuffle};
use music::features::{AiMarks, CollectionRadio, Radio};
use music::vault::Vault;
use music::{
    Analyzer, Ask, Contributor, Features, ItemId, Meter, MusicApi, PlaybackConfig,
    PlaybackEvent as BackendEvent, PlaybackEvents, PlaybackFactory, Player, Quality, RadioSeed,
    Spectrum, Track, TrackId, TrackSignal, Transcode, Tuning,
};
use ui::{Pin, PinKind};

/// Why the provider will play nothing more this session. Every later load fails the same way
/// without asking the engine again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The provider streams only to a signed-in listener.
    SignIn,
    /// The account's plan streams no full tracks. It holds the provider's page for a plan that
    /// does.
    Plan(&'static str),
}

/// Which engine a track plays through, read from what its id names: the signed-in account's
/// songs through the account's engine, files and stations through the local one, and songs of an
/// outside service's catalog through that service's guest engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Account,
    Local,
    Outside,
}

impl Lane {
    fn of(id: &TrackId) -> Self {
        match id {
            TrackId::Provider(_) => Self::Account,
            TrackId::Local(_) | TrackId::Station(_) => Self::Local,
            TrackId::Outside(_) => Self::Outside,
        }
    }
}

/// The guest engine of the outside service whose songs are playing or about to, built the first
/// time one of them loads.
struct OutsideEngine {
    /// The kind of the service it plays, the only songs it takes.
    service: String,
    player: Box<dyn Player>,
}

/// Only an insertion into an existing queue needs a skip to play now.
enum Placement {
    Started,
    Queued(QueuePlacement),
    Rejected,
}

/// How a load came about, which decides its debounce and whether the engine may keep its queue.
#[derive(Clone, Copy, PartialEq)]
enum Start {
    /// The user chose a track.
    Pick,
    /// The user skipped once.
    Skip,
    /// The user is skipping repeatedly; the load waits for the skipping to stop.
    Burst,
    /// The queue moved on by itself, so a gapless engine keeps the tail of the last track.
    Segue,
    /// The provider turned the last load down for now and the same track is asked for again.
    Retry,
}

impl Start {
    fn debounce(self) -> Duration {
        match self {
            Self::Burst => SKIP_DEBOUNCE,
            Self::Pick | Self::Skip | Self::Segue | Self::Retry => Duration::ZERO,
        }
    }
}

/// How a track came to be the current one, as far as it tells what becomes of the report its
/// engine last made of its sound.
#[derive(Clone, Copy)]
enum Arrival {
    /// A load was decided for it as the `Start` says.
    Loaded(Start),
    /// It is held paused without the engine being asked for it, so play loads it afresh: after
    /// a track that failed, a pause that came before its load went out, a restored queue.
    Held,
}

impl Arrival {
    /// Whether the report held for the track stays as it arrives. Only the queue moving on to
    /// it by itself keeps one, since that is the one arrival an engine may answer with a decoder
    /// it already opened, of which it says nothing more. The report held is then that
    /// decoder's: every load drops what was said of the other tracks of its engine, so one
    /// still there came since, from the decoder opened behind the track before.
    ///
    /// It may also be one the engine no longer has a decoder for: a track taken back out of
    /// line, or the same track coming round again. Then the engine says it loads the track,
    /// which drops the report an event later, and a track held instead of loaded loses it
    /// there. What the app asked the engine to line up is not consulted: it is not what the
    /// engine did, as when a change of quality takes the line back just after the engine
    /// crossed the join, and a report dropped on its word is never put back.
    fn keeps_report(self) -> bool {
        matches!(self, Self::Loaded(Start::Segue))
    }
}

/// What the engines reported about the sound of the last few tracks they opened, newest last,
/// for the signal path and `musicat current`. A report describes the one decoder that made it,
/// so it goes with that decoder: as its track becomes the current one any other way than by
/// the queue moving on to it, when the engine starts the track afresh or fails it, and when
/// the engine is replaced. A track lined up behind the playing one reports before it is heard
/// and keeps that report as the queue moves on to it.
#[derive(Default)]
struct Signals(VecDeque<(TrackId, TrackSignal)>);

impl Signals {
    /// What the engine said of the decoder `id` plays through, `None` until it opened one.
    fn of(&self, id: &TrackId) -> Option<&TrackSignal> {
        self.0
            .iter()
            .rev()
            .find(|(known, _)| known == id)
            .map(|(_, track)| track)
    }

    /// Takes in what an engine says, and returns whether that changed what is held. A `Signal`
    /// is kept for whichever track it names in place of any older one, since a queued track
    /// reports before it plays. One that says what is already held changes nothing, as when an
    /// engine reports a decoder again on carrying it on. A `Loading` says the engine starts its
    /// track afresh, whichever load asked for it, so what an earlier decoder said of that track
    /// is dropped.
    fn hear(&mut self, event: &BackendEvent) -> bool {
        match event {
            BackendEvent::Signal { id, track } => {
                let news = self.of(id) != Some(track);
                self.forget(|known| known == id);
                if self.0.len() == SIGNALS {
                    self.0.pop_front();
                }
                self.0.push_back((id.clone(), track.clone()));
                news
            }
            BackendEvent::Loading { id: Some(id), .. } => self.forget(|known| known == id),
            _ => false,
        }
    }

    /// Takes in that `id` became the current track as `arrival` says, and returns whether that
    /// changed what is held. Its own report stays or goes as [`Arrival::keeps_report`] says. A
    /// load leaves the engine with no other decoder than the one it plays, so everything else
    /// said of the tracks of its engine goes too. Without this the figures of an old decoder
    /// would stand until the engine answers, and for good when it is never asked or the load
    /// fails.
    fn arrive(&mut self, id: &TrackId, arrival: Arrival) -> bool {
        let kept = arrival.keeps_report();
        match arrival {
            Arrival::Loaded(_) => {
                let lane = Lane::of(id);
                self.forget(|known| Lane::of(known) == lane && !(kept && known == id))
            }
            Arrival::Held => self.forget(|known| known == id),
        }
    }

    /// Drops what was said of every track `gone` names, and returns whether there was any.
    fn forget(&mut self, gone: impl Fn(&TrackId) -> bool) -> bool {
        let held = self.0.len();
        self.0.retain(|(id, _)| !gone(id));
        self.0.len() != held
    }
}

/// An explicit scrub, even back to zero, overrides a queued gapless start.
fn load_position(at: Duration, scrub: Option<Duration>, start: Start) -> (Duration, bool) {
    match scrub {
        Some(target) => (target, false),
        None => (at, start == Start::Segue),
    }
}

/// What the user asked for last. It moves the moment they act, while `PlaybackState` waits for
/// the engine to confirm, so a control can follow the intent without waiting on the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Intent {
    Play,
    Pause,
}

/// What follows a track that failed to load or reopen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterFailure {
    /// The listener paused, or too many failed in a row: the next track is held paused.
    HoldNext,
    /// Repeat one: the same track again.
    Again,
    /// The queue moves on and plays.
    Advance,
}

impl Intent {
    /// Whether playback may start, carry on or move to another track without the listener
    /// asking. Only their latest word counts: nothing starts while it is pause, whatever the
    /// engine still reports. Every automatic start in `Playback` asks this.
    fn sounds(self) -> bool {
        self == Self::Play
    }

    /// Whether a track whose engine is rebuilt, as after a change of output or a reconnect,
    /// plays on the new one. `None` is a track that failed, which is not reloaded.
    fn carries(self, state: &PlaybackState) -> Option<bool> {
        match state {
            PlaybackState::Playing | PlaybackState::Loading | PlaybackState::Paused => {
                Some(self.sounds())
            }
            PlaybackState::Idle => Some(false),
            PlaybackState::Failed(_) => None,
        }
    }

    /// What follows a track that failed to load or reopen, after `exhausted` says too many have
    /// failed in a row.
    fn after_failure(self, exhausted: bool, repeat: Repeat) -> AfterFailure {
        match (self.sounds(), exhausted, repeat) {
            (false, _, _) | (true, true, _) => AfterFailure::HoldNext,
            (true, false, Repeat::One) => AfterFailure::Again,
            (true, false, _) => AfterFailure::Advance,
        }
    }

    /// While a file check holds the load, the engine cannot yet reflect the latest press.
    fn overtakes(self, reported: Self, deferred: bool, elapsed: Option<Duration>) -> bool {
        self != reported && (deferred || elapsed.is_some_and(|age| age < ECHO_WINDOW))
    }
}

use crate::queue::{Queue, QueuePlacement, Resume};
use crate::session::StorageScope;
use serde::{Deserialize, Serialize};

use crate::devices::{collection_of, lined_up};
use crate::{
    AppSettings, Devices, Elsewhere, Equalizer, Io, Library, LibraryEvent, Linked, LinkedChanged,
    Musicat, Network, Outcome, QueueKind, QueuePosition, Reconnected, Session, SessionEvent,
    SessionState, Shelf, Target, Toast, Toasts,
};

mod classification;
mod preview;
mod sync;
mod together;

use preview::{End, Held, Preview, PutBack, Taken};

pub(crate) use together::Hold;

/// An in-flight station request: either a song radio's opening page (before a continuation
/// exists) or a refill for the station the queue already follows.
enum StationFetch {
    Opening { _task: Task<()> },
    Refill { _task: Task<()> },
}

/// Where songs confirmed after the initial radio page may still be used.
enum RecommendationTarget {
    Start {
        next: Option<station::Next>,
        shuffled: bool,
        tries: StartTries,
    },
    Segue,
    Context,
    /// A stretch with nothing but unknown tracks, and the station it was fetched from, which is
    /// asked again if no verdict comes back, along with where the station goes on once it answers.
    Refill {
        asked: station::Station<Origin>,
        next: Option<station::Next>,
    },
    Similar(usize),
}

/// A start claimed by work that gathers its tracks elsewhere, which [`Playback::holds`] checks.
#[derive(Clone, Copy)]
pub(crate) struct Claim {
    starts: u64,
    sleeps: u64,
}

/// How a radio start has fared over the pages it asked for so far.
#[derive(Clone, Copy, Default)]
struct StartTries {
    /// How many pages in a row brought nothing to play.
    dry: u8,
    /// How many times a page was asked about again for want of a verdict, over the whole start,
    /// so a page after one that used up the retries gets none.
    unanswered: u8,
}

/// How many dropped songs are read at once.
const SONG_READS: usize = 8;
const POSITION_INTERVAL: Duration = Duration::from_millis(500);
const CLOCK_SETTLE: Duration = Duration::from_secs(1);
/// How far a position report may be from the clock and still be eased in. A report further off
/// means the clock was wrong rather than drifting, as when an engine started somewhere other
/// than where it said, so the clock jumps to it.
const CLOCK_JUMP: Duration = Duration::from_secs(2);
/// Position reports that can still arrive from before a seek: one already in the channel and
/// one for a packet decoded before the engine read the command. A successful seek keeps the
/// engine busy, so more than this while one is in flight means it never left the old position.
const STALE_POSITIONS: u8 = 2;
/// How far before a seek target the engine may land and still be shown at the target. A decoder
/// settles on the packet holding the target, a few tens of milliseconds early at most; showing
/// the target keeps a lyric clicked at its first word on that line, not the one before.
const SEEK_SNAP: Duration = Duration::from_millis(100);
const PRELOAD_BEFORE_END: Duration = Duration::from_secs(10);
const SKIP_DEBOUNCE: Duration = Duration::from_millis(250);
const RESTART_WINDOW: Duration = Duration::from_secs(3);
/// How long a radio station has to have played before its end counts as a dropped connection
/// worth tuning in to again.
const LIVE_RETUNE_AFTER: Duration = Duration::from_secs(10);
const KEY_COOLDOWN: Duration = Duration::from_secs(1);
/// How many more stretches a station fetches when every song of one is marked as made by AI and
/// left out, so a station that opens on such a song still starts.
const MARKED_STRETCHES: usize = 3;
/// How long after a play or pause press an engine event saying the opposite is taken for the
/// echo of an earlier press rather than news. Past it the engine is believed again, so a pause
/// the engine makes on its own is not lost for good.
const ECHO_WINDOW: Duration = Duration::from_secs(2);
/// How many loads in a row may fail before the queue stops moving on by itself and waits for
/// play.
const FAILURE_LIMIT: u8 = 3;
/// The wait before a track the provider turned down for now is asked for again. Each refusal in
/// a row doubles it, up to `THROTTLE_CAP`.
const THROTTLE_WAIT: Duration = Duration::from_secs(2);
const THROTTLE_CAP: Duration = Duration::from_secs(30);
/// How many refusals in a row a track is retried through before it is held paused until play.
const THROTTLE_LIMIT: u8 = 6;
const RESUME_STEP: Duration = Duration::from_secs(5);
/// How far one volume notch moves the level, as a share of full volume. The volume wheel and the
/// volume keys both take it, so the two agree.
pub const VOLUME_STEP: f32 = 0.05;
/// How far the seek keys move through the track.
const SEEK_STEP: Duration = Duration::from_secs(5);
/// How long a pause may last before play reloads the track instead of resuming the engine. What
/// an engine holds goes stale while paused, and resuming it plays out the queued audio and then
/// reports the track as ended. Apple's license asks for renewal 13 minutes after it is issued,
/// and that clock starts at the load rather than the pause, so this leaves room for a long track.
const STALE_PAUSE: Duration = Duration::from_secs(5 * 60);
const TAPER_DB: f32 = 50.;
/// A level this low counts as muted, matching the player's volume button.
const MUTE_THRESHOLD: f32 = 0.001;
/// How often a volume drag sends its level to the other device that has playback.
const VOLUME_SEND: Duration = Duration::from_millis(120);
/// The level a mute button restores when the volume was already zero.
const DEFAULT_UNMUTE_VOLUME: f32 = 0.7;
const SIMILAR_LIMIT: usize = 20;
/// How many tracks a restored queue kept by id alone are looked up at once.
const BARE_BATCH: usize = 100;

/// How many unreadable files a toast names before it cuts the list short.
const LISTED_FILES: usize = 5;
/// How many tracks' signal reports are kept: the one playing, the one queued behind it, and
/// room for a skip that has not been heard yet.
const SIGNALS: usize = 4;
/// How long the pointer rests on a play button before its collection is fetched, so a pointer
/// crossing a row of covers asks for none of them.
const WARM_DWELL: Duration = Duration::from_millis(40);
/// How long a fetched collection may start a press without being asked for again.
const WARM_TTL: Duration = Duration::from_secs(120);

/// A collection fetched for a play button, so a press on it need not wait for its tracks.
struct Warm<T = Task<()>> {
    origin: Origin,
    /// The tracks, the radio continuation and when they arrived.
    loaded: Option<(Vec<Track>, Option<station::Next>, Instant)>,
    /// The fetch while it runs unclaimed, tagged with its read token. A press moves it to the
    /// playback's `fetch`.
    fetch: Option<(u64, T)>,
    /// Drops `loaded` once `WARM_TTL` is up, so tracks no press can use any more are not held.
    expiry: Option<T>,
}

impl<T> Warm<T> {
    /// Whether a press on `origin` can use this, which takes a fetch still running or tracks
    /// that arrived recently.
    fn serves(&self, origin: &Origin) -> bool {
        let recent = self
            .loaded
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() < WARM_TTL);
        self.origin == *origin && (self.fetch.is_some() || recent)
    }

    /// Whether this warm slot is still waiting on the in-flight read identified by `origin` and
    /// `token`.
    fn awaits(&self, origin: &Origin, token: u64) -> bool {
        self.origin == *origin && self.fetch.as_ref().is_some_and(|(id, _)| *id == token)
    }

    /// Stores `tracks` and `next` for the matching in-flight read `token`, replacing the fetch
    /// with `expiry`. Returns `false` if this slot no longer awaits that read.
    fn finish(
        &mut self,
        origin: &Origin,
        token: u64,
        tracks: Vec<Track>,
        next: Option<station::Next>,
        expiry: Option<T>,
    ) -> bool {
        if !self.awaits(origin, token) {
            return false;
        }
        self.loaded = Some((tracks, next, Instant::now()));
        self.fetch = None;
        self.expiry = expiry;
        true
    }
}

/// The collection a press is waiting on, whether it asked for shuffle, and the token of the
/// in-flight read serving it.
struct Sought {
    origin: Origin,
    shuffled: bool,
    token: u64,
}

/// What a confirmed playlist event requires of any warmed slot or in-flight pressed playlist read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaylistInvalidation {
    /// Nothing warmed or in flight is affected.
    None,
    /// Only the warmed snapshot or unclaimed warm fetch was dropped.
    DroppedWarm,
    /// The pressed fetch for the playlist was invalidated and should be restarted with a fresh
    /// read.
    RefetchSought,
    /// The playlist was deleted while a pressed fetch was waiting on it, so the fetch is dropped
    /// without retrying.
    CancelSought,
}

/// A track the engine was asked to fetch ahead, and whether it was also lined up to follow the
/// current one gaplessly.
struct Preloaded {
    id: TrackId,
    segue: bool,
}

/// The position shown between the engine's reports. It runs on wall time from `reset` and is
/// nudged toward each report by `correct`, spread over a moment so the progress bar and the
/// lyrics glide instead of stepping. Parked, it holds `base`.
struct LiveClock {
    base: Duration,
    since: Option<Instant>,
    /// Seconds still to fold in from the last report, negative when the clock was ahead.
    correction: f64,
    /// Seconds over which the correction is folded in.
    settle: f64,
}

impl LiveClock {
    fn new() -> Self {
        Self {
            base: Duration::ZERO,
            since: None,
            correction: 0.,
            settle: CLOCK_SETTLE.as_secs_f64(),
        }
    }

    /// Puts the clock at `at`, running from now or parked there.
    fn reset(&mut self, at: Duration, running: bool) {
        self.base = at;
        self.since = running.then(Instant::now);
        self.correction = 0.;
        self.settle = CLOCK_SETTLE.as_secs_f64();
    }

    /// Update the clock when playback starts or a seek lands. Packet-based decoders
    /// may stop just short of the target. Interruptible seeks echo their exact target.
    fn landed(
        &mut self,
        at: Duration,
        target: &mut Option<Duration>,
        exact: bool,
        running: bool,
    ) -> Duration {
        if exact
            && let Some(requested) = *target
            && at != requested
        {
            self.reset(requested, false);
            return requested;
        }
        let position = match target.take() {
            Some(target) if at < target && target - at < SEEK_SNAP => target,
            _ => at,
        };
        self.reset(position, running);
        position
    }

    /// Folds a reported position in without a jump, unless it is more than `CLOCK_JUMP` off.
    fn correct(&mut self, toward: Duration) {
        self.correct_at(toward, Instant::now());
    }

    fn correct_at(&mut self, toward: Duration, now: Instant) {
        let shown = self.at(now);
        self.since = Some(now);
        let gap = signed_gap(toward, shown);
        // Eased in, a gap of a minute would hold the clock nearly still for that minute.
        if gap.abs() > CLOCK_JUMP.as_secs_f64() {
            self.base = toward;
            self.correction = 0.;
            self.settle = CLOCK_SETTLE.as_secs_f64();
            return;
        }
        self.base = shown;
        self.correction = gap;
        // A negative correction is spread over longer than the discrepancy itself, which keeps
        // the clock moving forward while it converges instead of ever snapping back.
        self.settle = CLOCK_SETTLE.as_secs_f64() + self.correction.abs();
    }

    fn now(&self) -> Duration {
        self.at(Instant::now())
    }

    fn at(&self, now: Instant) -> Duration {
        let Some(since) = self.since else {
            return self.base;
        };
        let elapsed = now.saturating_duration_since(since).as_secs_f64();
        let blend = (elapsed / self.settle).clamp(0., 1.);
        shifted(self.base, elapsed + self.correction * blend)
    }
}

/// Seconds from `from` to `to`, negative when `to` is earlier.
fn signed_gap(to: Duration, from: Duration) -> f64 {
    match to >= from {
        true => (to - from).as_secs_f64(),
        false => -(from - to).as_secs_f64(),
    }
}

/// `base` moved by `seconds`, never below zero.
fn shifted(base: Duration, seconds: f64) -> Duration {
    match seconds >= 0. {
        true => base.saturating_add(Duration::from_secs_f64(seconds)),
        false => base.saturating_sub(Duration::from_secs_f64(-seconds)),
    }
}

/// The linear gain for a volume level, on a decibel taper that spans `TAPER_DB` and is silent
/// at zero.
fn gain(level: f32) -> f32 {
    match level.clamp(0., 1.) {
        level if level <= 0. => 0.,
        level => 10f32.powf(TAPER_DB * (level - 1.) / 20.),
    }
}

/// What the engine has confirmed. `Playing` means audio is reaching the output; a track being
/// fetched, or a seek still buffering, reads `Loading`. What the user asked for lives in
/// `Intent` and can run ahead of this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackState {
    Idle,
    Playing,
    Paused,
    Loading,
    /// Nothing plays and this is why, in developer English.
    Failed(String),
}

/// Why a streaming track cannot play while the network is gone. Each reason is the Fluent key
/// of the toast that says so, and a row that cannot play shows the same words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// The track is downloaded, but the named provider opens its downloads only online, as
    /// Apple Music does.
    Download(SharedString),
    /// Offline mode keeps Musicat from streaming.
    OfflineMode,
    /// The network is gone.
    Offline,
}

impl Unreachable {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Download(_) => "toast-offline-unsupported",
            Self::OfflineMode => "toast-offline-mode",
            Self::Offline => "toast-offline",
        }
    }

    /// The provider the message names, for the `name` argument of its key.
    pub fn provider(&self) -> Option<&SharedString> {
        match self {
            Self::Download(provider) => Some(provider),
            Self::OfflineMode | Self::Offline => None,
        }
    }

    fn toast(&self, cx: &mut App) {
        match self.provider() {
            Some(provider) => Toasts::about(Outcome::Failed, self.key(), provider.clone(), cx),
            None => Toasts::show(Outcome::Failed, self.key(), cx),
        }
    }
}

/// What other entities hear from `Playback`: history records a start, the sheet closes on an
/// end, and scrobbling tells the provider about every pause and seek.
pub enum PlaybackEvent {
    StartedPlayback,
    EndedPlayback,
    Paused,
    /// The engine landed a seek, playing or paused.
    Seeked,
}

/// A drag of the volume slider: the level it is at, and the other device that had playback
/// when it began, `None` for this app.
struct Slide {
    level: f32,
    device: Option<String>,
    /// When the level was last sent to that device during the drag.
    sent: Option<Instant>,
}

/// Remembers the level silenced by a temporary mute, without saving it as a volume preference.
#[derive(Default)]
struct MuteMemory {
    restore: Option<f32>,
    target: Option<String>,
}

impl MuteMemory {
    /// Returns a temporary volume change for a mute request, preserving the first level silenced.
    fn change(&mut self, muted: bool, level: f32, target: Option<String>) -> Option<f32> {
        if self.restore.is_some() && self.target != target {
            self.forget();
        }
        if muted {
            return match level > MUTE_THRESHOLD {
                true => {
                    self.restore = Some(level);
                    self.target = target;
                    Some(0.)
                }
                false => None,
            };
        }
        match level > MUTE_THRESHOLD {
            true => {
                self.forget();
                None
            }
            false => {
                let restore = self.restore.take().unwrap_or(DEFAULT_UNMUTE_VOLUME);
                self.target = None;
                Some(restore)
            }
        }
    }

    /// Forgets the saved level when a volume change comes from another control.
    fn volume_changed(&mut self) {
        self.forget();
    }

    /// Forgets a mute restore level when its device reports a non-silent volume.
    fn reported_volume(&mut self, device: &str, level: f32) {
        if self.restore.is_some()
            && self.target.as_deref() == Some(device)
            && level > MUTE_THRESHOLD
        {
            self.forget();
        }
    }

    fn forget(&mut self) {
        self.restore = None;
        self.target = None;
    }
}

/// A one-shot request to pause after wall-clock time or when the current track ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sleep {
    After(Duration),
    EndOfTrack,
}

/// What kind of collection a queued track came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Whence {
    Album,
    Playlist,
    Artist,
    /// The radio of a track, whose id the origin carries.
    Radio,
    /// The radio of a whole album, playlist or artist, whose id the origin carries.
    #[serde(rename = "collection-radio")]
    CollectionRadio(RadioSeed),
    Saved,
    Local,
}

/// The collection a queued track came from. While one of its tracks plays, its page shows a pause
/// button and the queue names it. Two origins are the same collection when kind and id match, and
/// the name is only for display.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Origin {
    pub whence: Whence,
    /// The collection, or the seed track of a track's radio. The saved songs and the local
    /// files carry an empty one.
    pub id: ItemId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<SharedString>,
    /// For a playlist of the account connected beside the Musicat account in a queue that was
    /// saved, the name of the connection it was saved under. A linked id names a playlist and
    /// not the connection, so a saved queue says which one, and a restore forgets the origin
    /// when that is not the connection stored now. It is written as the queue is saved and
    /// read as it is restored, and is no part of what makes two origins the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
}

impl PartialEq for Origin {
    fn eq(&self, other: &Self) -> bool {
        self.whence == other.whence && self.id == other.id
    }
}

impl Eq for Origin {}

impl Origin {
    pub(crate) fn is_radio(&self) -> bool {
        matches!(self.whence, Whence::Radio | Whence::CollectionRadio(_))
    }

    /// A pin opens the requested recording even with shuffle enabled. Continuations
    /// contain recommendations, so must never be treated as a new seed.
    fn pinned_seed<'a>(&self, tracks: &'a [Track]) -> Option<&'a Track> {
        let [track] = tracks else { return None };
        (self.whence == Whence::Radio
            && track.id.as_ref().and_then(ItemId::of_track).as_ref() == Some(&self.id))
        .then_some(track)
    }

    /// A pinned song starts its own radio. Only the other entries are recommendations.
    fn filter_station(&self, tracks: &mut Vec<Track>, include_videos: bool) -> Vec<Track> {
        if !self.is_radio() || include_videos {
            return Vec::new();
        }
        let seed = if self.whence == Whence::Radio {
            tracks
                .iter()
                .position(|track| {
                    track.id.as_ref().and_then(ItemId::of_track).as_ref() == Some(&self.id)
                })
                .map(|index| tracks.remove(index))
        } else {
            None
        };
        let pending = station::recommendations(tracks, false);
        if let Some(seed) = seed {
            tracks.retain(|track| track.id != seed.id);
            tracks.insert(0, seed);
        }
        pending
    }

    pub fn album(id: ItemId) -> Self {
        Self::of(Whence::Album, id)
    }

    pub fn playlist(id: ItemId) -> Self {
        Self::of(Whence::Playlist, id)
    }

    pub fn artist(id: ItemId) -> Self {
        Self::of(Whence::Artist, id)
    }

    /// The radio `seed` starts. A station seeds none, and comes back with an empty id.
    pub fn radio(seed: &TrackId) -> Self {
        Self::of(Whence::Radio, ItemId::of_track(seed).unwrap_or_default())
    }

    pub fn collection_radio(seed: RadioSeed, id: ItemId) -> Self {
        Self::of(Whence::CollectionRadio(seed), id)
    }

    pub fn saved() -> Self {
        Self::of(Whence::Saved, ItemId::default())
    }

    pub fn local() -> Self {
        Self::of(Whence::Local, ItemId::default())
    }

    /// The shelf whose provider holds the collection.
    pub fn shelf(&self) -> Shelf {
        match self.whence {
            Whence::Local => Shelf::Local,
            _ => Shelf::of(&self.id),
        }
    }

    pub fn named(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Whether `load` can fetch this collection from its provider. Local files are listed only
    /// by the library, which starts them from its own table.
    fn fetched(&self) -> bool {
        !matches!(self.whence, Whence::Local)
    }

    /// Whether the collection may be fetched ahead of a press, as when the pointer rests on
    /// its play button. A playlist of the connected account is read whole and through its
    /// sign-in, with a search for every video in it, which only a press is reason for.
    fn warms(&self) -> bool {
        self.fetched() && !self.is_linked()
    }

    /// Whether this origin is the playlist with `id`.
    fn is_playlist(&self, id: &ItemId) -> bool {
        self.whence == Whence::Playlist && self.id == *id
    }

    /// Whether this origin was read through the account connected beside the Musicat account,
    /// as one of its playlists is.
    pub(crate) fn is_linked(&self) -> bool {
        self.id.is_linked()
    }

    /// Whether this origin is the listener's Liked Songs collection.
    fn is_saved(&self) -> bool {
        self.whence == Whence::Saved
    }

    /// Whether smart shuffle mixes recommendations into this collection: a playlist or the
    /// liked songs, which are the listener's own choice of songs to find more like.
    fn takes_recommendations(&self) -> bool {
        matches!(self.whence, Whence::Playlist | Whence::Saved)
    }

    /// Whether this origin can have tracks withheld while a removal waits on an Undo toast.
    fn has_withheld(&self) -> bool {
        matches!(self.whence, Whence::Playlist | Whence::Saved)
    }

    /// Loads the collection once for playback or queue placement, retaining radio continuation.
    /// A song pin loads just its seed. Playback fetches recommendations once the seed starts.
    pub(crate) async fn load(
        &self,
        client: &dyn MusicApi,
        features: &Features,
        skip_ai: bool,
        include_videos: bool,
    ) -> Result<(Vec<Track>, Option<station::Next>)> {
        let tracks = match self.whence {
            Whence::Album => client.album_tracks(self.id.as_str()).await?,
            Whence::Playlist => client.playlist_tracks(self.id.as_str()).await?,
            Whence::Artist => client.artist_tracks(self.id.as_str()).await?,
            Whence::Saved => client.saved_tracks().await?,
            Whence::Radio => {
                return Ok((vec![client.track(self.id.as_str()).await?], None));
            }
            Whence::CollectionRadio(_) if !features.has::<dyn Radio>() => {
                anyhow::bail!("the provider seeds no radio")
            }
            Whence::CollectionRadio(_) => {
                let (mut tracks, next) = self
                    .station(client, features, None, skip_ai, include_videos)
                    .await?;
                tracks.retain(|track| track.playable);
                return Ok((tracks, next));
            }
            Whence::Local => anyhow::bail!("local collections are supplied by the library"),
        };
        Ok((tracks, None))
    }

    /// The stretch of the station this origin names, from its start or from the continuation
    /// `from`. Only a radio is a station. `features` decide whether a collection's radio comes
    /// from the provider or is blended from track radios. With `skip_ai` the songs the provider
    /// marks as made by AI are left out before any of them can start playing.
    async fn station(
        &self,
        client: &dyn MusicApi,
        features: &Features,
        from: Option<&station::Next>,
        skip_ai: bool,
        include_videos: bool,
    ) -> Result<(Vec<Track>, Option<station::Next>)> {
        let marks = skip_ai.then(|| features.get::<dyn AiMarks>()).flatten();
        let mut tracks = Vec::new();
        let mut token = from.cloned();
        for _ in 0..=MARKED_STRETCHES {
            let (mut page, next) = match self.stretch(client, features, token.as_ref()).await {
                Err(_) if !tracks.is_empty() => return Ok((tracks, None)),
                result => result?,
            };
            crate::ai_filter::drop_marked(marks.clone(), &mut page).await;
            classification::remember(&page);
            tracks.extend(page);
            if next.is_none()
                || next == token
                || !needs_more(&tracks, include_videos, marks.is_some())
            {
                return Ok((tracks, if next == token { None } else { next }));
            }
            token = next;
        }
        Ok((tracks, token))
    }

    async fn stretch(
        &self,
        client: &dyn MusicApi,
        features: &Features,
        from: Option<&station::Next>,
    ) -> Result<(Vec<Track>, Option<station::Next>)> {
        let radio = features
            .get::<dyn Radio>()
            .context("the provider seeds no radio")?;
        match self.whence {
            Whence::CollectionRadio(seed) => {
                let native = features.get::<dyn CollectionRadio>();
                station::collection_radio(
                    client,
                    &*radio,
                    native.as_deref(),
                    seed,
                    self.id.as_str(),
                    from,
                )
                .await
            }
            _ => {
                let token = match from {
                    Some(next) => Some(next.provider().context("a song's radio is never blended")?),
                    None => None,
                };
                let (tracks, next) = radio.track_radio(self.id.as_str(), token).await?;
                Ok((tracks, next.map(station::Next::Provider)))
            }
        }
    }

    fn of(whence: Whence, id: ItemId) -> Self {
        Self {
            whence,
            id,
            name: None,
            connection: None,
        }
    }
}

impl Origin {
    /// The origin a pin plays as, or `None` for a folder, which holds playlists rather than
    /// tracks. The settings keep a pin's id as text, so this reads it back.
    pub fn of_pin(pin: &Pin) -> Option<Self> {
        let stored = || crate::pinned_item(pin);
        let origin = match pin.kind {
            PinKind::Album => Origin::album(stored()),
            PinKind::Playlist => Origin::playlist(stored()),
            PinKind::Artist => Origin::artist(stored()),
            PinKind::Song => Origin::radio(&crate::pinned_track(pin)),
            PinKind::Liked => Origin::saved(),
            // A station is tuned in rather than fetched, so its origin is one nothing loads, and
            // its address serves only to tell two stations apart
            PinKind::Station => Origin::of(Whence::Local, stored()),
            PinKind::Folder => return None,
        };
        Some(origin.named(pin.title.clone()))
    }
}

/// One song pin queued for insertion: already carrying its full metadata, or to be read from
/// its shelf's client.
enum WantedSong {
    Ready(Track),
    Fetch(Arc<dyn MusicApi>, String),
}

/// What a queue fetch reads: a whole collection, or songs in the order they go in.
enum Wanted {
    Collection(Origin),
    Songs {
        items: Vec<WantedSong>,
        dropped: usize,
        reason: Option<Unreachable>,
    },
}

/// What an async queue fetch brought back.
enum Loaded {
    Collection(Vec<Track>),
    Songs {
        tracks: Vec<Track>,
        dropped: usize,
        reason: Option<Unreachable>,
    },
}

/// Where files dropped on the queue go: `gap` upcoming tracks in, before the track whose queue
/// uid is `before`. The uid wins once the files are read, since the queue may have moved on.
struct DropAt {
    gap: usize,
    before: Option<String>,
}

impl DropAt {
    /// The gap to use now. Files dropped before a track that has since started or played go to
    /// the front of what is upcoming, and the recorded gap stands when the track is gone.
    fn resolve(&self, queue: &Queue) -> usize {
        let Some(before) = &self.before else {
            return self.gap;
        };
        match queue.position(before) {
            Some(crate::QueuePosition::Upcoming(at)) => at,
            Some(crate::QueuePosition::Current | crate::QueuePosition::Past(_)) => 0,
            None => self.gap,
        }
    }
}

/// A file handed in from the OS that could not be read as a track.
struct Unread {
    name: String,
    /// What the system said when the file was looked up, or `None` when the file is there but
    /// is not audio Musicat can read.
    error: Option<String>,
}

impl Unread {
    /// Names the file at `path` and keeps the error if it could not be reached at all.
    fn of(path: &Path) -> Self {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let error = std::fs::metadata(path).err().map(|error| error.to_string());
        Self { name, error }
    }
}

/// Notified on every position report, from the engine here or from the device being steered,
/// in place of `Playback`. It holds nothing; an observer reads the time from `Playback`, and
/// anything that draws or counts the position observes both.
pub struct PositionTick;

/// The session scope that initiated a local file deletion, so late reconciliation checks only
/// affect the queue or saved resume belonging to that account.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeletionOwner(DeletionScope);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DeletionScope {
    /// A known provider and account, which identifies its own live queue and saved resume even
    /// across sign-out and account switches.
    Identified {
        provider: &'static str,
        account: String,
    },
    /// An ambiguous or signed-out session without both a provider slug and account id, scoped to
    /// the sign-out generation so signing out isolates it from any later session.
    Session {
        provider: Option<&'static str>,
        generation: u64,
    },
}

impl DeletionOwner {
    fn from_parts(
        provider: Option<&'static str>,
        account: Option<String>,
        generation: u64,
    ) -> Self {
        match (provider, account.filter(|account| !account.is_empty())) {
            (Some(provider), Some(account)) => {
                Self(DeletionScope::Identified { provider, account })
            }
            (provider, _) => Self(DeletionScope::Session {
                provider,
                generation,
            }),
        }
    }

    fn identified(&self) -> Option<(&'static str, &str)> {
        match &self.0 {
            DeletionScope::Identified { provider, account } => Some((*provider, account.as_str())),
            DeletionScope::Session { .. } => None,
        }
    }

    /// Resolves the active owner for a deletion check, preserving `retained` across a sign-out
    /// that kept local rows and preserving `current` while an interactive sign-in is open.
    fn active(
        scope: (Option<&'static str>, Option<String>),
        generation: u64,
        retained: Option<&Self>,
        current: &Self,
        authorizing: bool,
    ) -> Self {
        if let Some(owner) = retained {
            return owner.clone();
        }
        if authorizing {
            return current.clone();
        }
        Self::from_parts(scope.0, scope.1, generation)
    }
}

/// Tracks local track ids whose on-disk replacement check is still in flight, counted per
/// [`DeletionOwner`] so overlapping batches do not release each other's shield early and
/// different sessions never interfere.
#[derive(Default)]
struct PendingDeletions {
    counts: HashMap<DeletionOwner, HashMap<TrackId, usize>>,
}

impl PendingDeletions {
    fn begin(&mut self, owner: &DeletionOwner, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        let entries = self.counts.entry(owner.clone()).or_default();
        for id in ids {
            *entries.entry(id.clone()).or_insert(0) += 1;
        }
    }

    fn release(&mut self, owner: &DeletionOwner, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        let Some(entries) = self.counts.get_mut(owner) else {
            return;
        };
        for id in ids {
            if let Some(count) = entries.get_mut(id) {
                if *count <= 1 {
                    entries.remove(id);
                } else {
                    *count -= 1;
                }
            }
        }
        if entries.is_empty() {
            self.counts.remove(owner);
        }
    }

    fn has_owner(&self, owner: &DeletionOwner) -> bool {
        self.counts.contains_key(owner)
    }

    fn contains(&self, owner: &DeletionOwner, id: &TrackId) -> bool {
        self.counts
            .get(owner)
            .is_some_and(|entries| entries.contains_key(id))
    }

    fn is_track_pending(&self, owner: &DeletionOwner, track: &Track) -> bool {
        track.id.as_ref().is_some_and(|id| self.contains(owner, id))
    }

    fn is_selectable(&self, owner: &DeletionOwner, track: &Track) -> bool {
        track.playable && !self.is_track_pending(owner, track)
    }

    fn prune_session_before(&mut self, generation: u64) {
        self.prune_session_before_keeping(generation, None);
    }

    fn prune_session_before_keeping(&mut self, generation: u64, keep: Option<&DeletionOwner>) {
        self.counts.retain(|owner, _| {
            keep == Some(owner)
                || !matches!(
                    owner.0,
                    DeletionScope::Session { generation: g, .. } if g < generation
                )
        });
    }
}

/// Updates deletion ownership on sign-out. When `retained_local` is true, the live queue kept
/// local rows via `Order::purge`, so the previous owner stays active and unpruned while
/// `generation` still advances so any later replacement account starts isolated.
fn deletion_owner_on_sign_out(
    generation: &mut u64,
    retained: &mut Option<DeletionOwner>,
    current: &mut DeletionOwner,
    pending: &mut PendingDeletions,
    scope: (Option<&'static str>, Option<String>),
    retained_local: bool,
) {
    let previous = current.clone();
    *generation = generation.wrapping_add(1);
    if retained_local {
        *retained = Some(previous.clone());
        pending.prune_session_before_keeping(*generation, Some(&previous));
        *current = previous;
    } else {
        *retained = None;
        pending.prune_session_before(*generation);
        *current = DeletionOwner::from_parts(scope.0, scope.1, *generation);
    }
}

/// Updates deletion ownership on sign-in, releasing any retained pre-sign-out owner and advancing
/// `generation` on a fresh sign-in without a prior sign-out so an unidentified replacement
/// account never collides with pending deletions from the previous session.
fn deletion_owner_on_sign_in(
    generation: &mut u64,
    retained: &mut Option<DeletionOwner>,
    current: &mut DeletionOwner,
    pending: &mut PendingDeletions,
    scope: (Option<&'static str>, Option<String>),
    reopened: bool,
) {
    let had_retained = retained.take().is_some();
    if !reopened && !had_retained {
        *generation = generation.wrapping_add(1);
    }
    pending.prune_session_before(*generation);
    *current = DeletionOwner::from_parts(scope.0, scope.1, *generation);
}

/// Releases a retained pre-sign-out deletion owner once the live queue has emptied.
fn deletion_owner_on_queue_empty(
    generation: u64,
    retained: &mut Option<DeletionOwner>,
    current: &mut DeletionOwner,
    pending: &mut PendingDeletions,
    scope: (Option<&'static str>, Option<String>),
) {
    if retained.take().is_some() {
        pending.prune_session_before(generation);
        *current = DeletionOwner::from_parts(scope.0, scope.1, generation);
    }
}

/// Every seek supersedes older previews. Only listener actions are shared with a
/// listen-together session, or incoming commands would echo back to the sender.
#[derive(Default)]
struct SeekHistory {
    listener: u64,
    revision: u64,
}

impl SeekHistory {
    fn record(&mut self, local_only: bool) {
        self.revision = self.revision.wrapping_add(1);
        if !local_only {
            self.listener += 1;
        }
    }
}

/// Identifies the playback request and current queue occurrence that an automatic advance was
/// deferred from, so unrelated queue edits or metadata refreshes do not cancel it while a new
/// playback request or a change to the current occurrence does.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DeferredAdvance {
    starts: u64,
    current_uid: Option<String>,
}

impl DeferredAdvance {
    fn capture(starts: u64, current_uid: Option<&str>) -> Self {
        Self {
            starts,
            current_uid: current_uid.map(str::to_owned),
        }
    }

    fn matches(&self, starts: u64, current_uid: Option<&str>) -> bool {
        self.starts == starts && self.current_uid.as_deref() == current_uid
    }
}

/// What automatic advancement should do next while local file deletion checks may be in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdvanceStep {
    /// Advance to the next playable upcoming track without skipping any pending playable song.
    Next,
    /// Wrap to the start of the queue under `Repeat::All`.
    Wrap,
    /// Hold the cursor in place until the blocking pending deletion check finishes.
    Defer,
    /// No playable track can follow.
    Stop,
}

/// Decides the next automatic advance step without skipping past a pending playable song.
fn automatic_advance_step<O: Clone + PartialEq>(
    order: &Order<O>,
    repeat: Repeat,
    pending: &PendingDeletions,
    owner: &DeletionOwner,
) -> AdvanceStep {
    let wrap = repeat == Repeat::All && order.ahead() == 0;
    match order.upcoming().find(|track| !wrap && track.playable) {
        Some(track) if pending.is_track_pending(owner, track) => AdvanceStep::Defer,
        Some(_) => AdvanceStep::Next,
        None if repeat == Repeat::All => match order.rewind_tracks().find(|track| track.playable) {
            Some(track) if pending.is_track_pending(owner, track) => AdvanceStep::Defer,
            Some(_) => AdvanceStep::Wrap,
            None => AdvanceStep::Stop,
        },
        None => AdvanceStep::Stop,
    }
}

/// The next playable song, including a repeat-all wrap. A pending deletion holds the
/// selection until the check finishes, just as it holds automatic advance.
fn following_in<O: Clone + PartialEq>(
    order: &Order<O>,
    repeat: Repeat,
    ends_here: bool,
    pending: impl Fn(&Track) -> bool,
) -> Option<&Track> {
    if ends_here {
        return None;
    }
    let next = match repeat {
        Repeat::One => None,
        Repeat::All if order.ahead() == 0 => order.rewind_tracks().find(|track| track.playable),
        _ => order.upcoming().find(|track| track.playable),
    }?;
    (!pending(next)).then_some(next)
}

/// The tracks given up on after failing to load: how many since launch and the last one.
#[derive(Default)]
struct GivenUp {
    count: u64,
    last: Option<TrackId>,
}

impl GivenUp {
    /// Counts one more track given up on. The same track failing again counts again, so each
    /// failure is noticed on its own.
    fn record(&mut self, id: Option<TrackId>) {
        self.count += 1;
        self.last = id;
    }
}

/// Everything the UI knows about what is playing, and the only thing that drives an engine.
/// Holds one engine for the streaming provider and one for local files, a `Queue` for what
/// comes next, and a clock for the position between the engine's reports. Views act through
/// its methods; the engine answers through `on_backend_event`; nothing else touches a `Player`.
pub struct Playback {
    state: PlaybackState,
    /// The last position the engine reported, or the one asked of it.
    position: Duration,
    clock: LiveClock,
    /// Notified on each position report, which notifies nothing else.
    ticks: Entity<PositionTick>,
    track: Option<Track>,
    engine: Option<Box<dyn Player>>,
    local_engine: Option<Box<dyn Player>>,
    outside_engine: Option<OutsideEngine>,
    /// Whether songs of outside services may be asked for, as the setting that also lets search
    /// ask their catalogs says. Off, no new load or preload of one reaches its service.
    outside_allowed: bool,
    session: Entity<Session>,
    queue: Entity<Queue>,
    settings: Entity<AppSettings>,
    level: f32,
    mute: MuteMemory,
    /// The level the volume slider is being dragged to, heard and shown but not yet saved.
    sliding: Option<Slide>,
    normalisation: bool,
    gapless: bool,
    transcode: Transcode,
    quality: Quality,
    /// Whether tracks that played are cached in `vault`, so playing one again downloads nothing.
    keep_tracks: bool,
    /// How many gigabytes the cache in `vault` may take.
    cache_gb: u32,
    /// Where tracks are kept, the downloads and the cache, shared with every engine.
    vault: Arc<Vault>,
    /// Reads the vault's master key from the keychain. The vault keeps nothing until it ends.
    _unlock: Task<()>,
    /// Evicts what no longer fits after the cache limit came down.
    resize: Option<Task<()>>,
    /// What the cache and the downloads take on disk, in bytes, as last measured.
    usage: Option<(u64, u64)>,
    /// Measures the vault, after any removal still under way.
    measuring: Option<Task<()>>,
    /// Whether a storage measurement asked for while the vault was unlocking still needs to run
    /// once the vault settles.
    measure_after_unlock: bool,
    /// The last removal of the cache or the downloads, which runs after the one before it. It is
    /// apart from `measuring`, which the next measure replaces, so a removal is never dropped
    /// before it ran.
    removing: Option<Shared<Task<()>>>,
    /// The `state::Equalizer`'s reader, shared with every engine started here, so a change
    /// reaches the output without a restart.
    equalizer: music::Equalizer,
    /// Shared with every engine like the equalizer's reader, and read only while watched.
    meter: Meter,
    /// Shared with every engine like the meter, so the equalizer screen can hear the music ahead
    /// of the equalizer.
    analyzer: Analyzer,
    /// What the engines reported about the sound of the tracks they hold a decoder for.
    signals: Signals,
    repeat: Repeat,
    radio: bool,
    include_music_videos: bool,
    stop_online: tokio::sync::watch::Sender<()>,
    allow_pending: tokio::sync::watch::Sender<()>,
    start_classification: Option<Task<()>>,
    /// The start whose radio waits in `start_classification` to ask about its first page again.
    /// Whatever the listener does meanwhile calls the wait off, so the start cannot undo it.
    start_retry: Option<u64>,
    classification: Option<Task<()>>,
    similar_classification: Option<Task<()>>,
    autoplay_classification: Option<Task<()>>,
    /// The track the current similar-tracks suggestions were drawn from.
    seeded: Option<TrackId>,
    /// The fetch of a song radio's opening page or the station's next stretch; one runs at a time.
    topping: Option<StationFetch>,
    /// Times in a row the station's stretch came back with no verdict for any of its tracks.
    unanswered: u8,
    /// The pause before such a stretch is asked for again; the station waits while it is set.
    station_wait: Option<Task<()>>,
    /// The streaming engine's event pump; dropping it stops listening.
    task: Option<Task<()>>,
    local_task: Option<Task<()>>,
    outside_task: Option<Task<()>>,
    /// Cleared as soon as a replacement is requested, before its debounce expires.
    play_request: Option<music::PlayRequest>,
    /// The pending load, held through its debounce; a newer load cancels it.
    load: Option<Task<()>>,
    /// The collection being fetched to start or extend the queue.
    fetch: Option<Task<()>>,
    /// The collection a press is waiting on, whether it asked for shuffle, and its read token.
    /// It means something only while `fetch` holds the load.
    sought: Option<Sought>,
    /// Monotonic token handed to each collection fetch so invalidated or superseded reads are
    /// ignored if they finish late.
    collect_token: u64,
    /// Reject Liked Songs enqueue reads that overlap a confirmed removal.
    saved_generation: u64,
    /// The collection last fetched for a play button, before or after its press.
    warm: Option<Warm>,
    enqueue: Option<(Option<Origin>, Task<()>)>,
    suggest: Option<Task<()>>,
    /// The track the engine was asked to fetch ahead, so it is asked once.
    preloaded: Option<Preloaded>,
    /// The track the engine was last asked to line up behind the current one, until it is taken
    /// back or a load replaces the lineup. Kept apart from `preloaded`, which a preload on hover
    /// overwrites while the engine still holds the join.
    lined: Option<TrackId>,
    /// When the user last skipped, for telling a burst of skips from one.
    skipped: Option<Instant>,
    /// No load goes out before this after a track failed, so a bad key cannot be hammered.
    blocked_until: Option<Instant>,
    /// Loads that failed since audio last played or the user last chose a track.
    failures: u8,
    /// The failure toast that offers another version, closed early when a later failure takes
    /// its place.
    failed_toast: Option<usize>,
    /// Loads the provider turned down for now since audio last played or the user last picked a
    /// track. It sets how long the next retry waits.
    throttles: u8,
    /// When the engine last reported a pause. It is wall-clock time so a suspend counts toward
    /// `STALE_PAUSE`, and a clock set back counts as stale.
    paused_at: Option<SystemTime>,
    refused: Option<Refusal>,
    /// Where the restored track resumes. Set until the engine has it ready or the user plays.
    resume_at: Option<Duration>,
    /// The seek the engine is carrying out while playing. One is in flight at a time: the clock
    /// waits at its target until the engine reports audio from there, and position reports
    /// from before it are ignored.
    seek_in_flight: Option<Duration>,
    /// The latest seek asked for while one was in flight. It goes out when that one lands, so
    /// a burst of seeks costs the engine two rather than one per click.
    seek_next: Option<Duration>,
    /// Position reports seen while a seek is in flight.
    stale_positions: u8,
    /// Where the last seek asked to go, until the engine reports where it landed.
    seek_target: Option<Duration>,
    intent: Intent,
    /// When the user last pressed play or pause, until the engine reports the state they asked
    /// for. Engines answer each press in order, so a quick pause and play gets a late `Paused`
    /// after the play, which must not overwrite `intent`.
    pressed: Option<Instant>,
    /// Whether the engine holds the restored track paused at `resume_at`, so play is instant.
    resume_ready: bool,
    /// The song an engine last reported playing. Only an outside song heard this way plays on, or
    /// stays paused, once the outside switch turns off; readiness says nothing of it.
    heard: Option<TrackId>,
    /// The queue occurrence of the track last taken up to play, which tells two plays of the
    /// same song apart by the sound rather than the queue's cursor: a skip refused before it
    /// loads leaves it as it was, and a queue edit never changes it.
    loaded: Option<String>,
    /// Whether the next `load_from` reloads the track already taken up, set by [`Self::reload`]
    /// and read once as that load begins, so a load it passes over to keeps its own occurrence.
    reloading: bool,
    /// Counts the plays taken up since launch, so lyrics can tell one hearing of a song from the
    /// next. Only [`Self::take_up_occurrence`] moves it, which a reload, a seek or a pause never
    /// reaches, and a preview put back returns it to the play the preview interrupted.
    plays: u64,
    /// Whether playback stopped on a stale session and continues once it reconnects.
    awaiting_reconnect: bool,
    /// The position last written to settings for resuming.
    stored: Duration,
    /// The account being asked about the songs of the restored queue.
    vetting: Option<Task<()>>,
    /// The account being asked about tracks a restored queue kept by id alone.
    looking_up: Option<Task<()>>,
    /// Tracks kept by id alone that the account did not answer for in this pass, left out of the
    /// lookups until the next sign-in or reconnect asks about them again.
    missed: HashSet<TrackId>,
    /// The missed track a pick asked about once more, so the answer, whatever it is, lets it
    /// play rather than ask again, until the next sign-in, reconnect or return of the network.
    asked_again: Option<TrackId>,
    /// Set when the network came back while a check or lookup of the restored queue was out,
    /// so it is asked again once, when that answers, rather than alongside it.
    recovered: bool,
    /// Set while the queue on show was restored before the account said which of its songs it
    /// may still play, so it is checked once the account is signed in and reachable.
    unvetted: bool,
    sleep: Option<Sleep>,
    sleep_task: Option<Task<()>>,
    /// The task still reading files, which the next batch waits for.
    pending_open: Option<Task<()>>,
    /// Disk reads can discover a replacement before the next library scan.
    opened_files: u64,
    /// The exact queue occurrence requested by the OS and the playback request it belongs to.
    deferred_open: Option<(String, u64)>,
    /// Set while the files of an open have not yet started anything, so the first readable
    /// batch of the burst plays even when it arrives as a tail.
    opening: bool,
    /// The device network, asked whether another device has playback to steer.
    devices: Option<WeakEntity<Devices>>,
    /// Whether the call being carried out is this app's own doing, which never steers.
    local: bool,
    seeks: SeekHistory,
    /// How many tracks played out to their end, which a listen-together session tells apart from the
    /// listener moving on.
    ends: u64,
    /// The tracks given up on after failing to load, which a listen together session tells
    /// apart from the listener moving on, so one member's failure never skips the song for
    /// everyone.
    given_up: GivenUp,
    /// How many times something was started or asked for, so work that gathers tracks for a
    /// while can tell whether the listener moved on before it finished.
    starts: u64,
    /// How many times a sleep timer ran out, which calls off such work too.
    sleeps: u64,
    /// Where the music of the track with this id starts after a section SponsorBlock skips from
    /// its opening. The previous button counts its restart window from there.
    lead_in: Option<(String, Duration)>,
    /// Cross-device playback state sync over [`music::features::PlaybackSync`].
    sync: sync::SyncState,
    /// Whether a listen together session drives playback, which keeps cross-device sync out.
    together: bool,
    /// Local files confirmed deleted while a session played, with the owner they were deleted
    /// for, so the queue put aside comes back without them.
    together_deleted: Vec<(together::Owner, Vec<TrackId>)>,
    /// Bumped on every sign-out so ambiguous deletion owners never carry across sessions.
    deletion_generation: u64,
    /// Owner carried across a sign-out whose queue retained local rows, cleared once the queue
    /// empties or another session signs in.
    retained_owner: Option<DeletionOwner>,
    /// Cached active deletion owner for methods that cannot read `Session` (such as `preload`).
    current_owner: DeletionOwner,
    /// Deleted local tracks awaiting on-disk replacement checks, counted per initiating owner.
    pending_deletions: PendingDeletions,
    /// Playback request and current occurrence when automatic advance had to wait for file checks.
    deferred_advance: Option<DeferredAdvance>,
    /// A selected file waiting for verification before the engine can load it.
    deferred_load: Option<TrackId>,
    /// The song previewed on its own, as the import review does, with what the listener had
    /// loaded put aside until it is over.
    preview: Option<Preview>,
}

impl EventEmitter<PlaybackEvent> for Playback {}

impl Playback {
    pub fn new(
        session: Entity<Session>,
        queue: Entity<Queue>,
        settings: Entity<AppSettings>,
        equalizer: &Entity<Equalizer>,
        database: storage::Database,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_app_quit(|this, _| {
            this.sync.stop_tasks();
            this.task = None;
            this.engine = None;
            std::future::ready(())
        })
        .detach();
        cx.subscribe(&session, |this, session, event, cx| match event {
            SessionEvent::SignedIn => {
                let (slug, account, reopened) = {
                    let session = session.read(cx);
                    (
                        session.playback_slug(),
                        session.saved_account(),
                        session.reopened(),
                    )
                };
                deletion_owner_on_sign_in(
                    &mut this.deletion_generation,
                    &mut this.retained_owner,
                    &mut this.current_owner,
                    &mut this.pending_deletions,
                    (slug, account),
                    reopened,
                );
                let Some(playback) = session.read(cx).playback() else {
                    if session.read(cx).local_only() {
                        this.adopt(cx);
                    }
                    this.clear_sync(cx);
                    return;
                };
                // an engine left from playing offline hands its track over where it stands
                match this.engine.is_some() && this.on_account() {
                    true => this.rebind(playback, cx),
                    false => this.start_engine(playback, cx),
                }
                this.adopt(cx);
                this.vet(cx);
                if this.usage.take().is_some() || this.measuring.take().is_some() {
                    this.measure(cx);
                }
                this.on_sync_session_change(cx);
            }
            SessionEvent::Reconnected => {
                let Some(playback) = session.read(cx).playback() else {
                    this.clear_sync(cx);
                    return;
                };
                this.rebind(playback, cx);
                this.vet(cx);
                this.on_sync_reconnected(cx);
            }
            SessionEvent::SignedOut => {
                let (slug, account) = {
                    let session = session.read(cx);
                    (session.playback_slug(), session.saved_account())
                };
                let retained_local = !this.queue.read(cx).is_empty();
                deletion_owner_on_sign_out(
                    &mut this.deletion_generation,
                    &mut this.retained_owner,
                    &mut this.current_owner,
                    &mut this.pending_deletions,
                    (slug, account),
                    retained_local,
                );
                this.teardown(cx);
            }
            // The online engine gives way to the one that plays downloads, picking the current
            // track up where it was. A provider with none stops streaming altogether.
            SessionEvent::WentOffline => {
                this.current_owner = this.deletion_owner(cx);
                this.stop_online.send_replace(());
                this.clear_sync(cx);
                match session.read(cx).playback() {
                    Some(playback) if !this.on_account() => this.start_engine(playback, cx),
                    Some(playback) => this.rebind(playback, cx),
                    None => this.teardown(cx),
                }
            }
            SessionEvent::LocalChanged => {
                if this.local_engine.is_none()
                    && let Some(playback) = session.read(cx).local_playback()
                {
                    this.start_local_engine(playback, cx);
                }
                this.refresh_local_metadata(cx);
            }
        })
        .detach();
        // An account out of reach still plays its downloads, through an engine the session builds
        // from the stored sign-in alone.
        cx.observe(&session, |this, session, cx| {
            let (sync, offline_playback) = {
                let session = session.read(cx);
                let sync = matches!(
                    session.state(),
                    SessionState::SignedIn(_) | SessionState::Offline(_)
                );
                let offline_playback = (this.engine.is_none()
                    && matches!(session.state(), SessionState::Offline(_)))
                .then(|| session.playback())
                .flatten();
                (sync, offline_playback)
            };
            if sync {
                // Restoring an offline account can bypass SignedIn.
                if this.retained_owner.take().is_some() {
                    this.pending_deletions
                        .prune_session_before(this.deletion_generation);
                }
                this.current_owner = this.deletion_owner(cx);
            }
            if let Some(playback) = offline_playback {
                this.start_engine(playback, cx);
                // the stored account's own queue, so what it kept can be played again offline
                this.adopt(cx);
            }
        })
        .detach();
        cx.observe(&queue, |this, _, cx| {
            if this.retained_owner.is_some() && this.queue.read(cx).is_empty() {
                let (slug, account) = {
                    let session = this.session.read(cx);
                    (session.playback_slug(), session.saved_account())
                };
                deletion_owner_on_queue_empty(
                    this.deletion_generation,
                    &mut this.retained_owner,
                    &mut this.current_owner,
                    &mut this.pending_deletions,
                    (slug, account),
                );
            }
            this.look_up_bare(cx);
            this.sync_station(cx);
            this.continue_station(cx);
            this.yield_autoplay(cx);
            this.suggest_similar(false, cx);
            this.reline(cx);
            if let Some(engine) = this.active_engine() {
                this.line_up(engine, cx);
            }
            this.on_sync_queue_changed(cx);
        })
        .detach();

        let level = settings.read(cx).volume();
        let normalisation = settings.read(cx).normalisation();
        let gapless = settings.read(cx).gapless();
        let transcode = settings.read(cx).transcode();
        let quality = settings.read(cx).quality();
        let keep_tracks = settings.read(cx).keep_tracks();
        let cache_gb = settings.read(cx).cache_gb();
        let vault = Arc::new(Vault::standard(crate::vault::bytes(cache_gb)));
        vault.share();
        vault.set_caching(keep_tracks);
        let unlock = cx.spawn({
            let vault = vault.clone();
            async move |this, cx| {
                crate::vault::unlock(vault, database, cx).await;
                this.update(cx, |this, cx| {
                    // Once the vault key settles, cached Musicat songs can play offline and any
                    // pending scoped storage measurement can read its account folders.
                    if !this.resume_ready && this.resume_at.is_some() {
                        this.prepare_resume(cx);
                    }
                    if this.measure_after_unlock || this.usage.is_some() || this.measuring.is_some()
                    {
                        this.measure(cx);
                    }
                    cx.notify();
                    cx.refresh_windows();
                })
                .ok();
            }
        });
        let (equalizer, meter) = (equalizer.read(cx).reader(), equalizer.read(cx).meter());
        let repeat = settings.read(cx).repeat();
        let radio = settings.read(cx).radio();
        let include_music_videos = settings.read(cx).include_music_videos();
        let outside_allowed = settings.read(cx).outside_search();
        let playback_sync = settings.read(cx).playback_sync();
        cx.observe(&settings, |this, settings, cx| {
            let include = settings.read(cx).include_music_videos();
            if this.include_music_videos != include {
                this.include_music_videos = include;
                if include {
                    this.allow_pending.send_replace(());
                    this.stop_online.send_replace(());
                } else {
                    this.queue.update(cx, |queue, cx| queue.filter_radio(cx));
                    this.reline(cx);
                    this.seeded = None;
                    this.continue_station(cx);
                    this.suggest_similar(false, cx);
                }
            }
            let allowed = settings.read(cx).outside_search();
            if allowed != this.outside_allowed {
                this.allow_outside(allowed, cx);
            }
            let sync_enabled = settings.read(cx).playback_sync();
            if sync_enabled != this.sync.enabled() {
                this.set_playback_sync_enabled(sync_enabled, cx);
            }
        })
        .detach();
        let playback_entity = cx.weak_entity();
        cx.defer(move |cx| {
            let Some((network, library, linked)) = cx.try_global::<Musicat>().map(|musicat| {
                (
                    musicat.network.clone(),
                    musicat.library.clone(),
                    musicat.linked.clone(),
                )
            }) else {
                return;
            };
            playback_entity
                .update(cx, |this, cx| {
                    this.watch_sync_network(&network, cx);
                    // a lookup the outage failed, or a check it held up, is asked again once
                    // the network is back, whether or not the session had to reconnect
                    cx.subscribe(&network, |this, _, _: &Reconnected, cx| this.vet(cx))
                        .detach();
                    cx.observe(&network, |this, _, cx| {
                        if Network::lost(cx) {
                            this.stop_online.send_replace(());
                        }
                    })
                    .detach();
                    this.watch_library(&library, cx);
                    this.watch_linked(&linked, cx);
                })
                .ok();
        });

        let current_owner = {
            let session = session.read(cx);
            DeletionOwner::from_parts(session.playback_slug(), session.saved_account(), 0)
        };
        let mut playback = Self {
            state: PlaybackState::Idle,
            position: Duration::ZERO,
            clock: LiveClock::new(),
            ticks: cx.new(|_| PositionTick),
            track: None,
            engine: None,
            local_engine: None,
            outside_engine: None,
            outside_allowed,
            session,
            queue,
            settings,
            level,
            mute: MuteMemory::default(),
            sliding: None,
            normalisation,
            gapless,
            transcode,
            quality,
            keep_tracks,
            cache_gb,
            vault,
            _unlock: unlock,
            resize: None,
            usage: None,
            measuring: None,
            measure_after_unlock: false,
            removing: None,
            equalizer,
            meter,
            analyzer: Analyzer::default(),
            signals: Signals::default(),
            repeat,
            radio,
            include_music_videos,
            stop_online: tokio::sync::watch::channel(()).0,
            allow_pending: tokio::sync::watch::channel(()).0,
            start_classification: None,
            start_retry: None,
            classification: None,
            similar_classification: None,
            autoplay_classification: None,
            seeded: None,
            topping: None,
            unanswered: 0,
            station_wait: None,
            task: None,
            local_task: None,
            outside_task: None,
            play_request: None,
            load: None,
            fetch: None,
            sought: None,
            collect_token: 0,
            saved_generation: 0,
            warm: None,
            enqueue: None,
            suggest: None,
            preloaded: None,
            lined: None,
            skipped: None,
            blocked_until: None,
            failures: 0,
            failed_toast: None,
            throttles: 0,
            paused_at: None,
            refused: None,
            resume_at: None,
            seek_in_flight: None,
            seek_next: None,
            stale_positions: 0,
            seek_target: None,
            intent: Intent::Pause,
            pressed: None,
            resume_ready: false,
            heard: None,
            loaded: None,
            reloading: false,
            plays: 0,
            awaiting_reconnect: false,
            stored: Duration::ZERO,
            vetting: None,
            looking_up: None,
            missed: HashSet::new(),
            asked_again: None,
            recovered: false,
            unvetted: false,
            sleep: None,
            sleep_task: None,
            pending_open: None,
            opened_files: 0,
            deferred_open: None,
            opening: false,
            devices: None,
            local: false,
            seeks: SeekHistory::default(),
            starts: 0,
            sleeps: 0,
            ends: 0,
            given_up: GivenUp::default(),
            lead_in: None,
            sync: sync::SyncState::new(playback_sync),
            together: false,
            together_deleted: Vec::new(),
            deletion_generation: 0,
            retained_owner: None,
            current_owner,
            pending_deletions: PendingDeletions::default(),
            deferred_advance: None,
            deferred_load: None,
            preview: None,
        };
        // Start the local engine at startup so files can play before the first scan.
        if let Some(factory) = playback.session.read(cx).local_playback() {
            playback.start_local_engine(factory, cx);
        }
        playback
    }

    /// Takes the device network, which tells whether another device has playback to steer.
    pub(crate) fn set_devices(&mut self, devices: WeakEntity<Devices>) {
        self.devices = Some(devices);
    }

    /// Runs `act` as this app's own doing, on the engine here even while another device has
    /// playback. What the device network asks of this app goes through it, which also keeps it
    /// from reading `Devices`, as that is being updated when such a request comes in.
    pub(crate) fn locally(
        &mut self,
        cx: &mut Context<Self>,
        act: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        self.local = true;
        act(self, cx);
        self.local = false;
    }

    /// The device network and the other device that has playback, when one does and a user action
    /// is to reach it instead of the engine here.
    fn steering(&self, cx: &App) -> Option<(Entity<Devices>, Elsewhere)> {
        if self.local {
            return None;
        }
        let devices = self.devices.as_ref()?.upgrade()?;
        let steered = devices.read(cx).steered()?;
        Some((devices, steered))
    }

    /// The other device that has playback, which is shown in place of this app's own track.
    pub fn steered(&self, cx: &App) -> Option<Elsewhere> {
        self.steering(cx).map(|(_, steered)| steered)
    }

    /// The active queue for every consumer, selected once from local or remote playback.
    pub fn shown_queue(&self, cx: &App) -> crate::QueueView {
        crate::QueueView::new(
            self.queue.clone(),
            self.steering(cx),
            matches!(self.state(), PlaybackState::Playing),
            cx,
        )
    }

    /// The track the player shows: the other device's while one is steered, else this app's own.
    pub fn shown_track(&self, cx: &App) -> Option<Track> {
        match self.steering(cx) {
            Some((devices, _)) => devices.read(cx).queue_tracks(crate::QueuePosition::Current),
            None => self.track.clone(),
        }
    }

    /// Whether [`Self::shown_track`] has a track, without copying it.
    /// How the shown track is listened to, the other device's while one is steered, without
    /// copying this app's own track out.
    pub fn shown_listen_mode(&self, cx: &App) -> ListenMode {
        match self.steering(cx) {
            Some((devices, _)) => ListenMode::of(
                devices
                    .read(cx)
                    .queue_tracks(crate::QueuePosition::Current)
                    .as_ref(),
            ),
            None => self.listen_mode(),
        }
    }

    pub fn has_shown_track(&self, cx: &App) -> bool {
        match self.steering(cx) {
            Some((devices, _)) => devices
                .read(cx)
                .has_queue_track(crate::QueuePosition::Current),
            None => self.track.is_some(),
        }
    }

    /// Who queued the shown track by hand, when the queue knows them by name. A track that plays
    /// on from an album or a playlist names nobody, even where the playlist credits whoever added
    /// it, so this also identifies who picked a song in a shared session.
    pub fn shown_adder(&self, cx: &App) -> Option<Arc<Contributor>> {
        let queued = match self.steering(cx) {
            Some((_, remote)) => remote
                .state
                .track
                .as_ref()
                .is_some_and(|track| track.queued),
            None => self.queue.read(cx).kind(QueuePosition::Current) == Some(QueueKind::Queued),
        };
        if !queued {
            return None;
        }
        self.shown_track(cx)?
            .meta
            .added_by
            .clone()
            .filter(|added| !added.name.is_empty() && added.name != added.id)
    }

    /// How far into the shown track playback is, and how long that track is.
    pub fn shown_time(&self, cx: &App) -> (Duration, Duration) {
        match self.steered(cx) {
            Some(remote) => {
                let duration = match remote.state.duration.is_zero() {
                    true => self
                        .shown_track(cx)
                        .map_or(Duration::ZERO, |track| track.duration),
                    false => remote.state.duration,
                };
                (remote.state.live_position(), duration)
            }
            None => (
                self.position,
                self.track
                    .as_ref()
                    .map_or(Duration::ZERO, |track| track.duration),
            ),
        }
    }

    /// How far into the shown track playback is right now: the other device's position while
    /// one is steered, else this app's live clock rather than its last report.
    pub fn shown_live_position(&self, cx: &App) -> Duration {
        match self.steered(cx) {
            Some(remote) => remote.state.live_position(),
            None => self.live_position(),
        }
    }

    /// Whether the shown track is playing: the other device's while one is steered, else
    /// whether this app's own is.
    pub fn shown_playing(&self, cx: &App) -> bool {
        match self.steered(cx) {
            Some(remote) => remote.state.playing,
            None => self.state == PlaybackState::Playing,
        }
    }

    /// The volume the controls show and change, on the other device while one is steered.
    pub fn shown_volume(&self, cx: &App) -> f32 {
        if let Some(slide) = &self.sliding {
            return slide.level;
        }
        self.steered(cx)
            .map_or(self.level, |steered| steered.device.volume)
    }

    /// Sends the command `make` builds to the other device that has playback, if one does, and
    /// says whether it did. A caller that got `true` leaves its own engine and queue alone.
    fn steer(&self, make: impl FnOnce(&Elsewhere) -> Command, cx: &App) -> bool {
        let Some((devices, steered)) = self.steering(cx) else {
            return false;
        };
        devices.read(cx).control(&steered.device.id, make(&steered));
        true
    }

    /// Has `Devices` carry out `act` on the other device that has playback, if one does, and says
    /// whether it did. The device shows the outcome at once rather than once it reports it.
    fn steer_shown(
        &self,
        act: impl FnOnce(&mut Devices, &Elsewhere, &mut Context<Devices>),
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((devices, steered)) = self.steering(cx) else {
            return false;
        };
        devices.update(cx, |devices, cx| act(devices, &steered, cx));
        cx.notify();
        true
    }

    /// Plays or pauses the other device that has playback, if one does, and says whether it did.
    /// The device shows the new state at once rather than once it reports it.
    fn steer_playing(&self, playing: bool, cx: &mut Context<Self>) -> bool {
        let Some((devices, steered)) = self.steering(cx) else {
            return false;
        };
        devices.update(cx, |devices, cx| {
            devices.set_playing(&steered.device.id, playing, cx)
        });
        cx.notify();
        true
    }

    /// Has the other device that has playback start the track at `index` of `tracks`, from the
    /// collection `origin` names, and says whether it did. A local file has no place there and
    /// plays here. The tracks after it go along for a device that cannot read the collection
    /// itself, such as a cast screen. While the queue shuffles, every other track goes in a
    /// shuffled order, since a shuffled start may pick any track to begin with.
    fn hand_over(
        &self,
        tracks: &[Track],
        index: usize,
        origin: Option<&Origin>,
        tail: Option<&[connect::QueuedTrack]>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(id) = tracks
            .get(index)
            .and_then(|track| track.provider_id())
            .map(str::to_owned)
        else {
            return false;
        };
        let shuffled = tail.is_none() && self.queue.read(cx).shuffle();
        let mut upcoming: Vec<_> = tracks
            .iter()
            .enumerate()
            .filter(|(at, _)| *at > index || shuffled && *at != index)
            .filter_map(|(_, track)| track.provider_id())
            .map(|id| connect::QueuedTrack::new(id.to_owned(), false))
            .collect();
        // a device that plays these as given would otherwise play them in order while this app
        // shuffles
        if shuffled {
            fastrand::shuffle(&mut upcoming);
        }
        if let Some(tail) = tail
            && !preserve_cast_queue(&mut upcoming, tail)
        {
            return false;
        }
        let context = origin.and_then(|origin| match origin.whence {
            Whence::Radio => Some(connect::Collection::Radio(origin.id.to_string())),
            Whence::CollectionRadio(seed) => Some(connect::Collection::CollectionRadio(
                seed,
                origin.id.to_string(),
            )),
            _ => collection_of(origin),
        });
        // Without a collection the receiver has no other way to recover the rows
        // before the opener. Shuffle already put every other song in the tail.
        let previous = match context.is_none() && !shuffled && tail.is_none() {
            true => handed_history(&tracks[..index]),
            false => Vec::new(),
        };
        self.start_elsewhere(
            connect::Snapshot {
                context,
                previous,
                track: Some(connect::QueuedTrack::new(id, false)),
                upcoming,
                playing: true,
                ..Default::default()
            },
            tracks,
            cx,
        )
    }

    /// Sends one start to the active device, if another one has playback. `tracks` are the songs
    /// it names, which the active device shows before it reports them.
    fn start_elsewhere(
        &self,
        state: connect::Snapshot,
        tracks: &[Track],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(devices) = self
            .devices
            .as_ref()
            .and_then(|devices| devices.upgrade())
            .filter(|_| !self.local)
        else {
            return false;
        };
        let Some(remote) = devices.read(cx).steered() else {
            return false;
        };
        let start = connect::Start {
            state: Arc::new(state),
            restart: true,
            ..Default::default()
        };
        devices.update(cx, |devices, cx| {
            devices.start_device(&remote.device.id, start, tracks, cx)
        });
        cx.notify();
        true
    }

    /// The album or playlist the current track plays inside while the queue follows its own
    /// order. A shuffled queue or a track queued on its own plays outside it.
    fn collection_for(&self, id: &TrackId, cx: &App) -> Option<connect::Collection> {
        let queue = self.queue.read(cx);
        let current = queue.current()?.id.as_ref() == Some(id);
        if !current || queue.shuffle() || queue.place().is_none() {
            return None;
        }
        collection_of(queue.origin()?).filter(|collection| {
            matches!(
                collection,
                connect::Collection::Album(_) | connect::Collection::Playlist(_)
            )
        })
    }

    /// Plays a track the user picked, from its start.
    pub fn play(&mut self, track: &Track, cx: &mut Context<Self>) {
        self.load_after(track, Start::Pick, cx);
    }

    /// Plays `track` alone from `at`, as pressing a moment of a song that is not the one playing
    /// asks, such as a point of its waveform or a time its description names. A device this one
    /// steers and a listen-together session start it the usual way from its start, since only
    /// this device's own engine takes a starting point.
    pub fn start_from(&mut self, track: Track, at: Duration, cx: &mut Context<Self>) {
        if !track.playable {
            return self.unavailable(Some(&track), cx);
        }
        if self.together || at.is_zero() || self.steering(cx).is_some() {
            return self.start(vec![track], 0, None, cx);
        }
        self.start_at(vec![track], 0, None, at, None, cx);
    }

    /// Plays `track` on its own from its start as a preview, as the import review offers its
    /// songs. The queue stays as it is, and what was loaded is put aside with its place and
    /// whether it played, to come back when [`Self::stop_preview`] is called or the preview ends.
    /// A preview replacing another keeps what the first put aside. Nothing of a preview counts
    /// as a listen: history, scrobbling, Discord, the other devices, cross-device sync and the
    /// saved session never hear of it. A song that cannot be played is turned down with the
    /// toast a picked song gets, and whatever was playing carries on. Nothing is previewed while
    /// a listen together session drives playback, since everything played here is the room's.
    pub fn preview(&mut self, track: &Track, cx: &mut Context<Self>) {
        let Some(id) = track.id.clone() else {
            return;
        };
        if self.together {
            log::info!("playback: no preview while a listen together session plays here");
            return;
        }
        if self.previewing() == Some(&id) {
            return;
        }
        if let Err(rejection) = self.check_load(track, cx) {
            return self.reject_start_load(track, rejection, cx);
        }
        if Lane::of(&id) == Lane::Outside && !self.ensure_outside(&id, cx) {
            return Self::toast_outside_rejected(track, "toast-track-unplayable", cx);
        }
        let earlier = self.preview.take();
        let replacing = earlier.is_some();
        let preview = Preview::begin(earlier, id.clone(), || self.holding());
        self.preview = Some(preview);
        // the listener's own track is not being heard, so nothing reports it meanwhile
        self.on_sync_stopped();
        let loaded = self.load_track(track, Duration::ZERO, Start::Pick, cx);
        let current = self.track.as_ref().and_then(|track| track.id.as_ref());
        if !loaded && current != Some(&id) {
            // the listener's own track was never stopped, unless an earlier preview stands in it
            match replacing {
                true => self.end_preview(End::Failed, cx),
                false => self.preview = None,
            }
        }
    }

    /// Ends the preview, if one plays, and puts back what it put aside: the same track at the
    /// same place, playing again if it was playing and paused otherwise, or nothing if nothing
    /// was loaded. Putting it back counts as no new play. The import review calls this when the
    /// listener stops a preview and when the review goes away.
    pub fn stop_preview(&mut self, cx: &mut Context<Self>) {
        self.end_preview(End::Stopped, cx);
    }

    /// The song being previewed, while one is, so a preview button can show that it plays.
    pub fn previewing(&self) -> Option<&TrackId> {
        self.preview.as_ref().map(|preview| &preview.id)
    }

    /// Ends the preview, if one plays, as another device takes playback over: what it put aside
    /// comes back paused, so nothing starts here.
    pub(crate) fn release_preview(&mut self, cx: &mut Context<Self>) {
        self.end_preview(End::Halted, cx);
    }

    /// What is loaded now, to put back after a preview.
    fn holding(&self) -> Held {
        match self.track.clone() {
            None => Held::Nothing,
            Some(track) => Held::Track {
                at: self.live_position(),
                playing: self.wants_playing(),
                track: Box::new(track),
                taken: Taken {
                    occurrence: self.loaded.clone(),
                    play: self.plays,
                },
            },
        }
    }

    /// Ends the preview, if one plays, for `end`, and puts back what it put aside as that end
    /// asks.
    fn end_preview(&mut self, end: End, cx: &mut Context<Self>) {
        let Some(preview) = self.preview.take() else {
            return;
        };
        match preview.finish(end) {
            PutBack::Leave => return,
            PutBack::Empty => {
                self.halt();
                self.track = None;
                self.state = PlaybackState::Idle;
                self.position = Duration::ZERO;
                self.clock.reset(Duration::ZERO, false);
                self.intent = Intent::Pause;
                self.pressed = None;
                self.resume_at = None;
                self.resume_ready = false;
                self.seek_in_flight = None;
                self.seek_next = None;
                self.seek_target = None;
            }
            PutBack::Track {
                track,
                at,
                resume,
                taken,
            } => self.put_back(*track, at, resume, taken, cx),
        }
        cx.notify();
    }

    /// Loads `track` again at `at` after a preview, held paused the way a restored session is,
    /// and plays it on when `resume` says so. The play it was is carried on, never begun again:
    /// it plays as the occurrence and play number it was `taken` up as, which the preview's own
    /// load replaced. A track that cannot be held stays paused there until play loads it, as
    /// does an outside song while outside playback is off, which resuming would only pass over.
    fn put_back(
        &mut self,
        track: Track,
        at: Duration,
        resume: bool,
        taken: Taken,
        cx: &mut Context<Self>,
    ) {
        let resume = resume
            && track
                .id
                .as_ref()
                .is_none_or(|id| may_request(id, self.outside_allowed));
        self.halt();
        self.loaded = taken.occurrence;
        self.plays = taken.play;
        self.track = Some(track);
        self.intent = Intent::Pause;
        self.pressed = None;
        self.state = PlaybackState::Paused;
        self.paused_at = None;
        self.position = at;
        self.clock.reset(at, false);
        self.resume_at = Some(at);
        self.resume_ready = false;
        self.seek_in_flight = None;
        self.seek_next = None;
        self.seek_target = None;
        self.prepare_resume(cx);
        if resume {
            // the track was playing here, so it plays on here whichever device is steered
            self.locally(cx, |this, cx| this.resume(cx));
        }
    }

    /// Handles what the engine says of the previewed song once it is over or cannot play: the
    /// listener hears why, the way any failed song says so, and their own track comes back.
    /// Returns whether `event` was such a word.
    fn preview_event(&mut self, event: &BackendEvent, cx: &mut Context<Self>) -> bool {
        if self.preview.is_none() {
            return false;
        }
        let provider = || {
            self.session
                .read(cx)
                .provider_name()
                .unwrap_or("this provider")
                .to_owned()
        };
        let end = match event {
            BackendEvent::Ended { .. } => End::Ended,
            BackendEvent::Unavailable { timed_out, .. } => {
                if let Some(track) = self.track.as_ref() {
                    let key = match timed_out {
                        true => "toast-track-timed-out",
                        false => "toast-track-unplayable",
                    };
                    log::warn!("playback: the previewed song failed to load");
                    let toast = Toast::new(Outcome::Failed, key)
                        .name(track.name.clone())
                        .target(song_target(track));
                    Toasts::post(toast, cx);
                }
                End::Failed
            }
            BackendEvent::Throttled { .. } => {
                Toasts::about(Outcome::Failed, "toast-throttled", provider(), cx);
                End::Failed
            }
            BackendEvent::Blocked => {
                Toasts::about(Outcome::Failed, "toast-network-blocked", provider(), cx);
                End::Failed
            }
            // the account turned playback down, so the held track comes back paused, and play
            // finds the refusal as it would have
            BackendEvent::Gated => {
                self.refused = Some(Refusal::SignIn);
                self.toast_refusal(Refusal::SignIn, cx);
                End::Halted
            }
            BackendEvent::Unsubscribed { upgrade } => {
                self.refused = Some(Refusal::Plan(upgrade));
                self.toast_refusal(Refusal::Plan(upgrade), cx);
                End::Halted
            }
            _ => return false,
        };
        self.play_request = None;
        self.end_preview(end, cx);
        true
    }

    /// Ends the preview of `track`, if one is under way, because it cannot be loaded or played:
    /// the listener hears why under the song's name with the Fluent `key`, and their own track
    /// comes back before anything of normal playback changes. Returns whether a preview ended.
    fn fail_preview(&mut self, track: &Track, key: &'static str, cx: &mut Context<Self>) -> bool {
        if self.preview.is_none() {
            return false;
        }
        log::warn!("playback: the previewed song cannot play ({key})");
        let toast = Toast::new(Outcome::Failed, key)
            .name(track.name.clone())
            .target(song_target(track));
        Toasts::post(toast, cx);
        self.play_request = None;
        self.end_preview(End::Failed, cx);
        true
    }

    /// The engine a track id belongs to: local files have their own, and so do the songs of an
    /// outside service, whose engine takes only that service's songs.
    fn engine_for(&self, id: &TrackId) -> Option<&dyn Player> {
        match Lane::of(id) {
            Lane::Account => self.engine.as_deref(),
            Lane::Local => self.local_engine.as_deref(),
            Lane::Outside => self
                .outside_engine
                .as_ref()
                .filter(|engine| id.service() == Some(engine.service.as_str()))
                .map(|engine| &*engine.player),
        }
    }

    /// The engine of `lane`, whichever songs it plays.
    fn engine_of(&self, lane: Lane) -> Option<&dyn Player> {
        match lane {
            Lane::Account => self.engine.as_deref(),
            Lane::Local => self.local_engine.as_deref(),
            Lane::Outside => self.outside_engine.as_ref().map(|engine| &*engine.player),
        }
    }

    /// The lane of the track loaded now, `None` with nothing loaded.
    fn lane(&self) -> Option<Lane> {
        Some(Lane::of(self.track.as_ref()?.id.as_ref()?))
    }

    /// Whether what is loaded, if anything, is the signed-in account's to play.
    fn on_account(&self) -> bool {
        self.lane().is_none_or(|lane| lane == Lane::Account)
    }

    /// Builds the guest engine of the service of the outside song `id`, unless one for that
    /// service is running, and says whether one is. An engine of another service gives way.
    fn ensure_outside(&mut self, id: &TrackId, cx: &mut Context<Self>) -> bool {
        let Some(service) = id.service() else {
            return false;
        };
        if self
            .outside_engine
            .as_ref()
            .is_some_and(|engine| engine.service == service)
        {
            return true;
        }
        let Some(playback) = self.session.read(cx).outside_playback(service) else {
            return false;
        };
        self.outside_task = None;
        retire(self.outside_engine.take().map(|engine| engine.player));
        let (player, events) = playback.start(self.config());
        log::info!("playback: starting the {service} guest engine");
        self.listen(events, Lane::Outside, cx);
        self.outside_engine = Some(OutsideEngine {
            service: service.to_owned(),
            player,
        });
        true
    }

    /// Follows the setting that lets songs of outside services be asked for. Turned off, nothing
    /// new reaches the service: whatever the guest engine fetched or is fetching ahead is
    /// dropped, and so is a fetch of the current outside song. Never heard, that song is passed
    /// over. Heard, it stays paused where it stood, unless it is a preview, which ends and gives
    /// the listener's own track back. A song already heard and fetched plays on, or
    /// stays paused, until it ends or the listener moves on.
    fn allow_outside(&mut self, allowed: bool, cx: &mut Context<Self>) {
        self.outside_allowed = allowed;
        if allowed {
            return cx.notify();
        }
        if self
            .preloaded
            .as_ref()
            .is_some_and(|held| held.id.is_outside())
        {
            self.preloaded = None;
        }
        let outside = self.lane() == Some(Lane::Outside);
        let current = self.track.as_ref().and_then(|track| track.id.as_ref());
        let cut = switched_off(
            outside,
            self.state == PlaybackState::Loading || self.resume_ready,
            current.is_some() && self.heard.as_ref() == current,
        );
        if let Some(engine) = self.engine_of(Lane::Outside) {
            match cut {
                SwitchedOff::PassOver | SwitchedOff::Hold | SwitchedOff::Stop => engine.stop(),
                SwitchedOff::Unfetch => engine.unfetch(),
            }
        }
        match (cut, self.track.clone()) {
            (SwitchedOff::PassOver, Some(track)) => {
                self.play_request = None;
                self.load = None;
                self.resume_ready = false;
                self.pass_over(&track, "toast-track-outside-off", Start::Pick, cx);
            }
            // The engine goes with its listener, as on an output rebuild, so an event it queued
            // for the fetch just stopped, such as a `Loading`, never lands on the held song.
            // Play loads it afresh through the switch, which turns that down with a toast.
            (SwitchedOff::Hold, Some(track)) => {
                self.play_request = None;
                self.load = None;
                self.outside_task = None;
                retire(self.outside_engine.take().map(|engine| engine.player));
                // a preview is never held: it ends, and the listener's own track comes back
                if self.fail_preview(&track, "toast-track-outside-off", cx) {
                    return;
                }
                let at = self.live_position();
                self.hold(at, cx);
            }
            _ => cx.notify(),
        }
    }

    /// Whether what is loaded plays on this device alone, as a file, a station or an outside
    /// song does, none of which the account's other apps know of.
    pub(crate) fn plays_here_only(&self) -> bool {
        self.lane().is_some_and(|lane| lane != Lane::Account)
    }

    fn active_engine(&self) -> Option<&dyn Player> {
        self.engine_for(self.track.as_ref()?.id.as_ref()?)
    }

    /// The spectrum of the music on its way into the equalizer, on every output.
    pub fn analyzer(&self) -> &Analyzer {
        &self.analyzer
    }

    /// The playing engine's spectrum, set to hear the track before or after the volume as the
    /// visualizer setting asks. Unavailable while another device has playback.
    pub fn spectrum(&self, cx: &App) -> Option<Spectrum> {
        if self.steered(cx).is_some() {
            return None;
        }
        let spectrum = self.active_engine()?.spectrum()?;
        spectrum.set_absolute(self.settings.read(cx).visualizer_absolute());
        Some(spectrum)
    }

    /// For the signal path, `None` while no engine is up for the track loaded now. Otherwise
    /// what its engine reported about the track's sound, `None` inside until it opened it.
    pub fn track_signal(&self) -> Option<Option<&TrackSignal>> {
        let id = self.track.as_ref()?.id.as_ref()?;
        self.engine_for(id)?;
        Some(self.signals.of(id))
    }

    /// Cancels a load still waiting and stops the engine of the current track, for a track that
    /// is let go without another taking its place.
    fn halt(&mut self) {
        self.play_request = None;
        self.load = None;
        if let Some(engine) = self.active_engine() {
            engine.stop();
        }
    }

    /// Pauses the engines the new track does not belong to, so no two ever sound at once. A
    /// station that played there is stopped, or its broadcast would keep downloading, and so is
    /// an outside song, so its service is asked for nothing more while it is not heard.
    fn silence_other(&self, id: &TrackId) {
        let lane = Lane::of(id);
        for other in [Lane::Account, Lane::Local, Lane::Outside] {
            if other == lane {
                continue;
            }
            let Some(engine) = self.engine_of(other) else {
                continue;
            };
            match other != Lane::Outside && self.listen_mode().holds_place() {
                true => engine.pause(),
                false => engine.stop(),
            }
        }
    }

    /// Fetches a track ahead, as when the pointer rests on its row, so playing it starts at
    /// once. Asked once per track; the current track is never preloaded.
    pub fn preload(&mut self, track: &Track) {
        if self.is_track_pending(track) {
            return;
        }
        self.preload_internal(track, false);
    }

    fn preload_internal(&mut self, track: &Track, segue: bool) {
        if !ListenMode::of(Some(track)).fetches_ahead() {
            return;
        }
        let Some(id) = track.id.as_ref() else {
            return;
        };
        // a preload asks the service for the song, which the listener may have turned off
        if !may_request(id, self.outside_allowed) {
            return;
        }
        if self.engine_for(id).is_none() {
            return;
        }
        if !track.playable || self.track.as_ref().and_then(|track| track.id.as_ref()) == Some(id) {
            return;
        }
        // A gapless join only ever happens inside one engine. Lining a track up in the engine
        // the current track does not play through would join it to whatever that engine last
        // held, and the load that follows would resume that track instead of this one.
        let segue = segue && Some(Lane::of(id)) == self.lane();
        if self
            .preloaded
            .as_ref()
            .is_some_and(|held| held.id == *id && (held.segue || !segue))
        {
            return;
        }
        self.preloaded = Some(Preloaded {
            id: id.clone(),
            segue,
        });
        let Some(engine) = self.engine_for(id) else {
            return;
        };
        match engine.preload(id, segue) {
            Ok(()) if segue => self.lined = Some(id.clone()),
            Ok(()) => {}
            Err(error) => {
                self.preloaded = None;
                log::warn!(
                    "playback: cannot preload a track: {}",
                    music::trouble::log_category(&error)
                );
            }
        }
    }

    fn load_after(&mut self, track: &Track, start: Start, cx: &mut Context<Self>) {
        self.load_from(track, Duration::ZERO, start, cx);
    }

    /// Validates every synchronous load gate for `track` without starting an engine or mutating
    /// playback state.
    fn check_load(&self, track: &Track, cx: &App) -> std::result::Result<TrackId, LoadRejection> {
        check_load_gate(
            track,
            self.refused,
            self.outside_allowed,
            |id| self.reason(id, cx),
            |id| self.has_engine_for(id, cx),
        )
    }

    /// Whether an engine is running or can be started synchronously for `id`.
    fn has_engine_for(&self, id: &TrackId, cx: &App) -> bool {
        match Lane::of(id) {
            Lane::Account => self.engine.is_some(),
            Lane::Local => self.local_engine.is_some(),
            Lane::Outside => id.service().is_some_and(|service| {
                self.outside_engine
                    .as_ref()
                    .is_some_and(|engine| engine.service == service)
                    || self.session.read(cx).outside_playback(service).is_some()
            }),
        }
    }

    /// Handles a synchronous load gate failure after the queue has already moved to `track`.
    fn handle_load_rejection(
        &mut self,
        track: &Track,
        rejection: LoadRejection,
        start: Start,
        cx: &mut Context<Self>,
    ) {
        // a preview turned down says why as a pick turned down would, and the listener's own
        // track comes back before anything of the queue's playback is touched
        if self.preview.is_some() {
            self.reject_start_load(track, rejection, cx);
            return self.end_preview(End::Failed, cx);
        }
        match rejection {
            LoadRejection::NoId => self.failed(format!("{} has no track id", track.name), cx),
            LoadRejection::Refused(refusal) => self.apply_refusal(refusal, cx),
            LoadRejection::Unavailable => self.unavailable(Some(track), cx),
            LoadRejection::Unreachable(reason) => Self::unreachable(reason, start, cx),
            LoadRejection::OutsideDisabled => {
                self.halt();
                self.pass_over(track, "toast-track-outside-off", start, cx);
            }
            LoadRejection::OutsideUnavailable => {
                self.halt();
                self.pass_over(track, "toast-track-unplayable", start, cx);
            }
            LoadRejection::NoEngine => {}
        }
    }

    /// Validates `track` against every synchronous load gate before changing shuffle, queue or
    /// current playback.
    fn accepts_transfer(&mut self, track: &Track, cx: &mut Context<Self>) -> bool {
        if self.is_track_pending(track) {
            return false;
        }
        if let Err(reason) = self.check_load(track, cx) {
            self.reject_start_load(track, reason, cx);
            return false;
        }
        true
    }

    /// Reports a synchronous load gate rejection before mutating the queue or interrupting
    /// active playback.
    fn reject_start_load(
        &mut self,
        track: &Track,
        rejection: LoadRejection,
        cx: &mut Context<Self>,
    ) {
        match rejection {
            LoadRejection::NoId => {
                let problem = format!("{} has no track id", track.name);
                match self.has_active_playback() {
                    true => log::error!("playback: {problem}"),
                    false => self.failed(problem, cx),
                }
            }
            LoadRejection::Refused(refusal) => match self.has_active_playback() {
                true => self.toast_refusal(refusal, cx),
                false => self.apply_refusal(refusal, cx),
            },
            LoadRejection::Unavailable => self.unavailable(Some(track), cx),
            LoadRejection::Unreachable(reason) => Self::unreachable(reason, Start::Pick, cx),
            LoadRejection::OutsideDisabled => {
                Self::toast_outside_rejected(track, "toast-track-outside-off", cx);
            }
            LoadRejection::OutsideUnavailable => {
                Self::toast_outside_rejected(track, "toast-track-unplayable", cx);
            }
            LoadRejection::NoEngine => {}
        }
    }

    fn toast_outside_rejected(track: &Track, key: &'static str, cx: &mut App) {
        log::warn!("playback: passing over a track ({key})");
        let toast = Toast::new(Outcome::Failed, key)
            .name(track.name.clone())
            .target(song_target(track));
        Toasts::post(toast, cx);
    }

    /// Loads a track to play from `at`, after the debounce `start` asks for. Whatever a preview
    /// put aside is let go, since what loads now is the listener's choice, once that choice
    /// passes the load's gates: one turned down ends the preview as failed instead, which gives
    /// the listener's own track back. Returns whether a load was scheduled.
    fn load_from(
        &mut self,
        track: &Track,
        at: Duration,
        start: Start,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.check_load(track, cx).is_ok() {
            self.end_preview(End::Overridden, cx);
        }
        self.load_track(track, at, start, cx)
    }

    /// Loads a track to play from `at`, after the debounce `start` asks for. The state reads
    /// Loading from here until the engine reports audio; a refusal or an unplayable track fails
    /// without reaching the engine. A preview under way is kept. Returns whether a load was
    /// scheduled.
    fn load_track(
        &mut self,
        track: &Track,
        at: Duration,
        start: Start,
        cx: &mut Context<Self>,
    ) -> bool {
        let reloading = std::mem::take(&mut self.reloading);
        let id = match self.check_load(track, cx) {
            Ok(id) => id,
            Err(rejection) => {
                self.handle_load_rejection(track, rejection, start, cx);
                return false;
            }
        };
        // a station is heard where its broadcast is now, wherever a resume or a session says
        let at = match ListenMode::of(Some(track)).holds_place() {
            true => at,
            false => Duration::ZERO,
        };
        let lane = Lane::of(&id);
        if self.is_track_pending(track) {
            if self.track.as_ref().and_then(|current| current.id.as_ref()) == Some(&id) {
                self.load = None;
                self.wait_for_file(id, at, cx);
            }
            return false;
        }
        // a track a restored queue kept by id alone is looked up before an engine gets it; one
        // the last lookup missed is asked about once more when it is picked, unless the network
        // is down, when it plays as it was saved and is asked about once the network is back
        if self.missed.contains(&id) && self.asked_again.as_ref() != Some(&id) && !Network::lost(cx)
        {
            self.missed.remove(&id);
            self.asked_again = self.awaits_details(track, cx).then(|| id.clone());
            if self.asked_again.is_none() {
                self.missed.insert(id.clone());
            }
        }
        if self.awaits_details(track, cx) {
            // what played before stops, so the one picked is the one paused or played
            self.halt();
            if !reloading {
                self.take_up_occurrence(track, cx);
            }
            self.track = Some(track.clone());
            self.load = None;
            // the load was asked to play, so the answer plays it whatever played before
            self.hold(at, cx);
            self.intent = Intent::Play;
            self.deferred_load = Some(id);
            self.look_up_bare(cx);
            return false;
        }
        if lane == Lane::Outside && !self.ensure_outside(&id, cx) {
            self.halt();
            self.pass_over(track, "toast-track-unplayable", start, cx);
            return false;
        }
        if self.engine_for(&id).is_none() {
            return false;
        }
        self.silence_other(&id);
        if !matches!(start, Start::Segue | Start::Retry) {
            self.failures = 0;
        }
        if start == Start::Pick {
            self.throttles = 0;
        }

        self.deferred_load = None;
        self.deferred_advance = None;
        self.deferred_open = None;
        self.play_request = None;
        if !reloading {
            self.take_up_occurrence(track, cx);
        }
        self.track = Some(track.clone());
        self.signals.arrive(&id, Arrival::Loaded(start));
        self.state = PlaybackState::Loading;
        self.position = at;
        self.clock.reset(at, false);
        self.preloaded = None;
        self.lined = None;
        self.resume_at = None;
        self.seek_in_flight = None;
        self.seek_next = None;
        self.seek_target = None;
        self.intent = Intent::Play;
        self.resume_ready = false;
        cx.notify();

        let wait = self
            .blocked_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
            .unwrap_or_default()
            .max(start.debounce());

        let track = track.clone();
        self.load = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                // the switch may have turned off while the load waited, so it is asked again here
                if !may_request(&id, this.outside_allowed) {
                    return this.pass_over(&track, "toast-track-outside-off", start, cx);
                }
                // Scrubs made during the debounce belong to this load. The previous
                // decoder can still own the engine until the load is dispatched.
                let (at, seamless) = load_position(at, this.seek_target, start);
                if this.is_track_pending(&track) {
                    return this.wait_for_file(id, at, cx);
                }
                if !this.intent.sounds() {
                    this.seek_target = None;
                    return this.hold(at, cx);
                }
                let Some(engine) = this.engine_for(&id) else {
                    // nothing can play a preview whose engine went while it waited
                    this.fail_preview(&track, "toast-track-unplayable", cx);
                    return;
                };
                // a preview plays alone, so nothing of the queue is lined up behind it
                match this.preview.is_some() {
                    true => {
                        engine.lineup(Vec::new());
                        engine.within(None);
                    }
                    false => {
                        this.line_up(engine, cx);
                        engine.within(this.collection_for(&id, cx).as_ref());
                    }
                }
                match engine.load(&id, at, seamless) {
                    Ok(request) => this.play_request = Some(request),
                    // no request was taken, so no later event ends the preview
                    Err(error) if this.preview.is_some() => {
                        log::warn!("playback: cannot load the previewed song: {error:#}");
                        this.fail_preview(&track, "toast-track-unplayable", cx);
                    }
                    Err(error) => {
                        // counted as given up on, as a failure the engine reports later is, so a
                        // listen together session holds for the song rather than follow it
                        this.give_up(Some(id.clone()));
                        // nothing will say it loads the track, so a report it arrived with
                        // would stand for a decoder no engine plays it through
                        this.signals.forget(|known| *known == id);
                        let reason = crate::blamed(&error, cx);
                        this.failed(reason, cx);
                    }
                }
            })
            .ok();
        }));
        true
    }

    /// Replaces the queue with `tracks` and plays the one at `index` if it is playable.
    pub fn start(
        &mut self,
        tracks: Vec<Track>,
        index: usize,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) {
        if let Some(track) = tracks.get(index).filter(|track| !track.playable) {
            return self.unavailable(Some(track), cx);
        }
        if tracks
            .get(index)
            .is_some_and(|track| self.is_track_pending(track))
        {
            return;
        }
        self.begin(tracks, index, origin, false, cx);
    }

    /// Replaces the queue with `tracks` and plays the one at `index` here from `at`, as another
    /// device handed it over. A seek after `start` would be lost while the track loads. A start
    /// refused by any synchronous load gate is rejected before changing shuffle or replacing the
    /// local queue, returning whether a load was scheduled.
    pub(crate) fn start_at(
        &mut self,
        tracks: Vec<Track>,
        index: usize,
        origin: Option<Origin>,
        at: Duration,
        shuffle: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !tracks
            .get(index)
            .is_some_and(|track| self.accepts_transfer(track, cx))
        {
            return false;
        }
        if let Some(shuffle) = shuffle {
            self.queue
                .update(cx, |queue, cx| queue.set_shuffle(shuffle, cx));
        }
        // like any start, this one outdates what earlier starts still have on their way
        self.start_classification = None;
        self.starts += 1;
        self.fetch = None;
        self.sought = None;
        let Some(track) = self
            .queue
            .update(cx, |queue, cx| queue.start(tracks, index, origin, cx))
        else {
            return false;
        };
        self.leave_station(cx);
        self.load_from(&track, at, Start::Pick, cx)
    }

    /// Replaces the queue with `tracks` and plays the first playable one, or a random one when
    /// shuffle is on.
    pub fn start_any(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.pick_opener(&tracks, false, cx) {
            self.start(tracks, index, origin, cx);
        }
    }

    /// Turn shuffle on and start the tracks from a random playable one.
    pub fn shuffle_any(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.pick_opener(&tracks, true, cx) {
            self.begin(tracks, index, origin, true, cx);
        }
    }

    /// Unlike preloading, an explicit play request explains why nothing can start.
    /// Prefer the offline reason for a song that would normally play.
    fn pick_opener(
        &mut self,
        tracks: &[Track],
        force_shuffle: bool,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let shuffle = force_shuffle || self.queue.read(cx).shuffle();
        if let Some(index) =
            collection_opener(tracks, shuffle, |track| self.unreachable_reason(track, cx))
        {
            return Some(index);
        }
        let track = match tracks {
            [only] => Some(only),
            _ => None,
        };
        self.unavailable(track, cx);
        None
    }

    /// Plays `seed` now and fills the queue behind it with its radio once that arrives.
    pub fn play_radio(&mut self, seed: &Track, cx: &mut Context<Self>) {
        if !seed.playable {
            return self.unavailable(Some(seed), cx);
        }
        if self.is_track_pending(seed) {
            return;
        }
        let Some(id) = seed.id.clone() else {
            return self.failed(format!("{} has no track id", seed.name), cx);
        };
        // a station has no radio of songs like it, so it plays on its own
        if ListenMode::of(Some(seed)).live() {
            return self.start(vec![seed.clone()], 0, None, cx);
        }

        let Some(shelf) = self.session.read(cx).catalog_shelf(&id) else {
            return self.start(vec![seed.clone()], 0, None, cx);
        };
        let origin = Origin::radio(&id).named(seed.name.clone());
        if self.client_for(shelf, cx).is_none() {
            return;
        }
        let radio = self.features(shelf, cx).get::<dyn Radio>();

        self.fetch = None;
        if !self.begin(vec![seed.clone()], 0, Some(origin.clone()), false, cx) {
            return;
        }

        let queue_generation = self.queue.read(cx).station_generation();
        let include_videos = self.include_music_videos;
        let title = seed.name.clone();
        self.sought = None;
        // A provider that seeds no station plays the track on its own.
        let Some(radio) = radio else {
            return;
        };
        self.start_classification = None;
        self.starts += 1;
        let start = self.starts;
        let marks = self.ai_marks(shelf, cx);
        // The seed can finish before this first page arrives. Keep the same
        // end-of-queue wait as subsequent station pages, even with autoplay off.
        self.topping = Some(StationFetch::Opening {
            _task: Io::global(cx).load_halted(
                async move {
                    let heard = HashSet::from([id.clone()]);
                    let (tracks, next) =
                        track_pages(&*radio, &id, &heard, marks, include_videos).await?;
                    Ok((tracks, next.map(station::Next::Provider)))
                },
                move |this, loaded, cx| {
                    this.topping = None;
                    cx.notify();
                    if this.starts != start
                        || this.origin(cx) != Some(&origin)
                        || this.queue.read(cx).station_generation() != queue_generation
                    {
                        return this.resume_after_lookup(cx);
                    }
                    match loaded {
                        Ok((mut tracks, next)) => {
                            // Apply the current preference even if the request began with videos on.
                            this.filter_recommendations(&mut tracks, &origin, false, cx);
                            let station =
                                next.map(|next| station::Station::of(origin.clone(), next));
                            this.queue.update(cx, |queue, cx| {
                                queue.extend_context(tracks, origin, cx);
                                if let Some(station) = station {
                                    queue.follow(station, cx);
                                }
                            });
                            this.continue_station(cx);
                        }
                        Err(error) => {
                            log::error!("playback: cannot load radio queue: {error:#}");
                            crate::noted(&error, cx);
                            Toasts::about(Outcome::Failed, "toast-radio-failed", title, cx);
                        }
                    }
                    if this.track.is_none() && this.queue.read(cx).has_next() {
                        // Selecting the next track resets intent. Keep a pause requested
                        // during the gap so the deferred load opens the decoder paused.
                        let intent = this.intent;
                        this.follow_queue(Start::Segue, cx);
                        if !intent.sounds() && this.track.is_some() {
                            this.intent = Intent::Pause;
                        }
                    } else if this.topping.is_none() && this.classification.is_none() {
                        this.stranded(cx);
                    }
                },
                cx,
            ),
        });
    }

    /// Appends a track, or starts playing it when nothing is queued.
    pub fn enqueue(&mut self, track: Track, cx: &mut Context<Self>) {
        self.enqueue_tracks(vec![track], None, QueuePlacement::End, cx);
    }

    pub fn play_next(&mut self, track: Track, cx: &mut Context<Self>) {
        self.enqueue_tracks(vec![track], None, QueuePlacement::Next, cx);
    }

    /// Queues a track after everything already lined up, or starts playing it when nothing is.
    pub fn play_last(&mut self, track: Track, cx: &mut Context<Self>) {
        self.enqueue_tracks(vec![track], None, QueuePlacement::Last, cx);
    }

    /// A remote batch represents independent requests. Only the opener must
    /// be playable now, and an unavailable opener must not discard later requests.
    pub(crate) fn enqueue_remote(&mut self, mut tracks: Vec<Track>, cx: &mut Context<Self>) {
        if self.queue.read(cx).current().is_none() {
            skip_rejected_openers(&mut tracks, |track| self.accepts_transfer(track, cx));
        }
        self.enqueue_tracks(tracks, None, QueuePlacement::End, cx);
    }

    /// Places tracks the user picked and says where they went, naming one track and counting
    /// several. Nothing is said when they start playback instead, since playing is the answer.
    pub fn enqueue_tracks(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        placement: QueuePlacement,
        cx: &mut Context<Self>,
    ) -> bool {
        let count = tracks.len();
        let named = match tracks.as_slice() {
            [only] => Some((only.name.clone(), song_target(only))),
            _ => None,
        };
        let placed = match self.place(tracks, origin, placement, cx) {
            Placement::Rejected => return false,
            Placement::Started => return true,
            Placement::Queued(placed) => placed,
        };
        match named {
            Some((name, target)) => {
                if let Some(key) = placed.toast("track") {
                    Toasts::linked(Outcome::Done, key, name, target, cx);
                }
            }
            None => {
                if let Some(key) = placed.toast("tracks") {
                    Toasts::post(Toast::new(Outcome::Done, key).count(count), cx);
                }
            }
        }
        true
    }

    /// The occurrence id of a queue row, for callers that address edits by id. A queue shown by
    /// another device has no local ids to give out.
    pub fn queue_uid(&self, position: QueuePosition, cx: &App) -> Option<String> {
        if self.steered(cx).is_some() {
            return None;
        }
        self.queue.read(cx).uid(position).map(str::to_owned)
    }

    /// Removes the row with `uid`, played or still to come, as its remove button does. The
    /// current row cannot be removed. Does nothing while another device has playback.
    pub fn remove_row(&mut self, uid: &str, cx: &mut Context<Self>) {
        if self.steered(cx).is_some() {
            return;
        }
        self.queue.update(cx, |queue, cx| {
            if let Some(position) = queue
                .position(uid)
                .filter(|position| *position != QueuePosition::Current)
            {
                queue.remove(position, cx);
            }
        });
    }

    /// Removes the upcoming queue row with `uid`, saying whether it was there. The current and
    /// past rows cannot be removed.
    pub fn remove_queued(&mut self, uid: &str, cx: &mut Context<Self>) -> bool {
        if self.steered(cx).is_some() {
            return false;
        }
        let Some(index) = self
            .queue
            .read(cx)
            .position(uid)
            .and_then(QueuePosition::upcoming)
        else {
            return false;
        };
        self.queue.update(cx, |queue, cx| {
            queue.remove(QueuePosition::Upcoming(index), cx)
        });
        true
    }

    /// Moves the upcoming row with `uid` to `gap`, saying whether it could be moved.
    pub fn move_queued(&mut self, uid: &str, gap: usize, cx: &mut Context<Self>) -> bool {
        if self.steered(cx).is_some() {
            return false;
        }
        let Some(from) = self
            .queue
            .read(cx)
            .position(uid)
            .and_then(QueuePosition::upcoming)
        else {
            return false;
        };
        self.queue
            .update(cx, |queue, cx| queue.move_upcoming_to_gap(from, gap, cx));
        true
    }

    /// Whether [`Self::clear_queued`] has a queued song, a station, or pending station work to
    /// drop.
    pub fn can_clear_queued(&self, cx: &App) -> bool {
        self.queue.read(cx).can_clear() || self.station_pending()
    }

    /// Drops everything queued after the current track and lets go of any station keeping the
    /// queue going, the same as the queue's Clear button. Does nothing while another device has
    /// playback.
    pub fn clear_queued(&mut self, cx: &mut Context<Self>) {
        if self.steered(cx).is_some() || !self.can_clear_queued(cx) {
            return;
        }
        let had_station_work = self.station_pending();
        self.cancel_station_work();
        let taken = self
            .queue
            .update(cx, |queue, cx| queue.clear_upcoming_taken(cx));
        if had_station_work && self.track.is_none() {
            self.station_gave_up(cx);
        }
        if !taken.is_empty() {
            self.queue
                .update(cx, |queue, cx| queue.report_cleared(taken, cx));
        }
        if had_station_work {
            cx.notify();
        }
    }

    /// Puts tracks into the queue at `placement` without a word, or starts playing them when
    /// nothing is queued. While another device has playback they go to the end of its queue
    /// instead. The caller must distinguish starting playback from a refusal.
    fn place(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        placement: QueuePlacement,
        cx: &mut Context<Self>,
    ) -> Placement {
        let playing = self.queue.read(cx).current().is_some();
        if tracks.is_empty() {
            return Placement::Rejected;
        }
        // the device that plays keeps its own queue, whatever this one holds
        if let Some(sent) = self.queue_elsewhere(&tracks, cx) {
            let placed = match placement {
                QueuePlacement::Gap(gap) => QueuePlacement::Gap(gap),
                _ => QueuePlacement::End,
            };
            return match sent {
                true => {
                    self.call_off_retry();
                    Placement::Queued(placed)
                }
                false => Placement::Rejected,
            };
        }
        if self.mixes(&tracks, cx) {
            return Placement::Rejected;
        }
        if !playing {
            let started = match origin {
                Some(origin) => self
                    .pick_opener(&tracks, false, cx)
                    .is_some_and(|index| self.begin(tracks, index, Some(origin), false, cx)),
                None => self.begin_ordered(tracks, cx),
            };
            return match started {
                true => Placement::Started,
                false => Placement::Rejected,
            };
        }
        let tracks = tracks.into_iter();
        let called_off = self.call_off_retry();
        self.queue
            .update(cx, |queue, cx| queue.insert(tracks, origin, placement, cx));
        // a queue that ended while the start waited plays the song queued in its place, which
        // then counts as started so a caller does not skip past it
        if called_off && self.intent.sounds() {
            let current = |this: &Self, cx: &App| {
                this.queue
                    .read(cx)
                    .uid(QueuePosition::Current)
                    .map(str::to_owned)
            };
            let before = current(self, cx);
            self.resume_after_lookup(cx);
            if current(self, cx) != before {
                return Placement::Started;
            }
        }
        Placement::Queued(placement)
    }

    /// Queue only whole, supported selections on the active Cast device, as one ordered command.
    fn queue_elsewhere(&self, tracks: &[Track], cx: &mut Context<Self>) -> Option<bool> {
        let (devices, steered) = self.steering(cx)?;
        let Some(command) = crate::devices::remote_enqueue(tracks) else {
            Toasts::show(Outcome::Info, "toast-queue-local-elsewhere", cx);
            return Some(false);
        };
        devices.read(cx).control(&steered.device.id, command);
        Some(true)
    }

    /// Play a CLI selection now, preserving the current item on rejection.
    pub(crate) fn play_queued(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) -> bool {
        // Cast appends to the tail. Advancing after an append could start an
        // unrelated queued track, so send a start for the whole supported selection.
        if let Some(remote) = self.steered(cx) {
            let handed = crate::devices::remote_selection(&tracks)
                && self.hand_over(
                    &tracks,
                    0,
                    origin.as_ref(),
                    Some(&remote.state.upcoming),
                    cx,
                );
            if handed {
                self.call_off_retry();
            }
            return handed;
        }
        match self.place(tracks, origin, QueuePlacement::Gap(0), cx) {
            Placement::Rejected => false,
            Placement::Started => true,
            Placement::Queued(_) => {
                self.next(cx);
                true
            }
        }
    }

    /// Opens paths handed in from the OS (a file-association launch or hand-off). They join the
    /// end of the manual queue in the order they were given. The first batch of a burst starts
    /// playing at once and skips what was queued by hand before it. A `tail` batch only joins,
    /// unless no batch of the burst has started anything yet or nothing is playing.
    pub fn open_paths(&mut self, paths: Vec<PathBuf>, tail: bool, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.resolve_paths(paths, None, tail, cx);
    }

    /// Queues paths dropped on the queue at `gap` upcoming tracks in, or at the end of the queue.
    pub fn enqueue_paths(
        &mut self,
        paths: Vec<PathBuf>,
        gap: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let gap = gap.unwrap_or(usize::MAX);
        let before = self
            .queue
            .read(cx)
            .uid(crate::QueuePosition::Upcoming(gap))
            .map(str::to_owned);
        self.resolve_paths(paths, Some(DropAt { gap, before }), false, cx);
    }

    /// Reads the files on the tokio runtime and plays what it could read. A later batch waits for
    /// the one before it, so tracks reach the queue in the order they came. Files it could not read
    /// are reported on a toast, as a failure when none could be read and as a warning otherwise.
    fn resolve_paths(
        &mut self,
        paths: Vec<PathBuf>,
        drop: Option<DropAt>,
        tail: bool,
        cx: &mut Context<Self>,
    ) {
        let provider = self.session.read(cx).local_provider();
        let previous_open = self.pending_open.take();
        self.pending_open = Some(Io::global(cx).load(
            async move {
                if let Some(previous) = previous_open {
                    previous.await;
                }
                // reading the tags blocks on the disk, which a tokio worker must not
                let read = tokio::task::spawn_blocking(move || {
                    let mut tracks = Vec::new();
                    let mut unread = Vec::new();
                    for path in paths {
                        let files = provider
                            .files_from_playlist(&path)
                            .or_else(|| provider.files_from_folder(&path))
                            .unwrap_or_else(|| vec![path.clone()]);
                        if files.is_empty() {
                            log::warn!("local: nothing to play in {}", path.display());
                            unread.push(Unread::of(&path));
                        }
                        for file in files {
                            match provider.track_from_path(&file) {
                                Some(track) => tracks.push(track),
                                None => {
                                    log::warn!("local: cannot open {}", file.display());
                                    unread.push(Unread::of(&file));
                                }
                            }
                        }
                    }
                    (tracks, unread)
                });
                anyhow::Ok(read.await?)
            },
            move |this, loaded, cx| match loaded {
                Ok((tracks, unread)) => {
                    if drop.is_none() && !tail {
                        this.opening = true;
                    }
                    report_unread(&unread, tracks.is_empty(), cx);
                    if tracks.is_empty() {
                        return;
                    }
                    this.opened_files = this.opened_files.wrapping_add(1);
                    match drop {
                        Some(drop) => {
                            let gap = drop.resolve(this.queue.read(cx));
                            this.insert_all(tracks, gap, None, cx);
                        }
                        None => this.locally(cx, |this, cx| {
                            let play = this.opening || this.track.is_none();
                            let at = this.queue.read(cx).manual_end();
                            let first = tracks.iter().position(|track| this.is_selectable(track));
                            let pending = tracks.iter().position(|track| track.playable);
                            this.call_off_retry();
                            this.queue.update(cx, |queue, cx| {
                                queue.insert(tracks, None, QueuePlacement::End, cx)
                            });
                            if play
                                && first.is_none()
                                && let Some(index) = pending
                            {
                                this.opening = false;
                                this.deferred_open = this
                                    .queue
                                    .read(cx)
                                    .uid(QueuePosition::Upcoming(at + index))
                                    .map(|uid| (uid.to_owned(), this.starts));
                            } else if play && let Some(first) = first {
                                this.opening = false;
                                this.fetch = None;
                                let track = this.queue.update(cx, |queue, cx| {
                                    queue.select(crate::QueuePosition::Upcoming(at + first), cx)
                                });
                                if let Some(track) = track {
                                    this.load_after(&track, Start::Pick, cx);
                                }
                            }
                        }),
                    }
                }
                Err(error) => log::warn!("playback: cannot open files: {error:#}"),
            },
            cx,
        ));
    }

    /// Inserts tracks `gap` places into the upcoming list without a word, or starts playing
    /// them when nothing is queued.
    pub fn insert_all(
        &mut self,
        tracks: Vec<Track>,
        gap: usize,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) {
        self.place(tracks, origin, QueuePlacement::Gap(gap), cx);
    }

    /// Fetches dropped pins and inserts them `gap` tracks ahead, or at the end. Songs go in
    /// without an origin, in the order given, preserving any full track metadata they carry so
    /// outside songs and offline downloads never need a network round-trip. A pinned collection
    /// goes in alone, while a station, a folder, or a mixed selection is refused.
    pub fn enqueue_pins(&mut self, pins: &[Pin], gap: Option<usize>, cx: &mut Context<Self>) {
        if pins.is_empty() {
            return;
        }
        let placement = QueuePlacement::Gap(gap.unwrap_or(usize::MAX));
        if !pins.iter().all(|pin| pin.kind == PinKind::Song) {
            if let [pin] = pins
                && pin.kind != PinKind::Station
                && let Some(origin) = Origin::of_pin(pin)
            {
                self.enqueue_from(Wanted::Collection(origin), placement, cx);
            }
            return;
        }

        let completed = cx
            .try_global::<Musicat>()
            .map(|musicat| musicat.downloads.read(cx).completed_tracks())
            .unwrap_or_default();
        let mut items = Vec::with_capacity(pins.len());
        let mut needs_fetch = false;
        let mut dropped = 0usize;
        let mut reason = None;
        for pin in pins {
            if let Some(track) = pin.payload.as_ref().and_then(|p| p.get::<Track>()) {
                items.push(WantedSong::Ready(track.clone()));
                continue;
            }
            let id = crate::pinned_track(pin);
            if let Some(track) = completed
                .iter()
                .find(|track| track.id.as_ref() == Some(&id))
            {
                items.push(WantedSong::Ready(track.clone()));
                continue;
            }
            // A signed-in session can still have a client after connectivity is lost.
            if let Some(unreachable) = self.reason(&id, cx) {
                dropped += 1;
                reason = reason.or(Some(unreachable));
                continue;
            }
            match self
                .session
                .read(cx)
                .catalog_shelf(&id)
                .and_then(|shelf| self.client_for(shelf, cx))
            {
                Some(client) => {
                    needs_fetch = true;
                    items.push(WantedSong::Fetch(client, id.to_string()));
                }
                None => dropped += 1,
            }
        }
        if items.is_empty() {
            if let Some(reason) = reason {
                Self::unreachable(reason, Start::Pick, cx);
            }
            return;
        }
        if !needs_fetch {
            let tracks = items
                .into_iter()
                .filter_map(|item| match item {
                    WantedSong::Ready(track) => Some(track),
                    WantedSong::Fetch(..) => None,
                })
                .collect();
            self.enqueue_dropped_songs(tracks, dropped, reason, placement, cx);
            return;
        }
        self.enqueue_from(
            Wanted::Songs {
                items,
                dropped,
                reason,
            },
            placement,
            cx,
        );
    }

    /// Places dropped songs into the queue in order via [`Self::enqueue_tracks`], explaining when
    /// offline mode or unavailable songs reject some or all of the selection.
    fn enqueue_dropped_songs(
        &mut self,
        tracks: Vec<Track>,
        unresolved: usize,
        unresolved_reason: Option<Unreachable>,
        placement: QueuePlacement,
        cx: &mut Context<Self>,
    ) {
        let outcome = partition_dropped_songs(tracks, |track| self.unreachable_reason(track, cx));
        if outcome.ready.is_empty() {
            if let Some(reason) = outcome.first_unreachable.or(unresolved_reason) {
                Self::unreachable(reason, Start::Pick, cx);
            } else if outcome.rejected_unavailable == 1 {
                self.unavailable(outcome.first_unavailable.as_ref(), cx);
            } else if outcome.rejected_unavailable > 1 {
                self.unavailable(None, cx);
            }
            return;
        }
        if self.steering(cx).is_none() && self.mixes(&outcome.ready, cx) {
            return;
        }
        let skipped = outcome.rejected_offline + outcome.rejected_unavailable + unresolved;
        if skipped > 0 {
            Toasts::post(
                Toast::new(Outcome::Info, "toast-queue-drop-partly").count(skipped),
                cx,
            );
        }
        self.enqueue_tracks(outcome.ready, None, placement, cx);
    }

    /// Fetches any collection through the same queue placement path.
    pub fn enqueue_collection(
        &mut self,
        origin: Origin,
        placement: QueuePlacement,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_from(Wanted::Collection(origin), placement, cx);
    }

    fn client_for(&self, shelf: Shelf, cx: &Context<Self>) -> Option<Arc<dyn MusicApi>> {
        let session = self.session.read(cx);
        match shelf.local() {
            true => session.local_client(),
            false => session.client(),
        }
    }

    /// Chooses whether `origin` fetches from a live client or starts from tracks already kept on
    /// disk while offline.
    fn collection_source(
        &self,
        origin: &Origin,
        cx: &Context<Self>,
    ) -> CollectionSource<Arc<dyn MusicApi>> {
        let local = origin.shelf().local();
        let client = self.client_for(origin.shelf(), cx);
        let offline_session = matches!(self.session.read(cx).state(), SessionState::Offline(_));
        resolve_collection_source(
            local,
            client,
            Network::lost(cx),
            Network::offline(cx),
            offline_session,
            || offline_collection_tracks(origin, cx),
        )
    }

    /// Whether the provider that owns `id` can seed a station. Without one there is nothing to
    /// keep a queue going, so the radio paths leave it alone rather than asking and getting
    /// nothing back.
    fn stations(&self, id: &TrackId, cx: &Context<Self>) -> bool {
        self.session
            .read(cx)
            .catalog_shelf(id)
            .is_some_and(|shelf| self.features(shelf, cx).has::<dyn Radio>())
    }

    /// What the provider of `shelf` can do.
    fn features(&self, shelf: Shelf, cx: &Context<Self>) -> Features {
        self.session.read(cx).features_of(shelf).clone()
    }

    /// Identifies the last removal that could invalidate this collection read.
    fn removal_generation(&self, origin: &Origin, cx: &App) -> Option<u64> {
        match origin.whence {
            Whence::Saved => Some(self.saved_generation),
            Whence::Playlist => Some(playlist_removal_generation(&origin.id, cx)),
            _ => None,
        }
    }

    /// Fetches tracks for the queue on the tokio runtime and places them on arrival, with a
    /// toast once they land or the fetch fails. One fetch runs at a time, and a second request
    /// while one runs is dropped before it shows anything. The tracks keep `origin` as the
    /// collection they were queued from.
    fn enqueue_from(&mut self, wanted: Wanted, placement: QueuePlacement, cx: &mut Context<Self>) {
        if self.enqueue.is_some() {
            return;
        }
        let origin = match &wanted {
            Wanted::Collection(origin) => Some(origin.clone()),
            Wanted::Songs { .. } => None,
        };
        let started_generation = origin
            .as_ref()
            .and_then(|origin| self.removal_generation(origin, cx));
        let source = match origin.as_ref().map(|origin| origin.whence) {
            Some(Whence::Album) => "album",
            Some(Whence::Playlist) => "playlist",
            Some(Whence::Artist) => "artist",
            _ => "tracks",
        };
        let load: BoxFuture<'static, Result<Loaded>> = match wanted {
            Wanted::Collection(origin) => match self.collection_source(&origin, cx) {
                CollectionSource::Client(client) => {
                    let shelf = origin.shelf();
                    let features = self.features(shelf, cx);
                    let skip_ai = self.skips_ai(cx);
                    let held = held_favorites(&origin, cx);
                    Box::pin(async move {
                        if let Some(tracks) = held {
                            return Ok(Loaded::Collection(Arc::unwrap_or_clone(tracks)));
                        }
                        origin
                            .load(&*client, &features, skip_ai, true)
                            .await
                            .map(|(tracks, _)| Loaded::Collection(tracks))
                    })
                }
                CollectionSource::Offline(mut tracks) => {
                    exclude_withheld(&origin, &mut tracks, cx);
                    let count = tracks.len();
                    if count == 0 {
                        return;
                    }
                    let placed = self.place(tracks, Some(origin), placement, cx);
                    if let Placement::Queued(placed) = placed
                        && let Some(key) = placed.toast(source)
                    {
                        Toasts::post(Toast::new(Outcome::Done, key).count(count), cx);
                    }
                    return;
                }
                CollectionSource::Unreachable(reason) => {
                    Self::unreachable(reason, Start::Pick, cx);
                    return;
                }
                CollectionSource::None => return,
            },
            Wanted::Songs {
                items,
                dropped,
                reason,
            } => Box::pin(async move {
                let (tracks, failed) = read_songs(items).await?;
                Ok(Loaded::Songs {
                    tracks,
                    dropped: dropped + failed,
                    reason,
                })
            }),
        };
        let queued_origin = origin.clone();
        let task = Io::global(cx).load(
            load,
            move |this, loaded, cx| {
                this.enqueue = None;
                match loaded {
                    Ok(Loaded::Collection(mut tracks)) => {
                        if let Some(origin) = origin.as_ref() {
                            let current_generation = this.removal_generation(origin, cx);
                            if playlist_enqueue_stale(started_generation, current_generation) {
                                this.enqueue_from(
                                    Wanted::Collection(origin.clone()),
                                    placement,
                                    cx,
                                );
                                return;
                            }
                            exclude_withheld(origin, &mut tracks, cx);
                        }
                        let count = tracks.len();
                        if count == 0 {
                            return;
                        }
                        let placed = this.place(tracks, origin, placement, cx);
                        if let Placement::Queued(placed) = placed
                            && let Some(key) = placed.toast(source)
                        {
                            Toasts::post(Toast::new(Outcome::Done, key).count(count), cx);
                        }
                    }
                    Ok(Loaded::Songs {
                        tracks,
                        dropped,
                        reason,
                    }) => {
                        this.enqueue_dropped_songs(tracks, dropped, reason, placement, cx);
                    }
                    Err(error) => {
                        log::error!("playback: cannot enqueue {source}: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-queue-failed", cx);
                    }
                }
            },
            cx,
        );
        self.enqueue = Some((queued_origin, task));
    }

    /// The collection the current track was queued from. `None` when the user added it on its
    /// own.
    pub fn origin<'a>(&self, cx: &'a App) -> Option<&'a Origin> {
        self.queue.read(cx).origin()
    }

    /// The collection the visible player is playing, including playback on Connect devices.
    pub fn shown_origin(&self, cx: &App) -> Option<Origin> {
        match self.steering(cx) {
            Some((devices, _)) => devices.read(cx).origin(cx),
            None => self.origin(cx).cloned(),
        }
    }

    /// What a play button for `origin` shows, read like `control`. `None` when the current track
    /// came from somewhere else, so pressing it starts `origin` afresh.
    pub fn playing_from(&self, origin: &Origin, cx: &App) -> Option<bool> {
        if let Some((devices, remote)) = self.steering(cx) {
            return (devices.read(cx).origin(cx).as_ref() == Some(origin))
                .then_some(remote.state.playing);
        }
        match self.origin(cx) == Some(origin) {
            true => self.control(),
            false => None,
        }
    }

    /// Whether a play button for `origin` shows pause: its tracks play, or a press on it is
    /// still fetching them. The second half is what answers the press in the frame it lands.
    pub fn engaged(&self, origin: &Origin, cx: &App) -> bool {
        self.playing_from(origin, cx) == Some(true) || self.awaits(origin)
    }

    /// Subscribes to [`LibraryEvent`] once `Musicat` is installed, so confirmed playlist edits
    /// invalidate warmed snapshots and in-flight reads for that playlist.
    fn watch_library(&mut self, library: &Entity<Library>, cx: &mut Context<Self>) {
        cx.subscribe(library, |this, _, event: &LibraryEvent, cx| {
            this.on_library_event(event, cx);
        })
        .detach();
    }

    /// Subscribes to the account connected beside the Musicat account, so nothing fetched
    /// through one connection starts playing once that connection has ended or been replaced.
    fn watch_linked(&mut self, linked: &Entity<Linked>, cx: &mut Context<Self>) {
        cx.subscribe(linked, |this, _, change: &LinkedChanged, cx| {
            this.on_linked_changed(*change, cx);
        })
        .detach();
    }

    /// Lets go of whatever was fetched, or is being fetched, through the connection that has
    /// just changed. A press that was waiting on it stops waiting: the playlist it asked for
    /// may be another account's by now, or nobody's.
    ///
    /// When the connection ended or was signed in to anew, the queue forgets that its songs
    /// came from one of its playlists. They are public songs and go on playing, but the id
    /// they were queued under may name another channel's playlist now, as every Liked Music
    /// shares one, and a play button for that playlist must load it rather than resume this.
    fn on_linked_changed(&mut self, change: LinkedChanged, cx: &mut Context<Self>) {
        if change == LinkedChanged::Account {
            self.queue
                .update(cx, |queue, cx| queue.forget_origins(Origin::is_linked, cx));
        }
        if let Some((Some(origin), _)) = &self.enqueue
            && origin.is_linked()
        {
            self.enqueue = None;
        }
        let sought = drop_linked_reads(self.fetch.is_some(), &mut self.warm, &mut self.sought);
        if sought {
            self.fetch = None;
            if self.is_loading() && self.track.is_none() {
                self.state = PlaybackState::Idle;
                cx.notify();
            }
        }
    }

    /// Drops any warmed playlist snapshot or in-flight read invalidated by a confirmed playlist
    /// edit, restarting a pressed fetch so the listener still starts the updated playlist.
    fn on_library_event(&mut self, event: &LibraryEvent, cx: &mut Context<Self>) {
        if let LibraryEvent::PlaylistGone(id) = event
            && let Some((Some(origin), _)) = &self.enqueue
            && origin.is_playlist(id)
        {
            self.enqueue = None;
        }
        if matches!(event, LibraryEvent::TrackUnsaved) {
            self.saved_generation = self.saved_generation.wrapping_add(1);
        }
        match invalidate_playlist_reads(
            event,
            self.fetch.is_some(),
            &mut self.warm,
            &mut self.sought,
        ) {
            PlaylistInvalidation::None | PlaylistInvalidation::DroppedWarm => {}
            PlaylistInvalidation::CancelSought => {
                self.fetch = None;
                if self.is_loading() && self.track.is_none() {
                    self.state = PlaybackState::Idle;
                    cx.notify();
                }
            }
            PlaylistInvalidation::RefetchSought => {
                let Some(origin) = self.sought.as_ref().map(|sought| sought.origin.clone()) else {
                    return;
                };
                let Some(client) = self.client_for(origin.shelf(), cx) else {
                    self.fetch = None;
                    self.sought = None;
                    if self.is_loading() && self.track.is_none() {
                        self.state = PlaybackState::Idle;
                        cx.notify();
                    }
                    return;
                };
                let token = self.next_collect_token();
                let fetch = self.collect(origin, client, Duration::ZERO, token, cx);
                if let Some(sought) = self.sought.as_mut() {
                    sought.token = token;
                }
                self.fetch = Some(fetch);
            }
        }
    }

    /// Allocates a fresh token for a collection fetch so a superseded or invalidated read can be
    /// ignored if its result arrives late.
    fn next_collect_token(&mut self) -> u64 {
        self.collect_token = self.collect_token.wrapping_add(1);
        self.collect_token
    }

    /// Whether a press on `origin` is waiting for its tracks.
    fn awaits(&self, origin: &Origin) -> bool {
        self.awaited() == Some(origin)
    }

    /// The collection a press is waiting for the tracks of, which play buttons already show as
    /// engaged.
    pub fn awaited(&self) -> Option<&Origin> {
        self.fetch.as_ref()?;
        self.sought.as_ref().map(|sought| &sought.origin)
    }

    /// Fetches `origin` ahead of a press, as when the pointer rests on its play button, so the
    /// press starts it at once. One collection is kept at a time. Asking again for the one held
    /// or the one playing does nothing.
    pub fn warm_origin(&mut self, origin: &Origin, cx: &mut Context<Self>) {
        if !origin.warms() {
            return;
        }
        if self.origin(cx) == Some(origin) || self.awaits(origin) {
            return;
        }
        if self.warm.as_ref().is_some_and(|warm| warm.serves(origin)) {
            return;
        }
        let Some(client) = self.client_for(origin.shelf(), cx) else {
            return;
        };
        let token = self.next_collect_token();
        let fetch = self.collect(origin.clone(), client, WARM_DWELL, token, cx);
        self.warm = Some(Warm {
            origin: origin.clone(),
            loaded: None,
            fetch: Some((token, fetch)),
            expiry: None,
        });
    }

    /// Lets go of the warmed collection `origin` once no press can use it any more.
    fn expire_warm(origin: Origin, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WARM_TTL).await;
            this.update(cx, |this, _| {
                if this
                    .warm
                    .as_ref()
                    .is_some_and(|warm| warm.origin == origin && warm.fetch.is_none())
                {
                    this.warm = None;
                }
            })
            .ok();
        })
    }

    /// Fetches the tracks of `origin` after `dwell` and hands them to `collected` with `token`.
    fn collect(
        &self,
        origin: Origin,
        client: Arc<dyn MusicApi>,
        dwell: Duration,
        token: u64,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let io = Io::global(cx);
        let features = self.features(origin.shelf(), cx);
        let skip_ai = self.skips_ai(cx);
        let include_videos = self.include_music_videos;
        let held = held_favorites(&origin, cx);
        cx.spawn(async move |this, cx| {
            if !dwell.is_zero() {
                cx.background_executor().timer(dwell).await;
            }
            let from = origin.clone();
            let loaded = crate::join(io.spawn(async move {
                match held {
                    // the library has every favorite already, so no page is read again
                    Some(tracks) => Ok((Arc::unwrap_or_clone(tracks), None)),
                    None => {
                        from.load(&*client, &features, skip_ai, include_videos)
                            .await
                    }
                }
            }))
            .await;
            this.update(cx, |this, cx| this.collected(origin, token, loaded, cx))
                .ok();
        })
    }

    /// Takes the tracks of `origin` once they arrive. A press that was waiting on them starts
    /// the queue. With no press they are kept for one, and the track a press would open is
    /// fetched ahead too. A read whose token is no longer awaited — because it was superseded or
    /// its playlist changed while it ran — is discarded.
    fn collected(
        &mut self,
        origin: Origin,
        token: u64,
        loaded: Result<(Vec<Track>, Option<station::Next>)>,
        cx: &mut Context<Self>,
    ) {
        let pressed = match self.fetch.is_some()
            && self
                .sought
                .as_ref()
                .is_some_and(|sought| sought.origin == origin && sought.token == token)
        {
            true => {
                self.fetch = None;
                self.sought.take().map(|sought| sought.shuffled)
            }
            false => None,
        };
        let held = self
            .warm
            .as_ref()
            .is_some_and(|warm| warm.awaits(&origin, token));
        if pressed.is_none() && !held {
            return;
        }
        match (loaded, pressed) {
            // the press takes the tracks, and the queue holds them from here
            (Ok((tracks, next)), Some(shuffled)) => {
                if held {
                    self.warm = None;
                }
                self.arrive(origin, tracks, next, shuffled, StartTries::default(), cx);
            }
            (Ok((tracks, next)), None) => {
                if !self.queue.read(cx).shuffle() {
                    let withheld = withheld_for(&origin, cx);
                    if let Some(index) = tracks.iter().position(|track| {
                        !is_withheld(&origin, track, &withheld)
                            && track.playable
                            && self.unreachable_reason(track, cx).is_none()
                    }) {
                        self.preload(&tracks[index]);
                    }
                }
                let expiry = Some(Self::expire_warm(origin.clone(), cx));
                if let Some(warm) = &mut self.warm {
                    warm.finish(&origin, token, tracks, next, expiry);
                }
            }
            (Err(error), pressed) => {
                if held {
                    self.warm = None;
                }
                match pressed {
                    None => log::debug!("playback: cannot fetch a collection ahead: {error:#}"),
                    Some(_) if self.has_active_playback() => {
                        log::error!("playback: cannot load context: {error:#}");
                        cx.notify();
                    }
                    Some(_) => {
                        if self.track.is_none() && self.queue.read(cx).has_next() {
                            log::warn!("playback: cannot load context: {error:#}");
                            return self.resume_after_lookup(cx);
                        }
                        let reason = crate::blamed(&error, cx);
                        self.resume_after_lookup(cx);
                        self.failed(reason, cx);
                    }
                }
            }
        }
    }

    /// Starts the queue from the fetched tracks of `origin`, shuffled when the press asked.
    fn arrive(
        &mut self,
        origin: Origin,
        mut tracks: Vec<Track>,
        next: Option<station::Next>,
        shuffled: bool,
        tries: StartTries,
        cx: &mut Context<Self>,
    ) {
        exclude_withheld(&origin, &mut tracks, cx);
        // The collection fetch is done. A track will set Loading again if it can start.
        if self.is_loading() && self.track.is_none() {
            self.state = PlaybackState::Idle;
            cx.notify();
        }
        if let Some(seed) = origin.pinned_seed(&tracks) {
            return self.play_radio(seed, cx);
        }
        let mut tracks = tracks;
        let pending = origin.filter_station(&mut tracks, self.include_music_videos);
        if tracks.is_empty() && !pending.is_empty() {
            return self.resolve_pending(
                pending,
                &origin,
                RecommendationTarget::Start {
                    next,
                    shuffled,
                    tries,
                },
                cx,
            );
        }
        if tracks.is_empty() && origin.is_radio() {
            return self.continue_start(origin, next, shuffled, tries, cx);
        }
        let Some(index) = self.pick_opener(&tracks, shuffled, cx) else {
            return;
        };
        let station = next.map(|next| station::Station::of(origin.clone(), next));
        if self.begin(tracks, index, Some(origin.clone()), shuffled, cx) {
            self.resolve_pending(pending, &origin, RecommendationTarget::Context, cx);
            if let Some(station) = station {
                self.queue.update(cx, |queue, cx| queue.follow(station, cx));
            }
        }
    }

    /// A failed explicit radio start should never replace active or manually queued playback.
    fn unavailable_radio(&mut self, error: Option<anyhow::Error>, cx: &mut Context<Self>) {
        if self.has_active_playback() {
            return;
        }
        let queued = self.queue.read(cx).has_next();
        self.resume_after_lookup(cx);
        if !queued && self.track.is_none() {
            let reason = error.map_or_else(
                || "no tracks are available to stream".to_owned(),
                |error| crate::blamed(&error, cx),
            );
            self.failed(reason, cx);
        }
    }

    /// A new station cannot own the queue until it finds a playable song. Follow
    /// untried cursors under the same start request and the station's dry limit.
    fn continue_start(
        &mut self,
        origin: Origin,
        next: Option<station::Next>,
        shuffled: bool,
        tries: StartTries,
        cx: &mut Context<Self>,
    ) {
        let tries = StartTries {
            dry: station::dry_after(tries.dry, 0),
            ..tries
        };
        let Some(token) = next.filter(|_| !station::ran_dry(tries.dry)) else {
            return self.unavailable_radio(None, cx);
        };
        let shelf = origin.shelf();
        if !shelf.local()
            && (Network::lost(cx)
                || matches!(self.session.read(cx).state(), SessionState::Offline(_)))
        {
            return self.unavailable_radio(None, cx);
        }
        let Some(client) = self.client_for(shelf, cx) else {
            return self.unavailable_radio(None, cx);
        };
        let features = self.features(shelf, cx);
        let skip_ai = self.skips_ai(cx);
        let include = self.include_music_videos;
        let start = self.starts;
        let replacements = self.queue.read(cx).replacements();
        let seed = origin.clone();
        self.start_classification = Some(Io::global(cx).load(
            async move {
                seed.station(&*client, &features, Some(&token), skip_ai, include)
                    .await
            },
            move |this, result, cx| {
                this.start_classification = None;
                if this.starts != start {
                    return;
                }
                if this.queue.read(cx).replacements() != replacements {
                    return this.resume_after_lookup(cx);
                }
                match result {
                    Ok((mut tracks, next)) => {
                        tracks.retain(|track| track.playable);
                        this.arrive(origin, tracks, next, shuffled, tries, cx);
                    }
                    Err(error) => this.unavailable_radio(Some(error), cx),
                }
            },
            cx,
        ));
    }

    /// Asks about a radio's first page again once `delay` has passed, as part of the same start,
    /// which a later start or a cancel calls off. Letting music videos in ends the wait, and the
    /// page plays as it is.
    fn retry_start(
        &mut self,
        pending: Vec<Track>,
        origin: Origin,
        target: RecommendationTarget,
        delay: Duration,
        cx: &mut Context<Self>,
    ) {
        let start = self.starts;
        let replacements = self.queue.read(cx).replacements();
        let mut allow_pending = self.allow_pending.subscribe();
        self.start_retry = Some(start);
        self.start_classification = Some(cx.spawn(async move |this, cx| {
            let wait = cx.background_executor().timer(delay);
            // letting music videos in plays the page at once
            tokio::select! {
                biased;
                _ = allow_pending.changed() => {}
                _ = wait => {}
            }
            this.update(cx, |this, cx| {
                this.start_classification = None;
                this.start_retry = None;
                if this.starts != start {
                    return;
                }
                if this.queue.read(cx).replacements() != replacements {
                    return this.resume_after_lookup(cx);
                }
                match (this.include_music_videos, target) {
                    (
                        true,
                        RecommendationTarget::Start {
                            next,
                            shuffled,
                            tries,
                        },
                    ) => this.arrive(origin, pending, next, shuffled, tries, cx),
                    (_, target) => this.resolve_pending(pending, &origin, target, cx),
                }
            })
            .ok();
        }));
    }

    /// Calls off a radio start waiting to ask about its first page again, so what the listener
    /// does meanwhile is not undone once it lands, and says whether one was waiting.
    fn call_off_retry(&mut self) -> bool {
        let waiting = self.start_retry.take() == Some(self.starts);
        if waiting {
            self.start_classification = None;
        }
        waiting
    }

    /// Whether a station fetch, classification or retry wait is still pending for the queue.
    fn station_pending(&self) -> bool {
        self.topping.is_some() || self.classification.is_some() || self.station_wait.is_some()
    }

    /// Calls off any in-flight station fetch, classification or retry wait.
    fn cancel_station_work(&mut self) {
        self.classification = None;
        self.topping = None;
        self.unanswered = 0;
        self.station_wait = None;
    }

    /// Drops any station refill or retry wait once the queue no longer follows a station. An
    /// opening song-radio page has no station attached yet and is cancelled through
    /// `cancel_station_work` instead.
    fn sync_station(&mut self, cx: &mut Context<Self>) {
        if self.queue.read(cx).station().is_some() {
            return;
        }
        let refill = matches!(self.topping, Some(StationFetch::Refill { .. }));
        if refill {
            self.topping = None;
        }
        let stopped = refill || self.station_wait.take().is_some();
        if stopped {
            self.unanswered = 0;
            cx.notify();
            if self.track.is_none() && self.classification.is_none() {
                self.station_gave_up(cx);
            }
        }
    }

    /// Yields an in-flight end-of-queue autoplay lookup once the queue again has songs or a
    /// station of its own, as after Undo on a cleared queue.
    fn yield_autoplay(&mut self, cx: &mut Context<Self>) {
        let autoplay = (self.sought.is_none() && self.fetch.is_some())
            || self.autoplay_classification.is_some();
        if !autoplay {
            return;
        }
        let queue = self.queue.read(cx);
        if !queue.has_next() && queue.station().is_none() {
            return;
        }
        if self.sought.is_none() {
            self.fetch = None;
        }
        self.autoplay_classification = None;
        if self.track.is_some()
            || self.start_classification.is_some()
            || (self.sought.is_some() && self.fetch.is_some())
        {
            return;
        }
        if self.queue.read(cx).has_next() {
            self.follow_station(cx);
        } else if !self.station_pending() {
            self.finish_exhausted(cx);
        }
    }

    /// Resumes a queue after a station classification is superseded: asks the station for another
    /// stretch if it is still attached, and otherwise moves an ended queue on (preserving a pause
    /// asked for in the gap) or hands it off when nothing remains pending.
    fn recover_station(&mut self, cx: &mut Context<Self>) {
        self.continue_station(cx);
        if self.track.is_some()
            || self.start_classification.is_some()
            || (self.sought.is_some() && self.fetch.is_some())
        {
            return;
        }
        if self.queue.read(cx).has_next() {
            self.follow_station(cx);
        } else if !self.station_pending() {
            self.station_gave_up(cx);
        }
    }

    /// Drops the station the queue was playing, continuation and fetch alike, once the queue
    /// is something else.
    fn leave_station(&mut self, cx: &mut Context<Self>) {
        self.cancel_classification();
        self.cancel_station_work();
        self.queue.update(cx, |queue, cx| queue.leave_station(cx));
    }

    /// Reports why a start target was rejected before handing over or mutating the queue.
    fn reject_start(&mut self, rejection: StartRejection, cx: &mut Context<Self>) {
        match rejection {
            StartRejection::Missing => self.unavailable(None, cx),
            StartRejection::Unavailable(track) => self.unavailable(Some(&track), cx),
            StartRejection::Unreachable(reason) => Self::unreachable(reason, Start::Pick, cx),
        }
    }

    /// Validates the opener of an ordered start against every synchronous load gate before
    /// replacing the queue, reporting any refusal or missing track.
    fn accept_ordered_start(&mut self, tracks: &[Track], cx: &mut Context<Self>) -> bool {
        if tracks
            .first()
            .is_some_and(|track| self.is_track_pending(track))
        {
            return false;
        }
        match check_ordered_start(
            tracks,
            self.refused,
            self.outside_allowed,
            |id| self.reason(id, cx),
            |id| self.has_engine_for(id, cx),
        ) {
            Ok(_) => true,
            Err(None) => {
                self.unavailable(None, cx);
                false
            }
            Err(Some(rejection)) => {
                if let Some(track) = tracks.first() {
                    self.reject_start_load(track, rejection, cx);
                }
                false
            }
        }
    }

    /// Starts a collection at `index` and returns whether the local queue took it. An unavailable
    /// or offline-unreachable track is rejected before handing over to another device or mutating
    /// the local queue.
    fn begin(
        &mut self,
        tracks: Vec<Track>,
        index: usize,
        origin: Option<Origin>,
        force_shuffle: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let steered = self.steering(cx).is_some();
        let hand_over = match begin_action(&tracks, index, steered, |track| {
            self.unreachable_reason(track, cx)
        }) {
            BeginAction::Reject(rejection) => {
                self.reject_start(rejection, cx);
                return false;
            }
            BeginAction::HandOver => true,
            BeginAction::Local => false,
        };
        // Gate the opener before touching shuffle or the queue. A start refused after the queue
        // moved would stop what is playing and leave the new songs showing as current.
        if !hand_over && !self.accepts_transfer(&tracks[index], cx) {
            return false;
        }
        if force_shuffle {
            self.queue
                .update(cx, |queue, cx| queue.set_shuffle(true, cx));
        }
        self.start_classification = None;
        self.starts += 1;
        self.fetch = None;
        self.sought = None;
        if hand_over && self.hand_over(&tracks, index, origin.as_ref(), None, cx) {
            return false;
        }
        let Some(track) = self
            .queue
            .update(cx, |queue, cx| queue.start(tracks, index, origin, cx))
        else {
            self.unavailable(None, cx);
            return false;
        };
        self.leave_station(cx);
        self.load_from(&track, Duration::ZERO, Start::Pick, cx)
    }

    /// Starts `tracks` from the first song in their exact order without reshuffling or changing
    /// the shuffle setting. Used when hand-queued or dropped songs start playback from an idle
    /// queue. Validates the opener against every synchronous load gate before replacing the queue.
    fn begin_ordered(&mut self, tracks: Vec<Track>, cx: &mut Context<Self>) -> bool {
        if !self.accept_ordered_start(&tracks, cx) {
            return false;
        }
        self.start_classification = None;
        self.starts += 1;
        self.fetch = None;
        self.sought = None;
        let Some(track) = self
            .queue
            .update(cx, |queue, cx| queue.start_ordered(tracks, None, cx))
        else {
            self.unavailable(None, cx);
            return false;
        };
        self.leave_station(cx);
        self.load_from(&track, Duration::ZERO, Start::Pick, cx)
    }

    /// Starts the queue from a collection, keeping the continuation if it is a station. Tracks
    /// fetched ahead by `warm_origin` start it at once, and a fetch still running is waited on
    /// rather than repeated. Offline, downloaded collections start from their kept tracks. Shows
    /// Loading only when nothing plays yet, so a failure mid-playback is logged rather than shown.
    fn gather(&mut self, origin: Origin, shuffled: bool, cx: &mut Context<Self>) {
        let client = match self.collection_source(&origin, cx) {
            CollectionSource::Client(client) => client,
            CollectionSource::Offline(tracks) => {
                self.start_classification = None;
                if self.cancel_classification() {
                    cx.notify();
                }
                self.starts += 1;
                self.fetch = None;
                self.sought = None;
                return self.arrive(origin, tracks, None, shuffled, StartTries::default(), cx);
            }
            CollectionSource::Unreachable(reason) => {
                Self::unreachable(reason, Start::Pick, cx);
                return;
            }
            CollectionSource::None => return,
        };
        if self.awaits(&origin) {
            return;
        }
        // The press supersedes autoplay even when a warm page needs classification.
        self.start_classification = None;
        if self.cancel_classification() {
            cx.notify();
        }
        self.starts += 1;
        let serves = self.warm.as_ref().is_some_and(|warm| warm.serves(&origin));
        let loaded = serves && self.warm.as_ref().is_some_and(|warm| warm.loaded.is_some());
        // the queue holds the tracks once they start it, so the warm copy is let go
        if loaded && let Some((tracks, next, _)) = self.warm.take().and_then(|warm| warm.loaded) {
            self.fetch = None;
            self.sought = None;
            return self.arrive(origin, tracks, next, shuffled, StartTries::default(), cx);
        }
        let running = match serves {
            true => self.warm.take().and_then(|warm| warm.fetch),
            false => None,
        };
        if !self.has_active_playback() && self.steering(cx).is_none() {
            // A collection fetch has no current track until it finds one to start.
            self.track = None;
            self.state = PlaybackState::Loading;
        }
        let (token, fetch) = match running {
            Some(running) => running,
            None => {
                let token = self.next_collect_token();
                let fetch = self.collect(origin.clone(), client, Duration::ZERO, token, cx);
                (token, fetch)
            }
        };
        self.fetch = Some(fetch);
        self.sought = Some(Sought {
            origin,
            shuffled,
            token,
        });
        cx.notify();
    }

    /// Whether a next press has a track to go to. Another device that has playback decides for
    /// itself, and repeat-all wraps a queue that has played anything back to its start.
    pub fn can_next(&self, cx: &App) -> bool {
        if self.steering(cx).is_some() {
            return true;
        }
        let sections = &self.queue.read(cx).sections;
        self.listen_mode().can_next(
            self.repeat,
            sections.upcoming,
            sections.past,
            sections.current,
        )
    }

    /// Local navigation supersedes both the collection fetch and any classification
    /// still needed before its first track can start.
    fn cancel_collection_start(&mut self, cx: &mut Context<Self>) {
        let loading_collection = self.sought.is_some()
            && self.fetch.is_some()
            && self.track.is_none()
            && self.is_loading();
        self.fetch = None;
        self.sought = None;
        self.start_classification = None;
        self.start_retry = None;
        if loading_collection {
            self.state = PlaybackState::Idle;
            cx.notify();
        }
    }

    /// Skips to the next playable track. During a preview the queue goes on from the listener's
    /// own track, and with nothing to move on to here the preview ends as a stop does.
    pub fn next(&mut self, cx: &mut Context<Self>) {
        self.move_on(cx);
        // a load lets the preview go, so one still on means next loaded nothing here
        self.stop_preview(cx);
    }

    /// Skips to the next playable track, or has the device that has playback skip.
    fn move_on(&mut self, cx: &mut Context<Self>) {
        self.call_off_retry();
        if self.steer_shown(
            |devices, remote, cx| devices.skip_device(&remote.device.id, true, cx),
            cx,
        ) {
            return;
        }
        self.cancel_collection_start(cx);
        // A successful load clears the deferred advance. A blocked skip must leave it armed.
        let start = self.burst();
        // Next on the last song of a repeating queue wraps like the end of the song does
        if self.repeat_in_effect() == Repeat::All && self.repeat_all_wraps(cx) {
            self.rewind_if_playable(start, cx);
            return;
        }
        self.follow_queue(start, cx);
    }

    /// Leaves `ids` out of what is still to come, keeping the current track and what already
    /// played. A track the engine lined up to join gaplessly is taken back, so it never starts.
    pub(crate) fn leave_out(&mut self, ids: &[TrackId], cx: &mut Context<Self>) {
        self.queue
            .update(cx, |queue, cx| queue.remove_upcoming(ids, cx));
        self.reline(cx);
    }

    /// Recheck the preference on arrival, including for a page requested before a toggle.
    fn filter_recommendations(
        &mut self,
        tracks: &mut Vec<Track>,
        origin: &Origin,
        similar: bool,
        cx: &mut Context<Self>,
    ) {
        let pending = station::recommendations(tracks, self.include_music_videos);
        let target = match similar {
            true => RecommendationTarget::Similar(SIMILAR_LIMIT.saturating_sub(tracks.len())),
            false => RecommendationTarget::Context,
        };
        self.resolve_pending(pending, origin, target, cx);
    }

    /// A manual addition can land after the previous track ended and before
    /// the lookup settled. Give that track precedence over autoplay.
    fn resume_after_lookup(&mut self, cx: &mut Context<Self>) {
        if self.start_classification.is_some() || (self.sought.is_some() && self.fetch.is_some()) {
            return;
        }
        if self.track.is_none() {
            if self.queue.read(cx).has_next() {
                self.follow_queue(Start::Segue, cx);
            } else if !self.station_pending() {
                self.finish_exhausted(cx);
            }
        }
    }

    fn cancel_classification(&mut self) -> bool {
        self.autoplay_classification = None;
        let station = self.classification.take().is_some();
        self.similar_classification = None;
        station
    }

    /// Suggestions and autoplay belong to one occurrence. Station pages belong to
    /// the queue, and an explicit collection start owns a separate request.
    fn resolve_pending(
        &mut self,
        pending: Vec<Track>,
        origin: &Origin,
        target: RecommendationTarget,
        cx: &mut Context<Self>,
    ) {
        if pending.is_empty()
            || self.include_music_videos
            || matches!(target, RecommendationTarget::Similar(0))
        {
            return;
        }
        let service = (!Network::lost(cx)
            && !matches!(self.session.read(cx).state(), SessionState::Offline(_)))
        .then(|| {
            self.features(origin.shelf(), cx)
                .get::<dyn music::features::TrackClassification>()
        })
        .flatten();
        let generation = self.starts;
        let current = self
            .queue
            .read(cx)
            .uid(QueuePosition::Current)
            .map(str::to_owned);
        let origin = origin.clone();
        let io = Io::global(cx);
        let batch_generation: fn(&Queue) -> u64 = match target {
            RecommendationTarget::Start { .. } => |queue| queue.replacements(),
            RecommendationTarget::Context | RecommendationTarget::Refill { .. } => {
                |queue| queue.station_generation()
            }
            RecommendationTarget::Similar(_) | RecommendationTarget::Segue => {
                |queue| queue.generation()
            }
        };
        let queue_generation = batch_generation(self.queue.read(cx));
        let stop_online = self.stop_online.subscribe();
        let mut allow_pending = self.allow_pending.subscribe();
        let notifies = matches!(
            target,
            RecommendationTarget::Context | RecommendationTarget::Refill { .. }
        );
        let slot = match target {
            RecommendationTarget::Start { .. } => &mut self.start_classification,
            RecommendationTarget::Similar(_) => &mut self.similar_classification,
            RecommendationTarget::Segue => &mut self.autoplay_classification,
            _ => &mut self.classification,
        };
        // Autoplay plays nothing until it knows, so it waits less than a page behind the queue.
        let wait = matches!(target, RecommendationTarget::Segue).then_some(station::AUTOPLAY_WAIT);
        *slot = Some(cx.spawn(async move |this, cx| {
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn_on(
                classification::resolve(service, pending.clone(), stop_online, wait),
                &io.handle(),
            );
            // Keep the original page until the UI applies the result. A preference
            // change can release it even while SQLite is busy.
            let resolved = tokio::select! {
                biased;
                _ = allow_pending.changed() => None,
                result = tasks.join_next() => Some(result.and_then(Result::ok).unwrap_or(
                    classification::Resolved { songs: Vec::new(), unanswered: true },
                )),
            };
            drop(tasks);
            this.update(cx, |this, cx| {
                match target {
                    RecommendationTarget::Start { .. } => this.start_classification = None,
                    RecommendationTarget::Segue => this.autoplay_classification = None,
                    RecommendationTarget::Similar(_) => this.similar_classification = None,
                    RecommendationTarget::Context | RecommendationTarget::Refill { .. } => {
                        this.classification = None;
                        cx.notify();
                    }
                }
                let station_target = matches!(
                    target,
                    RecommendationTarget::Context | RecommendationTarget::Refill { .. }
                );
                if this.starts != generation {
                    if station_target {
                        this.recover_station(cx);
                    }
                    return;
                }
                let stale = batch_generation(this.queue.read(cx)) != queue_generation;
                if matches!(
                    target,
                    RecommendationTarget::Similar(_) | RecommendationTarget::Segue
                ) && this.queue.read(cx).uid(QueuePosition::Current) != current.as_deref()
                {
                    return;
                }
                // A manual pick or restored queue can supersede autoplay while classification runs.
                if matches!(target, RecommendationTarget::Segue)
                    && (this.track.is_some()
                        || stale
                        || !this.radio
                        || this.repeat != Repeat::Off
                        || this.queue.read(cx).station().is_some()
                        || this.queue.read(cx).has_next())
                {
                    return this.resume_after_lookup(cx);
                }
                if stale {
                    if matches!(target, RecommendationTarget::Similar(_)) {
                        this.retry_similar(cx);
                    } else if station_target {
                        this.recover_station(cx);
                    } else {
                        this.resume_after_lookup(cx);
                    }
                    return;
                }
                let (mut songs, unanswered) = match (this.include_music_videos, resolved) {
                    (true, _) => (pending.clone(), false),
                    (false, Some(resolved)) => (resolved.songs, resolved.unanswered),
                    // A second toggle restored filtering before this callback ran.
                    (false, None) => return this.resolve_pending(pending, &origin, target, cx),
                };
                // A cached verdict says nothing about whether this engine can
                // open the recording after a network or session change.
                songs.retain(|track| this.unreachable_reason(track, cx).is_none());
                if let RecommendationTarget::Start {
                    next,
                    shuffled,
                    tries,
                } = target
                {
                    if songs.is_empty() && unanswered {
                        // Not knowing is not running dry: wait and ask about the same page again.
                        let Some(delay) = station::start_unanswered_retry(tries.unanswered) else {
                            log::warn!("playback: the radio's first page stayed unanswered");
                            return this.continue_start(origin, next, shuffled, tries, cx);
                        };
                        log::info!(
                            "playback: no verdict for the radio's first page, asking again in {}s",
                            delay.as_secs()
                        );
                        let target = RecommendationTarget::Start {
                            next,
                            shuffled,
                            tries: StartTries {
                                unanswered: tries.unanswered + 1,
                                ..tries
                            },
                        };
                        return this.retry_start(pending, origin, target, delay, cx);
                    }
                    if songs.is_empty() {
                        return this.continue_start(origin, next, shuffled, tries, cx);
                    }
                    return this.arrive(origin, songs, next, shuffled, tries, cx);
                }
                unheard(&mut songs, &this.queue.read(cx).ids());
                match target {
                    RecommendationTarget::Similar(limit) if this.suggesting() => {
                        songs.truncate(limit);
                        this.queue
                            .update(cx, |queue, cx| queue.extend_similar(songs, origin, cx));
                    }
                    RecommendationTarget::Refill { asked, .. } if songs.is_empty() && unanswered => {
                        if this.queue.read(cx).station() != Some(&asked) {
                            return this.resume_after_lookup(cx);
                        }
                        // Not knowing is not running dry: wait and ask for the same stretch again.
                        match station::unanswered_retry(this.unanswered) {
                            Some(delay) => {
                                this.unanswered += 1;
                                log::info!(
                                    "playback: no verdict for the station's stretch, asking again in {}s",
                                    delay.as_secs()
                                );
                                this.wait_for_station(delay, cx);
                            }
                            None => {
                                log::warn!(
                                    "playback: the station's stretch stayed unanswered, dropping it"
                                );
                                this.unanswered = 0;
                                this.queue.update(cx, |queue, cx| {
                                    queue.advance_station(&asked, None, cx);
                                });
                            }
                        }
                        if this.queue.read(cx).station().is_none() && this.topping.is_none() {
                            this.station_gave_up(cx);
                        }
                    }
                    RecommendationTarget::Context | RecommendationTarget::Refill { .. } => {
                        let landed = !songs.is_empty();
                        if let RecommendationTarget::Refill { asked, next } = target {
                            if this.queue.read(cx).station() != Some(&asked) {
                                return this.resume_after_lookup(cx);
                            }
                            this.unanswered = 0;
                            let next_station = asked.clone().landed(songs.len(), next);
                            this.queue.update(cx, |queue, cx| {
                                if queue.advance_station(&asked, next_station, cx)
                                    && !songs.is_empty()
                                {
                                    queue.extend_context(songs, origin, cx);
                                }
                            });
                        } else if !songs.is_empty() {
                            this.queue
                                .update(cx, |queue, cx| queue.extend_context(songs, origin, cx));
                        }
                        this.continue_station(cx);
                        if this.track.is_none()
                            && this.start_classification.is_none()
                            && !(this.sought.is_some() && this.fetch.is_some())
                        {
                            if (landed || this.topping.is_none()) && this.queue.read(cx).has_next()
                            {
                                this.follow_station(cx);
                            } else if this.topping.is_none() {
                                this.station_gave_up(cx);
                            }
                        }
                    }
                    RecommendationTarget::Segue => {
                        if songs.is_empty() {
                            return this.resume_after_lookup(cx);
                        }
                        this.leave_station(cx);
                        this.queue
                            .update(cx, |queue, cx| queue.extend_context(songs, origin, cx));
                        this.follow_queue(Start::Segue, cx);
                    }
                    _ => return,
                }
                cx.notify();
            })
            .ok();
        }));
        if notifies {
            cx.notify();
        }
    }

    /// Whether songs marked as made by AI are to be left out of what plays.
    fn skips_ai(&self, cx: &App) -> bool {
        self.settings.read(cx).skip_ai_music()
    }

    /// The marks of the provider holding `shelf` while songs made by AI are to be left out, for
    /// a batch that may start playing before the queue is looked at.
    fn ai_marks(&self, shelf: Shelf, cx: &Context<Self>) -> Option<Arc<dyn AiMarks>> {
        self.skips_ai(cx)
            .then(|| self.features(shelf, cx).get::<dyn AiMarks>())
            .flatten()
    }

    /// Changes when the OS opens or drops readable files, invalidating older path checks.
    pub fn opened_files_revision(&self) -> u64 {
        self.opened_files
    }

    /// Captures the active session's ownership scope before a local file deletion begins.
    pub fn deletion_owner(&self, cx: &App) -> DeletionOwner {
        let session = self.session.read(cx);
        let authorizing = matches!(session.state(), SessionState::Authorizing(_));
        let retained = self.retained_owner.as_ref().filter(|_| {
            !matches!(
                session.state(),
                SessionState::SignedIn(_) | SessionState::Offline(_)
            )
        });
        DeletionOwner::active(
            (session.playback_slug(), session.saved_account()),
            self.deletion_generation,
            retained,
            &self.current_owner,
            authorizing,
        )
    }

    /// Shields `ids` from queue advancement, direct jumps and preloading while their on-disk
    /// replacement checks are in flight for `owner`. Unlines any preloaded track that is now
    /// shielded when `owner` is still active; other sessions are unaffected.
    pub fn begin_deletion_check(
        &mut self,
        owner: &DeletionOwner,
        ids: &[TrackId],
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        self.pending_deletions.begin(owner, ids);
        self.current_owner = self.deletion_owner(cx);
        if *owner != self.current_owner {
            return;
        }
        // a shielded track no longer follows, so the engine lets go of it if it lined it up
        self.reline(cx);
        cx.notify();
    }

    /// Releases `checked` from the pending deletion shield for `owner` and removes confirmed
    /// `missing` tracks in one batch. When `owner` still matches the active session, removal
    /// applies to the live queue; otherwise, an identified owner updates only its saved resume so
    /// another account's live queue is never touched.
    pub fn finish_deletion_check(
        &mut self,
        owner: &DeletionOwner,
        checked: &[TrackId],
        missing: &[TrackId],
        cx: &mut Context<Self>,
    ) {
        self.pending_deletions.release(owner, checked);
        self.current_owner = self.deletion_owner(cx);
        // A returning account can be waiting for provider metadata with its live queue still empty.
        if !missing.is_empty()
            && let Some((provider, account)) = owner.identified()
        {
            self.settings.update(cx, |settings, cx| {
                settings.remove_deleted_from_resume(provider, account, missing, cx);
            });
            self.deleted_together((Some(provider), Some(account.to_owned())), missing);
        }
        if *owner != self.current_owner {
            return;
        }
        // A released song can be prefetched even when paused with no queue edit or tick.
        if !checked.is_empty() {
            cx.notify();
        }
        let waiting = self.track.is_none()
            && self.intent.sounds()
            && self.deferred_advance.as_ref().is_some_and(|deferred| {
                deferred.matches(self.starts, self.queue.read(cx).uid(QueuePosition::Current))
            });
        self.deferred_advance = None;
        if waiting {
            // The song already ended. A manual skip would pause it and lose the automatic
            // advance if the next file is still being checked by a different batch.
            if !missing.is_empty() {
                self.queue
                    .update(cx, |queue, cx| queue.remove_tracks(missing, cx));
            }
            self.advance(None, cx);
        } else if !missing.is_empty() {
            self.remove_from_queue(missing, cx);
        }
        if let Some(id) = &self.deferred_load
            && !self.pending_deletions.contains(owner, id)
        {
            let selected = self.track.as_ref().and_then(|track| track.id.as_ref()) == Some(id);
            self.deferred_load = None;
            if selected && self.intent.sounds() {
                self.reload_and_seek(self.position, cx);
            }
        }
        if let Some((uid, starts)) = self.deferred_open.take()
            && starts == self.starts
            && let Some(position @ QueuePosition::Upcoming(_)) = self.queue.read(cx).position(&uid)
        {
            if self.queue_position_pending_deletion(position, cx) {
                self.deferred_open = Some((uid, starts));
            } else {
                self.locally(cx, |this, cx| this.play_queue(&uid, cx));
            }
        }
    }

    /// Keep the listener's last transport request while holding the engine load.
    fn wait_for_file(&mut self, id: TrackId, at: Duration, cx: &mut Context<Self>) {
        let intent = self.intent;
        self.hold(at, cx);
        self.intent = intent;
        self.deferred_load = Some(id);
    }

    /// Records the playback request and current queue occurrence waiting on an in-flight file
    /// check so automatic advance can resume once verification finishes.
    fn defer_advance(&mut self, cx: &App) {
        let deferred =
            DeferredAdvance::capture(self.starts, self.queue.read(cx).uid(QueuePosition::Current));
        self.deferred_advance = Some(deferred);
    }

    fn has_pending_deletions(&self) -> bool {
        self.pending_deletions.has_owner(&self.current_owner)
    }

    fn is_track_pending(&self, track: &Track) -> bool {
        self.pending_deletions
            .is_track_pending(&self.current_owner, track)
    }

    fn is_selectable(&self, track: &Track) -> bool {
        self.pending_deletions
            .is_selectable(&self.current_owner, track)
    }

    /// Whether `Repeat::All` wraps now: at the end of the queue normally, or when every remaining
    /// upcoming track is shielded by an in-flight deletion check.
    fn repeat_all_wraps(&self, cx: &App) -> bool {
        let queue = self.queue.read(cx);
        queue.ahead() == 0
            || (self.has_pending_deletions()
                && !queue.upcoming().any(|track| self.is_selectable(track)))
    }

    /// Rewinds the queue unless an in-flight deletion check leaves no selectable track to land on,
    /// or blocks the first playable target of an automatic `Repeat::All` wrap.
    fn rewind_if_playable(&mut self, start: Start, cx: &mut Context<Self>) {
        if self.has_pending_deletions() {
            if start == Start::Segue {
                let first_pending = self
                    .queue
                    .read(cx)
                    .rewind_tracks()
                    .find(|track| track.playable)
                    .map(|track| self.is_track_pending(track));
                match first_pending {
                    Some(true) => {
                        if self.track.is_none() {
                            self.defer_advance(cx);
                        }
                        return;
                    }
                    None => return,
                    Some(false) => {}
                }
            } else {
                let has_target = self
                    .queue
                    .read(cx)
                    .rewind_tracks()
                    .any(|track| self.is_selectable(track));
                if !has_target {
                    return;
                }
            }
        }
        let before = self.queue.read(cx).generation();
        if let Some(track) = self.queue.update(cx, |queue, cx| queue.rewind(cx)) {
            self.on_sync_rewound(before, cx);
            self.follow_after(track, start, cx);
        }
    }

    /// Whether the queue entry at `position` is currently shielded by an in-flight deletion check
    /// for the active session's owner.
    fn queue_position_pending_deletion(&self, position: QueuePosition, cx: &App) -> bool {
        if !self.has_pending_deletions() {
            return false;
        }
        let queue = self.queue.read(cx);
        let track = match position {
            QueuePosition::Past(index) => queue.past().nth(index),
            QueuePosition::Current => queue.current(),
            QueuePosition::Upcoming(index) => queue.upcoming().nth(index),
        };
        track.is_some_and(|track| self.is_track_pending(track))
    }

    /// Removes `ids` from the queue. When the current track goes, the next one takes its place,
    /// playing only if the removed one was meant to be.
    pub fn remove_from_queue(&mut self, ids: &[TrackId], cx: &mut Context<Self>) {
        // a track a preview put aside and that is gone now is not brought back after it
        if let Some(preview) = self.preview.as_mut() {
            preview.forget(ids);
        }
        let current_removed = self
            .queue
            .update(cx, |queue, cx| queue.remove_tracks(ids, cx));
        if !current_removed {
            // a removed track the engine lined up to join gaplessly is taken back, so it never starts
            self.reline(cx);
            return;
        }
        let paused = self.intent == Intent::Pause;
        self.pause(cx);
        self.track = None;
        self.next(cx);
        // the load waits a turn before asking the engine, and holds the track if still paused
        if paused {
            self.intent = Intent::Pause;
        }
    }

    /// Notes a skip and says whether it is part of a burst, which loads only once the skipping
    /// stops.
    fn burst(&mut self) -> Start {
        let now = Instant::now();
        let rapid = self
            .skipped
            .replace(now)
            .is_some_and(|last| now.duration_since(last) < SKIP_DEBOUNCE);
        match rapid {
            true => Start::Burst,
            false => Start::Skip,
        }
    }

    /// Lines the next track up behind the current one once it is near its end, so a gapless
    /// engine can join them. An engine that fetched it already only queues it here.
    fn preload_next(&mut self, position: Duration, cx: &Context<Self>) {
        let Some(duration) = self.track.as_ref().map(|track| track.duration) else {
            return;
        };
        if duration.is_zero()
            || self.state != PlaybackState::Playing
            || duration.saturating_sub(position) > PRELOAD_BEFORE_END
        {
            return;
        }
        self.preload_upcoming(true, cx);
    }

    /// Asks the engine to fetch the next track, borrowing it from the queue.
    /// With `segue` it also queues that track for gapless playback near the end of the current track.
    fn preload_upcoming(&mut self, segue: bool, cx: &Context<Self>) {
        // a preview plays alone, and the queue goes on from the listener's own track
        if self.preview.is_some() {
            return;
        }
        let Some(next) = self.following(cx) else {
            self.preloaded = None;
            return;
        };
        self.preload_internal(&next, segue);
    }

    /// The track the queue plays when the current one ends, as far as the engine may fetch it
    /// ahead and line it up: `None` when nothing follows, when it waits on a lookup or a deletion
    /// check, or when it cannot be reached now.
    fn following(&self, cx: &App) -> Option<Track> {
        self.following_track(cx)
            .filter(|track| track.id.as_ref().is_none_or(|id| self.can_preload(id, cx)))
            .cloned()
    }

    /// Borrow the candidate before checking its availability, so a lyrics tick with a
    /// lookup already in hand can skip scanning the queue for unresolved entries.
    fn following_track<'a>(&self, cx: &'a App) -> Option<&'a Track> {
        following_in(
            self.queue.read(cx),
            self.repeat,
            self.sleep == Some(Sleep::EndOfTrack),
            |track| self.is_track_pending(track),
        )
    }

    /// Only resolved, reachable local queue entries are ready for audio or lyrics preloading.
    pub(crate) fn can_preload(&self, id: &TrackId, cx: &App) -> bool {
        let queue = self.queue.read(cx);
        self.reason(id, cx).is_none() && !queue.is_bare(id) && !queue.heard_bare(id)
    }

    /// The local queue candidate for lyrics. Previews play alone.
    pub(crate) fn lyrics_upcoming<'a>(&self, cx: &'a App) -> Option<&'a Track> {
        if self.preview.is_some() {
            return None;
        }
        self.following_track(cx)
    }

    /// Takes back the track lined up to join the current one once it is no longer the one that
    /// follows, whatever changed that: a removal, a clear, a reorder, shuffle, a track put next or
    /// a change of repeat. Near the end of the current track the one that follows now is lined up
    /// in its place. A lineup that still holds is left alone, so its join stays gapless.
    fn reline(&mut self, cx: &mut Context<Self>) {
        let Some(lined) = self.lined.as_ref() else {
            return;
        };
        let following = self.following(cx);
        if following.as_ref().and_then(|track| track.id.as_ref()) == Some(lined) {
            return;
        }
        self.unline();
        self.preload_next(self.position, cx);
    }

    pub fn radio(&self) -> bool {
        self.radio
    }

    /// Whether similar tracks may follow the queue. Repeating the whole queue rules them out, since
    /// the queue would never loop back to its start with suggestions after it.
    pub fn suggestions_allowed(&self) -> bool {
        self.repeat != Repeat::All
    }

    /// Whether similar tracks follow the queue right now, which takes radio on and a repeat that
    /// allows them.
    pub fn suggesting(&self) -> bool {
        self.radio && self.suggestions_allowed()
    }

    pub fn toggle_radio(&mut self, cx: &mut Context<Self>) {
        self.radio = !self.radio;
        let radio = self.radio;
        self.settings
            .update(cx, |settings, cx| settings.set_radio(radio, cx));
        match radio {
            true => self.suggest_similar(true, cx),
            false => self.forget_similar(cx),
        }
    }

    fn forget_similar(&mut self, cx: &mut Context<Self>) {
        self.similar_classification = None;
        let waiting = !self.radio && self.autoplay_classification.take().is_some();
        self.seeded = None;
        self.suggest = None;
        self.queue.update(cx, |queue, cx| queue.clear_similar(cx));
        if waiting {
            self.resume_after_lookup(cx);
        }
        cx.notify();
    }

    /// The track the suggestions are drawn from, which is whatever is playing. It is the track
    /// the listener chose and it is playable by definition, so a station is never seeded from
    /// something at the end of the queue that will be skipped for being unavailable.
    fn seed(&self, cx: &Context<Self>) -> Option<Track> {
        self.queue.read(cx).current().cloned()
    }

    /// Fetches the station's next stretch once fewer than `station::LOOKAHEAD` tracks are left to
    /// play, so the queue never reaches its end while the provider has more. What the queue
    /// has already heard is left out. The station is the queue itself, so it goes on whether
    /// or not radio suggestions are on; a fetch that fails drops the continuation and hands the
    /// end of the queue back to `advance` through `stranded`.
    fn continue_station(&mut self, cx: &mut Context<Self>) {
        if self.topping.is_some()
            || self.classification.is_some()
            || self.station_wait.is_some()
            || !station::runs_low(self.queue.read(cx).ahead())
        {
            return;
        }
        let Some(station) = self.queue.read(cx).station().cloned() else {
            return;
        };
        if !station.origin.shelf().local() && Network::lost(cx) {
            return;
        }
        let Some(client) = self.client_for(station.origin.shelf(), cx) else {
            return;
        };

        let heard = self.queue.read(cx).ids();
        let features = self.features(station.origin.shelf(), cx);
        let seed = station.origin.clone();
        let token = station.next().clone();
        let skip_ai = self.skips_ai(cx);
        let include_videos = self.include_music_videos;
        let queue_generation = self.queue.read(cx).generation();
        self.topping = Some(StationFetch::Refill {
            _task: Io::global(cx).load_halted(
                async move {
                    let (mut tracks, next) = seed
                        .station(&*client, &features, Some(&token), skip_ai, include_videos)
                        .await?;
                    unheard(&mut tracks, &heard);
                    anyhow::Ok((tracks, next))
                },
                move |this, loaded, cx| {
                    this.topping = None;
                    cx.notify();
                    if this.queue.read(cx).station() != Some(&station) {
                        return;
                    }
                    if this.queue.read(cx).generation() != queue_generation {
                        this.continue_station(cx);
                        if this.topping.is_none() {
                            this.resume_after_lookup(cx);
                        }
                        return;
                    }
                    match loaded {
                        Ok((mut tracks, next)) => {
                            let pending =
                                station::recommendations(&mut tracks, this.include_music_videos);
                            if tracks.is_empty() && !pending.is_empty() {
                                this.resolve_pending(
                                    pending,
                                    &station.origin,
                                    RecommendationTarget::Refill {
                                        asked: station.clone(),
                                        next,
                                    },
                                    cx,
                                );
                            } else {
                                this.unanswered = 0;
                                let fresh = tracks.len();
                                this.resolve_pending(
                                    pending,
                                    &station.origin,
                                    RecommendationTarget::Context,
                                    cx,
                                );
                                let origin = station.origin.clone();
                                let next_station = station.clone().landed(fresh, next);
                                let applied = this.queue.update(cx, |queue, cx| {
                                    if !queue.advance_station(&station, next_station, cx) {
                                        return false;
                                    }
                                    if !tracks.is_empty() {
                                        queue.extend_context(tracks, origin, cx);
                                    }
                                    true
                                });
                                if applied
                                    && fresh > 0
                                    && this.track.is_none()
                                    && this.start_classification.is_none()
                                    && !(this.sought.is_some() && this.fetch.is_some())
                                    && this.queue.read(cx).has_next()
                                {
                                    this.follow_station(cx);
                                }
                            }
                        }
                        Err(error) => {
                            this.queue.update(cx, |queue, cx| {
                                queue.advance_station(&station, None, cx);
                            });
                            log::warn!("playback: cannot continue the station: {error:#}");
                        }
                    }
                    if this.queue.read(cx).station().is_none() && this.classification.is_none() {
                        this.station_gave_up(cx);
                    }
                },
                cx,
            ),
        });
    }

    /// Moves onto the station's stretch that just landed on an ended queue. A pause asked for in
    /// the gap, by the listener or a sleep timer, holds, so the stretch opens paused.
    fn follow_station(&mut self, cx: &mut Context<Self>) {
        let intent = self.intent;
        self.follow_queue(Start::Segue, cx);
        if !intent.sounds() && self.track.is_some() {
            self.intent = Intent::Pause;
        }
    }

    /// Asks for the station's next stretch again once `delay` has passed, unless the queue has
    /// left the station by then. Until it does, `continue_station` holds off and the queue plays
    /// what it has; a queue that ends meanwhile waits for the station, as it does for a fetch.
    fn wait_for_station(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.station_wait = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                this.station_wait = None;
                cx.notify();
                this.continue_station(cx);
                if this.topping.is_none() {
                    this.station_gave_up(cx);
                }
            })
            .ok();
        }));
    }

    /// Hands an ended queue on once the station stops covering it, whether its retries ran out,
    /// a page failed or it ran dry. A pause asked for while it waited, by the listener or a sleep
    /// timer, ends the queue rather than letting autoplay start something new, as a sleep timer
    /// does when it ends, and ends it whatever repeat was set to meanwhile so Play can restart it.
    fn station_gave_up(&mut self, cx: &mut Context<Self>) {
        if self.start_classification.is_some() || (self.sought.is_some() && self.fetch.is_some()) {
            return;
        }
        match self.intent {
            Intent::Pause if self.queue.read(cx).has_next() => {
                if self.track.is_none() {
                    self.follow_station(cx);
                }
            }
            Intent::Pause => self.finish_exhausted(cx),
            // a song queued by hand while the station waited plays next, as it would have
            Intent::Play if self.queue.read(cx).has_next() => self.resume_after_lookup(cx),
            Intent::Play => self.stranded(cx),
        }
    }

    /// Picks playback back up when the station that was covering the end of the queue stops
    /// answering, by putting the track that ended through `advance` again, which is where radio
    /// takes over. Does nothing while anything is still playing or waiting to.
    fn stranded(&mut self, cx: &mut Context<Self>) {
        if self.track.is_some() || self.queue.read(cx).has_next() {
            return;
        }
        let ended = self.seed(cx);
        self.advance(ended, cx);
    }

    /// A discarded batch must not prevent a fresh request for the same seed.
    fn retry_similar(&mut self, cx: &mut Context<Self>) {
        self.seeded = None;
        self.suggest_similar(false, cx);
    }

    /// Fills the suggestions from the current track's radio when radio is on and there are
    /// none, and tops them up once fewer than `station::LOOKAHEAD` tracks are left to play, so the
    /// next batch has arrived long before the queue reaches it. What is already queued is left
    /// out, and the provider's best `SIMILAR_LIMIT` of the rest are kept. A failure is shown
    /// only when `asked`, that is when the user just turned radio on, since a top-up failing
    /// on its own is retried at the next change.
    fn suggest_similar(&mut self, asked: bool, cx: &mut Context<Self>) {
        if !self.radio {
            return;
        }
        if !self.suggestions_allowed() {
            return self.forget_similar(cx);
        }
        let held = self.queue.read(cx).similar().count();
        if held > 0 && !station::runs_low(self.queue.read(cx).upcoming().len()) {
            return;
        }
        let Some(seed) = self.seed(cx) else {
            return self.forget_similar(cx);
        };
        let Some(id) = seed.id.clone() else {
            return self.forget_similar(cx);
        };
        if ListenMode::of_id(Some(&id)).live() || !self.stations(&id, cx) {
            return self.forget_similar(cx);
        }
        if self.seeded.as_ref() == Some(&id) {
            return;
        }
        let Some(shelf) = self.session.read(cx).catalog_shelf(&id) else {
            return self.forget_similar(cx);
        };
        if !shelf.local() && Network::lost(cx) {
            return;
        }
        let Some(radio) = self.features(shelf, cx).get::<dyn Radio>() else {
            return self.forget_similar(cx);
        };

        let queued = self.queue.read(cx).ids();
        let marks = self.ai_marks(shelf, cx);
        let queue_generation = self.queue.read(cx).generation();
        let include_videos = self.include_music_videos;
        self.seeded = Some(id.clone());
        let title = seed.name.clone();
        let origin = Origin::radio(&id).named(seed.name);
        self.suggest = Some(Io::global(cx).load(
            async move {
                let (tracks, _) = track_pages(&*radio, &id, &queued, marks, include_videos).await?;
                anyhow::Ok(tracks)
            },
            move |this, loaded, cx| match loaded {
                Ok(_)
                    if !this.suggesting()
                        || this.seed(cx).and_then(|track| track.id) != this.seeded => {}
                Ok(_) if this.queue.read(cx).generation() != queue_generation => {
                    this.retry_similar(cx);
                }
                Ok(mut tracks) => {
                    unheard(&mut tracks, &this.queue.read(cx).ids());
                    this.filter_recommendations(&mut tracks, &origin, true, cx);
                    tracks.truncate(SIMILAR_LIMIT);
                    this.queue.update(cx, |queue, cx| match held {
                        0 => queue.suggest(tracks, origin, cx),
                        _ => queue.extend_similar(tracks, origin, cx),
                    });
                }
                Err(error) => {
                    this.seeded = None;
                    log::warn!("playback: cannot load similar tracks: {error:#}");
                    crate::noted(&error, cx);
                    if asked && this.suggesting() {
                        Toasts::about(Outcome::Failed, "toast-similar-failed", title, cx);
                    }
                }
            },
            cx,
        ));
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Switches the repeat mode and remembers it in settings.
    pub fn set_repeat(&mut self, repeat: Repeat, cx: &mut Context<Self>) {
        if self.steer(|_| Command::Repeat(repeat), cx) {
            return;
        }
        if !self.listen_mode().reorders() {
            return;
        }
        if self.repeat == repeat {
            return;
        }
        if repeat != Repeat::Off && self.autoplay_classification.take().is_some() {
            self.resume_after_lookup(cx);
        }
        self.repeat = repeat;
        self.reline(cx);
        self.settings
            .update(cx, |settings, cx| settings.set_repeat(repeat, cx));
        if let Some(engine) = &self.engine {
            engine.repeat(repeat);
        }
        self.suggest_similar(false, cx);
        cx.notify();
    }

    /// Tells `engine` what the queue plays after the current track, as far as an edit from
    /// another app reaches, ahead of a load and whenever the queue changes.
    fn line_up(&self, engine: &dyn Player, cx: &App) {
        let queue = self.queue.read(cx);
        // the line ends at a song the provider cannot play, such as a local file, which another
        // engine plays in between
        // and before a song still to be looked up, which has no details to fetch it by yet
        let upcoming = queue
            .connect_upcoming()
            .take(lined_up(queue).min(queue.settled_ahead()))
            .collect();
        engine.lineup(upcoming);
    }

    /// Takes back the track lined up behind the current one, for a change that alters what
    /// follows it.
    fn unline(&mut self) {
        self.preloaded = None;
        self.lined = None;
        if let Some(engine) = self.active_engine() {
            engine.unline();
        }
    }

    pub fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        let repeat = match self.shown_repeat(cx) {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        self.set_repeat(repeat, cx);
    }

    /// A binary on/off flip for surfaces (tray, dock menu) that do not fit the three-way
    /// cycle the player bar's button drives; `One` counts as on and flips straight to `Off`.
    pub fn toggle_repeat(&mut self, cx: &mut Context<Self>) {
        let repeat = match self.shown_repeat(cx) {
            Repeat::Off => Repeat::All,
            Repeat::All | Repeat::One => Repeat::Off,
        };
        self.set_repeat(repeat, cx);
    }

    /// The repeat setting of the device that has playback, which is this app's own unless
    /// another device is being steered.
    pub fn shown_repeat(&self, cx: &App) -> Repeat {
        self.steered(cx).map_or(self.repeat, |remote| {
            remote.state.repeat.unwrap_or_default()
        })
    }

    /// Turns shuffle on or off, on the other device when one has playback.
    pub fn set_shuffle(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.steer(|_| Command::Shuffle(on.into()), cx) {
            return;
        }
        if !self.listen_mode().reorders() {
            return;
        }
        self.queue.update(cx, |queue, cx| queue.set_shuffle(on, cx));
    }

    /// Flips shuffle from what the player shows, which is the other device's when it has playback.
    pub fn toggle_shuffle(&mut self, cx: &mut Context<Self>) {
        self.set_shuffle(!self.shown_shuffle(cx), cx);
    }

    /// Moves the shuffle button on, from off to shuffle, smart shuffle and off again. Smart
    /// shuffle is left out where it cannot mix: for a queue that plays anything but a playlist
    /// or the liked songs, with no radio to draw from, in a listen together session and for
    /// another device.
    pub fn cycle_shuffle(&mut self, cx: &mut Context<Self>) {
        let standing = self.smart_standing(cx);
        match standing.after(self.shown_shuffle_mode(cx)) {
            Shuffle::Smart if self.listen_mode().reorders() => {
                self.queue
                    .update(cx, |queue, cx| queue.set_shuffle_mode(Shuffle::Smart, cx));
            }
            Shuffle::Smart => {}
            mode => self.set_shuffle(mode.shuffles(), cx),
        }
    }

    /// How the device that has playback shuffles. Smart shuffle left on shows as plain shuffle
    /// while this app plays something it cannot mix recommendations into.
    pub fn shown_shuffle_mode(&self, cx: &App) -> Shuffle {
        match self.steered(cx) {
            Some(remote) => remote.state.shuffle.unwrap_or_default(),
            None => self
                .smart_standing(cx)
                .shown(self.queue.read(cx).shuffle_mode()),
        }
    }

    /// What smart shuffle asks about the queue here before it mixes into it, as it stands now.
    pub(crate) fn smart_standing(&self, cx: &App) -> Standing {
        let collection = self
            .queue
            .read(cx)
            .context_origin()
            .filter(|origin| origin.takes_recommendations());
        Standing {
            collection: collection.is_some(),
            radio: collection.is_some_and(|origin| {
                logic::smart::offered(self.session.read(cx).features_of(origin.shelf()))
            }),
            together: self.together,
            elsewhere: self.steered(cx).is_some(),
        }
    }

    /// Whether the device that has playback shuffles, which is this app's queue unless another
    /// device is being steered.
    pub fn shown_shuffle(&self, cx: &App) -> bool {
        self.steered(cx).map_or_else(
            || self.queue.read(cx).shuffle(),
            |remote| remote.state.shuffle.is_some_and(Shuffle::shuffles),
        )
    }

    /// Decides what follows a track that ended: the same one on repeat-one, the queue's start
    /// on repeat-all, more radio when it is on and the queue ran out, else the next in line.
    fn advance(&mut self, ended: Option<Track>, cx: &mut Context<Self>) {
        // A station that ended at once would only end again, so repeat never sends it back
        if ListenMode::of(ended.as_ref()).live() {
            return self.segue_queue(cx);
        }
        match self.repeat {
            Repeat::One => {
                let repeat_track = ended.or_else(|| self.queue.read(cx).current().cloned());
                match repeat_track {
                    Some(track) if track.playable && self.is_track_pending(&track) => {
                        if self.track.is_none() {
                            self.defer_advance(cx);
                        }
                    }
                    Some(track) if track.playable => self.load_after(&track, Start::Segue, cx),
                    _ => self.segue_queue(cx),
                }
            }
            Repeat::All if !self.has_pending_deletions() && self.repeat_all_wraps(cx) => {
                self.fetch = None;
                self.rewind_if_playable(Start::Segue, cx);
            }
            Repeat::All if self.has_pending_deletions() => match automatic_advance_step(
                std::ops::Deref::deref(self.queue.read(cx)),
                Repeat::All,
                &self.pending_deletions,
                &self.current_owner,
            ) {
                AdvanceStep::Defer => {
                    if self.track.is_none() {
                        self.defer_advance(cx);
                    }
                }
                AdvanceStep::Wrap => {
                    self.fetch = None;
                    self.rewind_if_playable(Start::Segue, cx);
                }
                AdvanceStep::Next => self.segue_queue(cx),
                AdvanceStep::Stop => {
                    self.fetch = None;
                }
            },
            // The station's next stretch is on its way; playing resumes when it lands.
            _ if (self.topping.is_some()
                || self.classification.is_some()
                || self.station_wait.is_some()
                || self.start_classification.is_some()
                || (self.sought.is_some() && self.fetch.is_some()))
                && !self.queue.read(cx).has_next() => {}
            _ if self.radio && !self.queue.read(cx).has_next() => {
                let seed = ended
                    .or_else(|| self.track.clone())
                    .filter(|seed| seed.id.as_ref().is_some_and(|id| self.stations(id, cx)));
                match seed {
                    Some(seed) => self.extend_radio(&seed, cx),
                    None => self.segue_queue(cx),
                }
            }
            _ => self.segue_queue(cx),
        }
    }

    /// Ends a queue that has run out with repeat off, moving its last song to history so Play
    /// can start it over. Does nothing while a track is loaded or more is queued.
    fn finish_queue(&mut self, cx: &mut Context<Self>) {
        if self.repeat == Repeat::Off {
            self.finish_exhausted(cx);
        }
    }

    /// A track that already ended with repeat off stays ended even if the
    /// listener changes repeat while its autoplay request is in flight.
    fn finish_exhausted(&mut self, cx: &mut Context<Self>) {
        if self.track.is_none() && !self.queue.read(cx).has_next() {
            // a collection the listener asked for meanwhile is still on its way and keeps its
            // fetch; only an autoplay fetch, which has no press behind it, is let go
            if self.sought.is_none() {
                self.fetch = None;
            }
            self.cancel_station_work();
            self.queue.update(cx, |queue, cx| queue.finish(cx));
            cx.notify();
        }
    }

    fn segue_queue(&mut self, cx: &mut Context<Self>) {
        self.fetch = None;
        self.follow_queue(Start::Segue, cx);
    }

    /// Appends the seed's radio to the queue and moves on, or just moves on if it fails.
    fn extend_radio(&mut self, seed: &Track, cx: &mut Context<Self>) {
        let Some(id) = seed.id.clone() else {
            return self.next(cx);
        };
        let Some(shelf) = self.session.read(cx).catalog_shelf(&id) else {
            return self.next(cx);
        };
        let Some(radio) = self.features(shelf, cx).get::<dyn Radio>() else {
            return self.next(cx);
        };

        let origin = Origin::radio(&id).named(seed.name.clone());
        let heard = self.queue.read(cx).ids();
        let marks = self.ai_marks(shelf, cx);
        self.sought = None;
        let queue_generation = self.queue.read(cx).generation();
        let generation = self.starts;
        let current = self
            .queue
            .read(cx)
            .uid(QueuePosition::Current)
            .map(str::to_owned);
        let include_videos = self.include_music_videos;
        self.fetch = Some(Io::global(cx).load_halted(
            async move {
                let (tracks, _) = track_pages(&*radio, &id, &heard, marks, include_videos).await?;
                anyhow::Ok(tracks)
            },
            move |this, loaded, cx| {
                this.fetch = None;
                match loaded {
                    _ if this.track.is_some()
                        || this.starts != generation
                        || this.queue.read(cx).uid(QueuePosition::Current)
                            != current.as_deref() => {}
                    _ if this.queue.read(cx).generation() != queue_generation
                        || !this.radio
                        || this.repeat != Repeat::Off
                        || this.queue.read(cx).station().is_some()
                        || this.queue.read(cx).has_next() =>
                    {
                        this.resume_after_lookup(cx)
                    }
                    Ok(mut tracks) => {
                        let pending =
                            station::recommendations(&mut tracks, this.include_music_videos);
                        if tracks.is_empty() {
                            if pending.is_empty() {
                                return this.resume_after_lookup(cx);
                            }
                            return this.resolve_pending(
                                pending,
                                &origin,
                                RecommendationTarget::Segue,
                                cx,
                            );
                        }
                        this.leave_station(cx);
                        this.queue.update(cx, |queue, cx| {
                            queue.extend_context(tracks, origin.clone(), cx)
                        });
                        this.follow_queue(Start::Segue, cx);
                        this.resolve_pending(pending, &origin, RecommendationTarget::Context, cx);
                    }
                    Err(error) => {
                        log::warn!("playback: cannot extend radio: {error:#}");
                        this.resume_after_lookup(cx);
                    }
                }
            },
            cx,
        ));
    }

    fn follow_queue(&mut self, start: Start, cx: &mut Context<Self>) {
        if start == Start::Segue
            && self.has_pending_deletions()
            && automatic_advance_step(
                std::ops::Deref::deref(self.queue.read(cx)),
                Repeat::Off,
                &self.pending_deletions,
                &self.current_owner,
            ) == AdvanceStep::Defer
        {
            if self.track.is_none() {
                self.defer_advance(cx);
            }
            return;
        }
        let Some(track) = self.playable_next(cx) else {
            if start == Start::Segue && self.station_pending() {
                return;
            }
            return self.finish_queue(cx);
        };
        self.load_after(&track, start, cx);
    }

    /// The next playable track the queue has, dropping the ones that are not and skipping any
    /// shielded by an in-flight deletion check for the active owner. Reaching the suggestions
    /// means radio has taken over from the station the queue was playing.
    fn playable_next(&mut self, cx: &mut Context<Self>) -> Option<Track> {
        if self.has_pending_deletions()
            && !self
                .queue
                .read(cx)
                .upcoming()
                .any(|track| self.is_selectable(track))
        {
            return None;
        }
        loop {
            let suggested = self.queue.read(cx).next_is_suggested();
            let track = self.queue.update(cx, |queue, cx| queue.next(cx))?;
            if suggested {
                self.leave_station(cx);
            }
            if self.is_selectable(&track) {
                return Some(track);
            }
        }
    }

    fn follow_after(&mut self, track: Track, start: Start, cx: &mut Context<Self>) {
        if self.is_selectable(&track) {
            self.load_after(&track, start, cx);
            return;
        }
        if start == Start::Segue {
            self.follow_queue(start, cx);
            return;
        }
        if let Some(track) = self.playable_next(cx) {
            self.load_after(&track, start, cx);
        }
    }

    pub fn has_previous(&self, cx: &App) -> bool {
        self.track.is_some() || self.queue.read(cx).has_previous()
    }

    /// Whether the previous button restarts the track rather than going back: a few seconds
    /// past its lead-in, or nothing to go back to.
    fn restarts(&self, cx: &App) -> bool {
        if self.track.is_none() {
            return false;
        }
        !self.queue.read(cx).has_previous()
            || (self.listen_mode().holds_place()
                && self.live_position() > self.restart_at() + RESTART_WINDOW)
    }

    /// How the current track is listened to, which decides the rules of the queue around it.
    pub fn listen_mode(&self) -> ListenMode {
        ListenMode::of(self.track.as_ref())
    }

    /// The repeat that steers next and previous.
    fn repeat_in_effect(&self) -> Repeat {
        self.listen_mode().repeat(self.repeat)
    }

    /// Tunes in to the last station in the queue, which is what previous does on the first one.
    fn last_station(&mut self, cx: &mut Context<Self>) {
        let ahead = self.queue.read(cx).upcoming().len();
        if ahead == 0 {
            return;
        }
        self.fetch = None;
        let start = self.burst();
        let last = crate::QueuePosition::Upcoming(ahead - 1);
        let Some(track) = self.queue.update(cx, |queue, cx| queue.select(last, cx)) else {
            return;
        };
        self.load_after(&track, start, cx);
    }

    /// Whether `tracks` would put songs and radio stations in one queue, which never happens.
    pub fn mixes(&self, tracks: &[Track], cx: &App) -> bool {
        logic::live::mixes(tracks, self.queue.read(cx).current())
    }

    /// Stops a station rather than pausing it. Its stream is dropped, so nothing piles up while
    /// it is silent, and play tunes in again where the broadcast is by then.
    fn stop_live(&mut self, cx: &mut Context<Self>) {
        self.deferred_advance = None;
        self.deferred_open = None;
        self.intent = Intent::Pause;
        self.pressed = Some(Instant::now());
        if let Some(engine) = self.active_engine() {
            engine.stop();
        }
        if let Some(track) = self.track.take() {
            self.track = Some(track);
        }
        self.resume_at = Some(Duration::ZERO);
        self.resume_ready = false;
        self.state = PlaybackState::Paused;
        self.position = Duration::ZERO;
        self.clock.reset(Duration::ZERO, false);
        cx.notify();
    }

    /// Whether a station that just ended was cut off rather than refused. A station never ends
    /// on its own, so one that played for a while lost its connection and is tuned in again.
    /// One that ends at once would only end again, so it moves on like any track.
    fn dropped_live(&self) -> bool {
        self.listen_mode().live() && self.live_position() >= LIVE_RETUNE_AFTER
    }

    /// Where the current track's music starts, past an opening SponsorBlock skips.
    fn restart_at(&self) -> Duration {
        let current = self.track.as_ref().and_then(|track| track.id.as_ref());
        self.lead_in
            .as_ref()
            .filter(|(id, _)| current.is_some_and(|current| current == id.as_str()))
            .map_or(Duration::ZERO, |(_, at)| *at)
    }

    pub fn lead_in(&self) -> Option<&(String, Duration)> {
        self.lead_in.as_ref()
    }

    /// Records where the music of the track with this id starts, so a restart lands there and
    /// going back still works right after the opening was skipped. It notifies nothing.
    pub fn set_lead_in(&mut self, lead_in: Option<(String, Duration)>) {
        self.lead_in = lead_in;
    }

    /// Goes back to the start of the track or to the one before. During a preview it goes back
    /// to the listener's own track instead, as a stop does.
    pub fn previous(&mut self, cx: &mut Context<Self>) {
        if self.preview.is_some() {
            return self.stop_preview(cx);
        }
        self.call_off_retry();
        if self.steer_shown(
            |devices, remote, cx| {
                let state = &remote.state;
                match state.track.is_some() && state.live_position() > RESTART_WINDOW {
                    true => devices.seek_device(&remote.device.id, Duration::ZERO, cx),
                    false => devices.skip_device(&remote.device.id, false, cx),
                }
            },
            cx,
        ) {
            return;
        }
        let wrap = self.listen_mode().wraps_back() && !self.queue.read(cx).has_previous();
        if !wrap && self.restarts(cx) {
            // A seek leaves the song-radio seed and its pending first page in place.
            if self.sought.is_some() || self.start_classification.is_some() {
                self.cancel_collection_start(cx);
            }
            return self.seek(self.restart_at(), cx);
        }
        self.cancel_collection_start(cx);
        if wrap {
            return self.last_station(cx);
        }
        let start = self.burst();
        if self.has_pending_deletions()
            && !self
                .queue
                .read(cx)
                .past()
                .any(|track| self.is_selectable(track))
        {
            return;
        }
        while let Some(track) = self.queue.update(cx, |queue, cx| queue.previous(cx)) {
            if !self.is_track_pending(&track) {
                self.load_after(&track, start, cx);
                return;
            }
        }
    }

    /// Jumps within the queue of the device that still owns the displayed playback.
    pub fn jump_remote_queue(&self, pick: &crate::RemoteQueuePick, cx: &mut Context<Self>) {
        if let Some((devices, remote)) = self.steering(cx)
            && remote.device.id == pick.device
            && remote.state.context == pick.context
        {
            devices.update(cx, |devices, cx| devices.jump_queue(pick, cx));
            cx.notify();
        }
    }

    /// Selects a stable local occurrence; selecting current toggles playback. Unavailable or
    /// unreachable rows are rejected before moving the queue cursor so the current row and player
    /// stay intact.
    pub fn play_queue(&mut self, uid: &str, cx: &mut Context<Self>) {
        let pick = {
            let app: &App = cx;
            queue_pick(self.queue.read(app), uid, |track| {
                self.unreachable_reason(track, app)
            })
        };
        let Some(pick) = pick else {
            return;
        };
        let position = match pick {
            // the current row is the listener's own track, which a preview put aside
            QueuePick::ToggleCurrent if self.preview.is_some() => {
                return self.end_preview(End::Resumed, cx);
            }
            QueuePick::ToggleCurrent => return self.toggle_play(cx),
            QueuePick::Unavailable(track) => return self.unavailable(Some(&track), cx),
            QueuePick::Unreachable(reason) => {
                return Self::unreachable(reason, Start::Pick, cx);
            }
            QueuePick::Select(position) => position,
        };
        if self.queue_position_pending_deletion(position, cx) {
            return;
        }
        self.fetch = None;
        self.start_classification = None;
        self.starts += 1;
        let suggested = self.queue.read(cx).kind(position) == Some(crate::QueueKind::Suggested);
        let track = self
            .queue
            .update(cx, |queue, cx| queue.select(position, cx));
        let Some(track) = track else { return };
        if suggested {
            self.leave_station(cx);
        }
        self.load_after(&track, Start::Pick, cx);
    }

    /// Moves the queue on to the upcoming track at `index` and plays it from `at`, as a Musicat
    /// Session does when it moves to a track this queue already has, so the rest of it stays. A
    /// track refused by any synchronous load gate is rejected before changing shuffle or moving
    /// the queue cursor, returning whether a load was scheduled.
    pub(crate) fn play_upcoming_at(
        &mut self,
        index: usize,
        at: Duration,
        shuffle: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        let candidate = self.queue.read(cx).upcoming().nth(index).cloned();
        if !candidate
            .as_ref()
            .is_some_and(|track| self.accepts_transfer(track, cx))
        {
            return false;
        }
        use crate::QueuePosition;
        let position = QueuePosition::Upcoming(index);
        self.fetch = None;
        self.start_classification = None;
        self.starts += 1;
        let suggested = self.queue.read(cx).kind(position) == Some(crate::QueueKind::Suggested);
        let track = self
            .queue
            .update(cx, |queue, cx| queue.select(position, cx));
        let Some(track) = track else {
            return false;
        };
        if let Some(shuffle) = shuffle {
            self.queue
                .update(cx, |queue, cx| queue.set_shuffle(shuffle, cx));
        }
        if suggested {
            self.leave_station(cx);
        }
        self.load_from(&track, at, Start::Pick, cx)
    }

    /// Plays on. A restored track the engine does not hold yet, or one paused for longer than
    /// `STALE_PAUSE`, is loaded afresh at its position.
    pub fn resume(&mut self, cx: &mut Context<Self>) {
        if self.steer_playing(true, cx) {
            return;
        }
        if self.can_restart_queue(cx) {
            self.rewind_if_playable(Start::Pick, cx);
            return;
        }
        if let Some(id) = self
            .track
            .as_ref()
            .filter(|track| self.is_track_pending(track))
            .and_then(|track| track.id.clone())
        {
            request_pending_play(&mut self.intent, &mut self.deferred_load, &self.state, id);
            self.pressed = Some(Instant::now());
            cx.notify();
            return;
        }
        self.intent = Intent::Play;
        self.pressed = Some(Instant::now());
        if let Some(at) = self.resume_at {
            if !self.resume_ready {
                return self.reload_and_seek(at, cx);
            }
            self.resume_at = None;
            self.resume_ready = false;
        }
        if self
            .paused_at
            .take()
            .is_some_and(|since| since.elapsed().unwrap_or(STALE_PAUSE) >= STALE_PAUSE)
        {
            log::info!("playback: paused too long to trust the engine, reloading the track");
            return self.reload_and_seek(self.position, cx);
        }
        if let Some(engine) = self.active_engine() {
            engine.play();
            cx.notify();
        }
    }

    /// Loads the current track again at `at`. An outside song's engine may have been retired
    /// while it was paused, as an output rebuild does, and its load builds it again.
    fn reload_and_seek(&mut self, at: Duration, cx: &mut Context<Self>) {
        let Some(track) = self.track.clone() else {
            return;
        };
        if !reloads_without(self.lane(), self.active_engine().is_some()) {
            return;
        }
        self.reload(&track, at, Start::Pick, cx);
    }

    /// Loads the track already taken up again, as `load_track` does, keeping the occurrence it
    /// plays as: the queue's cursor may since sit on another copy of it, after a skip refused
    /// before it loaded, or on the same entry renamed by a queue edit. That holds for a reload
    /// that waits on a lookup too, while a reload turned down that passes over to another queue
    /// entry, another copy of the same song included, takes up that entry's own occurrence. It is
    /// the same track again, so a preview it is stays one.
    fn reload(&mut self, track: &Track, at: Duration, start: Start, cx: &mut Context<Self>) {
        self.reloading = true;
        self.load_track(track, at, start, cx);
    }

    /// Has the engine fetch the restored track and hold it paused at `resume_at`, so the first
    /// play is instant. Until it says so, play loads the track instead.
    fn prepare_resume(&mut self, cx: &mut Context<Self>) {
        self.resume_ready = false;
        let Some(at) = self.resume_at else {
            return;
        };
        let Some(track) = self.track.clone() else {
            return;
        };
        // the engine is asked for the track afresh below, or not at all, so what it said of an
        // earlier decoder for it is over either way
        if let Some(id) = track.id.as_ref()
            && self.signals.arrive(id, Arrival::Held)
        {
            cx.notify();
        }
        if self.is_track_pending(&track) {
            return;
        }
        // A station held paused would download the broadcast the whole time, so play tunes in
        let Some(id) = track
            .id
            .as_ref()
            .filter(|_| track.playable && ListenMode::of(Some(&track)).holds_place())
        else {
            return;
        };
        // an account song of a restored queue waits for the account to vouch for it, so a song
        // it lost is never fetched before the check drops it
        if (self.unvetted || self.vetting.is_some() || self.queue.read(cx).is_bare(id))
            && id.provider().is_some()
        {
            return;
        }
        // holding it paused asks its service for it, which the listener may have turned off or
        // which cannot be reached while offline
        if !may_request(id, self.outside_allowed) || self.reason(id, cx).is_some() {
            return;
        }
        let Some(engine) = self.engine_for(id) else {
            return;
        };
        self.line_up(engine, cx);
        engine.within(self.collection_for(id, cx).as_ref());
        match engine.load_paused_at(id, at) {
            Ok(request) => {
                self.play_request = Some(request);
                self.resume_ready = true;
                self.state = PlaybackState::Paused;
                self.position = at;
                self.clock.reset(at, false);
            }
            Err(error) => log::warn!(
                "playback: cannot prepare {} for resume: {error:#}",
                track.name
            ),
        }
        cx.notify();
    }

    /// Restores the last session's track and queue from settings, paused where it stopped.
    /// Only when nothing is playing or queued, and only for the provider that saved it.
    fn adopt(&mut self, cx: &mut Context<Self>) {
        // a listen together session plays through the queue, and the account's own comes back
        // once it is over
        if self.together || self.track.is_some() || !self.queue.read(cx).is_empty() {
            return;
        }
        let session = self.session.read(cx);
        let Some(slug) = session.playback_slug() else {
            return;
        };
        let account = session.saved_account();
        let reopened = session.reopened();
        let signed_in = matches!(session.state(), SessionState::SignedIn(_));
        let Some(mut resume) = self.settings.update(cx, |settings, cx| {
            settings.resume_for(slug, account.as_deref(), reopened, signed_in, cx)
        }) else {
            return;
        };
        resume.keep(|id| !id.is_station());
        // The queue shows straight away, unchecked, and `vet` asks the account about its songs
        // once it can, dropping any it may no longer play. Only the account's own songs are its
        // to answer for; an outside song never reaches it.
        self.unvetted = resume.ids().any(|id| id.provider().is_some());
        self.take_up(resume, HashMap::new(), cx);
    }

    /// Asks the account about a restored queue it has not vouched for yet, showing its songs as
    /// the account has them now, and drops the ones it may no longer play when the provider's
    /// answers are whole. An unanswered check is asked again at the next sign-in or reconnect.
    /// The restored song is held ready to play only once the answer is in.
    fn vet(&mut self, cx: &mut Context<Self>) {
        // the queue on show during a listen together session is the session's
        if self.together {
            return;
        }
        // A check or lookup still out, perhaps with a client a reconnect replaced, asks again
        // once it answers rather than run alongside a new one, whose request would only add to
        // the old one still running.
        if self.vetting.is_some() || self.looking_up.is_some() {
            self.recovered = true;
            return;
        }
        // a sign-in or reconnect asks again about the tracks the last lookups missed
        self.missed.clear();
        self.asked_again = None;
        self.recovered = false;
        if !self.unvetted {
            return self.look_up_bare(cx);
        }
        let session = self.session.read(cx);
        let Some(client) = session.client() else {
            return;
        };
        let account = session.saved_account();
        // a track kept by id alone is asked about as it is looked up
        let asked: Vec<String> = self
            .queue
            .read(cx)
            .known_ids()
            .iter()
            .filter_map(TrackId::provider)
            .map(str::to_owned)
            .collect();
        self.unvetted = false;
        if asked.is_empty() {
            return self.look_up_bare(cx);
        }
        let checked: HashSet<String> = asked.iter().cloned().collect();
        let replacements = self.queue.read(cx).replacements();
        self.vetting = Some(Io::global(cx).load(
            async move { client.tracks_by_id(&asked).await },
            move |this: &mut Self, read, cx| {
                this.vetting = None;
                let recovered = std::mem::take(&mut this.recovered);
                let session = this.session.read(cx);
                // a sign-in that came while this was out asks about its own queue now
                if session.saved_account() != account {
                    if recovered {
                        this.vet(cx);
                    }
                    return;
                }
                // the queue on show belongs to a listen together session started meanwhile, and
                // the listener's own is checked once it comes back
                if this.together {
                    this.unvetted = true;
                    return;
                }
                // an answer about a queue the listener has since replaced is not this one's
                if this.queue.read(cx).replacements() != replacements {
                    return this.vet(cx);
                }
                // Only a provider whose answers are whole says a song is gone by leaving it
                // out; any other may have failed to look it up. A song queued since the check
                // was asked is not in it either way.
                let whole = session.answers_whole();
                match read {
                    Ok(read) if whole || !read.is_empty() => {
                        let gone: Vec<TrackId> = this
                            .queue
                            .read(cx)
                            .ids()
                            .into_iter()
                            .filter(|_| whole)
                            .filter(|id| {
                                id.provider().is_some_and(|song| {
                                    checked.contains(song) && !read.contains_key(song)
                                })
                            })
                            .collect();
                        this.queue.update(cx, |queue, cx| {
                            queue.refresh(|id| read.get(&id.to_string()), cx);
                            if !this.include_music_videos {
                                queue.filter_radio(cx);
                            }
                        });
                        if !this.include_music_videos {
                            this.reline(cx);
                        }
                        // the paused song shows as the account has it now too, its audio kept
                        let current = this
                            .track
                            .as_ref()
                            .and_then(|track| track.id.as_ref()?.provider())
                            .and_then(|song| read.get(song))
                            .cloned();
                        if let Some(fresh) = current {
                            this.refresh_track(&fresh, cx);
                        }
                        if !gone.is_empty() {
                            this.remove_from_queue(&gone, cx);
                        }
                        // a pick waiting on a row the check just answered plays now, as nothing
                        // else is left to look up for it
                        this.play_bare_current(cx);
                        // a recovery while this was out asks again about what was missed
                        match recovered {
                            true => this.vet(cx),
                            false => this.look_up_bare(cx),
                        }
                    }
                    answered => {
                        if let Err(error) = answered {
                            log::warn!(
                                "playback: cannot check the queue restored offline: {error:#}"
                            );
                        }
                        this.unvetted = true;
                        // the network or the session came back meanwhile, so the check is asked
                        // again now, of the client there is now
                        if recovered {
                            return this.vet(cx);
                        }
                        // the tracks kept by id alone are looked up all the same
                        this.look_up_bare(cx);
                    }
                }
            },
            cx,
        ));
    }

    /// Looks up the next batch of the tracks a restored queue kept by id alone, the current one
    /// and the soonest first, so they show and play as the account has them now. Each answer
    /// asks for the next batch, until none is left. A track the account dropped goes when its
    /// answers are whole; one a partial answer left out stays bare and is asked about again at
    /// the next sign-in or reconnect, as is a batch that failed.
    fn look_up_bare(&mut self, cx: &mut Context<Self>) {
        // a lookup asked for while the restored queue is checked waits for the check to answer
        if !self.may_look_up(cx) || self.looking_up.is_some() || self.vetting.is_some() {
            return;
        }
        let missed = &self.missed;
        let ids = self.queue.read(cx).bare(BARE_BATCH, |id| {
            id.provider().is_some() && !missed.contains(id)
        });
        if ids.is_empty() {
            return;
        }
        let session = self.session.read(cx);
        let Some(client) = session.client() else {
            return;
        };
        let account = session.saved_account();
        let asked: Vec<String> = ids
            .iter()
            .filter_map(TrackId::provider)
            .map(str::to_owned)
            .collect();
        let replacements = self.queue.read(cx).replacements();
        self.looking_up = Some(Io::global(cx).load(
            async move { client.tracks_by_id(&asked).await },
            move |this: &mut Self, read, cx| {
                this.looking_up = None;
                let recovered = std::mem::take(&mut this.recovered);
                let session = this.session.read(cx);
                // the queue on show belongs to a listen together session started meanwhile, and
                // the listener's own is looked up once it comes back
                if session.saved_account() != account || this.together {
                    // a sign-in that came while this was out asks about its own queue now
                    if recovered && !this.together {
                        this.vet(cx);
                    }
                    return;
                }
                // an answer about a queue the listener has since replaced is not this one's, and
                // a recovery or a check owed meanwhile, as after listen together, goes first
                if this.queue.read(cx).replacements() != replacements {
                    return match recovered {
                        true => this.vet(cx),
                        false => this.look_up_bare(cx),
                    };
                }
                let whole = session.answers_whole();
                let read = match read {
                    Ok(read) => read,
                    Err(error) => {
                        log::warn!("playback: cannot look up the restored queue: {error:#}");
                        this.missed.extend(ids);
                        this.play_bare_current(cx);
                        // the network or the session came back meanwhile, so what was missed is
                        // asked again
                        match recovered {
                            true => this.vet(cx),
                            false => this.look_up_bare(cx),
                        }
                        return;
                    }
                };
                let (gone, missed): (Vec<TrackId>, Vec<TrackId>) = ids
                    .into_iter()
                    .filter(|id| id.provider().is_some_and(|song| !read.contains_key(song)))
                    .partition(|_| whole);
                this.missed.extend(missed);
                this.queue.update(cx, |queue, cx| {
                    queue.refresh(|id| read.get(&id.to_string()), cx);
                    if !this.include_music_videos {
                        queue.filter_radio(cx);
                    }
                });
                if !this.include_music_videos {
                    this.reline(cx);
                }
                if !gone.is_empty() {
                    this.remove_from_queue(&gone, cx);
                }
                this.play_bare_current(cx);
                match recovered {
                    true => this.vet(cx),
                    false => this.look_up_bare(cx),
                }
            },
            cx,
        ));
    }

    /// Whether tracks kept by id alone can be looked up, now or once the check of the restored
    /// queue answers: signed in, and no listen together session showing its own queue.
    fn may_look_up(&self, cx: &App) -> bool {
        !self.together && self.session.read(cx).client().is_some()
    }

    /// Whether `track` is the current one and still to be looked up, with a lookup able to
    /// answer for it, so loading it waits rather than hand an engine a song with no details.
    fn awaits_details(&self, track: &Track, cx: &App) -> bool {
        let queue = self.queue.read(cx);
        let Some(id) = track.id.as_ref().filter(|id| id.provider().is_some()) else {
            return false;
        };
        queue.current_bare()
            && queue.current().and_then(|current| current.id.as_ref()) == Some(id)
            && !self.missed.contains(id)
            && self.may_look_up(cx)
    }

    /// Takes up the current track once its lookup has answered, or failed, as the one to play,
    /// and plays it when the listener pressed play meanwhile. One the account could not answer
    /// for plays as it was saved, as it would offline.
    pub(super) fn play_bare_current(&mut self, cx: &mut Context<Self>) {
        let current = self.queue.read(cx).current().cloned();
        // the playing copy takes the details it gained, keeping a length the engine reported
        if let Some(fresh) = current.clone() {
            match self.track.as_ref() {
                Some(track) if track.id == fresh.id && track.duration.is_zero() => {
                    self.track = Some(fresh);
                    cx.notify();
                }
                Some(track) if track.id == fresh.id => self.refresh_track(&fresh, cx),
                _ => {}
            }
        }
        if !self.resume_ready && self.resume_at.is_some() && self.deferred_load.is_none() {
            self.prepare_resume(cx);
        }
        let Some(id) = self.deferred_load.clone() else {
            return;
        };
        let waiting = current.as_ref().and_then(|track| track.id.as_ref()) == Some(&id)
            && self.track.as_ref().and_then(|track| track.id.as_ref()) == Some(&id);
        if !waiting || self.awaits_details(&current.unwrap_or_default(), cx) {
            return;
        }
        self.deferred_load = None;
        if self.intent.sounds() {
            self.reload_and_seek(self.position, cx);
        }
    }

    /// Restores a saved queue the account was asked about, its songs as `read` has them now.
    fn take_up(&mut self, resume: Resume, read: HashMap<String, Track>, cx: &mut Context<Self>) {
        let at = Duration::from_secs_f32(resume.position.max(0.));
        let revived = self.queue.update(cx, |queue, cx| {
            let revived = queue.revive(resume, cx);
            queue.refresh(|id| read.get(&id.to_string()), cx);
            if !self.include_music_videos {
                queue.filter_radio(cx);
            }
            revived.and_then(|_| queue.current().cloned())
        });
        let Some(track) = revived else {
            return;
        };
        self.take_up_occurrence(&track, cx);
        self.track = Some(track);
        self.state = PlaybackState::Paused;
        self.position = at;
        self.clock.reset(at, false);
        self.stored = at;
        self.resume_at = Some(at);
        self.prepare_resume(cx);
    }

    /// Writes the position to settings for resuming, every few seconds or when `force`d.
    fn remember(&mut self, force: bool, cx: &mut Context<Self>) {
        // the listener's own place was put aside with its queue, and comes back with it, and a
        // preview's place is never the listener's to come back to
        if self.together || self.preview.is_some() {
            return;
        }
        // a station has no place to come back to, so the next launch tunes in afresh
        let position = match self.listen_mode().holds_place() {
            true => self.position,
            false => Duration::ZERO,
        };
        if !force && position.abs_diff(self.stored) < RESUME_STEP {
            return;
        }
        self.stored = position;
        let seconds = position.as_secs_f32();
        self.settings
            .update(cx, |settings, cx| settings.set_resume_position(seconds, cx));
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) {
        if self.steer_playing(false, cx) {
            return;
        }
        if !self.listen_mode().holds_place() {
            return self.stop_live(cx);
        }
        self.deferred_advance = None;
        self.deferred_open = None;
        // The clock stops with the press, not when the engine gets round to answering it, which a
        // read blocked on the network can hold up. The pause it reports puts it where it stopped.
        if self.clock_runs() {
            let at = self.live_position();
            self.position = at;
            self.clock.reset(at, false);
        }
        self.intent = Intent::Pause;
        self.pressed = Some(Instant::now());
        if let Some(engine) = self.active_engine() {
            engine.pause();
            cx.notify();
        } else if self.deferred_load.is_some() {
            cx.notify();
        }
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.steered(cx) {
            self.steer_playing(!remote.state.playing, cx);
            return;
        }
        match self.wants_playing() {
            true => self.pause(cx),
            false => self.resume(cx),
        }
    }

    pub fn sleep(&self) -> Option<Sleep> {
        self.sleep
    }

    /// Replaces the active sleep request, dropping its timer task when cancelled or superseded.
    /// A timer that runs out while music plays pauses it and says so on a toast, and calls off
    /// a start still on its way.
    pub fn set_sleep(&mut self, sleep: Option<Sleep>, cx: &mut Context<Self>) {
        if sleep == Some(Sleep::EndOfTrack) {
            self.unline();
        }
        self.sleep = sleep;
        self.sleep_task = match sleep {
            Some(Sleep::After(after)) => Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(after).await;
                this.update(cx, |this, cx| {
                    this.sleep = None;
                    if this.wants_playing() {
                        Toasts::show(Outcome::Info, "toast-sleep-ended", cx);
                    }
                    // the track a preview put aside stays paused once the preview is over
                    if let Some(preview) = this.preview.as_mut() {
                        preview.hush();
                    }
                    this.call_off_starts(cx);
                    this.pause(cx);
                    cx.notify();
                })
                .ok();
            })),
            _ => None,
        };
        cx.notify();
    }

    /// Ends an end-of-track sleep request once its track has ended, holding the next track
    /// paused, and says so on a toast. It counts as a pause press, so the play a gapless join
    /// already sent for the next track is dropped rather than reported as a new listen.
    fn doze(&mut self, cx: &mut Context<Self>) {
        Toasts::show(Outcome::Info, "toast-sleep-ended", cx);
        self.sleep = None;
        self.sleep_task = None;
        self.intent = Intent::Pause;
        self.pressed = Some(Instant::now());
        self.call_off_starts(cx);
        let Some(track) = self.playable_next(cx) else {
            // A pending radio page must not wake playback after the timer expires.
            self.leave_station(cx);
            return self.finish_queue(cx);
        };
        self.take_up_occurrence(&track, cx);
        self.track = Some(track);
        self.resume_at = Some(Duration::ZERO);
        self.remember(true, cx);
        self.prepare_resume(cx);
    }

    /// Calls off every start still on its way as a sleep timer ends, a folder still being read
    /// included, since each would play once it lands.
    fn call_off_starts(&mut self, cx: &mut Context<Self>) {
        self.cancel_collection_start(cx);
        self.sleeps += 1;
    }

    /// Moves to the next playable track and holds it paused without fetching it, so play loads
    /// it then. Leaves nothing loaded when the queue has run out.
    fn hold_next(&mut self, cx: &mut Context<Self>) {
        self.fetch = None;
        // a seek still pending on the track that failed says nothing about the next one
        self.seek_target = None;
        let next = self.playable_next(cx);
        self.loaded = None;
        if let Some(track) = &next {
            self.take_up_occurrence(track, cx);
        }
        self.track = next;
        if self.track.is_some() {
            self.hold(Duration::ZERO, cx);
            self.remember(true, cx);
        }
    }

    /// Keeps the current track paused at `at` without asking the engine for it, so play loads
    /// it from there.
    fn hold(&mut self, at: Duration, cx: &mut Context<Self>) {
        if let Some(id) = self.track.as_ref().and_then(|track| track.id.as_ref()) {
            self.signals.arrive(id, Arrival::Held);
        }
        self.intent = Intent::Pause;
        self.state = PlaybackState::Paused;
        self.position = at;
        self.clock.reset(at, false);
        self.resume_at = Some(at);
        self.resume_ready = false;
        cx.notify();
    }

    /// Whether the engine reporting `reported` answers a press the user has since reversed.
    fn overtaken(&self, reported: Intent) -> bool {
        self.intent.overtakes(
            reported,
            self.deferred_load.is_some(),
            self.pressed.map(|pressed| pressed.elapsed()),
        )
    }

    /// Whether the user wants the current track playing, whatever the engine has managed so
    /// far. A transport control reads this; anything that follows the sound reads `state`.
    pub fn wants_playing(&self) -> bool {
        self.intent == Intent::Play && self.track.is_some()
    }

    /// What a play button for the current track shows. `Some(true)` is pause and `Some(false)`
    /// is play, and pressing either goes to `toggle_play`. `None` means nothing is loaded that a
    /// press could resume, so the button starts its tracks instead.
    pub fn control(&self) -> Option<bool> {
        self.has_active_playback().then(|| self.wants_playing())
    }

    /// Whether a play press with no track loaded starts the finished queue over instead of
    /// doing nothing.
    pub fn can_restart_queue(&self, cx: &App) -> bool {
        self.fetch.is_none()
            && self.track.is_none()
            && self.queue.read(cx).current().is_none()
            && self.queue.read(cx).has_previous()
    }

    /// Starts `origin` once its tracks are loaded. Local files are left to the library table.
    pub fn play_origin(&mut self, origin: Origin, cx: &mut Context<Self>) {
        if origin.fetched() {
            self.gather(origin, false, cx);
        }
    }

    /// Turns shuffle on and plays `origin` from a random track once its tracks are loaded.
    pub fn shuffle_origin(&mut self, origin: Origin, cx: &mut Context<Self>) {
        if origin.fetched() {
            self.gather(origin, true, cx);
        }
    }

    /// The play button of a collection page: pauses or resumes when the queue came from it,
    /// starts it otherwise.
    pub fn toggle_origin(&mut self, origin: &Origin, cx: &mut Context<Self>) {
        match self.playing_from(origin, cx) {
            Some(_) => self.toggle_play(cx),
            None => self.play_origin(origin.clone(), cx),
        }
    }

    /// Moves to `position`. While playing, the clock parks there until the engine reports
    /// audio from it. An engine whose seeks interrupt one another takes a newer one at once. A restored track
    /// not yet held by the engine only moves its resume point.
    pub fn seek(&mut self, position: Duration, cx: &mut Context<Self>) {
        self.seeks
            .record(local_seek(self.local, self.preview.is_some()));
        if self.steer_shown(
            |devices, remote, cx| devices.seek_device(&remote.device.id, position, cx),
            cx,
        ) {
            return;
        }
        if !self.listen_mode().holds_place() {
            return;
        }
        if self.resume_at.is_some() {
            self.resume_at = Some(position);
            if self.resume_ready
                && let Some(engine) = self.active_engine()
            {
                engine.seek(position);
            }
            self.position = position;
            self.clock.reset(position, false);
            self.remember(true, cx);
            self.on_sync_seeked(cx);
            cx.notify();
            return;
        }
        if self.active_engine().is_none() {
            return;
        }
        // The clock parks at the target; the engine's Seeked starts it again once audio from
        // there is playing. A loading or paused engine takes the seek at once and reports the
        // position with its Playing, so only a playing one needs the seek tracked. A loading
        // engine keeps only the latest target itself, and the audio thread merges seeks that
        // queue up behind a slow reopen.
        self.position = position;
        self.clock.reset(position, false);
        self.seek_target = Some(position);
        if self.state == PlaybackState::Loading && self.play_request.is_none() {
            cx.notify();
            return;
        }
        let playing = self.state == PlaybackState::Playing;
        let parked = playing && self.seek_in_flight.is_some() && !self.interruptible_seek();
        log::debug!(
            "playback: seek to {position:?} while {:?}{}",
            self.state,
            match parked {
                true => ", parked behind the one in flight",
                false => "",
            }
        );
        match (playing, parked) {
            (true, true) => self.seek_next = Some(position),
            (true, false) => {
                self.seek_in_flight = Some(position);
                self.stale_positions = 0;
                self.send_seek(position);
            }
            (false, _) => self.send_seek(position),
        }
        cx.notify();
    }

    /// A seek blocked on the network must never hold a newer scrub behind it, on an engine
    /// whose seeks can interrupt one another.
    fn interruptible_seek(&self) -> bool {
        self.active_engine()
            .is_some_and(|engine| engine.interrupts_seeks())
    }

    fn send_seek(&self, position: Duration) {
        if let Some(engine) = self.active_engine() {
            engine.seek(position);
        }
    }

    /// Sends the seek that queued up behind the one that just landed. It was counted in `seeks`
    /// when it was asked for, so it goes out as this app's own doing, or a listen-together session would
    /// share a seek the session itself made as the listener's.
    fn follow_up_seek(&mut self, cx: &mut Context<Self>) {
        if let Some(next) = self.seek_next.take() {
            self.locally(cx, |this, cx| this.seek(next, cx));
        }
    }

    /// Seeks to a share of the track, as the progress bar asks.
    pub fn seek_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        if self.steered(cx).is_some() {
            let (_, total) = self.shown_time(cx);
            return self.seek(total.mul_f32(fraction.clamp(0., 1.)), cx);
        }
        let Some(total) = self
            .track
            .as_ref()
            .map(|track| track.duration)
            .filter(|total| !total.is_zero())
        else {
            return;
        };

        let position = Duration::from_secs_f32(total.as_secs_f32() * fraction.clamp(0., 1.));
        self.seek(position, cx);
    }

    /// Whether sound is moving now: playing, and not parked behind a seek that has yet to land.
    pub fn sounding(&self) -> bool {
        self.state == PlaybackState::Playing && self.clock.since.is_some()
    }

    /// The queue occurrence the current track plays as, which tells two plays of the same song
    /// apart.
    pub fn occurrence<'a>(&self, cx: &'a App) -> Option<&'a str> {
        self.queue.read(cx).play_uid()
    }

    /// The queue occurrence of the track last taken up to play or held. Unlike
    /// [`Self::occurrence`] it stays put through a skip refused before it loads, through queue
    /// edits and through reloads, so it names the play being heard.
    pub fn loaded_occurrence(&self) -> Option<&str> {
        self.loaded.as_deref()
    }

    /// Notes the occurrence `track` is taken up to play or held as, before it replaces the
    /// current track. Every path that takes up a queue entry calls it, a load or a hold alike;
    /// one that only refreshes the track it has keeps the occurrence as it is.
    pub(super) fn take_up_occurrence(&mut self, track: &Track, cx: &App) {
        let queue = self.queue.read(cx);
        let cursor = queue.current().and_then(|current| current.id.as_ref());
        let cursor = cursor.zip(queue.current_uid());
        let had = self.track.as_ref().and_then(|track| track.id.as_ref());
        self.loaded = taken_up(cursor, had, track.id.as_ref(), self.loaded.take());
        self.plays = self.plays.wrapping_add(1);
    }

    /// Names the play being heard. It holds through seeks, pauses, a length the engine corrects
    /// and a reload that recovers the same play, and changes on every play taken up afresh: a
    /// pick, a skip, an advance, repeat-one or repeat-all coming round to the same song, and a
    /// restored or held track. A restart from the previous button seeks, so it keeps the play.
    pub(crate) fn lyrics_play_id(&self) -> u64 {
        self.plays
    }

    /// A reload can keep the same lyrics play while changing the encoded media.
    pub(crate) fn lyrics_request(&self) -> Option<music::PlayRequest> {
        self.play_request
    }

    /// Evidence of the recording heard here now, for a lyrics report, taken without reading
    /// it. Only an account's song heard on this device's own engine under the play request
    /// taken up last answers; a file, a station, an outside song, a preview, a pending or
    /// replaced load, a track another device plays and an engine that cannot name its file all
    /// answer `None`. The position is where the output is, not the shown clock.
    pub(crate) fn lyrics_audio(&self, cx: &App) -> Option<music::AudioEvidence> {
        if self.preview.is_some() || self.steered(cx).is_some() {
            return None;
        }
        let id = self.track.as_ref()?.id.as_ref()?;
        heard_evidence(self.engine.as_deref(), id, self.play_request)
    }

    /// How many seeks the listener asked for since launch.
    pub fn seeks(&self) -> u64 {
        self.seeks.listener
    }

    /// Changes on listener and incoming seeks, including commands waiting for a load.
    pub fn seek_revision(&self) -> u64 {
        self.seeks.revision
    }

    /// A remote seek waiting for audio must supersede previews as soon as it arrives.
    pub(crate) fn queue_remote_seek(&mut self, cx: &mut Context<Self>) {
        self.seeks.record(true);
        cx.notify();
    }

    /// How many tracks played out to their end since launch.
    pub fn ends(&self) -> u64 {
        self.ends
    }

    /// How many tracks failed to load and were given up on since launch.
    pub fn fails(&self) -> u64 {
        self.given_up.count
    }

    /// The track given up on last after it failed to load.
    pub fn given_up(&self) -> Option<&TrackId> {
        self.given_up.last.as_ref()
    }

    /// How many starts and fetches were asked for since launch.
    pub fn starts(&self) -> u64 {
        self.starts
    }

    /// Claims the next start for work that gathers its tracks elsewhere, such as a folder's
    /// Shuffle. A collection fetch still pending is dropped, since this request is newer. The
    /// work starts its tracks only while [`Self::holds`] still answers yes for the claim.
    pub(crate) fn claim_start(&mut self) -> Claim {
        self.fetch = None;
        self.start_classification = None;
        self.starts += 1;
        Claim {
            starts: self.starts,
            sleeps: self.sleeps,
        }
    }

    /// Whether work that claimed a start may still start its tracks: nothing else was started
    /// since, and no sleep timer ran out.
    pub(crate) fn holds(&self, claim: Claim) -> bool {
        claim.starts == self.starts && claim.sleeps == self.sleeps
    }

    pub fn state(&self) -> &PlaybackState {
        &self.state
    }

    /// The entity notified on every position report, which `Playback` itself is not. Observe it
    /// as well as `Playback` to follow the position as it moves.
    pub fn ticks(&self) -> &Entity<PositionTick> {
        &self.ticks
    }

    /// Tells the observers of `ticks` that the position moved.
    fn tick(&self, cx: &mut App) {
        self.ticks.update(cx, |_, cx| cx.notify());
    }

    /// The position as last reported or asked for. It only moves on events.
    pub fn position(&self) -> Duration {
        self.position
    }

    /// The position right now: the clock while playing, else `position`. Never past the end.
    pub fn live_position(&self) -> Duration {
        let live = match self.clock_runs() {
            true => self.clock.now(),
            false => self.position,
        };
        match self.track.as_ref().map(|track| track.duration) {
            Some(total) if !total.is_zero() => live.min(total),
            _ => live,
        }
    }

    /// Whether the shown position moves on its own: the engine is playing and no pause has been
    /// pressed since that it has yet to answer.
    fn clock_runs(&self) -> bool {
        self.state == PlaybackState::Playing && self.intent.sounds()
    }

    pub fn track(&self) -> Option<&Track> {
        self.track.as_ref()
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.state, PlaybackState::Loading)
    }

    /// Whether a track is loaded, whatever it is doing.
    fn has_active_playback(&self) -> bool {
        self.track.is_some()
            && matches!(
                self.state,
                PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Loading
            )
    }

    pub fn volume(&self) -> f32 {
        self.level
    }

    /// Whether the shown playback device is silent.
    pub fn muted(&self, cx: &App) -> bool {
        self.shown_volume(cx) <= MUTE_THRESHOLD
    }

    /// Toggles mute using the volume of the current playback device.
    pub fn toggle_muted(&mut self, cx: &mut Context<Self>) {
        self.set_muted(!self.muted(cx), cx);
    }

    /// Mutes or restores the shown playback device without saving the temporary level.
    pub fn set_muted(&mut self, muted: bool, cx: &mut Context<Self>) {
        let target = self.steered(cx).map(|remote| remote.device.id);
        let current = self.shown_volume(cx);
        let Some(level) = self.mute.change(muted, current, target) else {
            return;
        };
        self.apply_volume(level, false, cx);
    }

    /// Updates mute memory when the steered device reports its volume.
    pub(crate) fn reported_steered_volume(&mut self, device: &str, level: f32) {
        self.mute.reported_volume(device, level);
    }

    /// The gain the volume applies, 1 at full volume.
    pub fn volume_gain(&self) -> f32 {
        gain(self.level)
    }

    pub fn set_volume(&mut self, level: f32, cx: &mut Context<Self>) {
        self.mute.volume_changed();
        self.apply_volume(level, true, cx);
    }

    /// Changes the volume on the shown device and optionally remembers it as the preference.
    fn apply_volume(&mut self, level: f32, remember: bool, cx: &mut Context<Self>) {
        self.sliding = None;
        if let Some((devices, steered)) = self.steering(cx) {
            devices.update(cx, |devices, cx| {
                devices.set_volume(&steered.device.id, level.clamp(0., 1.), cx)
            });
            cx.notify();
            return;
        }
        self.level = level.clamp(0., 1.);
        if remember {
            self.settings
                .update(cx, |settings, cx| settings.set_volume(self.level, cx));
        }
        self.apply_gain();
        cx.notify();
    }

    /// Follows the volume slider while it is dragged: the level is heard at once, but nothing is
    /// saved and no observer wakes, since nearly every view and the media controls observe
    /// playback. The caller repaints itself, and calls `end_volume_slide` when the slider is let go.
    /// Another device that has playback is sent the level at most every `VOLUME_SEND`, since each
    /// change is a request it takes its time to answer.
    pub fn slide_volume(&mut self, level: f32, cx: &App) {
        let level = level.clamp(0., 1.);
        self.mute.volume_changed();
        let steering = self.steering(cx);
        let steered = steering
            .as_ref()
            .map(|(_, steered)| steered.device.id.clone());
        let (device, mut sent) = match self.sliding.take() {
            Some(slide) => (slide.device, slide.sent),
            None => (steered.clone(), None),
        };
        if let (Some((devices, _)), Some(id)) = (&steering, &device)
            && device == steered
            && sent.is_none_or(|sent| sent.elapsed() >= VOLUME_SEND)
        {
            devices.read(cx).control(id, Command::Volume(level));
            sent = Some(Instant::now());
        }
        // only a drag that began here and still is here is heard here
        let here = device.is_none() && steered.is_none();
        self.sliding = Some(Slide {
            level,
            device,
            sent,
        });
        if !here {
            return;
        }
        self.level = level;
        self.apply_gain();
    }

    /// Saves the level the slider was let go at and tells every observer, once per drag. A drag
    /// goes only to the device it started on, so one whose playback moved meanwhile is dropped.
    pub fn end_volume_slide(&mut self, cx: &mut Context<Self>) {
        let Some(slide) = self.sliding.take() else {
            return;
        };
        let steered = self.steered(cx).map(|steered| steered.device.id);
        if slide.device != steered {
            cx.notify();
            return;
        }
        self.set_volume(slide.level, cx);
    }

    /// Turns the volume by `steps` notches of `VOLUME_STEP` from the level shown, which is the
    /// other device's level while one is steered.
    pub fn nudge_volume(&mut self, steps: i8, cx: &mut Context<Self>) {
        let level = volume_after(self.shown_volume(cx), steps);
        self.set_volume(level, cx);
    }

    /// Moves `SEEK_STEP` forward or back through the shown track, stopping at its start and end.
    /// Seeks the other device while one is steered, and does nothing without a track.
    pub fn skip(&mut self, forward: bool, cx: &mut Context<Self>) {
        let (shown, total) = self.shown_time(cx);
        if total.is_zero() {
            return;
        }
        let at = match self.steered(cx) {
            Some(_) => shown,
            None => self.seek_target.unwrap_or_else(|| self.live_position()),
        };
        self.seek(seek_target(at, total, forward), cx);
    }

    /// Sends the gain for the current level to both engines.
    fn apply_gain(&self) {
        let level = gain(self.level);
        if let Some(engine) = self.engine.as_ref() {
            engine.set_gain(level);
        }
        if let Some(engine) = self.local_engine.as_ref() {
            engine.set_gain(level);
        }
        if let Some(engine) = self.outside_engine.as_ref() {
            engine.player.set_gain(level);
        }
    }

    pub fn normalisation(&self) -> bool {
        self.normalisation
    }

    pub fn gapless(&self) -> bool {
        self.gapless
    }

    pub fn transcode(&self) -> Transcode {
        self.transcode
    }

    pub fn quality(&self) -> Quality {
        self.quality
    }

    pub fn keep_tracks(&self) -> bool {
        self.keep_tracks
    }

    pub fn cache_gb(&self) -> u32 {
        self.cache_gb
    }

    /// What the cache and the downloads take on disk, in bytes, as last measured.
    pub fn usage(&self) -> Option<(u64, u64)> {
        self.usage
    }

    /// Measures what the cache and the downloads take on disk, off the main thread.
    pub fn measure_storage(&mut self, cx: &mut Context<Self>) {
        self.measure(cx);
    }

    /// Removes cached tracks and kept pages for the active storage scope, downloads aside, and
    /// measures the vault again after.
    pub fn clear_cache(&mut self, cx: &mut Context<Self>) {
        let vault = self.vault.clone();
        match self.session.read(cx).storage_scope() {
            StorageScope::Account { provider, account } => {
                let scope = format!("{provider}/{account}");
                let pages = crate::kept_pages::forget(Some(scope));
                let artist_pages = crate::artist_cache::forget(Some(
                    crate::artist_cache::Scope::of(provider, &account),
                ));
                let clear = vault.shelf(provider).within(account).defer_cache_clear();
                self.remove(cx, move || {
                    clear();
                    pages();
                    artist_pages();
                });
            }
            StorageScope::None => {}
            StorageScope::All => {
                let pages = crate::kept_pages::forget(None);
                let artist_pages = crate::artist_cache::forget(None);
                self.remove(cx, move || {
                    vault.forget();
                    pages();
                    artist_pages();
                });
            }
        }
    }

    /// Runs `work` off the main thread after the removal before it, held until it is done
    /// whatever is measured meanwhile, then measures the vault again.
    fn remove(&mut self, cx: &mut Context<Self>, work: impl FnOnce() + Send + 'static) {
        let before = self.removing.take();
        let removal = cx.background_executor().spawn(async move {
            if let Some(before) = before {
                before.await;
            }
            work();
        });
        self.removing = Some(removal.shared());
        self.measure(cx);
    }

    /// Measures the vault for the active storage scope off the main thread, once any removal
    /// under way is done, and keeps the usage it answers.
    fn measure(&mut self, cx: &mut Context<Self>) {
        let scope = self.session.read(cx).storage_scope();
        if matches!(scope, StorageScope::Account { .. }) && self.vault.unlocking() {
            self.usage = None;
            self.measure_after_unlock = true;
            return;
        }
        self.measure_after_unlock = false;
        let measured = scope.clone();
        let vault = self.vault.clone();
        let removing = self.removing.clone();
        self.measuring = Some(cx.spawn(async move |this, cx| {
            if let Some(removing) = removing {
                removing.await;
            }
            let usage = cx
                .background_executor()
                .spawn(async move {
                    match scope {
                        StorageScope::Account { provider, account } => {
                            vault.shelf(provider).within(account).usage()
                        }
                        StorageScope::None => (0, 0),
                        StorageScope::All => vault.usage(),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if this.session.read(cx).storage_scope() != measured {
                    return;
                }
                if this.usage != Some(usage) {
                    this.usage = Some(usage);
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Changes how many gigabytes the cache of played tracks may take. A lower limit evicts
    /// the least recently played tracks right away. Downloads do not count toward it.
    pub fn set_cache_gb(&mut self, gb: u32, cx: &mut Context<Self>) {
        let (low, high) = crate::vault::CACHE_GB_RANGE;
        let gb = gb.clamp(low, high);
        if self.cache_gb == gb {
            return;
        }
        self.cache_gb = gb;
        self.settings
            .update(cx, |settings, cx| settings.set_cache_gb(gb, cx));
        let vault = self.vault.clone();
        let bytes = crate::vault::bytes(gb);
        self.resize = Some(cx.background_spawn(async move { vault.set_limit(bytes) }));
        cx.notify();
    }

    /// Fetches all of a streaming track into the downloads without playing it, through the
    /// engine that would play it. `None` while there is no streaming engine.
    pub fn download(
        &self,
        id: &str,
        progress: music::Fraction,
    ) -> Option<BoxFuture<'static, Result<()>>> {
        self.engine
            .as_deref()
            .map(|engine| engine.download(&TrackId::Provider(id.to_owned()), progress))
    }

    /// Whether a streaming track plays with no network, which takes a download the provider can
    /// open offline. Until the vault has its key the engine cannot tell which tracks are
    /// downloaded, so the list of downloads answers for it, and the engine waits for the key.
    fn plays_offline(&self, id: &str, cx: &App) -> bool {
        let Some(engine) = self.engine.as_deref() else {
            return false;
        };
        let track = TrackId::Provider(id.to_owned());
        match self.vault.unlocking() {
            true => engine.plays_offline(&track) && crate::downloads::downloaded(id, cx),
            false => engine.plays_offline(&track),
        }
    }

    /// What checks and removes streaming downloads on a blocking thread, for the pass that
    /// works through delayed releases. `None` until the engine can inspect the unlocked shelf.
    pub(crate) fn releases(&self) -> Option<Arc<dyn music::Releases>> {
        self.engine
            .as_deref()
            .filter(|_| self.vault.unlocked())
            .and_then(|engine| engine.releases())
    }

    /// Removes the download of a streaming track.
    pub fn discard(&self, id: &str) {
        if let Some(engine) = self.engine.as_deref() {
            engine.discard(&TrackId::Provider(id.to_owned()));
        }
    }

    /// Removes the download of a streaming track the provider no longer serves, with its
    /// cached copies, so it does not play offline either.
    pub fn revoke(&self, id: &str) {
        if let Some(engine) = self.engine.as_deref() {
            engine.revoke(&TrackId::Provider(id.to_owned()));
        }
    }

    /// The vault downloads and the cache share, for removing every download at once.
    pub fn vault(&self) -> &Arc<Vault> {
        &self.vault
    }

    /// Rewrites the downloads `ids` that are still sealed as plain files, for a provider that
    /// keeps plain downloads. `None` while there is no streaming engine.
    pub fn unseal(&self, ids: Vec<String>) -> Option<BoxFuture<'static, ()>> {
        let ids = ids.into_iter().map(TrackId::Provider).collect();
        self.engine.as_deref().map(|engine| engine.unseal(ids))
    }

    /// Turns caching played tracks on or off. Turning it off also removes every cached track,
    /// and downloads stay.
    pub fn set_keep_tracks(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.keep_tracks == on {
            return;
        }
        self.keep_tracks = on;
        self.vault.set_caching(on);
        self.settings
            .update(cx, |settings, cx| settings.set_keep_tracks(on, cx));
        if !on {
            self.clear_cache(cx);
        }
        cx.notify();
    }

    pub fn set_gapless(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.gapless == on {
            return;
        }
        self.gapless = on;
        self.settings
            .update(cx, |settings, cx| settings.set_gapless(on, cx));
        self.retune(false, cx);
    }

    /// Changes how a converting server is asked to send tracks. The current track reloads in the
    /// new format where it was.
    pub fn set_transcode(&mut self, transcode: Transcode, cx: &mut Context<Self>) {
        if self.transcode == transcode {
            return;
        }
        self.transcode = transcode;
        self.settings
            .update(cx, |settings, cx| settings.set_transcode(transcode, cx));
        self.retune(true, cx);
    }

    /// Changes the stream level asked of a streaming service. The current track reloads at the
    /// new level where it was.
    pub fn set_quality(&mut self, quality: Quality, cx: &mut Context<Self>) {
        if self.quality == quality {
            return;
        }
        self.quality = quality;
        self.settings
            .update(cx, |settings, cx| settings.set_quality(quality, cx));
        self.retune(true, cx);
    }

    pub fn set_normalisation(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.normalisation == on {
            return;
        }
        self.normalisation = on;
        self.settings
            .update(cx, |settings, cx| settings.set_normalisation(on, cx));
        self.retune(false, cx);
    }

    /// Hands the changed settings to the running engines. One that cannot take them is rebuilt.
    /// With `refetch` the streaming engine reloads the current track at the new ask where it
    /// stands, since what it fetched is at the old one.
    fn retune(&mut self, refetch: bool, cx: &mut Context<Self>) {
        let tuning = self.tuning();
        // both engines drop what they fetched or lined up ahead at the old ask
        if refetch {
            self.preloaded = None;
            self.lined = None;
        }
        // the song playing is reloaded by its own engine alone
        let reload = reloads_after_retune(
            refetch,
            self.lane() == Some(Lane::Outside),
            self.outside_allowed,
        );
        if self
            .local_engine
            .as_ref()
            .is_some_and(|engine| !engine.retune(tuning))
        {
            self.restart_output(Lane::Local, None, cx);
        }
        match self
            .outside_engine
            .as_ref()
            .map(|engine| engine.player.retune(tuning))
        {
            Some(false) => self.restart_output(Lane::Outside, None, cx),
            // the new ask dropped its fetch, so a song still loading would never arrive
            Some(true) if reload == Some(Lane::Outside) => {
                self.reopen(Lane::Outside, None, false, cx)
            }
            _ => {}
        }
        match self.engine.as_ref().map(|engine| engine.retune(tuning)) {
            Some(false) => self.restart_output(Lane::Account, None, cx),
            Some(true) if reload == Some(Lane::Account) => {
                self.reopen(Lane::Account, None, false, cx)
            }
            _ => {}
        }
        cx.notify();
    }

    /// The settings the engines play with.
    fn tuning(&self) -> Tuning {
        Tuning {
            normalisation: self.normalisation,
            gapless: self.gapless,
            ask: Ask {
                quality: self.quality,
                transcode: self.transcode,
            },
        }
    }

    /// Rebuilds every running engine on the audio device it should play on now, as when the
    /// device is chosen in settings.
    pub(crate) fn restart_outputs(&mut self, cx: &mut Context<Self>) {
        self.restart_output(Lane::Account, None, cx);
        self.restart_output(Lane::Local, None, cx);
        self.restart_output(Lane::Outside, None, cx);
    }

    /// Rebuilds the streaming engine when it plays through a program that stays on the device it
    /// opened, so it moves to the system's new default output as Musicat's own stream did.
    pub(crate) fn follow_default_output(&mut self, cx: &mut Context<Self>) {
        if !self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.keeps_device())
        {
            return;
        }
        log::info!("playback: the system default output moved, restarting the streaming engine");
        self.restart_output(Lane::Account, None, cx);
    }

    /// Rebuilds the streaming engine when it plays through a program that takes the chosen
    /// output device only as it starts, so it moves on or off that device as it comes or goes.
    pub(crate) fn follow_chosen_output(&mut self, cx: &mut Context<Self>) {
        if !self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.takes_device_at_start())
        {
            return;
        }
        log::info!("playback: the chosen output came or went, restarting the streaming engine");
        self.restart_output(Lane::Account, None, cx);
    }

    /// Rebuilds the engine of `lane`, if it is running, on the audio device it
    /// should play on now. The engine of the current track reloads it where the clock stood,
    /// playing if it was and held paused there if it was not; the other one, or one with nothing
    /// loaded, comes back empty, so its stream still reopens at the device's new rate. A failed
    /// track is left as it is.
    fn restart_output(
        &mut self,
        lane: Lane,
        heard: Option<(TrackId, Duration)>,
        cx: &mut Context<Self>,
    ) {
        self.reopen(lane, heard, true, cx);
    }

    /// Reloads the current track where it stands on the engine of `lane`, as
    /// [`Self::restart_output`] says, rebuilding that engine first when `rebuild` is set.
    fn reopen(
        &mut self,
        lane: Lane,
        heard: Option<(TrackId, Duration)>,
        rebuild: bool,
        cx: &mut Context<Self>,
    ) {
        if self.engine_of(lane).is_none() {
            return;
        }
        let playback = match lane {
            Lane::Account => self.session.read(cx).playback(),
            Lane::Local => self.session.read(cx).local_playback(),
            Lane::Outside => self
                .outside_engine
                .as_ref()
                .and_then(|engine| self.session.read(cx).outside_playback(&engine.service)),
        };
        let Some(playback) = playback else {
            return;
        };
        let current = self
            .track
            .clone()
            .filter(|track| track.id.is_some() && Some(lane) == self.lane());
        // what the output had played beats the clock, which kept running while the device
        // switched and would put the reload past the start of a track that just began
        let at = heard
            .filter(|(id, _)| current.as_ref().and_then(|track| track.id.as_ref()) == Some(id))
            .map(|(_, at)| at)
            .unwrap_or_else(|| self.live_position());
        // a play the engine has yet to confirm, as when the output it woke had to reopen,
        // still plays on the new one, and a pause it has yet to confirm, as while a read blocks
        // on the network, stays paused on it
        let playing = self.intent.carries(&self.state);
        // the engine holds a paused track where it stood as it starts, as it does a restored one
        // whatever the engine held is gone or about to be, so play goes through the gated load
        // at `resume_at` until a new hold says otherwise
        if current.is_some() {
            self.play_request = None;
            self.load = None;
            self.preloaded = None;
            self.lined = None;
            self.resume_at = (playing == Some(false)).then_some(at);
            self.resume_ready = false;
        }

        match (rebuild, lane) {
            (false, _) => self.prepare_resume(cx),
            (true, Lane::Local) => {
                log::info!("playback: restarting the audio engine");
                self.local_task = None;
                retire(self.local_engine.take());
                self.start_local_engine(playback, cx);
            }
            (true, Lane::Account) => {
                log::info!("playback: restarting the audio engine");
                self.task = None;
                retire(self.engine.take());
                self.start_engine(playback, cx);
            }
            // built again by the next load of one of its songs, the reload just below included
            (true, Lane::Outside) => {
                log::info!("playback: restarting the outside engine");
                self.outside_task = None;
                retire(self.outside_engine.take().map(|engine| engine.player));
            }
        }
        // the same track again, so a preview it is stays one
        if let Some(track) = current
            && playing == Some(true)
        {
            self.reload(&track, at, Start::Pick, cx);
        }
    }

    /// Whether a track's failure is the session having gone stale, in which case the session
    /// reconnects and playback continues from `rebind`.
    fn ask_for_reconnect(&mut self, cx: &mut Context<Self>) -> bool {
        if self.track.is_none() {
            return false;
        }
        self.awaiting_reconnect = self
            .session
            .update(cx, |session, cx| session.reconnect_if_stale(cx));
        self.awaiting_reconnect
    }

    /// Moves playback onto a fresh engine, as after a reconnect, and resumes where it was if it
    /// was playing, loading to play, or waiting to.
    fn rebind(&mut self, playback: Arc<dyn PlaybackFactory>, cx: &mut Context<Self>) {
        // a reconnect was asked for by a track that was loading; a pause pressed since, or one
        // the engine has yet to confirm, stays paused on the new engine
        let state = match self.awaiting_reconnect {
            true => PlaybackState::Loading,
            false => self.state.clone(),
        };
        let resume = self.intent.carries(&state) == Some(true);
        self.awaiting_reconnect = false;
        let at = self.live_position();
        self.task = None;
        self.engine = None;
        self.preloaded = None;
        // a file playing on through the reconnect keeps what its own engine lined up
        self.lined.take_if(|id| Lane::of(id) == Lane::Account);
        self.blocked_until = None;
        // a file or an outside song playing now goes on as it was; only the account's own moves
        let ours = self.on_account();
        if ours && self.track.is_some() {
            self.resume_at = Some(at);
        }
        self.start_engine(playback, cx);
        if ours && resume {
            self.resume(cx);
        }
    }

    /// What an engine starts with: the settings and the handles every engine shares.
    fn config(&self) -> PlaybackConfig {
        PlaybackConfig {
            tuning: self.tuning(),
            position_interval: POSITION_INTERVAL,
            gain: gain(self.level),
            equalizer: self.equalizer.clone(),
            meter: self.meter.clone(),
            analyzer: self.analyzer.clone(),
            vault: Some(self.vault.clone()),
        }
    }

    /// Builds the streaming engine and starts pumping its events.
    fn start_engine(&mut self, playback: Arc<dyn PlaybackFactory>, cx: &mut Context<Self>) {
        let (engine, events) = playback.start(self.config());

        self.listen(events, Lane::Account, cx);
        engine.repeat(self.repeat);
        self.engine = Some(engine);
        self.refused = None;
        if self.on_account() {
            self.state = PlaybackState::Idle;
            self.position = Duration::ZERO;
            self.clock.reset(Duration::ZERO, false);
        }
        self.prepare_resume(cx);
        cx.notify();
    }

    fn start_local_engine(&mut self, playback: Arc<dyn PlaybackFactory>, cx: &mut Context<Self>) {
        let (engine, events) = playback.start(self.config());

        self.listen(events, Lane::Local, cx);
        self.local_engine = Some(engine);
        self.prepare_resume(cx);
    }

    /// Shows `fresh` as the playing track when it is a newer copy of the same one, leaving the
    /// audio alone. The length the engine reported stays, since positions are measured against it,
    /// and so does who queued it when the copy does not say.
    pub(crate) fn refresh_track(&mut self, fresh: &Track, cx: &mut Context<Self>) {
        let Some(track) = self.track.as_ref().filter(|track| track.id == fresh.id) else {
            return;
        };
        let mut fresh = Track {
            duration: track.duration,
            ..fresh.clone()
        };
        if fresh.meta.added_by.is_none() {
            fresh
                .meta
                .edit(|meta| meta.added_by.clone_from(&track.meta.added_by));
        }
        if track == &fresh {
            return;
        }
        self.track = Some(fresh);
        cx.notify();
    }

    /// Applies rescanned tags without restarting audio; a moved file reopens at the same position.
    fn refresh_local_metadata(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.track.as_ref() else {
            return;
        };
        let Some(track) = previous
            .id
            .as_ref()
            .and_then(|id| self.session.read(cx).refreshed_local_track(id))
            .cloned()
        else {
            return;
        };
        if previous == &track {
            return;
        }
        let moved = previous.id != track.id;
        if moved
            && track.playable
            && let Some(id) = track.id.as_ref()
        {
            self.load = None;
            self.seek_in_flight = None;
            self.seek_next = None;
            self.seek_target = None;
            if self.is_track_pending(&track) {
                self.halt();
                self.wait_for_file(id.clone(), self.position, cx);
            } else {
                let playing = self.intent.sounds()
                    && matches!(self.state, PlaybackState::Playing | PlaybackState::Loading);
                self.intent = match playing {
                    true => Intent::Play,
                    false => Intent::Pause,
                };
                self.resume_ready = !playing;
                self.clock.reset(self.position, false);
                if let Some(engine) = self.engine_for(id) {
                    let reopened = match playing {
                        true => engine.load(id, self.position, false),
                        false => engine.load_paused_at(id, self.position),
                    };
                    match reopened {
                        Ok(request) => self.play_request = Some(request),
                        Err(error) => {
                            self.track = Some(track);
                            return self.failed(
                                format!("cannot reopen a moved local track: {error:#}"),
                                cx,
                            );
                        }
                    }
                }
            }
        }
        self.track = Some(track);
        self.preloaded = None;
        self.remember(true, cx);
        cx.notify();
    }

    /// Pumps an engine's events into `on_backend_event` until the engine is dropped. It is the
    /// engine `lane` plays through from here on, so what the one before it said of the sound of
    /// its tracks is dropped: the new one holds none of those decoders.
    fn listen(&mut self, mut events: Box<dyn PlaybackEvents>, lane: Lane, cx: &mut Context<Self>) {
        if self.signals.forget(|id| Lane::of(id) == lane) {
            cx.notify();
        }
        let task = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.on_backend_event(event, lane, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
        match lane {
            Lane::Account => self.task = task,
            Lane::Local => self.local_task = task,
            Lane::Outside => self.outside_task = task,
        }
    }

    /// Applies what an engine reports. Events from the engine not playing the current track,
    /// or about another track, are dropped, so a late event from a previous load cannot move
    /// the clock.
    fn on_backend_event(&mut self, event: BackendEvent, lane: Lane, cx: &mut Context<Self>) {
        // an engine whose output has to reopen is rebuilt whether it plays the current track
        // or sits idle, since a dead engine would take the next track and play nothing
        if let BackendEvent::OutputChanged { heard } = event {
            self.restart_output(lane, heard, cx);
            return;
        }
        // what an engine says of a track's sound is kept or dropped for whichever track it
        // names, before the filters below, since a queued track reports before it plays
        if self.signals.hear(&event) {
            cx.notify();
        }
        if matches!(event, BackendEvent::Signal { .. }) {
            return;
        }
        // another app asked the engine for something, which Devices carries out as it does a
        // command over Connect. It reads playback while it runs, so it waits for this update.
        if let BackendEvent::Commanded(command) = event {
            if let Some(devices) = self.devices.as_ref().and_then(|devices| devices.upgrade()) {
                cx.defer(move |cx| devices.update(cx, |devices, cx| devices.run(command, cx)));
            }
            return;
        }
        if lane != self.lane().unwrap_or(Lane::Account) {
            return;
        }
        let current_id = self.track.as_ref().and_then(|track| track.id.as_ref());
        if !accepts_event(&event, current_id, self.play_request) {
            return;
        }
        // a track that would not load, or broke off, plays through no decoder
        if let BackendEvent::Unavailable { id: Some(id), .. } = &event
            && self.signals.forget(|known| known == id)
        {
            cx.notify();
        }
        if self.preview_event(&event, cx) {
            return;
        }
        if matches!(
            event,
            BackendEvent::Ended { .. } | BackendEvent::Unavailable { .. }
        ) {
            self.play_request = None;
        }
        // Pause and resume can acknowledge a transport change at the previous decoder's
        // position. Keep the latest target until the replacement decoder is ready.
        let pending = self.seek_target.filter(|_| self.interruptible_seek());
        if let Some(target) = pending
            && (matches!(event, BackendEvent::Position { .. })
                || matches!(event, BackendEvent::Seeked { at, .. } if at != target))
        {
            return;
        }
        match event {
            // A Loading with the current id is the engine restarting the load at a seek
            // target, so a seek queued behind it must survive.
            BackendEvent::Position { .. }
            | BackendEvent::Length { .. }
            | BackendEvent::Downloaded { .. }
            | BackendEvent::Loading { .. } => {}
            BackendEvent::Paused { .. } if pending.is_some() => {}
            BackendEvent::Playing { at, .. } if pending.is_some_and(|target| at != target) => {}
            BackendEvent::Playing { .. }
            | BackendEvent::Paused { .. }
            | BackendEvent::Seeked { .. } => {
                self.seek_in_flight = None;
            }
            _ => {
                self.seek_in_flight = None;
                self.seek_next = None;
            }
        }
        match event {
            // rebuilt or kept before the filters above
            BackendEvent::OutputChanged { .. }
            | BackendEvent::Signal { .. }
            | BackendEvent::Commanded(_) => {}
            BackendEvent::Unavailable { .. }
            | BackendEvent::Throttled { .. }
            | BackendEvent::Unsubscribed { .. }
            | BackendEvent::Blocked
                if self.resume_ready =>
            {
                self.resume_ready = false;
                self.state = PlaybackState::Paused;
                log::warn!("playback: cannot hold the restored track, waiting for play");
            }
            BackendEvent::Playing { .. } if self.overtaken(Intent::Play) => {
                log::debug!("playback: ignoring a play the user has since paused");
            }
            BackendEvent::Paused { .. } if self.overtaken(Intent::Pause) => {
                log::debug!("playback: ignoring a pause the user has since undone");
            }
            BackendEvent::Loading { at, .. } => {
                self.state = PlaybackState::Loading;
                self.position = at;
                self.clock.reset(at, false);
            }
            BackendEvent::Playing { at, .. } => {
                let started = self.state != PlaybackState::Playing;
                self.heard = self.track.as_ref().and_then(|track| track.id.clone());
                self.intent = Intent::Play;
                self.pressed = None;
                self.state = PlaybackState::Playing;
                self.paused_at = None;
                self.failures = 0;
                self.throttles = 0;
                self.position =
                    self.clock
                        .landed(at, &mut self.seek_target, pending.is_some(), true);
                if started {
                    self.tell(PlaybackEvent::StartedPlayback, cx);
                }
                self.on_sync_playing(cx);
                self.follow_up_seek(cx);
            }
            BackendEvent::Paused { at, .. } => {
                let at = pending.unwrap_or(at);
                self.intent = Intent::Pause;
                self.pressed = None;
                self.state = PlaybackState::Paused;
                self.paused_at = Some(SystemTime::now());
                self.position = at;
                self.clock.reset(at, false);
                self.remember(true, cx);
                self.tell(PlaybackEvent::Paused, cx);
                self.on_sync_paused(cx);
                self.follow_up_seek(cx);
            }
            BackendEvent::Seeked { at, .. } => {
                let running = self.clock_runs();
                self.position =
                    self.clock
                        .landed(at, &mut self.seek_target, pending.is_some(), running);
                self.remember(true, cx);
                self.tell(PlaybackEvent::Seeked, cx);
                self.on_sync_seeked(cx);
                self.follow_up_seek(cx);
            }
            BackendEvent::Position { at, .. } => {
                let mut failed = false;
                if self.seek_in_flight.is_some() {
                    self.stale_positions += 1;
                    if self.stale_positions <= STALE_POSITIONS {
                        return;
                    }
                    log::warn!("playback: the seek did not land, carrying on from {at:?}");
                    self.seek_in_flight = None;
                    failed = true;
                }
                self.position = at;
                match (self.clock_runs(), failed) {
                    (true, true) => self.clock.reset(at, true),
                    (true, false) => self.clock.correct(at),
                    (false, _) => self.clock.reset(at, false),
                }
                self.remember(false, cx);
                self.preload_next(at, cx);
                self.tick(cx);
                // a report that only moves the clock reaches the observers of `ticks` alone
                if !failed {
                    return;
                }
                self.follow_up_seek(cx);
            }
            BackendEvent::Downloaded { .. } => self.preload_upcoming(false, cx),
            BackendEvent::Length { duration, .. } => {
                if let Some(track) = self.track.as_mut()
                    && !duration.is_zero()
                    && track.duration != duration
                {
                    track.duration = duration;
                }
            }
            // an end already on its way when the listener stopped the station moves nowhere
            BackendEvent::Ended { .. } if self.listen_mode().live() && !self.intent.sounds() => {}
            BackendEvent::Ended { .. } if self.dropped_live() => {
                let Some(station) = self.track.clone() else {
                    return;
                };
                log::info!("playback: the station stopped sending, tuning in again");
                // a fresh load, since the station's decoder is gone and a seamless one would
                // resume nothing
                self.load_after(&station, Start::Retry, cx);
            }
            BackendEvent::Ended { .. } => {
                let ended = self.track.take();
                // the load of the track that ended is long done; a load `advance` schedules
                // takes its place, which says whether anything takes over the engine
                self.load = None;
                self.ends += 1;
                self.state = PlaybackState::Idle;
                self.position = Duration::ZERO;
                self.clock.reset(Duration::ZERO, false);
                self.on_sync_stopped();
                self.tell(PlaybackEvent::EndedPlayback, cx);
                match self.sleep == Some(Sleep::EndOfTrack) {
                    true => self.doze(cx),
                    false => {
                        self.advance(ended, cx);
                        // The engine may have joined a track the app no longer plays: one taken
                        // out as this one ended, too late for the unline, or one that became
                        // unreachable once lined up. With no load taking over, nothing may sound
                        // while the app waits for what comes next, such as a station's next page
                        // or the details of a restored track, or finds that nothing does.
                        if self.load.is_none()
                            && let Some(engine) = self.engine_of(lane)
                        {
                            engine.stop();
                        }
                    }
                }
            }
            BackendEvent::SteppedBack { .. } => {
                self.track = None;
                self.state = PlaybackState::Idle;
                self.position = Duration::ZERO;
                self.clock.reset(Duration::ZERO, false);
                self.on_sync_stopped();
                self.tell(PlaybackEvent::EndedPlayback, cx);
                if let Some(track) = self.queue.update(cx, |queue, cx| queue.previous(cx)) {
                    self.load_after(&track, Start::Segue, cx);
                }
            }
            BackendEvent::Throttled { .. } => self.throttled(cx),
            // only the account's session can go stale; an outside song failing is about that song
            BackendEvent::Unavailable { .. }
                if lane == Lane::Account && self.ask_for_reconnect(cx) =>
            {
                self.state = PlaybackState::Loading;
                log::warn!("playback: the provider went stale, waiting for a reconnect");
            }
            BackendEvent::Unavailable { timed_out, .. } => {
                let failed = self.track.take();
                self.give_up(failed.as_ref().and_then(|track| track.id.clone()));
                let target = failed.as_ref().and_then(song_target);
                let name = failed
                    .as_ref()
                    .map_or_else(|| "?".to_owned(), |track| track.name.clone());
                log::warn!(
                    "playback: {name} failed to load, backing off {}s",
                    KEY_COOLDOWN.as_secs()
                );
                self.blocked_until = Some(Instant::now() + KEY_COOLDOWN);
                self.failures = self.failures.saturating_add(1);
                self.state = PlaybackState::Idle;
                self.position = Duration::ZERO;
                self.clock.reset(Duration::ZERO, false);
                self.on_sync_stopped();
                let exhausted = self.failures >= FAILURE_LIMIT;
                if let Some(id) = self.failed_toast.take() {
                    Toasts::close(id, cx);
                }
                match exhausted {
                    true => {
                        log::warn!("playback: {FAILURE_LIMIT} tracks failed in a row, stopping");
                        Toasts::show(
                            Outcome::Failed,
                            match timed_out {
                                true => "toast-playback-timed-out",
                                false => "toast-playback-stopped",
                            },
                            cx,
                        );
                    }
                    false => {
                        let key = match timed_out {
                            true => "toast-track-timed-out",
                            false => "toast-track-unplayable",
                        };
                        let mut toast = Toast::new(Outcome::Failed, key).name(name).target(target);
                        // another recording is the listener's choice: the button only searches
                        // for the song, and nothing plays until they pick one
                        let offers = failed.as_ref().and_then(versions_query);
                        let searches = offers.is_some();
                        if let Some(asked) = offers {
                            toast = toast.open("toast-find-version", Target::Search(asked));
                        }
                        let id = Toasts::post(toast, cx);
                        self.failed_toast = searches.then_some(id);
                    }
                }
                self.tell(PlaybackEvent::EndedPlayback, cx);
                match self.intent.after_failure(exhausted, self.repeat) {
                    AfterFailure::HoldNext => self.hold_next(cx),
                    AfterFailure::Again => self.segue_queue(cx),
                    AfterFailure::Advance => self.advance(failed, cx),
                }
            }
            BackendEvent::Gated => {
                self.gate(cx);
                self.on_sync_stopped();
                self.tell(PlaybackEvent::EndedPlayback, cx);
            }
            BackendEvent::Unsubscribed { upgrade } => {
                self.unsubscribed(upgrade, cx);
                self.on_sync_stopped();
                self.tell(PlaybackEvent::EndedPlayback, cx);
            }
            BackendEvent::Blocked => self.network_blocked(cx),
        }
        cx.notify();
    }

    /// Tells the rest of the app of `event`, unless a preview plays, which counts as no listen.
    fn tell(&self, event: PlaybackEvent, cx: &mut Context<Self>) {
        if preview::told(self.preview.as_ref()) {
            cx.emit(event);
        }
    }

    /// Drops the streaming engine and everything derived from its session on sign-out. A local
    /// track keeps playing, and a local track a preview put aside comes back paused.
    fn teardown(&mut self, cx: &mut Context<Self>) {
        let preview = self.preview.take();
        self.forget_queue_work();
        self.forget_sync(cx);
        self.task = None;
        // the queue an outside song plays in is the account's, and it goes with the account
        self.outside_task = None;
        retire(self.outside_engine.take().map(|engine| engine.player));
        self.engine = None;
        self.signals.forget(|id| !id.is_local());
        if self.usage.take().is_some() || self.measuring.take().is_some() {
            self.measure(cx);
        }

        if self.lane() != Some(Lane::Local) {
            self.forget_track(cx);
            self.stored = Duration::ZERO;
            self.sleep = None;
            self.sleep_task = None;
        }
        // the account's songs went with it, so only a local track a preview put aside comes back
        if let Some(mut preview) = preview {
            let local = |track: &Track| track.id.as_ref().is_some_and(TrackId::is_local);
            if !matches!(&preview.held, Held::Track { track, .. } if local(track)) {
                preview.held = Held::Nothing;
            }
            self.preview = Some(preview);
            self.end_preview(End::Halted, cx);
        }
        cx.notify();
    }

    /// Calls off the work under way for the queue: a file check, a radio start or its retry,
    /// classification, a station's wait, a pin or collection lookup and a check of the saved
    /// queue. Nothing of it lands once the queue it was for is gone.
    fn forget_queue_work(&mut self) {
        self.deferred_open = None;
        self.deferred_advance = None;
        self.deferred_load = None;
        self.start_classification = None;
        self.start_retry = None;
        self.cancel_classification();
        // A station waiting to ask again belongs to the account going, even under a local file.
        self.station_wait = None;
        self.unanswered = 0;
        // A pending pin or collection lookup belongs to the departing queue even
        // when a local file keeps the audio device open across sign-out.
        self.enqueue = None;
        self.warm = None;
        // a check of the saved queue still out belongs to the account going
        self.vetting = None;
        self.looking_up = None;
        self.recovered = false;
        self.unvetted = false;
    }

    /// Lets go of the current track and everything asked of it: its load, fetch, suggestions,
    /// station, failures, seeks and the place it was to resume from.
    fn forget_track(&mut self, cx: &mut Context<Self>) {
        self.play_request = None;
        self.load = None;
        self.fetch = None;
        self.sought = None;
        self.suggest = None;
        self.seeded = None;
        self.leave_station(cx);
        self.preloaded = None;
        self.skipped = None;
        self.blocked_until = None;
        self.failures = 0;
        self.throttles = 0;
        self.paused_at = None;
        self.refused = None;
        self.track = None;
        self.state = PlaybackState::Idle;
        self.position = Duration::ZERO;
        self.clock.reset(Duration::ZERO, false);
        self.resume_at = None;
        self.seek_in_flight = None;
        self.seek_next = None;
        self.seek_target = None;
        self.resume_ready = false;
        self.awaiting_reconnect = false;
    }

    /// Moves past `track` without asking its service for it, saying why under the song's name
    /// with the Fluent `key`. Nothing takes its place: a song the listener picked stops there,
    /// and a queue moving on carries on with its next song, up to `FAILURE_LIMIT` in a row.
    fn pass_over(
        &mut self,
        track: &Track,
        key: &'static str,
        start: Start,
        cx: &mut Context<Self>,
    ) {
        // a preview is never the queue's to move on from: it ends, and the listener's own track
        // comes back
        if self.fail_preview(track, key, cx) {
            return;
        }
        log::warn!("playback: passing over a track ({key})");
        if let Some(id) = self.failed_toast.take() {
            Toasts::close(id, cx);
        }
        let toast = Toast::new(Outcome::Failed, key)
            .name(track.name.clone())
            .target(song_target(track));
        Toasts::post(toast, cx);
        self.track = None;
        self.state = PlaybackState::Idle;
        self.position = Duration::ZERO;
        self.clock.reset(Duration::ZERO, false);
        self.failures = self.failures.saturating_add(1);
        self.tell(PlaybackEvent::EndedPlayback, cx);
        match start == Start::Pick || self.failures >= FAILURE_LIMIT {
            true => self.hold_next(cx),
            false => self.advance(Some(track.clone()), cx),
        }
        cx.notify();
    }

    /// Explain a rejected pick without interrupting a song already playing.
    fn unavailable(&mut self, track: Option<&Track>, cx: &mut Context<Self>) {
        if !self.has_active_playback() {
            let problem = match track {
                Some(track) => format!("{} is not available to stream", track.name),
                None => "no tracks are available to stream".to_owned(),
            };
            self.failed(problem, cx);
        }
        Toasts::post(unavailable_toast(track), cx);
    }

    /// Counts the track `id` as given up on after it failed to load, however the failure came:
    /// the engine refusing the load at once or reporting it unavailable later.
    fn give_up(&mut self, id: Option<TrackId>) {
        self.given_up.record(id);
    }

    /// Stops with a reason the UI can show.
    fn failed(&mut self, problem: String, cx: &mut Context<Self>) {
        log::error!("playback: {problem}");
        self.state = PlaybackState::Failed(problem);
        cx.notify();
    }

    /// Asks for the current track again after the provider turned it down for now. The wait
    /// doubles with each refusal in a row. The first retry goes quietly, since a short burst
    /// often clears by then, and only the second refusal toasts. Past `THROTTLE_LIMIT`,
    /// or once the user has paused, the track is held until play.
    fn throttled(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.track.clone() else {
            return;
        };
        let provider = self
            .session
            .read(cx)
            .provider_name()
            .unwrap_or("this provider")
            .to_owned();
        let at = self.position;
        self.throttles = self.throttles.saturating_add(1);
        if !self.intent.sounds() {
            return self.hold(at, cx);
        }
        if self.throttles > THROTTLE_LIMIT {
            log::warn!(
                "playback: {provider} kept turning {} down, waiting for play",
                track.name
            );
            Toasts::about(Outcome::Failed, "toast-still-throttled", provider, cx);
            return self.hold(at, cx);
        }
        let wait = throttle_wait(self.throttles);
        log::warn!(
            "playback: {provider} turned {} down for now, retrying in {}s",
            track.name,
            wait.as_secs()
        );
        if self.throttles == 2 {
            Toasts::about(Outcome::Failed, "toast-throttled", provider, cx);
        }
        self.blocked_until = Some(Instant::now() + wait);
        self.reload(&track, at, Start::Retry, cx);
    }

    /// Holds the track the provider would not load because it refuses the network the app
    /// connects from. Every other track would fail the same way, so the queue stays put, and
    /// pressing play tries again once the listener has changed networks.
    fn network_blocked(&mut self, cx: &mut Context<Self>) {
        let provider = self
            .session
            .read(cx)
            .provider_name()
            .unwrap_or("this provider")
            .to_owned();
        log::warn!("playback: {provider} refuses requests from this network, waiting for play");
        Toasts::about(Outcome::Failed, "toast-network-blocked", provider, cx);
        self.hold(self.position, cx);
    }

    /// Turns down a track that has to be streamed while the network is gone. Whatever plays
    /// keeps playing, since a local file needs nothing, and only a track the user picked says
    /// so out loud: the queue moving on by itself would otherwise toast once a track.
    fn unreachable(reason: Unreachable, start: Start, cx: &mut App) {
        log::warn!("playback: nothing streams while the network is gone");
        if start == Start::Pick {
            reason.toast(cx);
        }
    }

    /// Why `track` cannot play here while the network is gone, or `None` when it can. A local
    /// file and a download the provider opens offline always play.
    pub fn unreachable_reason(&self, track: &Track, cx: &App) -> Option<Unreachable> {
        self.reason(track.id.as_ref()?, cx)
    }

    fn reason(&self, id: &TrackId, cx: &App) -> Option<Unreachable> {
        let offline_session = matches!(self.session.read(cx).state(), SessionState::Offline(_));
        // A guest service can still be reachable when only the signed-in service is down.
        if id.is_local() || (!Network::lost(cx) && (!offline_session || id.is_outside())) {
            return None;
        }
        // a station streams like any song, but nothing of it is ever downloaded
        let song = id.provider();
        if song.is_some_and(|song| self.plays_offline(song, cx)) {
            return None;
        }
        Some(
            match song.is_some_and(|song| crate::downloads::downloaded(song, cx)) {
                true => {
                    let provider = self.session.read(cx).provider_name();
                    Unreachable::Download(provider.unwrap_or("this provider").to_owned().into())
                }
                false if Network::offline(cx) => Unreachable::OfflineMode,
                false => Unreachable::Offline,
            },
        )
    }

    /// Records that the provider wants a signed-in listener and stops until sign-in.
    fn gate(&mut self, cx: &mut Context<Self>) {
        let first = self.refused.is_none();
        self.refused = Some(Refusal::SignIn);
        self.track = None;
        self.blocked_until = None;
        let provider = self
            .session
            .read(cx)
            .provider_name()
            .unwrap_or("this provider");
        self.state = PlaybackState::Failed(format!(
            "{provider} only streams to a signed-in listener; nothing will play until you sign in"
        ));
        if first {
            log::warn!(
                "playback: {provider} only streams to a signed-in listener, nothing will play \
                 until you sign in"
            );
        }
        Toasts::about(
            Outcome::Failed,
            "toast-sign-in-to-play",
            provider.to_owned(),
            cx,
        );
        cx.notify();
    }

    /// Records that the account's plan streams no full tracks and stops until the account or
    /// its engine changes. The toast links to `upgrade`, the provider's page for a plan that
    /// does, since Soloist and retrying cannot get past it.
    fn unsubscribed(&mut self, upgrade: &'static str, cx: &mut Context<Self>) {
        let first = self.refused.is_none();
        self.refused = Some(Refusal::Plan(upgrade));
        self.track = None;
        self.blocked_until = None;
        let provider = self
            .session
            .read(cx)
            .provider_name()
            .unwrap_or("this provider")
            .to_owned();
        self.state = PlaybackState::Failed(format!(
            "{provider} streams no full tracks to this account's plan"
        ));
        if first {
            log::warn!(
                "playback: {provider} streams no full tracks to this account's plan, nothing \
                 will play until the account changes"
            );
        }
        let toast = Toast::new(Outcome::Failed, "toast-plan-refused")
            .name(provider)
            .visit("toast-plan-upgrade", upgrade);
        Toasts::post(toast, cx);
        cx.notify();
    }

    /// Whether the account in use has a plan that streams no full tracks, as the last load
    /// found. The account card says so.
    pub fn plan_refused(&self) -> bool {
        matches!(self.refused, Some(Refusal::Plan(_)))
    }

    fn apply_refusal(&mut self, refusal: Refusal, cx: &mut Context<Self>) {
        match refusal {
            Refusal::SignIn => self.gate(cx),
            Refusal::Plan(upgrade) => self.unsubscribed(upgrade, cx),
        }
    }

    /// Shows the toast for a refusal already recorded on the account, without disturbing an
    /// active track on another lane.
    fn toast_refusal(&self, refusal: Refusal, cx: &mut App) {
        match refusal {
            Refusal::SignIn => {
                let provider = self
                    .session
                    .read(cx)
                    .provider_name()
                    .unwrap_or("this provider")
                    .to_owned();
                Toasts::about(Outcome::Failed, "toast-sign-in-to-play", provider, cx);
            }
            Refusal::Plan(upgrade) => {
                let provider = self
                    .session
                    .read(cx)
                    .provider_name()
                    .unwrap_or("this provider")
                    .to_owned();
                let toast = Toast::new(Outcome::Failed, "toast-plan-refused")
                    .name(provider)
                    .visit("toast-plan-upgrade", upgrade);
                Toasts::post(toast, cx);
            }
        }
    }
}

/// Only a specific song with a page in this library can offer a link.
fn unavailable_toast(track: Option<&Track>) -> Toast {
    match track {
        Some(track) => Toast::new(Outcome::Failed, "toast-track-unavailable")
            .name(track.name.clone())
            .target(song_target(track)),
        None => Toast::new(Outcome::Failed, "toast-nothing-available"),
    }
}

/// The song page a toast about `track` links to. A radio station has none.
fn song_target(track: &Track) -> Option<Target> {
    track
        .id
        .as_ref()
        // a station has no page, and an outside song none in the account
        .filter(|id| !id.is_station() && !id.is_outside())
        .map(|id| Target::Song(SharedString::from(id.to_string())))
}

/// What the search for another recording of `track` asks: the song's name without its version
/// and the first artist, so every version of it turns up. A station or a nameless track has
/// no other version to find.
fn versions_query(track: &Track) -> Option<SharedString> {
    if track.id.as_ref().is_some_and(TrackId::is_station) {
        return None;
    }
    let name = music::version::plain(&track.name);
    if name.is_empty() {
        return None;
    }
    let artist = track
        .artist_refs
        .first()
        .map_or(&*track.artists, |artist| artist.name.as_str());
    Some(format!("{name} {artist}").trim().to_owned().into())
}

/// Says which files handed in from the OS could not be opened. One file is named with its
/// reason, several are counted with their names below, and when others did open it is a
/// warning, since those still play.
fn report_unread(unread: &[Unread], nothing_read: bool, cx: &mut App) {
    match (unread, nothing_read) {
        ([], _) => {}
        ([only], true) => match &only.error {
            Some(error) => Toasts::with_detail(
                Outcome::Failed,
                "toast-open-failed",
                Some(only.name.clone().into()),
                error.clone(),
                cx,
            ),
            None => Toasts::about(
                Outcome::Failed,
                "toast-open-unsupported",
                only.name.clone(),
                cx,
            ),
        },
        (_, true) => {
            let toast = Toast::new(Outcome::Failed, "toast-open-all-failed")
                .count(unread.len())
                .detail(listed(unread));
            Toasts::post(toast, cx);
        }
        (_, false) => Toasts::with_detail(
            Outcome::Warning,
            "toast-open-some-failed",
            None,
            listed(unread),
            cx,
        ),
    }
}

/// The names of unreadable files for a toast's detail line, cut short after `LISTED_FILES`.
fn listed(unread: &[Unread]) -> String {
    let mut names = unread
        .iter()
        .take(LISTED_FILES)
        .map(|file| file.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if unread.len() > LISTED_FILES {
        names.push_str(", …");
    }
    names
}

/// How long to wait before the retry that follows the `throttles`th refusal in a row.
fn throttle_wait(throttles: u8) -> Duration {
    let doublings = u32::from(throttles.saturating_sub(1)).min(8);
    THROTTLE_WAIT
        .saturating_mul(1 << doublings)
        .min(THROTTLE_CAP)
}

/// Closing a slow output device can block for seconds. Release it off the UI thread.
fn retire(engine: Option<Box<dyn Player>>) {
    let Some(engine) = engine else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("engine-retire".to_owned())
        .spawn(move || drop(engine));
    if let Err(error) = spawned {
        log::warn!("playback: cannot retire the old engine off the main thread: {error}");
    }
}
/// The level `steps` notches of `VOLUME_STEP` from `level`, kept between silence and full volume.
fn volume_after(level: f32, steps: i8) -> f32 {
    (level + f32::from(steps) * VOLUME_STEP).clamp(0., 1.)
}

/// The position `SEEK_STEP` from `at` in the given direction, kept between the start of the track
/// and its end.
fn seek_target(at: Duration, total: Duration, forward: bool) -> Duration {
    match forward {
        true => at.saturating_add(SEEK_STEP).min(total),
        false => at.saturating_sub(SEEK_STEP),
    }
}

/// Which engine reloads the current song after the engines took new settings: none unless the
/// new ask dropped what they fetched, the guest engine for an outside song, since its fetch went
/// too, and the account's engine otherwise, as it always has. Never both, or one song is fetched
/// twice. With the outside switch off an outside song is not reloaded at all: reloading would
/// ask the service again, and refused, cut short a song that may play to its end. It plays on
/// as fetched, and the guest engine takes the new ask on its next permitted load.
fn reloads_after_retune(refetch: bool, outside: bool, outside_allowed: bool) -> Option<Lane> {
    match (refetch, outside, outside_allowed) {
        (false, _, _) => None,
        (true, true, true) => Some(Lane::Outside),
        (true, true, false) => None,
        (true, false, _) => Some(Lane::Account),
    }
}

/// Decoder events may already be in the UI queue when the listener replays the same id.
fn accepts_event(
    event: &BackendEvent,
    current: Option<&TrackId>,
    request: Option<music::PlayRequest>,
) -> bool {
    if event.id().is_some_and(|id| current != Some(id)) {
        return false;
    }
    match event {
        BackendEvent::Loading {
            request: issued, ..
        }
        | BackendEvent::Playing {
            request: issued, ..
        }
        | BackendEvent::Paused {
            request: issued, ..
        }
        | BackendEvent::Seeked {
            request: issued, ..
        }
        | BackendEvent::Position {
            request: issued, ..
        }
        | BackendEvent::Ended {
            request: issued, ..
        }
        | BackendEvent::Unavailable {
            request: issued, ..
        } => Some(*issued) == request,
        _ => true,
    }
}

/// What turning the outside switch off does to the guest engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchedOff {
    /// The outside song still being fetched, never heard, is stopped before its fetch lands and
    /// is passed over.
    PassOver,
    /// The outside song heard but being fetched again, as after a quality change, has that fetch
    /// stopped with the guest engine and its events, and stays paused where it stood.
    Hold,
    /// The outside song heard plays on, and only what was fetched ahead behind it goes.
    Unfetch,
    /// The guest engine plays nothing heard, so all it holds goes.
    Stop,
}

/// What turning the outside switch off does, given whether the current song is an outside one,
/// whether the engine is `fetching` it, as it does while it loads or holds it paused for a resume,
/// and whether the listener has `heard` it.
fn switched_off(outside: bool, fetching: bool, heard: bool) -> SwitchedOff {
    match (outside, fetching, heard) {
        (false, _, _) => SwitchedOff::Stop,
        (true, false, _) => SwitchedOff::Unfetch,
        (true, true, false) => SwitchedOff::PassOver,
        (true, true, true) => SwitchedOff::Hold,
    }
}

/// Whether the track loaded now on `lane` can be loaded again while its engine is `up` or not.
/// The guest engine is built by the load itself, so an outside song reloads without one.
fn reloads_without(lane: Option<Lane>, up: bool) -> bool {
    up || lane == Some(Lane::Outside)
}

/// Outcome of checking dropped songs against playability and offline reachability.
struct DroppedSongs {
    ready: Vec<Track>,
    rejected_offline: usize,
    rejected_unavailable: usize,
    first_unreachable: Option<Unreachable>,
    first_unavailable: Option<Track>,
}

/// Keeps dropped songs that can be queued in their original order, separating out stations,
/// offline-unreachable tracks, and unplayable tracks so the caller can explain any rejection.
fn partition_dropped_songs(
    tracks: Vec<Track>,
    mut unreachable_reason: impl FnMut(&Track) -> Option<Unreachable>,
) -> DroppedSongs {
    let mut out = DroppedSongs {
        ready: Vec::with_capacity(tracks.len()),
        rejected_offline: 0,
        rejected_unavailable: 0,
        first_unreachable: None,
        first_unavailable: None,
    };
    for track in tracks {
        if track.id.as_ref().is_some_and(TrackId::is_station) {
            continue;
        }
        if let Some(reason) = unreachable_reason(&track) {
            out.rejected_offline += 1;
            if out.first_unreachable.is_none() {
                out.first_unreachable = Some(reason);
            }
            continue;
        }
        if !track.playable {
            out.rejected_unavailable += 1;
            if out.first_unavailable.is_none() {
                out.first_unavailable = Some(track);
            }
            continue;
        }
        out.ready.push(track);
    }
    out
}

/// Reads dropped songs, each through the client of its own shelf, a few at a time and in their
/// order. Songs that already carried their metadata go straight through. A song that cannot be
/// read is left out and counted, and the read fails only when none could be read.
async fn read_songs(items: Vec<WantedSong>) -> Result<(Vec<Track>, usize)> {
    let reads: Vec<BoxFuture<'static, Result<Track>>> = items
        .into_iter()
        .map(|item| -> BoxFuture<'static, Result<Track>> {
            match item {
                WantedSong::Ready(track) => Box::pin(async move { Ok(track) }),
                WantedSong::Fetch(client, id) => Box::pin(async move { client.track(&id).await }),
            }
        })
        .collect();
    let read: Vec<Result<Track>> = stream::iter(reads).buffered(SONG_READS).collect().await;
    let mut tracks = Vec::new();
    let mut failed = 0usize;
    let mut failure = None;
    for song in read {
        match song {
            Ok(track) => tracks.push(track),
            Err(error) => {
                log::warn!("playback: cannot read a dropped song: {error:#}");
                failed += 1;
                failure = Some(error);
            }
        }
    }
    match (tracks.is_empty(), failure) {
        (true, Some(error)) => Err(error),
        _ => Ok((tracks, failed)),
    }
}

/// Whether a request for `id` may reach its service while the outside switch reads
/// `outside_allowed`. Every load, preload and paused hold asks this right before it reaches an
/// engine, since the switch can turn off while a load waits out its debounce.
fn may_request(id: &TrackId, outside_allowed: bool) -> bool {
    !id.is_station() && (!id.is_outside() || outside_allowed)
}

/// Fetch extra pages only when filtering depleted a batch, preserving the
/// original request count for providers without content classifications.
fn needs_more(tracks: &[Track], include_videos: bool, skip_ai: bool) -> bool {
    if tracks.is_empty() {
        return skip_ai;
    }
    if include_videos || tracks.iter().all(|t| station::automatic(t, false)) {
        return false;
    }
    let mut seen = HashSet::new();
    station::runs_low(
        tracks
            .iter()
            .filter(|track| {
                track.playable
                    && station::automatic(track, false)
                    && track.id.as_ref().is_some_and(|id| seen.insert(id))
            })
            .take(station::LOOKAHEAD)
            .count(),
    )
}

/// Song radio, search follow-ups and autoplay share the same bounded pagination.
async fn track_pages(
    radio: &dyn Radio,
    id: &TrackId,
    heard: &HashSet<TrackId>,
    marks: Option<Arc<dyn AiMarks>>,
    include_videos: bool,
) -> Result<(Vec<Track>, Option<String>)> {
    let mut token = None;
    let mut tracks = Vec::new();
    let seed = id.to_string();
    for _ in 0..=MARKED_STRETCHES {
        let (mut page, next) = match radio.track_radio(&seed, token.as_deref()).await {
            Err(_) if !tracks.is_empty() => return Ok((tracks, None)),
            result => result?,
        };
        // The preference can change while this page is in flight. Explicit provider
        // evidence always supersedes earlier local decisions, without an API lookup.
        classification::remember(&page);
        unheard(&mut page, heard);
        crate::ai_filter::drop_marked(marks.clone(), &mut page).await;
        tracks.extend(page);
        if next == token {
            return Ok((tracks, None));
        }
        token = next;
        if token.is_none() || !needs_more(&tracks, include_videos, marks.is_some()) {
            break;
        }
    }
    Ok((tracks, token))
}

/// What selecting a local queue occurrence should do before mutating the queue cursor.
#[derive(Debug, PartialEq)]
enum QueuePick {
    /// The occurrence is already the current row; toggle playback instead of jumping.
    ToggleCurrent,
    /// The occurrence is unavailable; reject it without moving the queue cursor.
    Unavailable(Box<Track>),
    /// The occurrence cannot be reached offline; reject it without moving the queue cursor.
    Unreachable(Unreachable),
    /// The occurrence is playable at `position` and may become current.
    Select(QueuePosition),
}

/// Decides how `play_queue` handles `uid` without moving `order`'s cursor.
fn queue_pick(
    order: &Order<Origin>,
    uid: &str,
    unreachable_reason: impl FnOnce(&Track) -> Option<Unreachable>,
) -> Option<QueuePick> {
    let position = order.position(uid)?;
    if position == QueuePosition::Current {
        return Some(QueuePick::ToggleCurrent);
    }
    let track = match position {
        QueuePosition::Past(at) => order.past().nth(at),
        QueuePosition::Current => order.current(),
        QueuePosition::Upcoming(at) => order.upcoming().nth(at),
    }?;
    if !track.playable {
        return Some(QueuePick::Unavailable(Box::new(track.clone())));
    }
    if let Some(reason) = unreachable_reason(track) {
        return Some(QueuePick::Unreachable(reason));
    }
    Some(QueuePick::Select(position))
}

/// Why a track cannot be scheduled on a local engine right now.
#[derive(Debug, PartialEq, Eq)]
enum LoadRejection {
    /// The track is marked unavailable by its provider.
    Unavailable,
    /// The track carries no id for any engine to open.
    NoId,
    /// The signed-in account already refused playback for the rest of this session.
    Refused(Refusal),
    /// The track has to be streamed while the network is unavailable.
    Unreachable(Unreachable),
    /// The outside-services setting is turned off.
    OutsideDisabled,
    /// No guest playback factory is available for the outside track's service.
    OutsideUnavailable,
    /// The engine for this track's lane is not running.
    NoEngine,
}

/// Validates every synchronous gate that `load_from` checks before scheduling an engine load.
fn check_load_gate(
    track: &Track,
    refused: Option<Refusal>,
    outside_allowed: bool,
    unreachable_reason: impl FnOnce(&TrackId) -> Option<Unreachable>,
    has_engine: impl FnOnce(&TrackId) -> bool,
) -> std::result::Result<TrackId, LoadRejection> {
    if !track.playable {
        return Err(LoadRejection::Unavailable);
    }
    let Some(id) = track.id.clone() else {
        return Err(LoadRejection::NoId);
    };
    if id.is_station() {
        return Err(LoadRejection::Unavailable);
    }
    let lane = Lane::of(&id);
    // a refusal is the account's, and stops only the account's songs
    if lane == Lane::Account
        && let Some(refusal) = refused
    {
        return Err(LoadRejection::Refused(refusal));
    }
    if let Some(reason) = unreachable_reason(&id) {
        return Err(LoadRejection::Unreachable(reason));
    }
    if lane == Lane::Outside {
        if !may_request(&id, outside_allowed) {
            return Err(LoadRejection::OutsideDisabled);
        }
        if !has_engine(&id) {
            return Err(LoadRejection::OutsideUnavailable);
        }
        return Ok(id);
    }
    if !has_engine(&id) {
        return Err(LoadRejection::NoEngine);
    }
    Ok(id)
}

/// Why starting `tracks` at `index` must be rejected before mutating the local queue.
#[derive(Debug, PartialEq)]
enum StartRejection {
    /// `index` is out of range for `tracks`.
    Missing,
    /// The selected track is not playable.
    Unavailable(Box<Track>),
    /// The selected track cannot be reached offline.
    Unreachable(Unreachable),
}

/// Validates the track selected for a local queue start before the queue is replaced.
fn check_start(
    tracks: &[Track],
    index: usize,
    unreachable_reason: impl FnOnce(&Track) -> Option<Unreachable>,
) -> Result<(), StartRejection> {
    let Some(track) = tracks.get(index) else {
        return Err(StartRejection::Missing);
    };
    if !track.playable {
        return Err(StartRejection::Unavailable(Box::new(track.clone())));
    }
    if let Some(reason) = unreachable_reason(track) {
        return Err(StartRejection::Unreachable(reason));
    }
    Ok(())
}

/// Validates the opening track of an ordered start against every synchronous load gate before
/// replacing the queue. Returns `Err(None)` when `tracks` is empty and `Err(Some(rejection))`
/// when the opener fails a load gate.
fn check_ordered_start(
    tracks: &[Track],
    refused: Option<Refusal>,
    outside_allowed: bool,
    unreachable_reason: impl FnOnce(&TrackId) -> Option<Unreachable>,
    has_engine: impl FnOnce(&TrackId) -> bool,
) -> std::result::Result<TrackId, Option<LoadRejection>> {
    let Some(track) = tracks.first() else {
        return Err(None);
    };
    check_load_gate(
        track,
        refused,
        outside_allowed,
        unreachable_reason,
        has_engine,
    )
    .map_err(Some)
}

/// Asks `engine`, the account's, for evidence of `id` heard under `request`. A song of any other
/// lane, or no request taken up, answers `None` before the engine is asked.
fn heard_evidence(
    engine: Option<&dyn Player>,
    id: &TrackId,
    request: Option<music::PlayRequest>,
) -> Option<music::AudioEvidence> {
    if Lane::of(id) != Lane::Account {
        return None;
    }
    engine?.audio_evidence(id, request?)
}

/// What `Playback::begin` does with a selected track before mutating the queue or steering
/// another device.
#[derive(Debug, PartialEq)]
enum BeginAction {
    /// Reject the start with its reason before handing over or mutating the queue.
    Reject(StartRejection),
    /// Send the start to the steered device.
    HandOver,
    /// Start the collection on this device's queue.
    Local,
}

/// Decides whether starting `tracks` at `index` is rejected, handed over to a steered device, or
/// started locally. Playability and offline reachability always run before remote handover so
/// unreachable streaming tracks are never sent to another device.
fn begin_action(
    tracks: &[Track],
    index: usize,
    steered: bool,
    unreachable_reason: impl FnOnce(&Track) -> Option<Unreachable>,
) -> BeginAction {
    if let Err(rejection) = check_start(tracks, index, unreachable_reason) {
        return BeginAction::Reject(rejection);
    }
    match steered && tracks.get(index).and_then(Track::provider_id).is_some() {
        true => BeginAction::HandOver,
        false => BeginAction::Local,
    }
}

/// Where a collection's tracks come from when playing or queueing an origin.
#[derive(Debug, PartialEq)]
enum CollectionSource<C> {
    /// Fetch through the provider's live client (online streaming or local library).
    Client(C),
    /// Use tracks already kept on disk for offline playback.
    Offline(Vec<Track>),
    /// The streaming collection is not kept on disk while offline.
    Unreachable(Unreachable),
    /// No client is available for this shelf and nothing is kept on disk.
    None,
}

/// Chooses whether a collection loads from its live client or from tracks already kept on disk.
/// Local collections always use the local client. Streaming collections use the live client while
/// online and fall back to kept offline tracks when the network is gone or no online client is
/// present.
fn resolve_collection_source<C>(
    local: bool,
    client: Option<C>,
    network_lost: bool,
    offline_mode: bool,
    offline_session: bool,
    kept: impl FnOnce() -> Option<Vec<Track>>,
) -> CollectionSource<C> {
    if local {
        return match client {
            Some(client) => CollectionSource::Client(client),
            None => CollectionSource::None,
        };
    }
    let offline = network_lost || offline_session;
    if !offline {
        if let Some(client) = client {
            return CollectionSource::Client(client);
        }
        return match kept() {
            Some(tracks) => CollectionSource::Offline(tracks),
            None => CollectionSource::None,
        };
    }
    if let Some(tracks) = kept() {
        return CollectionSource::Offline(tracks);
    }
    match offline_session || client.is_some() {
        true => CollectionSource::Unreachable(match offline_mode {
            true => Unreachable::OfflineMode,
            false => Unreachable::Offline,
        }),
        false => CollectionSource::None,
    }
}

/// Tracks of a streaming collection already kept on disk for offline playback, matching what
/// `Detail` opens when the provider cannot be reached.
fn offline_collection_tracks(origin: &Origin, cx: &App) -> Option<Vec<Track>> {
    let musicat = cx.try_global::<Musicat>()?;
    match origin.whence {
        Whence::Album => musicat
            .downloads
            .read(cx)
            .album_detail(&origin.id)
            .map(|detail| detail.tracks),
        Whence::Playlist => musicat
            .downloads
            .read(cx)
            .playlist_detail(&origin.id)
            .map(|detail| detail.tracks),
        Whence::Saved => {
            let tracks = musicat.library.read(cx).state(Shelf::Streaming).tracks();
            (!tracks.is_empty()).then(|| tracks.to_vec())
        }
        Whence::Artist | Whence::Radio | Whence::CollectionRadio(_) | Whence::Local => None,
    }
}

/// The favorites the library holds whole, when `origin` is Liked Songs, so playing or queueing
/// them starts at once instead of reading every page from the provider again.
fn held_favorites(origin: &Origin, cx: &App) -> Option<Arc<Vec<Track>>> {
    if !origin.is_saved() {
        return None;
    }
    let tracks = cx
        .try_global::<Musicat>()?
        .library
        .read(cx)
        .whole_favorites(origin.shelf())?;
    log::info!(
        "playback: liked songs start from the {} songs the library holds",
        tracks.len()
    );
    Some(tracks)
}

/// Test requests only up to the first accepted start, preserving the rest of the queue verbatim.
fn skip_rejected_openers(tracks: &mut Vec<Track>, accept: impl FnMut(&Track) -> bool) {
    let skipped = tracks.iter().position(accept).unwrap_or(tracks.len());
    tracks.drain(..skipped);
}

/// Picks the index a collection opens on: a playable, reachable track (random when `shuffle` is
/// on, first otherwise), falling back to the first playable track so the caller can report why it
/// cannot be reached offline, or `None` when nothing in `tracks` is playable.
fn collection_opener(
    tracks: &[Track],
    shuffle: bool,
    mut unreachable_reason: impl FnMut(&Track) -> Option<Unreachable>,
) -> Option<usize> {
    let chosen = match shuffle {
        true => {
            let playable: Vec<usize> = tracks
                .iter()
                .enumerate()
                .filter(|(_, track)| track.playable && unreachable_reason(track).is_none())
                .map(|(index, _)| index)
                .collect();
            fastrand::choice(&playable).copied()
        }
        false => tracks
            .iter()
            .position(|track| track.playable && unreachable_reason(track).is_none()),
    };
    chosen.or_else(|| tracks.iter().position(|track| track.playable))
}

/// The playlist's committed-removal generation from `Library`, or `0` when no `Musicat` global is
/// installed.
fn playlist_removal_generation(playlist: &ItemId, cx: &App) -> u64 {
    cx.try_global::<Musicat>()
        .map(|musicat| musicat.library.read(cx).removal_generation(playlist))
        .unwrap_or_default()
}

/// Whether an in-flight playlist enqueue read overlapped a committed removal and must be rejected
/// instead of placing potentially stale rows into the queue.
fn playlist_enqueue_stale(
    started_generation: Option<u64>,
    current_generation: Option<u64>,
) -> bool {
    started_generation.is_some() && started_generation != current_generation
}

/// Tracks currently withheld from `origin` while their removal waits on an Undo toast.
/// Empty for origins other than playlists and Liked Songs, or when no `Musicat` global is
/// installed.
fn withheld_for(origin: &Origin, cx: &App) -> HashSet<TrackId> {
    let Some(musicat) = cx.try_global::<Musicat>() else {
        return HashSet::new();
    };
    let library = musicat.library.read(cx);
    match origin.whence {
        Whence::Playlist => library
            .withheld(&origin.id)
            .iter()
            .map(|id| id.membership_key().into_owned())
            .collect(),
        Whence::Saved => library.withheld_saved(),
        _ => HashSet::new(),
    }
}

/// Removes tracks currently withheld from `origin` before they are played or queued.
fn exclude_withheld(origin: &Origin, tracks: &mut Vec<Track>, cx: &App) {
    let withheld = withheld_for(origin, cx);
    drop_withheld(origin, tracks, &withheld);
}

/// Whether `track` is currently withheld from a playlist or Liked Songs while its removal waits
/// on its Undo toast. Always `false` for other origins.
fn is_withheld(origin: &Origin, track: &Track, withheld: &HashSet<TrackId>) -> bool {
    origin.has_withheld()
        && track
            .id
            .as_ref()
            .is_some_and(|id| withheld.contains(id.membership_key().as_ref()))
}

/// Drops tracks currently withheld from a playlist or Liked Songs while their removal waits on
/// its Undo toast. Other origins are left untouched.
fn drop_withheld(origin: &Origin, tracks: &mut Vec<Track>, withheld: &HashSet<TrackId>) {
    if !origin.has_withheld() || withheld.is_empty() {
        return;
    }
    tracks.retain(|track| !is_withheld(origin, track, withheld));
}

/// Drops the warmed snapshot or unclaimed fetch of a collection read through the connected
/// account, and the collection a press is waiting on when it is one, answering whether a press
/// was. The connection they were read through has changed, and their ids do not say which
/// connection that was.
fn drop_linked_reads<T>(
    fetching: bool,
    warm: &mut Option<Warm<T>>,
    sought: &mut Option<Sought>,
) -> bool {
    if warm.as_ref().is_some_and(|warm| warm.origin.is_linked()) {
        *warm = None;
    }
    let waiting = fetching
        && sought
            .as_ref()
            .is_some_and(|sought| sought.origin.is_linked());
    if waiting {
        *sought = None;
    }
    waiting
}

/// Drops any warmed snapshot or in-flight read belonging to a playlist or Liked Songs collection
/// that `event` confirmed changed, leaving pending Undo holds intact so Undo can still restore the
/// tracks.
fn invalidate_playlist_reads<T>(
    event: &LibraryEvent,
    fetching: bool,
    warm: &mut Option<Warm<T>>,
    sought: &mut Option<Sought>,
) -> PlaylistInvalidation {
    let matches = |origin: &Origin| match event {
        LibraryEvent::TrackSaved | LibraryEvent::TrackUnsaved => origin.is_saved(),
        _ => crate::detail::edited(event).is_some_and(|playlist| origin.is_playlist(playlist)),
    };
    let dropped_warm = warm.as_ref().is_some_and(|warm| matches(&warm.origin));
    if dropped_warm {
        *warm = None;
    }
    let matches_sought = fetching
        && sought
            .as_ref()
            .is_some_and(|sought| matches(&sought.origin));
    if !matches_sought {
        return match dropped_warm {
            true => PlaylistInvalidation::DroppedWarm,
            false => PlaylistInvalidation::None,
        };
    }
    match event {
        LibraryEvent::PlaylistGone(_) => {
            *sought = None;
            PlaylistInvalidation::CancelSought
        }
        _ => PlaylistInvalidation::RefetchSought,
    }
}

/// Records a play request for a currently selected track shielded by a pending deletion check.
/// Sets `intent` to `Intent::Play` and arms `deferred_load` whenever the engine is not already
/// playing, so completion loads the track unless the listener pauses first.
fn request_pending_play(
    intent: &mut Intent,
    deferred_load: &mut Option<TrackId>,
    state: &PlaybackState,
    id: TrackId,
) {
    // A Pause can still be in flight while the engine reports Playing.
    if *intent == Intent::Pause || *state != PlaybackState::Playing {
        *deferred_load = Some(id);
    }
    *intent = Intent::Play;
}

/// CLI Play Now inserts ahead of the existing queue. Reject an oversized handoff
/// before the receiver replaces its playlist and loses the overflow.
fn preserve_cast_queue(
    upcoming: &mut Vec<connect::QueuedTrack>,
    tail: &[connect::QueuedTrack],
) -> bool {
    if upcoming.len() + tail.len() > connect::CAST_UPCOMING_LIMIT {
        return false;
    }
    upcoming.extend_from_slice(tail);
    true
}

/// The provider rows preceding the chosen song in a handed listing, in display order.
fn handed_history(before: &[Track]) -> Vec<connect::QueuedTrack> {
    before
        .iter()
        .filter_map(Track::provider_id)
        .map(|id| connect::QueuedTrack::new(id.to_owned(), false))
        .collect()
}

/// Whether a seek stays out of what a listen together session hears as the listener's own: one
/// an incoming command made, and one within a preview, which the listener hears alone.
fn local_seek(commanded: bool, previewing: bool) -> bool {
    commanded || previewing
}

/// The occurrence a track `taking` is taken up as: the queue cursor's, a song and its
/// occurrence, when the cursor is on it. A reload of the song already held, `had`, while the
/// cursor sits on another song, as after a refused skip, keeps the occurrence it `kept`.
fn taken_up(
    cursor: Option<(&TrackId, &str)>,
    had: Option<&TrackId>,
    taking: Option<&TrackId>,
    kept: Option<String>,
) -> Option<String> {
    match cursor {
        Some((song, uid)) if Some(song) == taking => Some(uid.to_owned()),
        _ if had.is_some() && had == taking => kept,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use logic::queue::Order;
    use music::{ItemId, Track, TrackId};

    use super::{
        AdvanceStep, AfterFailure, BeginAction, CollectionSource, DEFAULT_UNMUTE_VOLUME,
        DeferredAdvance, DeletionOwner, GivenUp, Intent, Lane, LibraryEvent, LiveClock,
        LoadRejection, MuteMemory, Origin, PendingDeletions, PlaybackState, PlaylistInvalidation,
        QueuePick, QueuePosition, Refusal, Repeat, Sought, StartRejection, SwitchedOff,
        Unreachable, VOLUME_STEP, Warm, automatic_advance_step, begin_action, check_load_gate,
        check_ordered_start, check_start, collection_opener, deletion_owner_on_queue_empty,
        deletion_owner_on_sign_in, deletion_owner_on_sign_out, drop_withheld, following_in, gain,
        invalidate_playlist_reads, is_withheld, may_request, partition_dropped_songs,
        playlist_enqueue_stale, queue_pick, reloads_after_retune, reloads_without,
        request_pending_play, resolve_collection_source, seek_target, switched_off,
        unavailable_toast, volume_after,
    };
    use super::{drop_linked_reads, heard_evidence, local_seek, taken_up};

    #[test]
    fn incoming_seek_invalidates_previews_without_echoing_to_listeners() {
        let mut seeks = super::SeekHistory::default();
        seeks.record(false);
        let preview = seeks.revision;
        seeks.record(true);
        assert_ne!(seeks.revision, preview);
        assert_eq!(seeks.listener, 1);
    }

    #[test]
    fn a_seek_within_a_preview_is_never_the_listeners_to_share() {
        let mut seeks = super::SeekHistory::default();
        seeks.record(local_seek(false, true));
        assert_eq!(seeks.revision, 1);
        assert_eq!(seeks.listener, 0);
        seeks.record(local_seek(false, false));
        assert_eq!(seeks.listener, 1);
        seeks.record(local_seek(true, false));
        assert_eq!(seeks.listener, 1);
    }

    #[test]
    fn handed_history_keeps_earlier_favorites_including_repeats() {
        let tracks = ["a", "a", "c"].map(|id| Track {
            id: Some(TrackId::Provider(id.to_owned())),
            ..Track::default()
        });
        let past = super::handed_history(&tracks[..2]);
        assert_eq!(
            past.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["a", "a"]
        );
    }

    #[test]
    fn cast_play_now_preserves_repeats_and_rejects_overflow_before_replacement() {
        use music::connect::{CAST_UPCOMING_LIMIT, QueuedTrack};
        let next = QueuedTrack::new("selection".into(), false);
        let repeated = QueuedTrack::new("existing".into(), false);
        let mut pending = vec![next.clone(); CAST_UPCOMING_LIMIT - 2];
        assert!(super::preserve_cast_queue(
            &mut pending,
            &[repeated.clone(), repeated.clone()]
        ));
        assert_eq!(
            &pending[CAST_UPCOMING_LIMIT - 2..],
            &[repeated.clone(), repeated]
        );
        assert!(!super::preserve_cast_queue(&mut pending, &[next]));
        assert_eq!(pending.len(), CAST_UPCOMING_LIMIT);
    }

    #[test]
    fn a_scrub_during_debounce_overrides_the_pending_start() {
        let latest = Duration::from_secs(37);
        assert_eq!(
            super::load_position(Duration::ZERO, Some(latest), super::Start::Burst),
            (latest, false)
        );
        assert_eq!(
            super::load_position(latest, Some(Duration::ZERO), super::Start::Segue),
            (Duration::ZERO, false)
        );
        assert_eq!(
            super::load_position(Duration::ZERO, None, super::Start::Segue),
            (Duration::ZERO, true)
        );
    }

    #[test]
    fn cast_rejects_the_entire_batch_before_queuing_an_unsupported_song() {
        let native = music::Track {
            id: Some(TrackId::Provider("video".into())),
            ..Default::default()
        };
        let guest = music::Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, "42")),
            ..Default::default()
        };
        let local = music::Track {
            id: Some(TrackId::Local("file.flac".into())),
            ..Default::default()
        };
        assert_eq!(
            crate::devices::remote_enqueue(std::slice::from_ref(&native)),
            Some(super::Command::Enqueue {
                id: "video".into(),
                added_by: None,
            })
        );
        assert_eq!(
            crate::devices::remote_enqueue(&[native.clone(), native.clone()]),
            Some(super::Command::EnqueueBatch {
                ids: vec!["video".into(), "video".into()],
                added_by: None,
            })
        );
        assert!(crate::devices::remote_enqueue(std::slice::from_ref(&guest)).is_none());
        assert!(crate::devices::remote_enqueue(&[native.clone(), guest]).is_none());
        assert!(crate::devices::remote_enqueue(&[native, local]).is_none());
    }

    #[test]
    fn replay_rejects_decoder_events_already_in_the_ui_queue() {
        let id = TrackId::outside(music::SOUNDCLOUD, "42");
        let first = music::PlayRequest::fresh();
        for event in [
            super::BackendEvent::Playing {
                id: Some(id.clone()),
                request: first,
                at: std::time::Duration::ZERO,
            },
            super::BackendEvent::Paused {
                id: Some(id.clone()),
                request: first,
                at: std::time::Duration::ZERO,
            },
            super::BackendEvent::Seeked {
                id: Some(id.clone()),
                request: first,
                at: std::time::Duration::ZERO,
            },
            super::BackendEvent::Position {
                id: Some(id.clone()),
                request: first,
                at: std::time::Duration::ZERO,
            },
            super::BackendEvent::Ended {
                id: Some(id.clone()),
                request: first,
            },
            super::BackendEvent::Unavailable {
                id: Some(id.clone()),
                request: first,
                timed_out: true,
            },
        ] {
            assert!(super::accepts_event(&event, Some(&id), Some(first)));
            assert!(!super::accepts_event(&event, Some(&id), None));
            assert!(!super::accepts_event(
                &event,
                Some(&id),
                Some(music::PlayRequest::fresh())
            ));
        }
    }

    #[test]
    fn soundcloud_song_pin_starts_its_recording_before_related_tracks() {
        let origin =
            super::Origin::radio(&TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42"));
        let song = |id| music::Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, id)),
            playable: true,
            ..Default::default()
        };
        let seed = song("42");
        assert_eq!(origin.pinned_seed(std::slice::from_ref(&seed)), Some(&seed));
        assert!(origin.pinned_seed(&[song("43")]).is_none());
    }

    #[test]
    fn automatic_queue_counts_distinct_playable_songs_when_filtering() {
        use music::{ContentKind, Track};
        let row = |id: usize, content_kind| Track {
            id: Some(TrackId::Provider(id.to_string())),
            content_kind,
            playable: true,
            ..Track::default()
        };
        let mut rows = vec![row(0, ContentKind::Song); logic::station::LOOKAHEAD];
        rows.push(row(99, ContentKind::Video));
        assert!(super::needs_more(&rows, false, false));
        assert!(!super::needs_more(&rows, true, false));
        rows.extend((1..logic::station::LOOKAHEAD).map(|id| row(id, ContentKind::Song)));
        assert!(!super::needs_more(&rows, false, false));
    }

    #[tokio::test]
    async fn song_radio_filters_marks_before_accepting_the_first_playable_page() {
        use music::Track;
        struct Pages;
        #[async_trait::async_trait]
        impl music::features::Radio for Pages {
            async fn track_radio(
                &self,
                _: &str,
                cursor: Option<&str>,
            ) -> anyhow::Result<(Vec<Track>, Option<String>)> {
                let (id, next) = match cursor {
                    None => ("marked", Some("more".into())),
                    Some("more") => ("kept", None),
                    _ => panic!("unexpected cursor"),
                };
                Ok((
                    vec![Track {
                        id: Some(TrackId::from(id)),
                        playable: true,
                        content_kind: music::ContentKind::Song,
                        ..Default::default()
                    }],
                    next,
                ))
            }
        }
        #[async_trait::async_trait]
        impl music::features::AiMarks for Pages {
            async fn made_by_ai(&self, _: &[Track]) -> anyhow::Result<Vec<TrackId>> {
                Ok(vec![TrackId::from("marked")])
            }
        }
        let (tracks, _) = super::track_pages(
            &Pages,
            &TrackId::from("seed"),
            &Default::default(),
            Some(std::sync::Arc::new(Pages)),
            true,
        )
        .await
        .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, Some(TrackId::from("kept")));
    }

    #[tokio::test]
    async fn automatic_queue_stops_on_a_repeated_continuation_after_an_unknown_page() {
        use music::{ContentKind, Track};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Pages(AtomicUsize);
        #[async_trait::async_trait]
        impl music::features::Radio for Pages {
            async fn track_radio(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> anyhow::Result<(Vec<Track>, Option<String>)> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok((
                    vec![Track {
                        id: Some(TrackId::from("unknown")),
                        content_kind: ContentKind::Unknown,
                        playable: true,
                        ..Track::default()
                    }],
                    Some("repeat".into()),
                ))
            }
        }
        let pages = Pages(AtomicUsize::new(0));
        let (mut tracks, next) = super::track_pages(
            &pages,
            &TrackId::from("seed"),
            &Default::default(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(pages.0.load(Ordering::Relaxed), 2);
        assert!(next.is_none());
        let pending = logic::station::recommendations(&mut tracks, false);
        assert!(tracks.is_empty());
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn automatic_queue_preserves_a_pinned_video_and_filters_only_its_followers() {
        use music::{ContentKind, Track};
        let video = |id: &str| Track {
            id: Some(TrackId::from(id)),
            playable: true,
            content_kind: ContentKind::Video,
            ..Track::default()
        };
        let origin = super::Origin::radio(&TrackId::from("seed"));
        let mut tracks = vec![video("seed"), video("recommended")];
        assert!(origin.filter_station(&mut tracks, false).is_empty());
        assert_eq!(tracks, [video("seed")]);
    }

    #[test]
    fn idle_collection_placement_picks_playable_reachable_opener() {
        let playlist = ["unavailable", "online", "downloaded"].map(|name| Track {
            id: Some(TrackId::Provider(name.into())),
            name: name.into(),
            playable: name != "unavailable",
            ..Default::default()
        });
        let offline = |song: &Track| (song.name == "online").then_some(Unreachable::Offline);
        assert_eq!(collection_opener(&playlist, false, |_| None), Some(1));
        for shuffle in [false, true] {
            assert_eq!(collection_opener(&playlist, shuffle, offline), Some(2));
        }
        assert_eq!(collection_opener(&playlist[..1], false, |_| None), None);
        // When everything is offline, preserve the reason for the first playable song.
        let at = collection_opener(&playlist[..2], false, offline).unwrap();
        assert_eq!(
            check_start(&playlist, at, offline),
            Err(StartRejection::Unreachable(Unreachable::Offline))
        );
    }

    #[test]
    fn start_check_rejects_unplayable_unreachable_and_missing_before_queue_mutation() {
        let track = |id: &str, name: &str, playable: bool| Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let mut order = Order::<Origin>::new(false);
        order.start(
            vec![track("cur", "Current", true), track("up", "Upcoming", true)],
            0,
            None,
        );
        let rev = order.revision();

        let handover = vec![
            track("dead", "Unavailable Handover", false),
            track("net", "Online Only", true),
            track("ok", "Ready", true),
        ];

        assert_eq!(
            check_start(&handover, 99, |_| None),
            Err(StartRejection::Missing)
        );
        assert!(matches!(
            check_start(&handover, 0, |_| Some(Unreachable::Offline)),
            Err(StartRejection::Unavailable(rejected)) if rejected.name == "Unavailable Handover"
        ));
        assert_eq!(
            check_start(&handover, 1, |_| Some(Unreachable::OfflineMode)),
            Err(StartRejection::Unreachable(Unreachable::OfflineMode))
        );
        // Existing queue stays intact when handover is rejected.
        assert_eq!(order.revision(), rev);
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("Current"));

        assert_eq!(check_start(&handover, 2, |_| None), Ok(()));
        order.start(handover, 2, None);
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("Ready"));
    }

    #[test]
    fn transfer_gates_reject_refused_accounts_but_allow_other_lanes() {
        let song = |id| Track {
            id: Some(id),
            playable: true,
            ..Track::default()
        };
        let account = song(TrackId::Provider("account".into()));
        let local = song(TrackId::Local("file.flac".into()));
        let station = song(TrackId::Station("https://radio.example/stream".into()));
        let outside = song(TrackId::outside(music::SOUNDCLOUD, "42"));
        let gate = |track: &Track, refused, allowed, engine| {
            check_load_gate(track, refused, allowed, |_| None, |_| engine)
        };
        for reason in [Refusal::SignIn, Refusal::Plan("https://example.org")] {
            assert_eq!(
                gate(&account, Some(reason), true, true),
                Err(LoadRejection::Refused(reason))
            );
            assert!(gate(&local, Some(reason), true, true).is_ok());
            assert!(gate(&outside, Some(reason), true, true).is_ok());
        }
        assert_eq!(
            gate(&station, None, true, true),
            Err(LoadRejection::Unavailable)
        );
        assert_eq!(
            gate(&account, None, true, false),
            Err(LoadRejection::NoEngine)
        );
        assert_eq!(
            gate(&outside, None, false, true),
            Err(LoadRejection::OutsideDisabled)
        );
        assert_eq!(
            gate(&outside, None, true, false),
            Err(LoadRejection::OutsideUnavailable)
        );
    }

    #[test]
    fn ordered_start_validates_load_gates_before_replacing_finished_queue() {
        let track = |id: TrackId, name: &str, playable: bool| Track {
            id: Some(id),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let mut order = Order::<Origin>::new(false);
        order.start(
            vec![track(TrackId::Provider("done".into()), "Finished", true)],
            0,
            None,
        );
        order.finish();
        assert!(order.current().is_none());
        let rev = order.revision();

        let refusal = Refusal::Plan("https://example.org");
        let dropped = vec![track(
            TrackId::Provider("stream".into()),
            "Refused Song",
            true,
        )];
        assert_eq!(
            check_ordered_start(&dropped, Some(refusal), true, |_| None, |_| true),
            Err(Some(LoadRejection::Refused(refusal)))
        );
        assert_eq!(order.revision(), rev);
        assert!(order.current().is_none());
        assert_eq!(
            order
                .past()
                .map(|song| song.name.as_str())
                .collect::<Vec<_>>(),
            ["Finished"]
        );

        let unavailable = vec![track(TrackId::Provider("dead".into()), "Dead", false)];
        assert_eq!(
            check_ordered_start(
                &unavailable,
                Some(refusal),
                true,
                |_| Some(Unreachable::Offline),
                |_| true
            ),
            Err(Some(LoadRejection::Unavailable))
        );
        assert_eq!(
            check_ordered_start(&[], Some(refusal), true, |_| None, |_| true),
            Err(None)
        );

        let local = vec![track(TrackId::Local("file.flac".into()), "Local", true)];
        assert_eq!(
            check_ordered_start(&local, Some(refusal), true, |_| None, |_| true),
            Ok(TrackId::Local("file.flac".into()))
        );
    }

    #[test]
    fn begin_action_rejects_offline_and_unavailable_before_remote_handover() {
        let track = |id: TrackId, name: &str, playable: bool| Track {
            id: Some(id),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let tracks = vec![
            track(TrackId::Provider("dead".into()), "Unavailable", false),
            track(TrackId::Provider("stream".into()), "Streaming", true),
            track(TrackId::Local("local.flac".into()), "Local", true),
        ];

        assert_eq!(
            begin_action(&tracks, 1, true, |_| Some(Unreachable::Offline)),
            BeginAction::Reject(StartRejection::Unreachable(Unreachable::Offline))
        );
        assert!(matches!(
            begin_action(&tracks, 0, true, |_| Some(Unreachable::Offline)),
            BeginAction::Reject(StartRejection::Unavailable(rejected))
                if rejected.name == "Unavailable"
        ));
        assert_eq!(
            begin_action(&tracks, 1, true, |_| None),
            BeginAction::HandOver
        );
        assert_eq!(begin_action(&tracks, 2, true, |_| None), BeginAction::Local);
        assert_eq!(
            begin_action(&tracks, 1, false, |_| None),
            BeginAction::Local
        );
        assert_eq!(
            begin_action(&tracks, 99, true, |_| None),
            BeginAction::Reject(StartRejection::Missing)
        );
    }

    #[test]
    fn collection_source_uses_kept_tracks_offline_and_live_client_online() {
        let downloaded = Track {
            id: Some(TrackId::Provider("dl-1".into())),
            name: "Downloaded".into(),
            playable: true,
            ..Track::default()
        };

        // Online streaming keeps the provider-loading path even when a downloaded copy exists.
        assert_eq!(
            resolve_collection_source(false, Some("live"), false, false, false, || {
                Some(vec![downloaded.clone()])
            }),
            CollectionSource::Client("live")
        );

        // Offline mode and lost connections fall back to kept downloaded tracks.
        assert_eq!(
            resolve_collection_source(false, None::<&str>, true, true, true, || {
                Some(vec![downloaded.clone()])
            }),
            CollectionSource::Offline(vec![downloaded.clone()])
        );
        assert_eq!(
            resolve_collection_source(false, Some("live"), true, false, false, || {
                Some(vec![downloaded.clone()])
            }),
            CollectionSource::Offline(vec![downloaded])
        );

        // Without kept tracks, offline streaming reports why it cannot be reached.
        assert_eq!(
            resolve_collection_source(false, None::<&str>, true, true, true, || None),
            CollectionSource::Unreachable(Unreachable::OfflineMode)
        );
        assert_eq!(
            resolve_collection_source(false, Some("live"), true, false, false, || None),
            CollectionSource::Unreachable(Unreachable::Offline)
        );

        // Local collections always use the local client, and signed-out streaming does nothing.
        assert_eq!(
            resolve_collection_source(true, Some("local"), true, true, true, || None),
            CollectionSource::Client("local")
        );
        assert_eq!(
            resolve_collection_source(false, None::<&str>, true, true, false, || None),
            CollectionSource::None
        );
    }

    #[test]
    fn stale_playlist_enqueue_is_detected_on_generation_change() {
        assert!(!playlist_enqueue_stale(None, None));
        assert!(!playlist_enqueue_stale(Some(0), Some(0)));
        assert!(!playlist_enqueue_stale(Some(3), Some(3)));
        assert!(playlist_enqueue_stale(Some(0), Some(1)));
        assert!(playlist_enqueue_stale(Some(2), Some(3)));
        assert!(playlist_enqueue_stale(Some(2), Some(0)));
    }

    #[test]
    fn liked_songs_excludes_held_favorite_removals_while_preserving_warmed_undo() {
        let track = |id: &str, name: &str| Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let saved = Origin::saved();
        let held_id = TrackId::Provider("a".into());
        let withheld: HashSet<TrackId> = [held_id.clone()].into_iter().collect();
        let warmed_tracks = vec![
            track("a", "Unhearted"),
            track("b", "Still Liked"),
            track("c", "Also Liked"),
        ];
        let mut warm = Some(Warm::<()> {
            origin: saved.clone(),
            loaded: Some((warmed_tracks.clone(), None, Instant::now())),
            fetch: None,
            expiry: None,
        });

        // Preload skips the held favorite removal while the warm slot keeps the full snapshot.
        let preload_target = warmed_tracks
            .iter()
            .find(|t| !is_withheld(&saved, t, &withheld));
        assert_eq!(preload_target.map(|t| t.name.as_str()), Some("Still Liked"));

        // Playing or enqueueing while held excludes the removed favorite.
        let mut during_hold = warmed_tracks.clone();
        drop_withheld(&saved, &mut during_hold, &withheld);
        let names: Vec<_> = during_hold.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Still Liked", "Also Liked"]);

        // Playlist events leave a warmed Liked Songs snapshot intact for Undo.
        let mut sought = None;
        let playlist_id = ItemId::provider("pl-1");
        assert_eq!(
            invalidate_playlist_reads(
                &LibraryEvent::TracksDropped {
                    playlist: playlist_id,
                    tracks: vec![held_id],
                },
                false,
                &mut warm,
                &mut sought,
            ),
            PlaylistInvalidation::None
        );
        assert!(warm.as_ref().is_some_and(|slot| slot.serves(&saved)));

        // After Undo clears the held set, warmed playback and enqueue include the track again.
        let mut after_undo = warm
            .as_ref()
            .and_then(|slot| slot.loaded.as_ref())
            .map(|(tracks, _, _)| tracks.clone())
            .unwrap();
        drop_withheld(&saved, &mut after_undo, &HashSet::new());
        let names: Vec<_> = after_undo.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Unhearted", "Still Liked", "Also Liked"]);

        // Confirming a newly saved track invalidates a warmed Liked Songs snapshot.
        assert_eq!(
            invalidate_playlist_reads(&LibraryEvent::TrackSaved, false, &mut warm, &mut sought),
            PlaylistInvalidation::DroppedWarm
        );
        assert!(warm.is_none());
    }

    #[test]
    fn idle_remote_batch_keeps_every_request_after_the_first_playable_song() {
        let song = |name: &str, playable| Track {
            name: name.into(),
            playable,
            ..Track::default()
        };
        let mut tracks = vec![
            song("B", false),
            song("C", true),
            song("D", false),
            song("C", true),
        ];
        let mut checked = Vec::new();
        super::skip_rejected_openers(&mut tracks, |track| {
            checked.push(track.name.clone());
            super::check_start(std::slice::from_ref(track), 0, |_| None).is_ok()
        });
        assert_eq!(checked, ["B", "C"]);
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["C", "D", "C"]
        );
        super::skip_rejected_openers(&mut tracks, |_| false);
        assert!(tracks.is_empty());
    }

    #[test]
    fn unavailable_queue_selection_is_rejected_without_moving_cursor() {
        let track = |id: &str, name: &str, playable: bool| Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let mut order = Order::<Origin>::new(false);
        order.start(
            vec![
                track("past-dead", "Past Dead", false),
                track("now-ok", "Current", true),
                track("next-dead", "Next Dead", false),
                track("next-ok", "Next Ok", true),
            ],
            1,
            None,
        );
        let past_dead = order.uid(QueuePosition::Past(0)).unwrap().to_owned();
        let current = order.uid(QueuePosition::Current).unwrap().to_owned();
        let next_dead = order.uid(QueuePosition::Upcoming(0)).unwrap().to_owned();
        let next_ok = order.uid(QueuePosition::Upcoming(1)).unwrap().to_owned();

        assert_eq!(
            queue_pick(&order, &current, |_| None),
            Some(QueuePick::ToggleCurrent)
        );
        match queue_pick(&order, &next_dead, |_| None) {
            Some(QueuePick::Unavailable(rejected)) => {
                let toast = unavailable_toast(Some(&rejected));
                assert_eq!(toast.key.as_ref(), "toast-track-unavailable");
                assert_eq!(toast.name.as_deref(), Some("Next Dead"));
            }
            other => panic!("expected unavailable rejection, got {other:?}"),
        }
        assert!(matches!(
            queue_pick(&order, &past_dead, |_| None),
            Some(QueuePick::Unavailable(rejected)) if rejected.name == "Past Dead"
        ));
        assert_eq!(
            queue_pick(&order, &next_ok, |_| Some(Unreachable::OfflineMode)),
            Some(QueuePick::Unreachable(Unreachable::OfflineMode))
        );
        assert_eq!(
            queue_pick(&order, &next_ok, |_| None),
            Some(QueuePick::Select(QueuePosition::Upcoming(1)))
        );
        assert_eq!(queue_pick(&order, "missing-uid", |_| None), None);
        assert_eq!(order.current_uid(), Some(current.as_str()));
        assert_eq!(
            order.current().map(|song| song.name.as_ref()),
            Some("Current")
        );
    }

    #[test]
    fn pending_playlist_removal_also_hides_the_legacy_soundcloud_spelling() {
        let origin = Origin::playlist(ItemId::provider("pl-1"));
        let withheld = HashSet::from([TrackId::outside(music::SOUNDCLOUD, "42")]);
        let row = Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42")),
            ..Track::default()
        };
        assert!(is_withheld(&origin, &row, &withheld));
    }

    #[test]
    fn playlist_fetch_excludes_withheld_tracks_and_keeps_other_origins() {
        let track = |id: Option<&str>, name: &str| Track {
            id: id.map(|id| TrackId::Provider(id.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let withheld: HashSet<TrackId> = [TrackId::Provider("b".into())].into_iter().collect();
        let original = vec![
            track(Some("a"), "First"),
            track(Some("b"), "Withheld"),
            track(Some("c"), "Third"),
            track(Some("b"), "Withheld Duplicate"),
            track(None, "Nameless"),
        ];

        let playlist = Origin::playlist(ItemId::provider("pl-1"));
        assert!(is_withheld(&playlist, &original[1], &withheld));
        assert!(!is_withheld(&playlist, &original[0], &withheld));
        assert!(!is_withheld(&playlist, &original[4], &withheld));

        let mut playlist_tracks = original.clone();
        drop_withheld(&playlist, &mut playlist_tracks, &withheld);
        let names: Vec<_> = playlist_tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["First", "Third", "Nameless"]);

        let album = Origin::album(ItemId::provider("al-1"));
        assert!(!is_withheld(&album, &original[1], &withheld));
        let mut album_tracks = original;
        drop_withheld(&album, &mut album_tracks, &withheld);
        assert_eq!(album_tracks.len(), 5);
    }

    #[test]
    fn confirmed_playlist_removal_invalidates_warmed_snapshot_while_preserving_undo() {
        let track = |id: &str, name: &str| Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let playlist_id = ItemId::provider("pl-1");
        let playlist = Origin::playlist(playlist_id.clone());
        let removed = TrackId::Provider("b".into());
        let tracks = vec![
            track("a", "First"),
            track("b", "Removed"),
            track("c", "Third"),
        ];
        let mut warm = Some(Warm::<()> {
            origin: playlist.clone(),
            loaded: Some((tracks.clone(), None, Instant::now())),
            fetch: None,
            expiry: None,
        });
        let mut sought = None;

        // Holding tracks for Undo leaves the warmed snapshot intact so Undo can still restore them.
        assert_eq!(
            invalidate_playlist_reads(
                &LibraryEvent::TracksHeld {
                    playlist: playlist_id.clone(),
                    tracks: vec![removed.clone()],
                },
                false,
                &mut warm,
                &mut sought,
            ),
            PlaylistInvalidation::None
        );
        assert!(warm.as_ref().is_some_and(|slot| slot.serves(&playlist)));

        // Undoing the removal keeps the warmed snapshot with the restored track.
        assert_eq!(
            invalidate_playlist_reads(
                &LibraryEvent::TracksRestored {
                    playlist: playlist_id.clone(),
                    tracks: vec![removed.clone()],
                },
                false,
                &mut warm,
                &mut sought,
            ),
            PlaylistInvalidation::None
        );
        assert_eq!(
            warm.as_ref()
                .and_then(|slot| slot.loaded.as_ref())
                .map(|(loaded, _, _)| loaded.len()),
            Some(3)
        );

        // Confirming the removal drops the stale warmed snapshot.
        assert_eq!(
            invalidate_playlist_reads(
                &LibraryEvent::TracksDropped {
                    playlist: playlist_id.clone(),
                    tracks: vec![removed.clone()],
                },
                false,
                &mut warm,
                &mut sought,
            ),
            PlaylistInvalidation::DroppedWarm
        );
        assert!(warm.is_none());

        // Confirmed removals for another playlist never drop an unrelated playlist or an album.
        let mut other_playlist = Some(Warm::<()> {
            origin: Origin::playlist(ItemId::provider("pl-2")),
            loaded: Some((tracks.clone(), None, Instant::now())),
            fetch: None,
            expiry: None,
        });
        let mut same_id_album = Some(Warm::<()> {
            origin: Origin::album(playlist_id.clone()),
            loaded: Some((tracks, None, Instant::now())),
            fetch: None,
            expiry: None,
        });
        let dropped = LibraryEvent::TracksDropped {
            playlist: playlist_id,
            tracks: vec![removed],
        };
        assert_eq!(
            invalidate_playlist_reads(&dropped, false, &mut other_playlist, &mut sought),
            PlaylistInvalidation::None
        );
        assert!(other_playlist.is_some());
        assert_eq!(
            invalidate_playlist_reads(&dropped, false, &mut same_id_album, &mut sought),
            PlaylistInvalidation::None
        );
        assert!(same_id_album.is_some());
    }

    /// The Liked Music of two channels carries one id. Tracks warmed under one connection must
    /// not start under the next, loaded or still on their way, and neither must a press that
    /// was waiting on them. Whatever was read through no connection stays.
    #[test]
    fn a_change_of_connection_drops_what_was_fetched_through_the_old_one() {
        let track = Track {
            id: Some(TrackId::Provider("a".into())),
            name: "From the first channel".into(),
            playable: true,
            ..Track::default()
        };
        let liked = Origin::playlist(ItemId::linked("LM"));
        let own = Origin::playlist(ItemId::provider("pl-1"));
        assert!(liked.is_linked() && !own.is_linked());
        // a pointer resting on its play button reads nothing: only a press does
        assert!(!liked.warms() && own.warms());

        let mut loaded = Some(Warm::<()> {
            origin: liked.clone(),
            loaded: Some((vec![track], None, Instant::now())),
            fetch: None,
            expiry: None,
        });
        assert!(loaded.as_ref().unwrap().serves(&liked));
        let mut sought = None;
        assert!(!drop_linked_reads(false, &mut loaded, &mut sought));
        assert!(loaded.is_none());

        let mut running = Some(Warm::<()> {
            origin: liked.clone(),
            loaded: None,
            fetch: Some((1, ())),
            expiry: None,
        });
        let mut sought = Some(Sought {
            origin: liked,
            shuffled: false,
            token: 2,
        });
        assert!(drop_linked_reads(true, &mut running, &mut sought));
        assert!(running.is_none() && sought.is_none());

        let mut kept = Some(Warm::<()> {
            origin: own.clone(),
            loaded: None,
            fetch: Some((3, ())),
            expiry: None,
        });
        let mut sought = Some(Sought {
            origin: own,
            shuffled: false,
            token: 4,
        });
        assert!(!drop_linked_reads(true, &mut kept, &mut sought));
        assert!(kept.is_some() && sought.is_some());
    }

    #[test]
    fn confirmed_playlist_removal_invalidates_in_flight_warm_and_sought_reads() {
        let track = |id: &str, name: &str| Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let playlist_id = ItemId::provider("pl-1");
        let playlist = Origin::playlist(playlist_id.clone());
        let dropped = LibraryEvent::TracksDropped {
            playlist: playlist_id.clone(),
            tracks: vec![TrackId::Provider("b".into())],
        };

        // An in-flight warm fetch is dropped on confirmed removal, and a late stale token cannot
        // populate a replacement warm read.
        let mut warm = Some(Warm::<()> {
            origin: playlist.clone(),
            loaded: None,
            fetch: Some((1, ())),
            expiry: None,
        });
        let mut sought = None;
        assert_eq!(
            invalidate_playlist_reads(&dropped, false, &mut warm, &mut sought),
            PlaylistInvalidation::DroppedWarm
        );
        assert!(warm.is_none());

        let mut replacement = Warm::<()> {
            origin: playlist.clone(),
            loaded: None,
            fetch: Some((2, ())),
            expiry: None,
        };
        assert!(!replacement.finish(&playlist, 1, vec![track("b", "Stale")], None, None));
        assert!(replacement.loaded.is_none());
        assert!(replacement.finish(&playlist, 2, vec![track("a", "Fresh")], None, None));
        assert_eq!(
            replacement
                .loaded
                .as_ref()
                .map(|(loaded, _, _)| loaded[0].name.as_ref()),
            Some("Fresh")
        );

        // An in-flight pressed read restarts on confirmed removal, cancels on deletion, and is
        // ignored once no fetch task is running.
        sought = Some(Sought {
            origin: playlist.clone(),
            shuffled: true,
            token: 3,
        });
        assert_eq!(
            invalidate_playlist_reads(&dropped, true, &mut warm, &mut sought),
            PlaylistInvalidation::RefetchSought
        );
        assert!(sought.is_some());
        assert_eq!(
            invalidate_playlist_reads(&dropped, false, &mut warm, &mut sought),
            PlaylistInvalidation::None
        );
        assert_eq!(
            invalidate_playlist_reads(
                &LibraryEvent::PlaylistGone(playlist_id),
                true,
                &mut warm,
                &mut sought,
            ),
            PlaylistInvalidation::CancelSought
        );
        assert!(sought.is_none());
    }

    #[test]
    fn dropped_songs_keep_order_outside_and_offline_downloads() {
        let track = |id: TrackId, name: &str, playable: bool| Track {
            id: Some(id),
            name: name.into(),
            album: format!("Album {name}").into(),
            playable,
            ..Track::default()
        };
        let outside = track(TrackId::outside("youtube", "yt-1"), "Outside", true);
        let downloaded = track(TrackId::Provider("dl-1".into()), "Downloaded", true);
        let online_only = track(TrackId::Provider("net-1".into()), "Streaming", true);
        let unavailable = track(TrackId::Provider("dead-1".into()), "Unavailable", false);
        let station = track(TrackId::Station("radio-1".into()), "Radio", true);

        let outcome = partition_dropped_songs(
            vec![outside, online_only, downloaded, unavailable, station],
            |song| match song.id.as_ref() {
                Some(TrackId::Provider(id)) if id == "net-1" => Some(Unreachable::OfflineMode),
                _ => None,
            },
        );
        let names: Vec<_> = outcome.ready.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Outside", "Downloaded"]);
        assert_eq!(outcome.ready[0].album.as_ref(), "Album Outside");
        assert_eq!(outcome.rejected_offline, 1);
        assert_eq!(outcome.rejected_unavailable, 1);
        assert!(matches!(
            outcome.first_unreachable,
            Some(Unreachable::OfflineMode)
        ));
        assert_eq!(
            outcome.first_unavailable.as_ref().map(|t| t.name.as_str()),
            Some("Unavailable")
        );
    }

    #[test]
    fn unavailable_picks_only_link_to_existing_song_pages() {
        let toast = |id| {
            unavailable_toast(Some(&Track {
                id,
                name: "Song".into(),
                ..Default::default()
            }))
        };
        assert!(
            toast(Some(TrackId::Provider("upload".into())))
                .target
                .is_some()
        );
        for id in [
            None,
            Some(TrackId::outside("youtube", "video")),
            Some(TrackId::Station("radio".into())),
        ] {
            let message = toast(id);
            assert!(message.target.is_none());
            assert_eq!(message.name.as_deref(), Some("Song"));
        }
        let collection = unavailable_toast(None);
        assert!(collection.name.is_none() && collection.target.is_none());
    }

    /// A quality change reloads a YouTube Music song through the guest engine, whose pending
    /// fetch the new ask dropped, and through that engine alone.
    #[test]
    fn a_retune_reloads_the_song_through_its_own_engine() {
        assert_eq!(reloads_after_retune(true, true, true), Some(Lane::Outside));
        assert_eq!(reloads_after_retune(true, false, true), Some(Lane::Account));
        assert_eq!(
            reloads_after_retune(true, false, false),
            Some(Lane::Account)
        );
        assert_eq!(reloads_after_retune(false, true, true), None);
        assert_eq!(reloads_after_retune(false, false, true), None);
    }

    /// With the outside switch off, a quality change neither reloads the outside song still
    /// playing out, which would ask the service again and, refused, cut it short, nor reloads
    /// it through the account's engine.
    #[test]
    fn a_retune_with_the_switch_off_lets_an_outside_song_finish() {
        assert_eq!(reloads_after_retune(true, true, false), None);
    }

    /// Turning the outside switch off never lets a song start that was not yet heard: one still
    /// loading is stopped before its fetch can land and passed over, one heard plays on with
    /// only its fetch-ahead dropped, and an idle guest engine lets go of everything it holds.
    #[test]
    fn the_outside_switch_stops_what_is_not_yet_heard() {
        // a song loading or held for a resume that nobody heard is passed over
        assert_eq!(switched_off(true, true, false), SwitchedOff::PassOver);
        // one heard and fetched again, as a paused song is after a quality change, keeps its
        // place while that fetch stops
        assert_eq!(switched_off(true, true, true), SwitchedOff::Hold);
        // one heard and fetched plays on, and only what lies ahead goes
        assert_eq!(switched_off(true, false, true), SwitchedOff::Unfetch);
        assert_eq!(switched_off(true, false, false), SwitchedOff::Unfetch);
        for (fetching, heard) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(switched_off(false, fetching, heard), SwitchedOff::Stop);
        }
    }

    /// A paused outside song whose engine an output rebuild retired still resumes, since its
    /// load builds the engine again, while a track of a lane whose engine is down does not.
    #[test]
    fn a_paused_outside_song_reloads_without_its_engine() {
        assert!(reloads_without(Some(Lane::Outside), false));
        assert!(!reloads_without(Some(Lane::Account), false));
        assert!(!reloads_without(Some(Lane::Local), false));
        assert!(!reloads_without(None, false));
        assert!(reloads_without(Some(Lane::Account), true));
    }

    /// The outside switch is read when a load is dispatched, not when it was scheduled: a
    /// YouTube Music song asked for while the switch was on is not requested once it is off,
    /// while an upload loads either way.
    #[test]
    fn the_outside_switch_is_read_at_dispatch() {
        let video = TrackId::outside("youtube", "dQw4w9WgXcQ");
        let upload = TrackId::Provider("f23859a8-cc51-4e9d-9133-039b5cf33b14".into());
        let mut allowed = true;
        assert!(may_request(&video, allowed), "scheduled while on");
        allowed = false;
        assert!(
            !may_request(&video, allowed),
            "dispatched after turning off"
        );
        assert!(may_request(&upload, allowed));
        assert!(may_request(&TrackId::Local("a.flac".into()), allowed));
    }

    /// Each song plays through the engine its id names: an upload by its id on the account's,
    /// a YouTube Music result by its video id on the guest engine, never one for the other.
    #[test]
    fn a_song_plays_through_the_engine_its_id_names() {
        assert_eq!(
            Lane::of(&TrackId::Provider(
                "f23859a8-cc51-4e9d-9133-039b5cf33b14".into()
            )),
            Lane::Account
        );
        assert_eq!(
            Lane::of(&TrackId::outside("youtube", "dQw4w9WgXcQ")),
            Lane::Outside
        );
        assert_eq!(Lane::of(&TrackId::Local("a.flac".into())), Lane::Local);
        assert_eq!(
            Lane::of(&TrackId::Station("https://radio.example/stream".into())),
            Lane::Local
        );
    }

    #[test]
    fn never_amplifies_past_unity() {
        assert_eq!(gain(1.), 1.);
        for step in 0..=100 {
            assert!(gain(step as f32 / 100.) <= 1.);
        }
    }

    #[test]
    fn silences_a_closed_slider() {
        assert_eq!(gain(0.), 0.);
        assert_eq!(gain(-1.), 0.);
        assert_eq!(gain(2.), 1.);
    }

    #[test]
    fn rises_with_the_slider() {
        let mut last = gain(0.);
        for step in 1..=100 {
            let next = gain(step as f32 / 100.);
            assert!(next > last, "gain fell at {step}");
            last = next;
        }
    }

    #[test]
    fn halves_the_slider_to_the_taper_midpoint() {
        let expected = 10f32.powf(-super::TAPER_DB / 40.);
        assert!((gain(0.5) - expected).abs() < 1e-6);
    }

    #[test]
    fn mute_restores_the_last_volume_and_repeated_switches_are_safe() {
        let mut mute = MuteMemory::default();
        assert_eq!(mute.change(true, 0.62, None), Some(0.));
        assert_eq!(mute.change(true, 0., None), None);
        assert_eq!(mute.change(false, 0., None), Some(0.62));
        assert_eq!(mute.change(false, 0.62, None), None);
    }

    #[test]
    fn a_volume_change_while_muted_discards_the_stale_restore_level() {
        let mut mute = MuteMemory::default();
        assert_eq!(mute.change(true, 0.4, None), Some(0.));
        mute.volume_changed();
        assert_eq!(mute.change(false, 0.25, None), None);
    }

    #[test]
    fn mute_handles_zero_volume_without_inventing_a_restore_level() {
        let mut mute = MuteMemory::default();
        assert_eq!(mute.change(true, 0., None), None);
        assert_eq!(mute.change(false, 0., None), Some(DEFAULT_UNMUTE_VOLUME));
    }

    #[test]
    fn mute_does_not_restore_a_different_remote_device() {
        let mut mute = MuteMemory::default();
        assert_eq!(mute.change(true, 0.55, Some("device-a".into())), Some(0.));
        assert_eq!(
            mute.change(false, 0., Some("device-b".into())),
            Some(DEFAULT_UNMUTE_VOLUME)
        );
    }

    #[test]
    fn resume_from_an_old_decoder_keeps_the_replacement_seek_parked() {
        let mut clock = LiveClock::new();
        let requested = Duration::from_secs(37);
        let mut target = Some(requested);
        clock.reset(requested, false);
        let old = Duration::from_secs(17);
        assert_eq!(clock.landed(old, &mut target, true, true), requested);
        assert_eq!(target, Some(requested));
        assert_eq!(clock.at(Instant::now() + Duration::from_secs(2)), requested);
        clock.landed(requested, &mut target, true, true);
        assert_eq!(target, None);
        assert!(clock.at(Instant::now() + Duration::from_secs(2)) > requested);
    }

    #[test]
    fn live_clock_does_not_jump_when_corrected() {
        let began = Instant::now();
        let mut clock = LiveClock {
            base: Duration::from_secs(10),
            since: Some(began),
            correction: 0.,
            settle: 1.,
        };
        let corrected = began + Duration::from_millis(500);
        let before = clock.at(corrected);

        clock.correct_at(Duration::from_secs(10), corrected);

        assert_eq!(clock.at(corrected), before);
    }

    #[test]
    fn live_clock_slews_backward_corrections_without_reversing() {
        let began = Instant::now();
        let corrected = began + Duration::from_secs(1);
        let mut clock = LiveClock {
            base: Duration::from_secs(10),
            since: Some(began),
            correction: 0.,
            settle: 1.,
        };
        clock.correct_at(Duration::from_secs(9), corrected);

        let samples = (0..=30).map(|step| clock.at(corrected + Duration::from_millis(step * 100)));
        let mut previous = Duration::ZERO;
        for sample in samples {
            assert!(sample >= previous);
            previous = sample;
        }
    }

    #[test]
    fn volume_keys_move_by_the_wheel_step() {
        assert!((volume_after(0.5, 1) - (0.5 + VOLUME_STEP)).abs() < 1e-6);
        assert!((volume_after(0.5, -1) - (0.5 - VOLUME_STEP)).abs() < 1e-6);
        assert!((volume_after(0.5, 1) - 0.55).abs() < 1e-6);
    }

    #[test]
    fn volume_keys_stop_at_silence_and_full_volume() {
        assert_eq!(volume_after(0.98, 1), 1.);
        assert_eq!(volume_after(0.02, -1), 0.);
        assert_eq!(volume_after(1., 1), 1.);
    }

    #[test]
    fn seek_keys_move_five_seconds_each_way() {
        let total = Duration::from_secs(100);
        assert_eq!(
            seek_target(Duration::from_secs(10), total, true),
            Duration::from_secs(15)
        );
        assert_eq!(
            seek_target(Duration::from_secs(10), total, false),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn seek_keys_stop_at_the_start_and_end_of_the_track() {
        let total = Duration::from_secs(100);
        assert_eq!(
            seek_target(Duration::from_secs(2), total, false),
            Duration::ZERO
        );
        assert_eq!(seek_target(Duration::from_secs(98), total, true), total);
    }

    #[test]
    fn deferred_advance_survives_metadata_refresh_and_skips_a_verified_deletion() {
        let owner = DeletionOwner::from_parts(Some("local"), None, 0);
        let song = |name: &str| music::Track {
            id: Some(TrackId::Local(name.into())),
            playable: true,
            ..Default::default()
        };
        let mut current = song("a");
        let next = song("b");
        let ids = [current.id.clone().unwrap(), next.id.clone().unwrap()];
        let mut order = logic::queue::Order::new(false);
        order.start(vec![current.clone(), next], 0, Some("album"));
        let generation = order.generation();
        let mut pending = PendingDeletions::default();
        pending.begin(&owner, &ids);
        assert!(
            !order
                .current()
                .into_iter()
                .chain(order.upcoming())
                .any(|track| pending.is_selectable(&owner, track))
        );
        current.name = "Updated".into();
        assert!(order.refresh(|id| (Some(id) == current.id.as_ref()).then_some(&current)));
        assert_eq!(generation, order.generation());

        let mut separate = logic::queue::Order::new(false);
        separate.start(vec![current, song("b")], 0, Some("album"));
        pending.release(&owner, &ids[..1]);
        assert!(separate.remove_tracks(&ids[..1]));
        assert!(
            !separate
                .upcoming()
                .any(|track| pending.is_selectable(&owner, track))
        );
        pending.release(&owner, &ids[1..]);
        assert!(
            separate
                .upcoming()
                .any(|track| pending.is_selectable(&owner, track))
        );
        order.remove_tracks(&ids[1..]);
        order.finish();
        assert!(order.current().is_none() && order.has_previous());
    }

    #[test]
    fn deletion_owner_isolates_accounts_and_unidentified_sessions() {
        let acct_a = DeletionOwner::from_parts(Some("musicat"), Some("acct-a".into()), 0);
        let acct_b = DeletionOwner::from_parts(Some("musicat"), Some("acct-b".into()), 0);
        let acct_a_later = DeletionOwner::from_parts(Some("musicat"), Some("acct-a".into()), 3);
        let anon_0 = DeletionOwner::from_parts(Some("musicat"), None, 0);
        let anon_1 = DeletionOwner::from_parts(Some("musicat"), None, 1);

        assert_ne!(acct_a, acct_b);
        assert_eq!(acct_a, acct_a_later);
        assert_ne!(anon_0, anon_1);
        assert_ne!(anon_0, acct_a);
        assert_eq!(acct_a.identified(), Some(("musicat", "acct-a")));
        assert!(anon_0.identified().is_none());
    }

    #[test]
    fn pending_deletions_count_overlapping_batches_and_isolate_owners() {
        use music::Track;

        let acct_a = DeletionOwner::from_parts(Some("musicat"), Some("acct-a".into()), 0);
        let acct_b = DeletionOwner::from_parts(Some("musicat"), Some("acct-b".into()), 0);
        let anon_0 = DeletionOwner::from_parts(Some("musicat"), None, 0);
        let a = TrackId::Local("/music/a.flac".into());
        let b = TrackId::Local("/music/b.flac".into());
        let c = TrackId::Local("/music/c.flac".into());
        let track = |id: &TrackId| Track {
            id: Some(id.clone()),
            playable: true,
            ..Track::default()
        };
        let upcoming = [track(&a), track(&b), track(&c)];

        let mut pending = PendingDeletions::default();
        pending.begin(&acct_a, &[a.clone(), b.clone()]);
        pending.begin(&acct_a, &[b.clone(), c.clone()]);
        pending.begin(&anon_0, std::slice::from_ref(&a));

        // acct_a skips shielded tracks; acct_b on the same provider is unaffected.
        assert_eq!(
            upcoming.iter().find(|t| pending.is_selectable(&acct_a, t)),
            None
        );
        assert_eq!(
            upcoming
                .iter()
                .find(|t| pending.is_selectable(&acct_b, t))
                .and_then(|t| t.id.as_ref()),
            Some(&a)
        );

        // Finishing the first overlapping batch unshields `a` while `b` stays shielded.
        pending.release(&acct_a, &[a.clone(), b.clone()]);
        assert!(pending.is_selectable(&acct_a, &upcoming[0]));
        assert!(!pending.is_selectable(&acct_a, &upcoming[1]));
        assert!(!pending.is_selectable(&acct_a, &upcoming[2]));

        // Sign-out pruning drops stale anonymous sessions without touching identified owners.
        pending.prune_session_before(1);
        assert!(!pending.contains(&anon_0, &a));
        assert!(pending.contains(&acct_a, &b));

        // Finishing the second batch unshields `b` and `c`.
        pending.release(&acct_a, &[b, c]);
        assert!(pending.is_selectable(&acct_a, &upcoming[1]));
        assert!(pending.is_selectable(&acct_a, &upcoming[2]));
    }

    #[test]
    fn sign_out_retaining_local_rows_keeps_pending_owner_while_isolating_replacement_accounts() {
        let local_a = TrackId::Local("/music/a.flac".into());
        let local_b = TrackId::Local("/music/b.flac".into());

        // Local-only sign-out that retains local rows keeps the local owner active and shielded
        // until a replacement account (identified or unidentified) signs in.
        let mut generation = 0;
        let mut retained = None;
        let mut current = DeletionOwner::from_parts(Some("local"), Some("local".into()), 0);
        let local_owner = current.clone();
        let mut pending = PendingDeletions::default();
        pending.begin(&local_owner, std::slice::from_ref(&local_a));

        deletion_owner_on_sign_out(
            &mut generation,
            &mut retained,
            &mut current,
            &mut pending,
            (None, None),
            true,
        );
        assert_eq!(current, local_owner);
        assert_eq!(retained.as_ref(), Some(&local_owner));
        assert_eq!(
            DeletionOwner::active((None, None), generation, retained.as_ref(), &current, false),
            local_owner
        );
        assert!(pending.contains(&current, &local_a));

        // Signing into an unidentified replacement account drops the retained owner and isolates it.
        deletion_owner_on_sign_in(
            &mut generation,
            &mut retained,
            &mut current,
            &mut pending,
            (Some("spotify"), None),
            false,
        );
        assert!(retained.is_none());
        assert_ne!(current, local_owner);
        assert!(!pending.contains(&current, &local_a));

        // An unidentified session whose sign-out retains local rows stays shielded while signed out,
        // then yields to a new generation when another unidentified account signs in on the same provider.
        let anon_owner = current.clone();
        pending.begin(&anon_owner, std::slice::from_ref(&local_b));
        deletion_owner_on_sign_out(
            &mut generation,
            &mut retained,
            &mut current,
            &mut pending,
            (Some("spotify"), None),
            true,
        );
        assert_eq!(current, anon_owner);
        assert!(pending.contains(&current, &local_b));

        deletion_owner_on_sign_in(
            &mut generation,
            &mut retained,
            &mut current,
            &mut pending,
            (Some("spotify"), None),
            true,
        );
        assert!(retained.is_none());
        assert_ne!(current, anon_owner);
        assert!(!pending.contains(&anon_owner, &local_b));
        assert!(!pending.contains(&current, &local_b));

        // Emptying a retained queue while signed out releases the retained owner and prunes stale
        // anonymous pending deletions.
        let signed_out_anon = current.clone();
        pending.begin(&signed_out_anon, std::slice::from_ref(&local_b));
        deletion_owner_on_sign_out(
            &mut generation,
            &mut retained,
            &mut current,
            &mut pending,
            (None, None),
            true,
        );
        assert_eq!(current, signed_out_anon);
        assert!(pending.contains(&current, &local_b));

        deletion_owner_on_queue_empty(
            generation,
            &mut retained,
            &mut current,
            &mut pending,
            (None, None),
        );
        assert!(retained.is_none());
        assert_ne!(current, signed_out_anon);
        assert!(!pending.contains(&signed_out_anon, &local_b));
    }

    #[test]
    fn previous_requires_a_playable_nonpending_history_target() {
        let owner = DeletionOwner::from_parts(Some("local"), None, 0);
        let song = |name: &str, playable: bool| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let unplayable = song("unplayable", false);
        let pending_song = song("pending", true);
        let current = song("current", true);
        let pending_id = pending_song.id.clone().unwrap();

        let mut order = Order::<Origin>::new(false);
        order.start(vec![unplayable, pending_song.clone(), current], 2, None);
        let rev = order.revision();

        let mut pending = PendingDeletions::default();
        pending.begin(&owner, std::slice::from_ref(&pending_id));

        // An unplayable non-pending entry in history does not satisfy the previous guard.
        assert!(
            !order
                .past()
                .any(|track| pending.is_selectable(&owner, track))
        );
        assert_eq!(order.revision(), rev);
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("current"));

        // When an earlier playable non-pending entry exists, previous skips the pending one.
        let earlier = song("earlier", true);
        let mut order = Order::<Origin>::new(false);
        order.start(vec![earlier, pending_song, song("now", true)], 2, None);
        assert!(
            order
                .past()
                .any(|track| pending.is_selectable(&owner, track))
        );
        let landed = std::iter::from_fn(|| order.previous())
            .find(|track| !pending.is_track_pending(&owner, track));
        assert_eq!(landed.as_ref().map(|t| t.name.as_str()), Some("earlier"));
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("earlier"));
    }

    /// Nothing starts or moves on by itself while the listener's latest word is pause: an engine
    /// rebuilt under a pause it has yet to confirm stays paused, as does one rebuilt after a
    /// reconnect, and a track that fails to load while paused holds the next one paused.
    #[test]
    fn nothing_starts_or_moves_on_while_the_listener_paused() {
        let live = [
            PlaybackState::Playing,
            PlaybackState::Loading,
            PlaybackState::Paused,
        ];
        for state in &live {
            assert_eq!(Intent::Pause.carries(state), Some(false), "{state:?}");
            assert_eq!(Intent::Play.carries(state), Some(true), "{state:?}");
        }
        for intent in [Intent::Play, Intent::Pause] {
            assert_eq!(intent.carries(&PlaybackState::Idle), Some(false));
            assert_eq!(intent.carries(&PlaybackState::Failed("gone".into())), None);
        }

        for exhausted in [false, true] {
            for repeat in [Repeat::Off, Repeat::All, Repeat::One] {
                assert_eq!(
                    Intent::Pause.after_failure(exhausted, repeat),
                    AfterFailure::HoldNext
                );
            }
        }
        assert_eq!(
            Intent::Play.after_failure(true, Repeat::One),
            AfterFailure::HoldNext
        );
        assert_eq!(
            Intent::Play.after_failure(false, Repeat::One),
            AfterFailure::Again
        );
        assert_eq!(
            Intent::Play.after_failure(false, Repeat::All),
            AfterFailure::Advance
        );
        assert!(Intent::Play.sounds());
        assert!(!Intent::Pause.sounds());
    }

    #[test]
    fn pending_play_sets_intent_arms_deferred_load_and_allows_pause() {
        let id = TrackId::Local("/music/pending.flac".into());

        // Resuming a paused deferred load sets play intent while keeping it armed for completion.
        let mut intent = Intent::Pause;
        let mut deferred_load = Some(id.clone());
        request_pending_play(
            &mut intent,
            &mut deferred_load,
            &PlaybackState::Paused,
            id.clone(),
        );
        assert_eq!(intent, Intent::Play);
        assert_eq!(deferred_load.as_ref(), Some(&id));

        // A subsequent pause clears the play intent without disturbing the deferred load slot.
        intent = Intent::Pause;
        assert_eq!(intent, Intent::Pause);
        assert_eq!(deferred_load.as_ref(), Some(&id));

        // Resuming a paused pending track that was not yet deferred arms deferred_load too.
        let mut deferred_load = None;
        request_pending_play(
            &mut intent,
            &mut deferred_load,
            &PlaybackState::Paused,
            id.clone(),
        );
        assert_eq!(intent, Intent::Play);
        assert_eq!(deferred_load.as_ref(), Some(&id));

        // Play before the engine acknowledges Pause must still resume after verification.
        intent = Intent::Pause;
        let mut deferred_load = None;
        request_pending_play(
            &mut intent,
            &mut deferred_load,
            &PlaybackState::Playing,
            id.clone(),
        );
        assert_eq!(deferred_load.as_ref(), Some(&id));

        // Verification outlives the usual echo window. A late acknowledgement cannot
        // undo the newer request, in either direction, until the hold is released.
        let late = Some(super::ECHO_WINDOW + Duration::from_secs(1));
        assert!(intent.overtakes(Intent::Pause, deferred_load.is_some(), late));
        assert!(!intent.overtakes(Intent::Pause, false, late));
        assert!(Intent::Pause.overtakes(Intent::Play, true, late));
        assert!(!intent.overtakes(Intent::Play, true, late));

        // A play press while already playing keeps play intent without arming an unnecessary reload.
        let mut deferred_load = None;
        request_pending_play(&mut intent, &mut deferred_load, &PlaybackState::Playing, id);
        assert_eq!(intent, Intent::Play);
        assert!(deferred_load.is_none());
    }

    #[test]
    fn deferred_advance_survives_unrelated_row_removal_and_yields_to_user_intervention() {
        let song = |name: &str| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let past = song("past");
        let mut current = song("current");
        let pending_next = song("pending");
        let unrelated = song("unrelated");

        let mut order = Order::new(false);
        order.start(
            vec![past, current.clone(), pending_next, unrelated],
            1,
            Some("album"),
        );
        let starts = 4;
        let deferred = DeferredAdvance::capture(starts, order.uid(QueuePosition::Current));
        let generation = order.generation();

        // Metadata refresh keeps the blocked advance valid.
        current.name = "current (edited)".into();
        assert!(order.refresh(|id| (Some(id) == current.id.as_ref()).then_some(&current)));
        assert!(deferred.matches(starts, order.uid(QueuePosition::Current)));

        // Removing an unrelated upcoming or past row bumps queue generation/revision
        // without cancelling the blocked advance for the current occurrence.
        assert!(order.remove(QueuePosition::Upcoming(1)).is_some());
        assert_ne!(order.generation(), generation);
        assert!(deferred.matches(starts, order.uid(QueuePosition::Current)));

        assert!(order.remove(QueuePosition::Past(0)).is_some());
        assert!(deferred.matches(starts, order.uid(QueuePosition::Current)));

        // A newer playback request or removing the current occurrence cancels it.
        assert!(!deferred.matches(starts + 1, order.uid(QueuePosition::Current)));
        assert!(order.remove_tracks(current.id.as_slice()));
        assert!(!deferred.matches(starts, order.uid(QueuePosition::Current)));
    }

    #[test]
    fn automatic_advance_defers_for_pending_upcoming_song_instead_of_skipping_past_it() {
        let owner = DeletionOwner::from_parts(Some("local"), None, 0);
        let song = |name: &str, playable: bool| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let a = song("a", true);
        let unplayable = song("unplayable", false);
        let b = song("b", true);
        let c = song("c", true);
        let d = song("d", true);
        let b_id = b.id.clone().unwrap();
        let c_id = c.id.clone().unwrap();

        // A pending playable upcoming song blocks automatic advance even when later songs are ready.
        let mut order = Order::new(false);
        order.start(vec![a, unplayable, b, c, d], 0, Some("album"));
        let mut pending = PendingDeletions::default();
        pending.begin(&owner, std::slice::from_ref(&b_id));
        pending.begin(&owner, std::slice::from_ref(&c_id));

        assert_eq!(
            automatic_advance_step(&order, Repeat::Off, &pending, &owner),
            AdvanceStep::Defer
        );
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("a"));

        // When batch 1 confirms `b` missing while batch 2 still checks `c`, advance stays deferred
        // instead of skipping past `c` to `d`.
        pending.release(&owner, std::slice::from_ref(&b_id));
        order.remove_tracks(std::slice::from_ref(&b_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::Off, &pending, &owner),
            AdvanceStep::Defer
        );
        assert_eq!(order.current().map(|t| t.name.as_str()), Some("a"));

        // Once batch 2 verifies `c` is still on disk, advance resumes in order at `c`.
        pending.release(&owner, std::slice::from_ref(&c_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::Off, &pending, &owner),
            AdvanceStep::Next
        );
        let next = std::iter::from_fn(|| order.advance()).find(|track| track.playable);
        assert_eq!(next.as_ref().map(|t| t.name.as_str()), Some("c"));
        assert_eq!(order.upcoming().next().map(|t| t.name.as_str()), Some("d"));
    }

    #[test]
    fn automatic_advance_repeat_all_defers_for_pending_upcoming_and_wrap_targets() {
        let owner = DeletionOwner::from_parts(Some("local"), None, 0);
        let song = |name: &str| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let a = song("a");
        let b = song("b");
        let c = song("c");
        let d = song("d");
        let a_id = a.id.clone().unwrap();
        let b_id = b.id.clone().unwrap();
        let c_id = c.id.clone().unwrap();

        // A pending upcoming song under Repeat::All defers instead of wrapping prematurely.
        let mut order = Order::new(false);
        order.start(vec![a.clone(), b.clone(), c.clone()], 1, Some("album"));
        let mut pending = PendingDeletions::default();
        pending.begin(&owner, std::slice::from_ref(&c_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Defer
        );
        pending.release(&owner, std::slice::from_ref(&c_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Next
        );
        order.remove_tracks(std::slice::from_ref(&c_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Wrap
        );

        // At the end of a Repeat::All queue, pending tracks at the start of history defer across
        // separate batches instead of wrapping past them to later songs.
        let mut wrap_order = Order::new(false);
        wrap_order.start(vec![a, b, c, d], 3, Some("album"));
        pending.begin(&owner, std::slice::from_ref(&a_id));
        pending.begin(&owner, std::slice::from_ref(&b_id));
        assert_eq!(
            automatic_advance_step(&wrap_order, Repeat::All, &pending, &owner),
            AdvanceStep::Defer
        );

        pending.release(&owner, std::slice::from_ref(&a_id));
        wrap_order.remove_tracks(std::slice::from_ref(&a_id));
        assert_eq!(
            automatic_advance_step(&wrap_order, Repeat::All, &pending, &owner),
            AdvanceStep::Defer
        );

        pending.release(&owner, std::slice::from_ref(&b_id));
        assert_eq!(
            automatic_advance_step(&wrap_order, Repeat::All, &pending, &owner),
            AdvanceStep::Wrap
        );
        assert_eq!(
            wrap_order.rewind().as_ref().map(|t| t.name.as_str()),
            Some("b")
        );
    }

    #[test]
    fn automatic_advance_repeat_all_ignores_filtered_history_on_wrap() {
        let owner = DeletionOwner::from_parts(Some("local"), None, 0);
        let song = |name: &str| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        };
        let a = song("a");
        let b = song("b");
        let c = song("c");
        let a_id = a.id.clone().unwrap();
        let b_id = b.id.clone().unwrap();

        let mut order = Order::new(false);
        order.start(vec![a, b, c], 2, Some("album"));
        order.filter_matching(|entry| entry.track.id.as_ref() == Some(&a_id));

        // A pending filtered-out history row does not block wrapping to the first kept row.
        let mut pending = PendingDeletions::default();
        pending.begin(&owner, std::slice::from_ref(&a_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Wrap
        );
        pending.release(&owner, std::slice::from_ref(&a_id));

        // A non-pending filtered-out history row does not mask a pending first kept row.
        pending.begin(&owner, std::slice::from_ref(&b_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Defer
        );

        pending.release(&owner, std::slice::from_ref(&b_id));
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Wrap
        );
        assert_eq!(order.rewind().as_ref().map(|t| t.name.as_str()), Some("b"));

        // When every remaining row is filtered out, Repeat::All stops instead of wrapping.
        order.filter_matching(|_| true);
        assert_eq!(
            automatic_advance_step(&order, Repeat::All, &pending, &owner),
            AdvanceStep::Stop
        );
    }

    #[test]
    fn a_track_is_taken_up_as_the_occurrence_it_plays_as() {
        let (a, b) = (TrackId::from("a"), TrackId::from("b"));
        let kept = || Some("first".to_owned());
        // a load or a hold of the cursor's entry, another copy of the song included
        assert_eq!(
            taken_up(Some((&a, "second")), Some(&a), Some(&a), kept()).as_deref(),
            Some("second")
        );
        assert_eq!(
            taken_up(Some((&b, "next")), None, Some(&b), None).as_deref(),
            Some("next")
        );
        // a reload of the song playing while a refused skip left the cursor on another one
        assert_eq!(
            taken_up(Some((&b, "next")), Some(&a), Some(&a), kept()),
            kept()
        );
        // a song the cursor is not on, with nothing held of it, has no occurrence to name
        assert_eq!(
            taken_up(Some((&b, "next")), Some(&b), Some(&a), kept()),
            None
        );
        assert_eq!(taken_up(None, None, Some(&a), kept()), None);
    }

    /// Every failure to load counts, a load the engine refused at once included, and the same
    /// track failing again counts again, so a listen together session notices each one and
    /// holds for its song.
    #[test]
    fn each_failure_to_load_is_counted_with_its_track() {
        let song = TrackId::Provider("a".into());
        let mut given_up = GivenUp::default();
        assert_eq!((given_up.count, given_up.last.as_ref()), (0, None));
        given_up.record(Some(song.clone()));
        assert_eq!((given_up.count, given_up.last.as_ref()), (1, Some(&song)));
        given_up.record(Some(song.clone()));
        assert_eq!((given_up.count, given_up.last.as_ref()), (2, Some(&song)));
        given_up.record(None);
        assert_eq!((given_up.count, given_up.last.as_ref()), (3, None));
    }

    #[test]
    fn lyrics_and_audio_follow_the_next_playable_song_across_edits_and_repeats() {
        let song = |name: &str, playable| Track {
            id: Some(TrackId::Local(name.into())),
            name: name.into(),
            playable,
            ..Track::default()
        };
        let next = |order: &Order<&str>, repeat| {
            following_in(order, repeat, false, |_| false).map(|t| t.name.clone())
        };
        let mut order = Order::new(false);
        order.start(
            vec![
                song("a", true),
                song("x", false),
                song("b", true),
                song("c", true),
            ],
            0,
            Some("album"),
        );
        assert_eq!(next(&order, Repeat::Off).as_deref(), Some("b"));
        assert_eq!(next(&order, Repeat::One), None);
        assert!(following_in(&order, Repeat::Off, true, |_| false).is_none());
        assert!(following_in(&order, Repeat::Off, false, |t| t.name.as_str() == "b").is_none());

        order.move_upcoming_to_gap(2, 0);
        assert_eq!(next(&order, Repeat::All).as_deref(), Some("c"));
        order.remove_upcoming(&[TrackId::Local("c".into())]);
        assert_eq!(next(&order, Repeat::Off).as_deref(), Some("b"));

        order.start(
            vec![song("x", false), song("a", true), song("b", true)],
            2,
            Some("album"),
        );
        assert_eq!(next(&order, Repeat::Off), None);
        assert_eq!(next(&order, Repeat::All).as_deref(), Some("a"));
        assert!(following_in(&order, Repeat::All, false, |t| t.name.as_str() == "a").is_none());

        order.start(
            vec![song("a", true), song("b", true), song("x", false)],
            1,
            Some("album"),
        );
        assert_eq!(next(&order, Repeat::Off), None);
        assert_eq!(next(&order, Repeat::All).as_deref(), Some("a"));
    }

    /// Lyrics evidence is asked only of the account's engine, for a song of the account and
    /// the play request taken up for it, never for a file, a station or a load not yet taken up.
    #[test]
    fn lyrics_evidence_asks_the_account_engine_for_the_request_taken_up() {
        #[derive(Default)]
        struct Asked(std::sync::Mutex<Vec<(TrackId, music::PlayRequest)>>);

        impl music::Player for Asked {
            fn load(
                &self,
                _: &TrackId,
                _: Duration,
                _: bool,
            ) -> anyhow::Result<music::PlayRequest> {
                anyhow::bail!("not loaded in this test")
            }
            fn load_paused_at(
                &self,
                _: &TrackId,
                _: Duration,
            ) -> anyhow::Result<music::PlayRequest> {
                anyhow::bail!("not loaded in this test")
            }
            fn preload(&self, _: &TrackId, _: bool) -> anyhow::Result<()> {
                Ok(())
            }
            fn play(&self) {}
            fn pause(&self) {}
            fn seek(&self, _: Duration) {}
            fn set_gain(&self, _: f32) {}
            fn audio_evidence(
                &self,
                id: &TrackId,
                request: music::PlayRequest,
            ) -> Option<music::AudioEvidence> {
                self.0.lock().unwrap().push((id.clone(), request));
                None
            }
        }

        let engine = Asked::default();
        let song = TrackId::Provider("song".to_owned());
        let taken = music::PlayRequest::fresh();
        let file = TrackId::Local("song.flac".into());
        let station = TrackId::Station("radio.example".to_owned());
        assert!(heard_evidence(Some(&engine), &song, None).is_none());
        assert!(heard_evidence(Some(&engine), &file, Some(taken)).is_none());
        assert!(heard_evidence(Some(&engine), &station, Some(taken)).is_none());
        assert!(heard_evidence(None, &song, Some(taken)).is_none());
        assert!(engine.0.lock().unwrap().is_empty());

        assert!(heard_evidence(Some(&engine), &song, Some(taken)).is_none());
        assert_eq!(*engine.0.lock().unwrap(), vec![(song, taken)]);
    }

    fn sound_of(encoding: music::Encoding) -> music::TrackSignal {
        music::TrackSignal {
            encoding: Some(encoding),
            rate: 44_100,
            channels: 2,
            normalisation: music::Normalisation::Off,
            direct: false,
        }
    }

    /// The engine opening a decoder for `id`, which reports what it decodes to.
    fn opened(id: &TrackId, encoding: music::Encoding) -> super::BackendEvent {
        super::BackendEvent::Signal {
            id: id.clone(),
            track: sound_of(encoding),
        }
    }

    /// The engine starting `id` afresh, as it says before it fetches and opens it.
    fn loading(id: &TrackId) -> super::BackendEvent {
        super::BackendEvent::Loading {
            id: Some(id.clone()),
            request: music::PlayRequest::fresh(),
            at: Duration::ZERO,
        }
    }

    /// The queue moving on to a track by itself.
    const MOVED_ON: super::Arrival = super::Arrival::Loaded(super::Start::Segue);
    /// Every load that asks the engine for a track afresh.
    const AFRESH: [super::Start; 4] = [
        super::Start::Pick,
        super::Start::Skip,
        super::Start::Burst,
        super::Start::Retry,
    ];

    fn failed(id: &TrackId) -> super::BackendEvent {
        super::BackendEvent::Unavailable {
            id: Some(id.clone()),
            request: music::PlayRequest::fresh(),
            timed_out: false,
        }
    }

    /// Only the queue moving on by itself keeps the report a track arrives with. What was
    /// lined up is no part of it.
    #[test]
    fn only_the_queue_moving_on_keeps_the_report_a_track_arrives_with() {
        assert!(MOVED_ON.keeps_report());
        assert!(!super::Arrival::Held.keeps_report());
        for start in AFRESH {
            assert!(!super::Arrival::Loaded(start).keeps_report());
        }
    }

    /// A change of quality loads the same track again. What its old decoder said must not stand
    /// while the new one loads, nor after a load that fails, and the new figures take its place.
    #[test]
    fn a_track_loaded_afresh_loses_what_its_old_decoder_said() {
        let song = TrackId::Provider("song".to_owned());
        let normal = music::Encoding::Aac { kbps: 128 };
        let low = music::Encoding::Aac { kbps: 48 };
        for start in AFRESH {
            let mut signals = super::Signals::default();
            assert!(signals.hear(&opened(&song, normal)));
            assert_eq!(signals.of(&song), Some(&sound_of(normal)));

            // the reload is decided: nothing is known of the track until its decoder opens
            assert!(signals.arrive(&song, super::Arrival::Loaded(start)));
            assert_eq!(signals.of(&song), None);
            // the engine starts it, and a load that then fails says nothing more
            assert!(!signals.hear(&loading(&song)));
            assert!(!signals.hear(&failed(&song)));
            assert_eq!(signals.of(&song), None);

            assert!(signals.hear(&opened(&song, low)));
            assert_eq!(signals.of(&song), Some(&sound_of(low)));
        }
    }

    /// Song A played and comes again after B. The quality is turned down while B plays, B is
    /// loaded again and that fetch fails. The queue moves on to A by itself, and nothing of A
    /// is decoding. B's own loads cleared everything said of their engine's tracks, A's earlier
    /// play and a decoder opened for A behind B alike, so A arrives with nothing to show,
    /// through the wait before its load and after a pause that keeps the load from going out.
    #[test]
    fn an_advance_after_a_failed_reload_finds_nothing_of_an_older_play() {
        let a = TrackId::Provider("a".to_owned());
        let b = TrackId::Provider("b".to_owned());
        let high = music::Encoding::Aac { kbps: 256 };
        let mut signals = super::Signals::default();
        signals.hear(&loading(&a));
        signals.hear(&opened(&a, high));
        signals.arrive(&b, super::Arrival::Loaded(super::Start::Skip));
        assert_eq!(signals.of(&a), None);
        signals.hear(&loading(&b));
        signals.hear(&opened(&b, high));
        // A is lined up behind B, and its decoder opens and reports
        signals.hear(&opened(&a, high));
        assert_eq!(signals.of(&a), Some(&sound_of(high)));

        // the quality is turned down: B is loaded again, which clears the lot
        signals.arrive(&b, super::Arrival::Loaded(super::Start::Pick));
        assert_eq!(signals.of(&a), None);
        signals.hear(&loading(&b));
        signals.hear(&failed(&b));

        assert!(!signals.arrive(&a, MOVED_ON));
        assert_eq!(signals.of(&a), None);
        // paused before the load went out: A is held, and the engine is never asked
        assert!(!signals.arrive(&a, super::Arrival::Held));
        assert_eq!(signals.of(&a), None);
    }

    /// The same, with the one thing that can still leave a report of A behind: its decoder
    /// behind B finished opening just as B was loaded again, and its report came in after that
    /// load cleared the rest. A arrives with it, and it goes as soon as the engine says it loads
    /// A, or as A is held when the listener paused first.
    #[test]
    fn a_report_that_came_in_late_goes_as_the_track_loads_or_is_held() {
        let a = TrackId::Provider("a".to_owned());
        let b = TrackId::Provider("b".to_owned());
        let high = music::Encoding::Aac { kbps: 256 };
        let late = || {
            let mut signals = super::Signals::default();
            signals.hear(&opened(&b, high));
            signals.arrive(&b, super::Arrival::Loaded(super::Start::Pick));
            signals.hear(&opened(&a, high));
            signals.hear(&loading(&b));
            signals.hear(&failed(&b));
            signals.arrive(&a, MOVED_ON);
            assert_eq!(signals.of(&a), Some(&sound_of(high)));
            signals
        };

        let mut loaded = late();
        assert!(loaded.hear(&loading(&a)));
        assert_eq!(loaded.of(&a), None);

        let mut held = late();
        assert!(held.arrive(&a, super::Arrival::Held));
        assert_eq!(held.of(&a), None);
    }

    /// Paused while B's fetch is out, B fails and the next track is held without being fetched.
    /// Whatever was said of it before is not what play will load.
    #[test]
    fn a_track_held_unfetched_after_a_failure_shows_nothing_said_of_it_before() {
        let a = TrackId::Provider("a".to_owned());
        let file = TrackId::Local("song.flac".into());
        let flac = music::Encoding::Flac {
            depth: 16,
            rate: 44_100,
        };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&a, music::Encoding::Aac { kbps: 256 }));
        signals.hear(&opened(&file, flac));

        assert!(signals.arrive(&a, super::Arrival::Held));
        assert_eq!(signals.of(&a), None);
        // a held track says nothing of what another engine holds
        assert_eq!(signals.of(&file), Some(&sound_of(flac)));
    }

    /// File B opens behind file A and reports, and the engine crosses the join. Whatever
    /// happens next on the app's side before it hears of A's end, the queue moves on to B and
    /// B's report is still there: a change of quality that took back what the app had lined
    /// up, or B being so short that its decoder has already run out and only its queued sound
    /// is left. The engine says nothing more of a decoder it carries on, so the report B
    /// arrives with is the only one there will be.
    #[test]
    fn a_track_that_joined_keeps_its_report_whatever_became_of_the_line() {
        let a = TrackId::Local("a.flac".into());
        let b = TrackId::Local("b.flac".into());
        let flac = music::Encoding::Flac {
            depth: 16,
            rate: 44_100,
        };
        let mut signals = super::Signals::default();
        signals.hear(&loading(&a));
        signals.hear(&opened(&a, flac));
        signals.hear(&opened(&b, flac));

        // the first ends and the queue moves on: the second's stays, the first's is over
        assert!(signals.arrive(&b, MOVED_ON));
        assert_eq!(signals.of(&b), Some(&sound_of(flac)));
        assert_eq!(signals.of(&a), None);
    }

    /// Streaming track B joins A and arrives with the report of its decoder. The quality is
    /// changed right then, and B is loaded again while the engine still has the play for the
    /// old decoder to take. Nothing reports that decoder a second time, so the old figures go
    /// with the reload and only the new decoder's come back.
    #[test]
    fn a_track_reloaded_right_after_it_joined_shows_only_its_new_decoder() {
        let a = TrackId::Provider("a".to_owned());
        let b = TrackId::Provider("b".to_owned());
        let high = music::Encoding::Aac { kbps: 256 };
        let low = music::Encoding::Aac { kbps: 48 };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&a, high));
        signals.hear(&opened(&b, high));
        signals.arrive(&b, MOVED_ON);
        assert_eq!(signals.of(&b), Some(&sound_of(high)));

        assert!(signals.arrive(&b, super::Arrival::Loaded(super::Start::Pick)));
        assert_eq!(signals.of(&b), None);
        assert!(!signals.hear(&loading(&b)));
        assert_eq!(signals.of(&b), None);
        assert!(signals.hear(&opened(&b, low)));
        assert_eq!(signals.of(&b), Some(&sound_of(low)));
    }

    /// A track opened behind the playing one and then taken back out of line, by a queue edit
    /// or a shuffle, still has its report when the queue reaches it by itself later on. The
    /// engine has no decoder for it and says it loads it, which is where the report goes; held
    /// before that, it goes there.
    #[test]
    fn a_track_taken_out_of_line_loses_its_report_as_the_engine_loads_it() {
        let a = TrackId::Provider("a".to_owned());
        let b = TrackId::Provider("b".to_owned());
        let opus = music::Encoding::Opus { kbps: 160 };
        let unlined = || {
            let mut signals = super::Signals::default();
            signals.hear(&opened(&a, opus));
            signals.hear(&opened(&b, opus));
            signals.arrive(&b, MOVED_ON);
            assert_eq!(signals.of(&b), Some(&sound_of(opus)));
            signals
        };

        let mut loaded = unlined();
        assert!(loaded.hear(&loading(&b)));
        assert_eq!(loaded.of(&b), None);

        let mut held = unlined();
        assert!(held.arrive(&b, super::Arrival::Held));
        assert_eq!(held.of(&b), None);
    }

    /// The same track coming round again, on repeat or as the one song of a queue that
    /// repeats, arrives with the report of the play that just ended. The engine opens it anew
    /// and says so, and the new decoder's report takes its place.
    #[test]
    fn a_track_that_comes_round_again_reports_anew_as_it_loads() {
        let song = TrackId::Provider("song".to_owned());
        let opus = music::Encoding::Opus { kbps: 160 };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&song, opus));

        assert!(!signals.arrive(&song, MOVED_ON));
        assert!(signals.hear(&loading(&song)));
        assert_eq!(signals.of(&song), None);
        assert!(signals.hear(&opened(&song, opus)));
    }

    /// Each engine's reports are its own. A file that follows a stream, a stream that follows
    /// a file and a song of an outside service each clear only what was said of the tracks of
    /// the engine they play through, and a file the queue comes back to, which its engine held
    /// paused meanwhile, shows its report until that engine says it loads it again.
    #[test]
    fn a_load_clears_only_what_was_said_of_its_own_engine() {
        let stream = TrackId::Provider("stream".to_owned());
        let other = TrackId::Provider("other".to_owned());
        let file = TrackId::Local("song.flac".into());
        let outside = TrackId::outside(music::SOUNDCLOUD, "42");
        let aac = music::Encoding::Aac { kbps: 256 };
        let mp3 = music::Encoding::Mp3 { kbps: 128 };
        let flac = music::Encoding::Flac {
            depth: 16,
            rate: 44_100,
        };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&file, flac));
        signals.hear(&opened(&stream, aac));
        signals.hear(&opened(&outside, mp3));

        // another stream is picked: the file's and the outside song's are not its engine's
        assert!(signals.arrive(&other, super::Arrival::Loaded(super::Start::Pick)));
        assert_eq!(signals.of(&stream), None);
        assert_eq!(signals.of(&file), Some(&sound_of(flac)));
        assert_eq!(signals.of(&outside), Some(&sound_of(mp3)));
        signals.hear(&opened(&other, aac));

        // the queue moves on from the stream to the file it played before
        assert!(!signals.arrive(&file, MOVED_ON));
        assert_eq!(signals.of(&file), Some(&sound_of(flac)));
        assert_eq!(signals.of(&other), Some(&sound_of(aac)));
        assert!(signals.hear(&loading(&file)));
        assert_eq!(signals.of(&file), None);
        signals.hear(&opened(&file, flac));

        // and on to the outside song, which loads afresh too
        assert!(!signals.arrive(&outside, MOVED_ON));
        assert!(signals.hear(&loading(&outside)));
        assert_eq!(signals.of(&outside), None);
        assert_eq!(signals.of(&file), Some(&sound_of(flac)));
        assert_eq!(signals.of(&other), Some(&sound_of(aac)));
    }

    /// A track that broke off, or would not load, plays through no decoder. Playback drops its
    /// report by this same call when the engine says so, and when a load cannot be sent at all.
    /// The track lined up behind it may have joined already, and keeps its own.
    #[test]
    fn a_track_that_failed_loses_what_was_said_of_it() {
        let song = TrackId::Provider("song".to_owned());
        let next = TrackId::Provider("next".to_owned());
        let opus = music::Encoding::Opus { kbps: 160 };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&song, music::Encoding::Aac { kbps: 256 }));
        signals.hear(&opened(&next, opus));

        assert!(signals.forget(|known| *known == song));
        assert_eq!(signals.of(&song), None);
        assert!(!signals.arrive(&next, MOVED_ON));
        assert_eq!(signals.of(&next), Some(&sound_of(opus)));
    }

    /// A decoder opened again for the same track, as a seek does, reports the same sound, which
    /// changes nothing, so nothing that follows playback is told twice.
    #[test]
    fn a_report_of_the_same_sound_again_is_no_news() {
        let song = TrackId::Provider("song".to_owned());
        let opus = music::Encoding::Opus { kbps: 160 };
        let mut signals = super::Signals::default();
        assert!(signals.hear(&opened(&song, opus)));
        assert!(!signals.hear(&opened(&song, opus)));
        assert_eq!(signals.of(&song), Some(&sound_of(opus)));
    }

    /// The same track reporting anything else is news, whichever figure moved: the gain when
    /// normalisation is turned on, which the engine reports for the decoder it holds, as much
    /// as the encoding, the rate or the channels of a decoder opened anew.
    #[test]
    fn a_report_that_differs_in_any_figure_is_news() {
        let song = TrackId::Provider("song".to_owned());
        let opus = music::Encoding::Opus { kbps: 160 };
        let held = sound_of(opus);
        let report = |track: &music::TrackSignal| super::BackendEvent::Signal {
            id: song.clone(),
            track: track.clone(),
        };
        for changed in [
            music::TrackSignal {
                normalisation: music::Normalisation::Gain(-3.5),
                ..held
            },
            music::TrackSignal {
                encoding: Some(music::Encoding::Opus { kbps: 128 }),
                ..held
            },
            music::TrackSignal {
                encoding: None,
                ..held
            },
            music::TrackSignal {
                rate: 48_000,
                ..held
            },
            music::TrackSignal {
                channels: 1,
                ..held
            },
            music::TrackSignal {
                direct: true,
                ..held
            },
        ] {
            let mut signals = super::Signals::default();
            signals.hear(&report(&held));
            assert!(signals.hear(&report(&changed)), "{changed:?}");
            assert_eq!(signals.of(&song), Some(&changed));
            // and the changed report again is no news in its turn
            assert!(!signals.hear(&report(&changed)));
        }
        // one gain is not another
        let mut signals = super::Signals::default();
        let quieter = music::TrackSignal {
            normalisation: music::Normalisation::Gain(-3.5),
            ..held
        };
        let quietest = music::TrackSignal {
            normalisation: music::Normalisation::Gain(-6.),
            ..held
        };
        signals.hear(&report(&quieter));
        assert!(signals.hear(&report(&quietest)));
    }

    /// A new engine holds none of the decoders the one before it opened, and the engines of the
    /// other tracks are not touched by its start.
    #[test]
    fn a_replaced_engine_takes_what_it_said_with_it() {
        let song = TrackId::Provider("song".to_owned());
        let file = TrackId::Local("song.flac".into());
        let flac = music::Encoding::Flac {
            depth: 16,
            rate: 44_100,
        };
        let mut signals = super::Signals::default();
        signals.hear(&opened(&song, music::Encoding::Aac { kbps: 128 }));
        signals.hear(&opened(&file, flac));

        assert!(signals.forget(|id| Lane::of(id) == Lane::Account));
        assert_eq!(signals.of(&song), None);
        assert_eq!(signals.of(&file), Some(&sound_of(flac)));
        assert!(!signals.forget(|id| Lane::of(id) == Lane::Account));
    }

    #[test]
    fn only_the_last_few_tracks_keep_what_was_said_of_their_sound() {
        let ids: Vec<_> = (0..=super::SIGNALS)
            .map(|at| TrackId::Provider(at.to_string()))
            .collect();
        let mut signals = super::Signals::default();
        for id in &ids {
            signals.hear(&opened(id, music::Encoding::Aac { kbps: 128 }));
        }
        assert_eq!(signals.of(&ids[0]), None);
        assert!(ids[1..].iter().all(|id| signals.of(id).is_some()));
    }
}
