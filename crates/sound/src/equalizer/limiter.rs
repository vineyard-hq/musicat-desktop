//! Holds the output under full scale on the audio thread, so a boosted curve stays as loud as the
//! music around it and its peaks are turned down instead of clipped. The signal is delayed by a
//! short lookahead, and the gain starts falling that long before a peak arrives, so no sample
//! leaves above the ceiling and the gain never jumps. Nothing here allocates, locks or blocks.
//!
//! The lookahead is audio the limiter still holds when its input ends, so whoever ends the music
//! feeds it [`lookahead`] frames of silence to let the last of it out, when it says it is
//! [`holding`](Limiter::holding) any.

use std::collections::VecDeque;
use std::time::Duration;

use super::MAX_CHANNELS;

/// The loudest sample the limiter lets through, about -0.1 dBFS.
const CEILING: f32 = 0.988;
/// How far ahead the limiter sees, which is also how long the gain takes to fall to a peak.
const LOOKAHEAD: Duration = Duration::from_millis(5);
/// How long the gain takes to come most of the way back up once a peak has passed.
const RELEASE: Duration = Duration::from_millis(80);
/// How long switching the limiter on or off crossfades between the delayed signal and the dry one.
const FADE: Duration = Duration::from_millis(10);
/// The most frames of lookahead kept, enough for 5 ms at 384 kHz. A higher rate looks ahead
/// for less time, which stays exact and only makes the gain fall faster.
const MAX_LOOKAHEAD: usize = 1920;

/// A lookahead peak limiter over interleaved frames, one gain for every channel so the stereo
/// image stays put. It is fed a frame's channels in order and gives back each sample from
/// `LOOKAHEAD` ago, turned down as far as the loudest channel of any frame within it needs.
pub(crate) struct Limiter {
    /// Whether the limiter was last asked to run.
    on: bool,
    /// Whether the delay line runs, which it does while on and while fading out.
    running: bool,
    /// Whether no frame has been fed since the format was taken up, or since the signal broke
    /// off. What is asked of the limiter then is taken at once, since there is nothing going out
    /// to fade over from.
    fresh: bool,
    /// Whether the signal broke off since the last frame.
    broken: bool,
    channels: usize,
    /// The lookahead in frames, at least one.
    window: usize,
    release: f32,
    /// How far the mix moves each frame while fading.
    fade_step: f32,
    /// The delayed frames, `window` of them, each `MAX_CHANNELS` wide.
    delay: Box<[f32]>,
    /// The frame being fed, until its last channel arrives.
    incoming: [f32; MAX_CHANNELS],
    /// The gains each frame of the window needs, as a monotonic queue of frame number and gain,
    /// so its front is the smallest gain within the lookahead.
    wanted: VecDeque<(u64, f32)>,
    /// The released gain of each frame of the window, which the gain applied is the mean of.
    released: Box<[f32]>,
    sum: f64,
    /// The released gain as it last moved, which falls at once and rises by `release`.
    envelope: f32,
    /// The gain applied to the frame going out.
    gain: f32,
    /// How many frames have been fed since the last reset, and where the next one is stored.
    frame: u64,
    slot: usize,
    /// How much of the output comes from the limited, delayed path rather than the dry one.
    mix: f32,
}

impl Limiter {
    /// An idle limiter. Its buffers are made here, off the audio thread, at their largest.
    pub(crate) fn new() -> Self {
        Self {
            on: false,
            running: false,
            fresh: true,
            broken: false,
            channels: 0,
            window: 1,
            release: 0.,
            fade_step: 1.,
            delay: vec![0.; MAX_LOOKAHEAD * MAX_CHANNELS].into_boxed_slice(),
            incoming: [0.; MAX_CHANNELS],
            wanted: VecDeque::with_capacity(MAX_LOOKAHEAD + 1),
            released: vec![1.; MAX_LOOKAHEAD].into_boxed_slice(),
            sum: 0.,
            envelope: 1.,
            gain: 1.,
            frame: 0,
            slot: 0,
            mix: 0.,
        }
    }

    /// Takes up a new rate and channel count, and forgets what the delay held, since it belongs
    /// to another format or another place in the music. A stream with more channels than there
    /// is room for passes through.
    pub(crate) fn set_format(&mut self, rate: u32, channels: u16) {
        self.channels = match usize::from(channels) {
            0..=MAX_CHANNELS => usize::from(channels),
            _ => 0,
        };
        self.window = lookahead(rate);
        let rate = f64::from(rate);
        self.release = (-1. / (RELEASE.as_secs_f64() * rate)).exp() as f32;
        self.fade_step = (1. / (FADE.as_secs_f64() * rate)).min(1.) as f32;
        self.fresh = true;
        self.reset();
    }

    /// Asks the limiter to run or not, at the start of a frame. Turning on starts the delay and
    /// fades over to it once it is full, and turning off fades back to the dry signal first.
    /// Both are for a change within a signal that keeps going. On the first frame of a format,
    /// and on the first one after a break when the answer changed meanwhile, the limiter starts
    /// as asked: fully limited from an empty delay, or resting.
    pub(crate) fn set(&mut self, on: bool) {
        let on = on && self.channels > 0;
        let (fresh, broken) = (
            std::mem::take(&mut self.fresh),
            std::mem::take(&mut self.broken),
        );
        if fresh || (broken && on != self.on) {
            self.on = on;
            self.running = on;
            self.reset();
            if on {
                self.mix = 1.;
            }
            return;
        }
        self.on = on;
        if self.on && !self.running {
            self.running = true;
            self.reset();
        }
    }

    /// Marks a break in the signal, as when the queue runs empty. A limiter left alone carries
    /// on across it with what it holds. One that is asked for something else by the time the
    /// signal is back takes that up at once, since nothing was going out to fade over from.
    pub(crate) fn interrupt(&mut self) {
        self.broken = true;
    }

    /// Whether the limiter holds music it has yet to let out, which it does while the delayed
    /// signal is heard. Feeding it [`lookahead`] frames of silence lets that out.
    pub(crate) fn holding(&self) -> bool {
        self.running && self.mix > 0.
    }

    /// Feeds `sample`, channel `channel` of the frame under way, and returns what goes out in
    /// its place. Channels must arrive in order, each frame complete. A sample that is not a
    /// number is taken as silence while the limiter runs, since no gain brings it under the
    /// ceiling.
    pub(crate) fn process(&mut self, channel: usize, sample: f32) -> f32 {
        if !self.running || channel >= self.channels {
            return sample;
        }
        let sample = match sample.is_finite() {
            true => sample,
            false => 0.,
        };
        let delayed = self.delay[self.slot * MAX_CHANNELS + channel] * self.gain;
        self.incoming[channel] = sample;
        let out = match self.mix {
            0. => sample,
            1. => delayed,
            mix => sample + (delayed - sample) * mix,
        };
        if channel + 1 == self.channels {
            self.complete();
        }
        out
    }

    /// Takes in the frame just fed: the gain it needs joins the window, the gain for the frame
    /// that goes out next is worked out, and the mix steps toward where it is headed.
    fn complete(&mut self) {
        let frames = &self.incoming[..self.channels];
        let peak = frames
            .iter()
            .fold(0f32, |peak, sample| peak.max(sample.abs()));
        let needed = match peak > CEILING {
            true => CEILING / peak,
            false => 1.,
        };

        while self.wanted.back().is_some_and(|&(_, gain)| gain >= needed) {
            self.wanted.pop_back();
        }
        self.wanted.push_back((self.frame, needed));
        let oldest = self.frame.saturating_sub(self.window as u64 - 1);
        while self
            .wanted
            .front()
            .is_some_and(|&(frame, _)| frame < oldest)
        {
            self.wanted.pop_front();
        }
        let held = self.wanted.front().map_or(1., |&(_, gain)| gain);

        self.envelope = match held < self.envelope {
            true => held,
            false => held + (self.envelope - held) * self.release,
        };
        self.sum += f64::from(self.envelope - self.released[self.slot]);
        self.released[self.slot] = self.envelope;

        let start = self.slot * MAX_CHANNELS;
        self.delay[start..start + self.channels].copy_from_slice(frames);
        self.frame += 1;
        self.slot += 1;
        if self.slot == self.window {
            self.slot = 0;
            // A running sum drifts, so it is counted afresh once per window.
            self.sum = self.released[..self.window]
                .iter()
                .map(|&g| f64::from(g))
                .sum();
        }
        // The mean covers the frame that goes out next and every frame after it in the delay,
        // and each of those gains is at most what that frame needs, so neither is ever over.
        self.gain = (self.sum / self.window as f64).min(1.) as f32;

        let filled = self.frame >= self.window as u64;
        self.mix = match (self.on, filled) {
            (true, true) => (self.mix + self.fade_step).min(1.),
            (true, false) => self.mix,
            (false, _) => (self.mix - self.fade_step).max(0.),
        };
        if !self.on && self.mix == 0. {
            self.running = false;
        }
    }

    /// Empties the delay and lets the gain rest at unity, as after a seek. Output already fully
    /// limited stays so, starting from silence while the delay refills.
    pub(crate) fn reset(&mut self) {
        self.delay.fill(0.);
        self.released[..self.window].fill(1.);
        self.sum = self.window as f64;
        self.wanted.clear();
        self.envelope = 1.;
        self.gain = 1.;
        self.frame = 0;
        self.slot = 0;
        if !self.on {
            self.mix = 0.;
            self.running = false;
        }
    }
}

/// How many frames the limiter looks ahead at `rate`, which is how many it still holds once its
/// input ends.
pub(crate) fn lookahead(rate: u32) -> usize {
    ((LOOKAHEAD.as_secs_f64() * f64::from(rate)).round() as usize).clamp(1, MAX_LOOKAHEAD)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `frames` of `channels` through a limiter that is on, and returns what came out.
    fn run(limiter: &mut Limiter, channels: usize, frames: &[f32]) -> Vec<f32> {
        frames
            .chunks(channels)
            .flat_map(|frame| {
                limiter.set(true);
                frame
                    .iter()
                    .enumerate()
                    .map(|(channel, &sample)| limiter.process(channel, sample))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn sine(rate: f64, hz: f64, amplitude: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let s = (amplitude * (std::f64::consts::TAU * hz * n as f64 / rate).sin()) as f32;
                [s, s * 0.5]
            })
            .collect()
    }

    #[test]
    fn no_sample_leaves_above_the_ceiling() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 2);
        // A loud tone with a sudden jump in level, the case a limiter without lookahead clips.
        let mut input = sine(48_000., 100., 0.5, 4_800);
        input.extend(sine(48_000., 100., 4.0, 9_600));
        let out = run(&mut limiter, 2, &input);
        let loudest = out.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        // The gain is worked out in f64 and applied in f32, which may round up by an ulp.
        assert!(loudest <= CEILING * (1. + 1e-6), "{loudest}");
        // The second channel is turned down by the same gain as the first.
        let tail = &out[out.len() - 2..];
        assert!((tail[1] - tail[0] * 0.5).abs() < 1e-6);
    }

    #[test]
    fn quiet_music_passes_unchanged_one_lookahead_late() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 2);
        let input = sine(48_000., 440., 0.9, 2_000);
        let out = run(&mut limiter, 2, &input);
        let delay = lookahead(48_000) * 2;
        // On from the first frame, it has nothing dry to fade over from: silence while the
        // lookahead fills, then the music as it came.
        assert!(out[..delay].iter().all(|sample| *sample == 0.));
        assert_eq!(out[delay..], input[..input.len() - delay]);
    }

    #[test]
    fn switching_on_mid_stream_fades_over_from_the_dry_signal() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 2);
        let input = sine(48_000., 440., 0.9, 4_000);
        let (before, after) = input.split_at(2_000);
        for frame in before.chunks(2) {
            limiter.set(false);
            assert_eq!(limiter.process(0, frame[0]), frame[0]);
            assert_eq!(limiter.process(1, frame[1]), frame[1]);
        }
        let out = run(&mut limiter, 2, after);
        let delay = limiter.window * 2;
        // The fade in waits for the delay to fill, so the first window is still dry.
        assert_eq!(out[..delay], after[..delay]);
        let faded = delay + ((1. / limiter.fade_step) as usize + 2) * 2;
        for (out, dry) in out[faded..].iter().zip(&after[faded - delay..]) {
            assert_eq!(out, dry);
        }
    }

    #[test]
    fn a_new_format_starts_as_asked_whatever_ran_before() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 1);
        run(&mut limiter, 1, &[2.; 2_000]);
        assert!(limiter.holding());
        // The next track, with the limiter switched off while nothing played: no frame told
        // the limiter, so it still believes it is on.
        limiter.set_format(48_000, 1);
        limiter.set(false);
        assert_eq!(limiter.process(0, 0.5), 0.5);
        assert!(!limiter.running && !limiter.holding());
    }

    #[test]
    fn a_break_takes_a_changed_setting_at_once_and_keeps_an_unchanged_one() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 1);
        let ramp: Vec<f32> = (0..1_000).map(|n| n as f32 / 2_000.).collect();
        run(&mut limiter, 1, &ramp);

        // Still on after the break, it carries on with what it holds.
        limiter.interrupt();
        limiter.set(true);
        assert_eq!(limiter.process(0, 0.), ramp[1_000 - limiter.window]);

        // Switched off across a break, it rests at once rather than fading from what it held.
        limiter.interrupt();
        limiter.set(false);
        assert_eq!(limiter.process(0, 0.25), 0.25);
        assert!(!limiter.running);

        // And switched on across one, it starts limited from an empty delay.
        limiter.interrupt();
        limiter.set(true);
        assert_eq!(limiter.process(0, 2.), 0.);
        assert!(limiter.holding());
    }

    #[test]
    fn switching_on_and_off_never_jumps() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 1);
        // A slow tone, five milliseconds of which is half a turn: the delayed signal is the dry
        // one upside down, so a switch without a fade would jump by up to twice its level.
        let tone: Vec<f32> = (0..12_000)
            .map(|n| (0.5 * (std::f64::consts::TAU * 100. * f64::from(n) / 48_000.).sin()) as f32)
            .collect();
        let out: Vec<f32> = tone
            .iter()
            .enumerate()
            .map(|(n, &sample)| {
                limiter.set((2_000..6_000).contains(&n) || n >= 9_000);
                limiter.process(0, sample)
            })
            .collect();
        let step = |samples: &[f32]| {
            samples
                .windows(2)
                .fold(0f32, |step, pair| step.max((pair[1] - pair[0]).abs()))
        };
        assert!(step(&out) < 4. * step(&tone), "{}", step(&out));
        assert_eq!(out[8_000..9_000], tone[8_000..9_000]);
    }

    #[test]
    fn samples_that_are_not_numbers_go_out_as_silence() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 2);
        let mut input = sine(48_000., 440., 0.9, 2_000);
        let clean = input.clone();
        for (at, bad) in [
            (600, f32::INFINITY),
            (601, f32::NAN),
            (1_000, f32::NEG_INFINITY),
        ] {
            input[at] = bad;
        }
        let out = run(&mut limiter, 2, &input);
        assert!(out.iter().all(|sample| sample.is_finite()));
        assert!(out.iter().all(|sample| sample.abs() <= CEILING));
        let delay = lookahead(48_000) * 2;
        for (at, (out, dry)) in out[delay..].iter().zip(&clean).enumerate() {
            match at {
                600 | 601 | 1_000 => assert_eq!(*out, 0.),
                _ => assert_eq!(out, dry),
            }
        }
    }

    #[test]
    fn turning_off_fades_back_to_the_dry_signal() {
        let mut limiter = Limiter::new();
        limiter.set_format(48_000, 1);
        let loud: Vec<f32> = (0..2_000)
            .map(|n| if n % 2 == 0 { 2. } else { -2. })
            .collect();
        run(&mut limiter, 1, &loud);
        for &sample in &loud {
            limiter.set(false);
            limiter.process(0, sample);
        }
        assert!(!limiter.running);
        assert_eq!(limiter.process(0, 2.), 2.);
    }
}
