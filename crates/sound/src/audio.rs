use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};

use crate::equalizer::{Equalizer, FilterStage, Limiter};
use crate::spectrum::{Analyzer, Probe, Spectrum, Tap};

pub const RAMP: Duration = Duration::from_millis(25);
/// How long the outputs keep feeding the meter after it was last read, in audio. A screen reads
/// it many times a second, so this only bounds how long a meter nobody reads still costs.
pub(crate) const METER_HOLD: Duration = Duration::from_secs(2);
/// The loudest sample an integer device takes: the largest `f32` below one, since one itself
/// overflows a 24-bit sample and wraps to the far end of the scale.
const FULL_SCALE: f32 = 1. - f32::EPSILON / 2.;
#[derive(Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Volume {
    pub fn new(gain: f32) -> Self {
        Self(Arc::new(AtomicU32::new(gain.to_bits())))
    }

    pub fn set(&self, gain: f32) {
        self.0.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// The shared peak level after volume and the limiter and before clamping. Each read enables
/// recording for `METER_HOLD` of audio.
#[derive(Clone, Debug, Default)]
pub struct Meter(Arc<MeterState>);

#[derive(Debug, Default)]
struct MeterState {
    /// The loudest sample's bits, as `record` keeps them.
    peak: AtomicU32,
    /// How many times the meter was read, which every output watches to know it is wanted.
    reads: AtomicU32,
}

impl Meter {
    /// The loudest absolute sample recorded since the last call, as a linear amplitude, and a
    /// fresh start for the next one. The outputs record for `METER_HOLD` of audio after each
    /// call, so after a longer gap it holds only the start of it.
    pub fn take(&self) -> f32 {
        self.0.reads.fetch_add(1, Ordering::Relaxed);
        f32::from_bits(self.0.peak.swap(0, Ordering::Relaxed))
    }

    /// How many times the meter was read so far, which moves on with every read.
    fn reads(&self) -> u32 {
        self.0.reads.load(Ordering::Relaxed)
    }

    /// Keeps the largest finite amplitude. Non-negative floats and their bit patterns sort
    /// in the same order.
    fn record(&self, sample: f32) {
        let bits = sample.abs().to_bits();
        // A plain load first, since a new loudest sample is rare once the meter has warmed up.
        if sample.is_finite() && bits > self.0.peak.load(Ordering::Relaxed) {
            self.0.peak.fetch_max(bits, Ordering::Relaxed);
        }
    }
}

/// What the queue's chunks and the chain that plays them tell each other. Each chunk publishes
/// its rate, channel count and cue generation as it yields its first sample, and zero tells the
/// chain to pass through queue silence without processing it. The chain says back whether its
/// limiter holds music it has yet to let out, which a chunk of release silence asks as it starts.
#[derive(Clone, Default)]
pub(crate) struct PublishedFormat(Arc<Published>);

#[derive(Default)]
struct Published {
    word: AtomicU64,
    held: AtomicBool,
}

impl PublishedFormat {
    pub(crate) fn publish(&self, rate: SampleRate, channels: ChannelCount, born: u32) {
        let word =
            u64::from(born as u16) << 48 | u64::from(rate.get()) << 16 | u64::from(channels.get());
        self.0.word.store(word, Ordering::Relaxed);
    }

    /// Marks the queue empty on the audio thread. The chain passes silence through until
    /// another chunk publishes its format.
    pub(crate) fn clear(&self) {
        self.0.word.store(0, Ordering::Relaxed);
    }

    /// Says whether the chain's limiter holds music it has yet to let out.
    fn hold(&self, held: bool) {
        self.0.held.store(held, Ordering::Relaxed);
    }

    /// Whether the chain's limiter holds music it has yet to let out, as of the last frame the
    /// chain played.
    pub(crate) fn held(&self) -> bool {
        self.0.held.load(Ordering::Relaxed)
    }
}

/// Which channel of its frame each sample a chain stage pulls belongs to, counted from the
/// format the playing chunk published. A change of format starts a new frame, and so does the
/// first chunk after the queue ran dry.
pub(crate) struct Frames {
    format: PublishedFormat,
    /// The word last read, so a change is noticed on the sample that brings it.
    seen: u64,
    /// The format and cue generation the stages last took up. A queue that runs dry and comes
    /// back in both keeps their state, so an underrun adds no click to its gap.
    taken: u64,
    channel: u16,
}

/// Where the sample just pulled sits in its frame.
pub(crate) struct Place {
    pub channel: u16,
    /// Whether this sample brought a format or cue generation other than the one last taken up,
    /// which the stage takes up before using it.
    pub changed: bool,
}

impl Frames {
    pub(crate) fn new(format: PublishedFormat) -> Self {
        // a chain that played this queue before may have left its own answer behind
        format.hold(false);
        Self {
            format,
            seen: 0,
            taken: 0,
            channel: 0,
        }
    }

    /// Pulls the next sample from `input` and places it in its frame. The place is `None` while
    /// no chunk has a format published, and the stage passes those samples through untouched.
    pub(crate) fn pull(
        &mut self,
        input: &mut impl Iterator<Item = f32>,
    ) -> Option<(f32, Option<Place>)> {
        let sample = input.next()?;
        // The chunk publishes during the pull, so the word is read after it.
        let word = self.format.0.word.load(Ordering::Relaxed);
        if word != self.seen {
            self.seen = word;
            self.channel = 0;
        }
        let channels = self.channels();
        if channels == 0 {
            return Some((sample, None));
        }
        let changed = word != self.taken;
        self.taken = word;

        let channel = self.channel;
        self.channel += 1;
        if self.channel >= channels {
            self.channel = 0;
        }
        Some((sample, Some(Place { channel, changed })))
    }

    /// Tells the queue's chunks whether the limiter holds music it has yet to let out.
    pub(crate) fn hold(&self, held: bool) {
        self.format.hold(held);
    }

    pub(crate) fn rate(&self) -> u32 {
        (self.seen >> 16) as u32
    }

    pub(crate) fn channels(&self) -> u16 {
        self.seen as u16
    }
}

/// What sits between the queue and the device: the analyzer listening ahead of the equalizer,
/// then the equalizer, the volume ramp and the limiter, with the spectrum tap and the meter
/// listening at the end. Every engine builds one and hands it to the output.
pub struct Chain {
    pub volume: Volume,
    /// Hears the music ahead of the equalizer for the equalizer screen, shared like `meter`.
    pub analyzer: Analyzer,
    pub equalizer: Equalizer,
    pub spectrum: Spectrum,
    pub meter: Meter,
}

impl Chain {
    /// `source` run through the equalizer and then the volume ramp, with the spectrum tap at the
    /// end, ready for the mixer. Every chunk queued on `source` publishes into `format`, and
    /// `clamped` holds it within full scale, for a device whose integer samples would wrap.
    /// `rate` is what the device runs at, which every chunk is resampled to before it is queued,
    /// and `channels` how many channels it takes, which every frame is dealt out to here.
    pub(crate) fn apply<S: Source>(
        &self,
        source: S,
        format: PublishedFormat,
        rate: u32,
        channels: ChannelCount,
        clamped: bool,
    ) -> Chained<S> {
        Chained::new(
            source,
            self,
            format,
            SampleRate::new(rate),
            channels,
            clamped,
        )
    }
}

/// A player's queue run through its `Chain`: the probe hears it, the equalizer filters it, the
/// volume ramps it and the limiter holds it under full scale, then the tap and the meter hear
/// it, and an integer device gets it held within full scale. One frame count places every sample
/// for all of them.
///
/// What comes out is always whole frames of the device's own channel count, whatever plays: a
/// mono track, a 5.1 one, or nothing. The mixer behind it reads a source's shape once per span
/// and loses its place when the shape changes under it, which left a stereo track that followed
/// a mono one playing its left channel on the right. So the chain deals every frame out to the
/// device's channels itself and tells the mixer one shape that never changes.
pub(crate) struct Chained<I> {
    input: I,
    frames: Frames,
    dealing: Dealing,
    probe: Probe,
    equalizer: FilterStage,
    limiter: Limiter,
    /// What the queue was last told of the limiter holding music back.
    held: bool,
    volume: Volume,
    tap: Tap,
    /// Whether the tap hears the samples from before the gain. It is read once per frame so
    /// every channel of a frame agrees.
    unscaled: bool,
    meter: Meter,
    /// Whether the frame under way feeds the meter, decided at its first sample.
    metering: bool,
    /// The meter's read count as last seen, and how many frames it is fed for since.
    meter_reads: u32,
    meter_left: u32,
    /// How many frames `METER_HOLD` lasts at the format playing.
    meter_hold: u32,
    /// Whether the output is held within full scale, for a device whose integer samples would
    /// wrap. The tap and the meter hear the sample before the clamp, so they still see the over.
    clamped: bool,
    /// The device's rate, reported while no chunk has played yet. rodio's empty queue reports a
    /// 48 kHz default, and the mixer then resamples the silence of a player that never plays,
    /// such as the idle local engine's, which takes a third of a core on a 44.1 kHz device.
    idle_rate: Option<SampleRate>,

    current: f32,
    target: f32,
    step: f32,
    frames_left: u32,
    ramp_frames: u32,
}

impl<I: Source> Chained<I> {
    fn new(
        input: I,
        chain: &Chain,
        format: PublishedFormat,
        idle_rate: Option<SampleRate>,
        channels: ChannelCount,
        clamped: bool,
    ) -> Self {
        let gain = chain.volume.get();
        Self {
            input,
            frames: Frames::new(format),
            dealing: Dealing::new(channels),
            probe: chain.analyzer.probe(),
            equalizer: FilterStage::new(chain.equalizer.clone()),
            limiter: Limiter::new(),
            held: false,
            volume: chain.volume.clone(),
            tap: chain.spectrum.attach(),
            unscaled: false,
            meter: chain.meter.clone(),
            metering: false,
            meter_reads: chain.meter.reads(),
            meter_left: 0,
            meter_hold: 0,
            clamped,
            idle_rate,
            current: gain,
            target: gain,
            step: 0.0,
            frames_left: 0,
            ramp_frames: 1,
        }
    }

    /// Takes up a new format. Every stage learns it, and the ramp keeps its length in time.
    fn resync(&mut self) {
        let rate = self.frames.rate();
        let channels = self.frames.channels();
        self.equalizer.set_format(rate, channels);
        self.limiter.set_format(rate, channels);
        self.probe.format(rate, channels);
        self.tap.format(rate, channels);
        self.ramp_frames = (RAMP.as_secs_f64() * rate as f64).round().max(1.0) as u32;
        self.frames_left = self.frames_left.min(self.ramp_frames);
        self.meter_hold = (METER_HOLD.as_secs_f64() * rate as f64) as u32;
        self.meter_left = self.meter_left.min(self.meter_hold);
    }

    /// Whether the frame starting now feeds the meter: for `METER_HOLD` after any read of it.
    fn metered(&mut self) -> bool {
        let reads = self.meter.reads();
        if reads != self.meter_reads {
            self.meter_reads = reads;
            self.meter_left = self.meter_hold;
        }
        let metered = self.meter_left > 0;
        self.meter_left = self.meter_left.saturating_sub(1);
        metered
    }
}

impl<I: Source> Iterator for Chained<I> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(sample) = self.dealing.waiting() {
                return Some(sample);
            }
            let (sample, place) = self.frames.pull(&mut self.input)?;
            let Some(place) = place else {
                self.limiter.interrupt();
                return Some(self.dealing.idle(sample));
            };
            let output = self.play(sample, &place);
            let dealt = self
                .dealing
                .deal(place.channel, self.frames.channels(), output);
            // a channel the device has no place for is played through the chain and dropped
            if let Some(sample) = dealt {
                return Some(sample);
            }
        }
    }
}

impl<I: Source> Chained<I> {
    /// One sample of the music through every stage, as the device is to hear it.
    fn play(&mut self, sample: f32, place: &Place) -> f32 {
        if place.changed {
            self.resync();
        }
        self.probe.hear(place.channel, sample);
        if place.channel == 0 {
            self.equalizer.begin();
            self.limiter.set(self.equalizer.limiting());
            let held = self.limiter.holding();
            if held != self.held {
                self.held = held;
                self.frames.hold(held);
            }
            self.unscaled = self.tap.begin();
            self.metering = self.metered();
            let requested = self.volume.get().max(0.0);

            if requested.to_bits() != self.target.to_bits() {
                self.target = requested;
                self.frames_left = self.ramp_frames;
                self.step = (self.target - self.current) / self.ramp_frames as f32;
            }

            if self.frames_left > 0 {
                self.current += self.step;
                self.frames_left -= 1;

                if self.frames_left == 0 {
                    self.current = self.target;
                }
            }
        }

        let equalized = self.equalizer.process(usize::from(place.channel), sample);
        let output = self
            .limiter
            .process(usize::from(place.channel), equalized * self.current);
        let heard = match self.unscaled {
            true => equalized,
            false => output,
        };
        self.tap.push(place.channel, heard);
        if self.metering {
            self.meter.record(output);
        }

        match self.clamped {
            true => output.clamp(-1., FULL_SCALE),
            false => output,
        }
    }
}

impl<I: Source> Source for Chained<I> {
    /// No span at all: the shape told here never changes, so the mixer has nothing to read
    /// again.
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZero<u16> {
        self.dealing.to
    }

    fn sample_rate(&self) -> NonZero<u32> {
        match self.idle_rate {
            Some(rate) if self.frames.rate() == 0 => rate,
            _ => self.input.sample_rate(),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.input.try_seek(position)?;
        self.equalizer.reset();
        self.limiter.reset();
        Ok(())
    }
}

/// Deals the frames of whatever plays out to the channels of the device, one sample at a time,
/// so that what leaves the chain is whole device frames in step with the mixer. It does what
/// the mixer's own converter did: a mono track plays on the first two channels, any other on as
/// many of its own as the device has, and the rest of the device's stay silent.
struct Dealing {
    /// How many channels the device takes.
    to: ChannelCount,
    /// Which channel of the device's frame the next sample dealt lands in.
    slot: u16,
    /// Samples dealt and still to hand out. It is sized once for the most a single sample of
    /// the music can deal, so nothing is allocated on the audio thread.
    waiting: VecDeque<f32>,
    /// The first channel of the frame under way, which a mono track repeats.
    first: f32,
}

impl Dealing {
    fn new(to: ChannelCount) -> Self {
        Self {
            to,
            slot: 0,
            waiting: VecDeque::with_capacity(2 * usize::from(to.get())),
            first: 0.,
        }
    }

    /// The next sample dealt earlier, if any is waiting.
    fn waiting(&mut self) -> Option<f32> {
        self.waiting.pop_front()
    }

    /// A sample of the silence an empty queue plays, which goes out as it is. The queue plays it
    /// a frame of the last track's channel count at a time, and every sample of that takes one
    /// of the device's here. So where the track has more channels than the device, music that
    /// comes back after an underrun waits out the rest of such a frame: a few samples, with
    /// every frame still in its place.
    fn idle(&mut self, sample: f32) -> f32 {
        self.step();
        sample
    }

    /// Takes `sample`, channel `channel` of a frame of `channels`, and returns the next sample
    /// for the device, or nothing when the device has no channel for it. A frame of the music
    /// always starts a frame of the device: one that silence or a cut left open is filled up
    /// first.
    fn deal(&mut self, channel: u16, channels: u16, sample: f32) -> Option<f32> {
        let to = self.to.get();
        if channel == 0 {
            while self.slot != 0 {
                self.push(0.);
            }
            self.first = sample;
        }
        if channel < to {
            self.push(sample);
        }
        if channel + 1 == channels {
            for extra in channels..to {
                let repeated = channels == 1 && extra == 1;
                self.push(match repeated {
                    true => self.first,
                    false => 0.,
                });
            }
        }
        self.waiting.pop_front()
    }

    fn push(&mut self, sample: f32) {
        self.waiting.push_back(sample);
        self.step();
    }

    /// Moves on to the device's next channel.
    fn step(&mut self) {
        self.slot += 1;
        if self.slot == self.to.get() {
            self.slot = 0;
        }
    }
}

pub struct Trimmed<I> {
    input: I,
    head: u64,
    body: Option<u64>,
    emitted: u64,
    primed: bool,
    first: Option<f32>,
    rate: u64,
    channels: u64,
}

impl<I: Source> Trimmed<I> {
    pub fn new(input: I, skip: Duration, take: Option<Duration>) -> Self {
        let rate = input.sample_rate().get() as u64;
        let channels = input.channels().get() as u64;

        Self {
            head: whole_frames(skip, rate, channels),
            body: take.map(|take| whole_frames(take, rate, channels)),
            emitted: 0,
            primed: false,
            first: None,
            rate,
            channels,
            input,
        }
    }

    /// A paused progressive seek needs proof that the target contains audio.
    /// Retain that first sample so the next pull still starts on a frame boundary.
    pub(crate) fn prime(&mut self, cancelled: impl Fn() -> bool) -> Option<()> {
        self.skip_head(cancelled)?;
        if self.first.is_none() {
            self.first = Some(self.input.next()?);
        }
        Some(())
    }

    fn skip_head(&mut self, cancelled: impl Fn() -> bool) -> Option<()> {
        if !self.primed {
            for sample in 0..self.head {
                if sample % 4096 == 0 && cancelled() {
                    return None;
                }
                self.input.next()?;
            }
            self.primed = true;
        }
        Some(())
    }

    fn offset(&self) -> Duration {
        self.playing_time(self.head)
    }

    /// How long `samples` play for.
    fn playing_time(&self, samples: u64) -> Duration {
        Duration::from_secs_f64(samples as f64 / (self.rate * self.channels) as f64)
    }
}

impl<I: Source> Iterator for Trimmed<I> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        self.skip_head(|| false)?;
        if self.body.is_some_and(|body| self.emitted >= body) {
            return None;
        }

        let sample = self.first.take().or_else(|| self.input.next())?;
        self.emitted += 1;
        Some(sample)
    }
}

impl<I: Source> Source for Trimmed<I> {
    fn current_span_len(&self) -> Option<usize> {
        self.input.current_span_len()
    }

    fn channels(&self) -> NonZero<u16> {
        self.input.channels()
    }

    fn sample_rate(&self) -> NonZero<u32> {
        self.input.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        match self.body {
            Some(body) => Some(self.playing_time(body)),
            None => self
                .input
                .total_duration()
                .map(|whole| whole.saturating_sub(self.offset())),
        }
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.input.try_seek(position + self.offset())?;
        self.primed = true;
        self.first = None;
        self.emitted = whole_frames(position, self.rate, self.channels);
        Ok(())
    }
}

/// The samples `span` covers at `rate` frames a second, rounded to whole frames, so a cut never
/// lands between the channels of one frame and swaps them for the rest of the track.
fn whole_frames(span: Duration, rate: u64, channels: u64) -> u64 {
    ((span.as_secs_f64() * rate as f64).round() as u64).saturating_mul(channels)
}

#[cfg(test)]
mod tests {
    use rodio::buffer::SamplesBuffer;

    use super::*;
    use crate::equalizer::{Curve, EqualizerWriter, Preamp};

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    /// Every band raised by 9 dB with the preamp left at 0 dB, which sends loud music over full
    /// scale.
    fn boost() -> Curve {
        let filters = Curve::bands(&[9.; 10]).filters().to_vec();
        Curve::new(Preamp::Manual(0.), filters).unwrap()
    }

    /// Half a second of a loud 60 Hz and 3 kHz mix in stereo, the right channel quieter.
    fn loud() -> Vec<f32> {
        (0..RATE / 2)
            .flat_map(|n| {
                let at = std::f64::consts::TAU * f64::from(n) / f64::from(RATE);
                let sample = (0.6 * (60. * at).sin() + 0.35 * (3_000. * at).sin()) as f32;
                [sample, sample * 0.8]
            })
            .collect()
    }

    /// What a device hears of `input` through a chain playing `writer`'s equalizer at `volume`.
    fn chained(writer: &EqualizerWriter, volume: f32, input: &[f32]) -> Vec<f32> {
        over(writer, volume, input).collect()
    }

    /// `input` behind a chain playing `writer`'s equalizer at `volume`.
    fn over(writer: &EqualizerWriter, volume: f32, input: &[f32]) -> Chained<SamplesBuffer> {
        let chain = Chain {
            volume: Volume::new(volume),
            analyzer: Analyzer::default(),
            equalizer: writer.reader(),
            spectrum: Spectrum::new(),
            meter: Meter::default(),
        };
        let format = PublishedFormat::default();
        let (rate, channels) = (SampleRate::new(RATE), ChannelCount::new(CHANNELS));
        format.publish(rate.unwrap(), channels.unwrap(), 0);
        let source = SamplesBuffer::new(channels.unwrap(), rate.unwrap(), input);
        chain.apply(source, format, RATE, channels.unwrap(), false)
    }

    /// What the chain made of `input` before it had a limiter: the equalizer, then the volume.
    fn unlimited(writer: &EqualizerWriter, volume: f32, input: &[f32]) -> Vec<f32> {
        let mut stage = FilterStage::new(writer.reader());
        stage.set_format(RATE, CHANNELS);
        input
            .chunks(usize::from(CHANNELS))
            .flat_map(|frame| {
                stage.begin();
                let frame: Vec<f32> = frame
                    .iter()
                    .enumerate()
                    .map(|(channel, &sample)| stage.process(channel, sample) * volume)
                    .collect();
                frame
            })
            .collect()
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0f32, |peak, s| peak.max(s.abs()))
    }

    #[test]
    fn a_chain_without_the_limiter_plays_what_it_always_did() {
        let input = loud();
        for volume in [1., 0.37] {
            let writer = EqualizerWriter::new(true, false, boost());
            let heard = chained(&writer, volume, &input);
            assert_eq!(heard, unlimited(&writer, volume, &input));
        }
    }

    #[test]
    fn the_limiter_holds_a_boost_under_full_scale() {
        let input = loud();
        let writer = EqualizerWriter::new(true, true, boost());
        let heard = chained(&writer, 1., &input);
        assert_eq!(heard.len(), input.len());
        assert!(peak(&unlimited(&writer, 1., &input)) > 1.);
        // A chain that opens with the limiter on is limited from its first sample.
        assert!(peak(&heard) < 1., "{}", peak(&heard));
        // It turned the peaks down rather than the music: the level stays near the ceiling.
        assert!(peak(&heard) > 0.95);
    }

    #[test]
    fn a_seek_drops_what_the_limiter_held() {
        // A ramp, so every sample says which frame it came from.
        let input: Vec<f32> = (0..RATE / 2)
            .flat_map(|n| [n as f32 / RATE as f32; 2])
            .collect();
        let writer = EqualizerWriter::new(true, true, Curve::bands(&[]));
        let mut chain = over(&writer, 1., &input);
        chain.by_ref().take(2 * 2_000).for_each(drop);
        chain.try_seek(Duration::from_millis(100)).unwrap();

        // Five milliseconds of lookahead, in stereo.
        let held = 2 * 240;
        let heard: Vec<f32> = chain.take(held + 64).collect();
        assert!(heard[..held].iter().all(|sample| *sample == 0.));
        assert_eq!(heard[held..], input[2 * 4_800..2 * 4_800 + 64]);
    }

    /// What `frames` of `channels` channels come out as on a device of `to` channels.
    fn dealt(to: u16, channels: u16, frames: &[f32]) -> Vec<f32> {
        let mut dealing = Dealing::new(ChannelCount::new(to).unwrap());
        let mut out = Vec::new();
        for frame in frames.chunks(usize::from(channels)) {
            for (channel, &sample) in frame.iter().enumerate() {
                out.extend(dealing.deal(channel as u16, channels, sample));
                out.extend(std::iter::from_fn(|| dealing.waiting()));
            }
        }
        out
    }

    #[test]
    fn a_frame_is_dealt_out_to_the_channels_the_device_has() {
        // the device's own shape goes through as it is
        assert_eq!(dealt(2, 2, &[1., 2., 3., 4.]), [1., 2., 3., 4.]);
        // a mono track plays on the first two channels and no further
        assert_eq!(dealt(2, 1, &[1., 2.]), [1., 1., 2., 2.]);
        assert_eq!(dealt(4, 1, &[1., 2.]), [1., 1., 0., 0., 2., 2., 0., 0.]);
        assert_eq!(dealt(1, 1, &[1., 2.]), [1., 2.]);
        // fewer channels than the device leave the rest silent
        assert_eq!(
            dealt(4, 2, &[1., 2., 3., 4.]),
            [1., 2., 0., 0., 3., 4., 0., 0.]
        );
        // more channels than the device are played as far as it goes
        assert_eq!(
            dealt(2, 6, &[1., 2., 3., 4., 5., 6., 7., 8., 9., 10., 11., 12.]),
            [1., 2., 7., 8.]
        );
        assert_eq!(dealt(1, 2, &[1., 2., 3., 4.]), [1., 3.]);
    }

    #[test]
    fn a_frame_of_the_music_always_starts_a_frame_of_the_device() {
        let mut dealing = Dealing::new(ChannelCount::new(4).unwrap());
        // An empty queue plays its silence one sample at a time, here three of them, which
        // leaves the device's frame open. So does a frame of the music cut short.
        let mut out: Vec<f32> = (0..3).map(|_| dealing.idle(0.)).collect();
        for (channel, sample) in [(0, 1.), (1, 2.), (0, 3.), (1, 4.)] {
            out.extend(dealing.deal(channel, 2, sample));
            out.extend(std::iter::from_fn(|| dealing.waiting()));
        }
        assert_eq!(out, [0., 0., 0., 0., 1., 2., 0., 0., 3., 4., 0., 0.]);

        let mut dealing = Dealing::new(ChannelCount::new(2).unwrap());
        let mut out = Vec::new();
        for (channel, sample) in [(0, 1.), (0, 3.), (1, 4.)] {
            out.extend(dealing.deal(channel, 2, sample));
            out.extend(std::iter::from_fn(|| dealing.waiting()));
        }
        assert_eq!(out, [1., 0., 3., 4.]);
    }

    #[test]
    fn the_chain_tells_the_mixer_one_shape_whatever_plays() {
        let writer = EqualizerWriter::new(true, false, boost());
        let chain = over(&writer, 1., &loud());
        assert_eq!(chain.current_span_len(), None);
        assert_eq!(chain.channels().get(), CHANNELS);
    }

    #[test]
    fn the_limiter_rests_while_the_equalizer_is_off() {
        let input: Vec<f32> = loud().iter().map(|sample| sample * 2.).collect();
        let writer = EqualizerWriter::new(false, true, boost());
        assert_eq!(chained(&writer, 1., &input), input);
    }
}
