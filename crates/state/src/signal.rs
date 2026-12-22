//! What the equalizer screen shows of the sound on its way out: the spectrum of the music ahead
//! of the equalizer, the signal path from the track to the device, and the output meter. Nothing
//! is analysed or read unless a screen holds a watch.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::channel::oneshot;
use gpui::prelude::*;
use gpui::{Context, Entity, Subscription, Task};
use music::equalizer::MAX_CHANNELS;
use music::output::{DeviceInfo, Sample};
use music::{Level, Normalisation, TrackSignal};

use crate::{Equalizer, Outputs, Playback, PlaybackState};

/// How often the spectrum is read while watched, about sixty times a second. The analysis moves
/// on every 32nd of its window, about 11 ms at 48 kHz, so every read has something new.
const SPECTRUM_TICK: Duration = Duration::from_millis(16);
/// How many spectrum ticks pass between two reads of the output meter: every one, so the meter
/// moves as smoothly as the spectrum.
const METER_EVERY: u32 = 1;
/// How long a watch keeps reading once nothing plays: past the meter's peak hold and its fall
/// from full scale to the floor, and past the clip warning's hold, after which no read moves
/// anything and the watch rests until playback changes.
const QUIET: Duration = Duration::from_secs(5);
/// How many bits of a sample the 32-bit floats Musicat works in carry.
pub const FLOAT_BITS: u8 = 24;

/// The spectrum heard ahead of the equalizer, the signal path and the output meter, read while a
/// screen holds the one watch `watch` returns.
pub struct Signal {
    playback: Entity<Playback>,
    outputs: Entity<Outputs>,
    equalizer: Entity<Equalizer>,
    /// The latest levels, `None` while nothing is loaded or before a window has filled.
    levels: Option<Vec<Level>>,
    path: Option<SignalPath>,
    /// Alive while a watch task or a `Following` is held, so the path is read only then. Every
    /// holder shares the one `Arc`, so the path stops being read only once the last lets go.
    watched: Weak<()>,
    /// Wakes the watches resting while nothing plays, sent on the next change of playback.
    resting: Vec<oneshot::Sender<()>>,
    _subscriptions: [Subscription; 3],
}

/// Keeps the signal path read for as long as it is held, without the spectrum or the meter.
pub struct Following {
    _held: Arc<()>,
}

/// What happens to the sound on its way out, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalPath {
    /// What the engine knows about the track playing: how it is encoded, what it decodes to and
    /// how it is normalised. `None` until the engine has opened it.
    pub track: Option<TrackSignal>,
    /// The equalizer, while it is on.
    pub equalizer: Option<Equalizing>,
    /// The volume as the slider shows it, from 0 to 1.
    pub level: f32,
    /// The gain the volume applies, 1 at full volume.
    pub volume: f32,
    /// The stream Musicat plays into, which every track is resampled to, with what the sound
    /// server says of the sink it plays on. `None` while none is open.
    pub stream: Option<DeviceInfo>,
}

/// What the equalizer does while on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Equalizing {
    pub preamp_db: f64,
    /// Whether its filters leave every sample untouched at the rate that plays.
    pub passes_through: bool,
    /// Whether its limiter runs, which holds every sample under full scale and so changes the
    /// loudest ones even under a flat curve.
    pub limiter: bool,
}

/// Something Musicat does that changes the samples it decoded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// The track carries more bits than the floats Musicat works in, so they are rounded.
    Rounded {
        from: u8,
    },
    /// The engine plays the track to the system's output by itself, as Soloist does, so what
    /// happens to the sound after it is not Musicat's to tell.
    Direct,
    /// A fixed normalisation gain, in decibels.
    Normalised(f32),
    /// Musicat's resampler, for a track at another rate than the stream.
    Resampled {
        from: u32,
        to: u32,
    },
    Equalized,
    /// The volume's gain as a factor.
    Volume(f32),
    /// The equalizer's limiter, which turns down whatever would leave over its ceiling.
    Limited,
    Remixed {
        from: u16,
        to: u16,
    },
    /// The device takes fewer bits than the track carries, or integers for a track that has
    /// no bit depth of its own. `from` is the bits Musicat carries, `None` for such a track.
    Requantized {
        from: Option<u8>,
        to: u8,
    },
}

impl SignalPath {
    /// Everything that keeps what leaves Musicat from being the decoded track bit for bit, in
    /// the order it happens. Empty means bit-perfect from Musicat.
    pub fn changes(&self) -> Vec<Change> {
        if self.direct() {
            return vec![Change::Direct];
        }
        let mut changes = Vec::new();
        let bits = self
            .track
            .as_ref()
            .and_then(|track| track.encoding?.depth());
        if let Some(from) = bits.filter(|bits| *bits > FLOAT_BITS) {
            changes.push(Change::Rounded { from });
        }
        if let Some(Normalisation::Gain(db)) = self.track.as_ref().map(|track| track.normalisation)
            && db != 0.
        {
            changes.push(Change::Normalised(db));
        }
        if let Some((from, to)) = self.resampled() {
            changes.push(Change::Resampled { from, to });
        }
        if self
            .equalizer
            .is_some_and(|eq| eq.preamp_db != 0. || !eq.passes_through)
        {
            changes.push(Change::Equalized);
        }
        if self.volume != 1. {
            changes.push(Change::Volume(self.volume));
        }
        if self.equalizer.is_some_and(|eq| eq.limiter) {
            changes.push(Change::Limited);
        }
        if let (Some(track), Some(stream)) = (&self.track, &self.stream) {
            if track.channels != stream.format.channels {
                changes.push(Change::Remixed {
                    from: track.channels,
                    to: stream.format.channels,
                });
            }
            if let Sample::Integer(to) = stream.format.sample
                && bits.is_none_or(|bits| bits.min(FLOAT_BITS) > to)
            {
                changes.push(Change::Requantized {
                    from: bits.map(|bits| bits.min(FLOAT_BITS)),
                    to,
                });
            }
        }
        changes
    }

    /// Whether the engine plays the track past Musicat's own sound path, straight to the system.
    /// The equalizer and the stream are left out of such a path.
    pub fn direct(&self) -> bool {
        self.track.as_ref().is_some_and(|track| track.direct)
    }

    /// The track's rate and the stream's, when Musicat resamples one to the other.
    pub fn resampled(&self) -> Option<(u32, u32)> {
        let (from, to) = (self.track.as_ref()?.rate, self.stream.as_ref()?.format.rate);
        (from != to).then_some((from, to))
    }

    /// The rate the sound server runs the sink at when it differs from the stream's, so it
    /// resamples again. `None` when it is the same or nothing says.
    pub fn server_rate(&self) -> Option<u32> {
        let stream = self.stream.as_ref()?;
        let sink = stream.sink.as_ref()?.format?;
        (sink.rate != stream.format.rate).then_some(sink.rate)
    }
}

impl Signal {
    /// Reads the signal path again whenever playback, the outputs or the equalizer change while
    /// a watch is held.
    pub fn new(
        playback: Entity<Playback>,
        outputs: Entity<Outputs>,
        equalizer: Entity<Equalizer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = [
            cx.observe(&playback, |this, _, cx| {
                for rest in this.resting.drain(..) {
                    rest.send(()).ok();
                }
                this.follow_path(cx);
            }),
            cx.observe(&outputs, |this, _, cx| this.follow_path(cx)),
            cx.observe(&equalizer, |this, _, cx| this.follow_path(cx)),
        ];
        Self {
            playback,
            outputs,
            equalizer,
            levels: None,
            path: None,
            watched: Weak::new(),
            resting: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// The signal path as last read, while a screen watches it and a track is loaded.
    pub fn path(&self) -> Option<&SignalPath> {
        self.path.as_ref()
    }

    /// The spectrum ahead of the equalizer, in dBFS, while a track is loaded and watched.
    pub fn levels(&self) -> Option<&[Level]> {
        self.levels.as_deref()
    }

    /// Analyses the music ahead of the equalizer, reads the output meter and follows the signal
    /// path for as long as the returned task is held. The spectrum and the meter start afresh,
    /// and everything stops with the task. While nothing plays the reads stop once the meter has
    /// fallen, and start again as playback changes.
    pub fn watch(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let watch = Arc::new(self.playback.read(cx).analyzer().watch());
        let held = self.hold();
        self.levels = None;
        self.equalizer
            .update(cx, |equalizer, cx| equalizer.reset_meter(cx));
        self.read_path(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let _held = held;
            let mut quiet: Option<Instant> = None;
            for tick in (1..=METER_EVERY).cycle() {
                cx.background_executor().timer(SPECTRUM_TICK).await;
                let reading = watch.clone();
                let levels = cx.background_spawn(async move { reading.read() }).await;
                let Ok(playing) = this.update(cx, |this, cx| {
                    this.show(levels, cx);
                    if tick == METER_EVERY {
                        this.equalizer
                            .update(cx, |equalizer, cx| equalizer.read_meter(cx));
                    }
                    this.playing(cx)
                }) else {
                    break;
                };
                if playing {
                    quiet = None;
                    continue;
                }
                let now = Instant::now();
                if now.duration_since(*quiet.get_or_insert(now)) < QUIET {
                    continue;
                }
                let (wake, woken) = oneshot::channel();
                if this.update(cx, |this, _| this.resting.push(wake)).is_err() {
                    break;
                }
                // A dropped sender wakes it too, which only costs one more quiet stretch.
                woken.await.ok();
                quiet = None;
            }
        })
    }

    /// Whether something plays or is about to, which is when a read can find the sound moving.
    fn playing(&self, cx: &Context<Self>) -> bool {
        matches!(
            self.playback.read(cx).state(),
            PlaybackState::Playing | PlaybackState::Loading
        )
    }

    /// Follows the signal path alone for as long as the returned guard is held, for a screen that
    /// shows where the sound goes but not how loud it is.
    pub fn follow(&mut self, cx: &mut Context<Self>) -> Following {
        let held = self.hold();
        self.read_path(cx);
        Following { _held: held }
    }

    /// The one `Arc` every watch and follower holds, made afresh when none is held.
    fn hold(&mut self) -> Arc<()> {
        self.watched.upgrade().unwrap_or_else(|| {
            let held = Arc::new(());
            self.watched = Arc::downgrade(&held);
            held
        })
    }

    /// Reads the signal path after a change, while a watch is held.
    fn follow_path(&mut self, cx: &mut Context<Self>) {
        if self.watched.strong_count() > 0 {
            self.read_path(cx);
        }
    }

    fn read_path(&mut self, cx: &mut Context<Self>) {
        let playback = self.playback.read(cx);
        let outputs = self.outputs.read(cx);
        let eq = self.equalizer.read(cx);
        let path = playback.track_signal().map(|track| {
            // a track its engine plays to the system itself never reaches the stream
            let direct = track.is_some_and(|track| track.direct);
            let stream = outputs.current().filter(|_| !direct).cloned();
            let equalizer = (eq.enabled() && !direct).then(|| Equalizing {
                preamp_db: eq.preamp_db(),
                passes_through: stream
                    .as_ref()
                    .is_some_and(|stream| eq.played().passes_through(stream.format.rate)),
                limiter: limits(eq.limiter(), track),
            });
            SignalPath {
                track: track.cloned(),
                equalizer,
                level: playback.volume(),
                volume: playback.volume_gain(),
                stream,
            }
        });
        if path != self.path {
            self.path = path;
            cx.notify();
        }
    }

    /// Takes in a read, cleared while nothing is loaded.
    fn show(&mut self, levels: Option<Vec<Level>>, cx: &mut Context<Self>) {
        let loaded = matches!(
            self.playback.read(cx).state(),
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Loading
        );
        let levels = levels.filter(|_| loaded);
        if levels != self.levels {
            self.levels = levels;
            cx.notify();
        }
    }
}

/// Whether the limiter runs on `track` when its switch is `on`. A track with more channels than
/// the equalizer has room for passes through both untouched.
fn limits(on: bool, track: Option<&TrackSignal>) -> bool {
    on && track.is_none_or(|track| usize::from(track.channels) <= MAX_CHANNELS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A track at full volume through an equalizer that is on and flat, with the limiter as
    /// given: the path on which only the limiter can change a sample.
    fn flat(limiter: bool) -> SignalPath {
        SignalPath {
            track: Some(TrackSignal {
                encoding: None,
                rate: 48_000,
                channels: 2,
                normalisation: Normalisation::Off,
                direct: false,
            }),
            equalizer: Some(Equalizing {
                preamp_db: 0.,
                passes_through: true,
                limiter,
            }),
            level: 1.,
            volume: 1.,
            stream: None,
        }
    }

    #[test]
    fn a_flat_equalizer_without_the_limiter_changes_nothing() {
        assert_eq!(flat(false).changes(), []);
    }

    #[test]
    fn the_limiter_is_a_change_even_under_a_flat_equalizer() {
        assert_eq!(flat(true).changes(), [Change::Limited]);
    }

    #[test]
    fn the_limiter_is_listed_after_the_volume_it_follows() {
        let path = SignalPath {
            volume: 0.5,
            ..flat(true)
        };
        assert_eq!(path.changes(), [Change::Volume(0.5), Change::Limited]);
    }

    #[test]
    fn a_track_with_more_channels_than_the_limiter_takes_is_not_limited() {
        let mut path = flat(false);
        let track = path.track.as_mut().unwrap();
        assert!(limits(true, Some(track)));
        assert!(!limits(false, Some(track)));
        track.channels = 10;
        assert!(!limits(true, Some(track)));
        assert!(limits(true, None));
    }

    #[test]
    fn a_track_played_past_musicat_is_not_limited() {
        let mut path = flat(true);
        path.equalizer = None;
        path.track.as_mut().unwrap().direct = true;
        assert_eq!(path.changes(), [Change::Direct]);
    }
}
