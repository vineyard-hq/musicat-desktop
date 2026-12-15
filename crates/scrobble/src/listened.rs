//! How long a play has been heard, timed one way for the history and for every scrobble.

use std::time::{Duration, Instant};

/// How far past what could have played in the time between two reports the sound may move
/// and still count as heard, for reports that arrive late.
const REPORT_SLACK: Duration = Duration::from_secs(1);

/// How long a play has been heard, counted only from the positions the sound itself reports.
/// A stall that holds the sound still adds nothing, nor does a jump further than could have
/// played, as a seek is. A position someone asked for, by a seek, a load or a restore, is no
/// evidence of sound and is passed as `None`, which closes the stretch on what was confirmed.
#[derive(Clone, Copy, Debug, Default)]
pub struct Listened {
    /// Sound heard up to the last confirmed position.
    heard: Duration,
    /// The position the sound was last confirmed at, and when, while the play goes on.
    mark: Option<(Duration, Instant)>,
}

impl Listened {
    /// A play nothing has been heard of yet, timed from `at` when the sound reports it playing.
    pub fn starting(playing: bool, at: Option<Duration>, now: Instant) -> Self {
        let mut listened = Self::default();
        listened.hear(playing, at, now);
        listened
    }

    /// Counts what the sound moved since the last confirmed position up to `at`, the position
    /// it reports now, and keeps timing while `playing` and `at` is known.
    pub fn hear(&mut self, playing: bool, at: Option<Duration>, now: Instant) {
        if let (Some(at), Some((from, then))) = (at, self.mark) {
            self.heard += progress(from, at, now.saturating_duration_since(then));
        }
        self.mark = at.filter(|_| playing).map(|at| (at, now));
    }

    /// How long the play has been heard, as far as the sound has confirmed.
    pub fn heard(&self) -> Duration {
        self.heard
    }
}

/// How much of the move from `from` to `to` was heard over `elapsed`: none when the sound went
/// back or jumped further than it could have played in that time.
fn progress(from: Duration, to: Duration, elapsed: Duration) -> Duration {
    let Some(moved) = to.checked_sub(from) else {
        return Duration::ZERO;
    };
    match moved > elapsed * 2 + REPORT_SLACK {
        true => Duration::ZERO,
        false => moved,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::Listened;

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_pause_and_a_seek_ahead_leave_time_out() {
        let start = Instant::now();
        let at = |seconds| start + secs(seconds);
        let mut listened = Listened::starting(true, Some(secs(0)), start);

        listened.hear(false, Some(secs(30)), at(30));
        listened.hear(true, Some(secs(30)), at(90));
        listened.hear(true, Some(secs(40)), at(100));
        // a seek ahead jumps further than the time passed could have played
        listened.hear(true, Some(secs(120)), at(101));
        listened.hear(true, Some(secs(130)), at(111));

        assert_eq!(listened.heard(), secs(50));
    }

    #[test]
    fn buffering_that_holds_the_sound_still_is_not_heard() {
        let start = Instant::now();
        let at = |seconds| start + secs(seconds);
        let mut listened = Listened::starting(true, Some(secs(0)), start);

        listened.hear(true, Some(secs(25)), at(25));
        // the buffer runs dry and the sound stands at 25 seconds for ten seconds while playing
        for second in 26..=35 {
            listened.hear(true, Some(secs(25)), at(second));
        }
        listened.hear(true, Some(secs(26)), at(36));

        assert_eq!(listened.heard(), secs(26));
    }

    #[test]
    fn a_requested_position_is_not_heard() {
        let start = Instant::now();
        let millis = Duration::from_millis;
        let mut listened = Listened::starting(true, Some(millis(29_000)), start);
        listened.hear(true, Some(millis(29_500)), start + millis(500));

        // a scrub to 30.4 s before the next report: the position is only asked for
        listened.hear(false, None, start + millis(600));
        assert_eq!(listened.heard(), millis(500));

        // the seek lands and the sound reports from there
        listened.hear(true, Some(millis(30_400)), start + millis(900));
        listened.hear(true, Some(millis(30_900)), start + millis(1_400));
        assert_eq!(listened.heard(), millis(1_000));
    }

    #[test]
    fn the_sound_after_a_landed_seek_counts_from_where_it_landed() {
        let start = Instant::now();
        let millis = Duration::from_millis;
        let at = |ms: u64| start + millis(ms);
        // a 120-second song heard for 20 seconds, reported every half second
        let mut listened = Listened::starting(true, Some(millis(0)), start);
        for ms in (500..=20_000).step_by(500) {
            listened.hear(true, Some(millis(ms)), at(ms));
        }
        // a seek to 79.6 s is asked for, then lands, then the sound reports from 80.1 s on
        listened.hear(true, None, at(20_100));
        listened.hear(true, Some(millis(79_600)), at(20_300));
        for (step, ms) in (80_100..=119_600).step_by(500).enumerate() {
            listened.hear(true, Some(millis(ms)), at(20_800 + 500 * step as u64));
        }
        listened.hear(true, Some(millis(119_700)), at(60_500));

        assert_eq!(listened.heard(), millis(60_100));
    }

    #[test]
    fn a_start_and_a_resume_count_from_their_first_place() {
        let start = Instant::now();
        let millis = Duration::from_millis;
        let at = |ms: u64| start + millis(ms);
        // the engine says the track plays from 0 before its first report half a second in
        let mut listened = Listened::starting(true, Some(millis(0)), start);
        listened.hear(true, Some(millis(500)), at(500));
        assert_eq!(listened.heard(), millis(500));

        // paused at 0.7 s, resumed there a minute later, first report half a second on
        listened.hear(false, Some(millis(700)), at(700));
        listened.hear(true, Some(millis(700)), at(60_700));
        listened.hear(true, Some(millis(1_200)), at(61_200));
        assert_eq!(listened.heard(), millis(1_200));
    }
}
