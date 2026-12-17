//! The maths of a seek bar: how far through a track playback is and how its clocks read, and
//! the drag that moves its thumb.

use std::time::Duration;

use gpui::{App, SharedString};
use i18n::t;
use music::TrackId;
use state::Playback;
use ui::clock;

/// How far a fraction has to move before a redraw shows it.
const STEP: f32 = 0.004;
/// The width of a seek bar clock in ems, for a track under and over an hour.
const CLOCK_SHORT: f32 = 3.4;
const CLOCK_LONG: f32 = 5.4;
/// The extra room, in ems, the right clock takes while it leads with a minus sign.
const CLOCK_SIGN: f32 = 0.6;

/// How far through `total` `elapsed` is, from 0 to 1.
pub(crate) fn fraction(elapsed: Duration, total: Duration) -> f32 {
    match total.is_zero() {
        true => 0.,
        false => (elapsed.as_secs_f32() / total.as_secs_f32()).clamp(0., 1.),
    }
}

/// The width of one seek bar clock in ems. It fits a clock for a track of `total`, and adds the
/// minus sign when `time_left` makes the right clock count down.
pub(crate) fn clock_ems(total: Duration, time_left: bool) -> f32 {
    let base = match total.as_secs() >= 3600 {
        true => CLOCK_LONG,
        false => CLOCK_SHORT,
    };
    match time_left {
        true => base + CLOCK_SIGN,
        false => base,
    }
}

/// The right seek clock, with a spoken countdown when showing time left.
#[derive(Default)]
pub(crate) struct EndClock {
    pub(crate) text: SharedString,
    pub(crate) spoken: Option<SharedString>,
}

/// A drag on a seek bar: where it has the thumb and the song it began on. A drag let go by a
/// change under it, as seeking stopping or the song changing, seeks nowhere for the rest of
/// that gesture, and a fresh press starts over.
#[derive(Default)]
pub(crate) struct SeekDrag {
    at: Option<f32>,
    song: Option<TrackId>,
    dropped: bool,
}

/// The progress and clocks a seek bar shows, with radio time left blank.
#[derive(Default)]
pub(crate) struct SeekTime {
    pub(crate) progress: f32,
    pub(crate) elapsed: SharedString,
    pub(crate) end: EndClock,
}

impl SeekTime {
    /// Formats playback time for render, using a pending drag in place of playback progress.
    pub(crate) fn of(
        elapsed: Duration,
        total: Duration,
        pending: Option<f32>,
        live: bool,
        time_left: bool,
    ) -> Self {
        match live {
            true => Self::default(),
            false => Self {
                progress: pending.unwrap_or_else(|| fraction(elapsed, total)),
                elapsed: clock(elapsed),
                end: EndClock::of(elapsed, total, time_left),
            },
        }
    }
}

impl EndClock {
    /// The right-hand clock for a track at `elapsed` of `total`. Call it in `render`, since it
    /// resolves Fluent strings.
    pub(crate) fn of(elapsed: Duration, total: Duration, time_left: bool) -> Self {
        match time_left {
            true => {
                let left = clock(total.saturating_sub(elapsed));
                Self {
                    text: t!("player-time-left", time = &left),
                    spoken: Some(t!("player-time-left-spoken", time = &left)),
                }
            }
            false => Self {
                text: clock(total),
                spoken: None,
            },
        }
    }
}

impl SeekDrag {
    /// Where the drag has the thumb, while one is going on.
    pub(crate) fn at(&self) -> Option<f32> {
        self.at
    }

    /// Moves the thumb to `fraction`, remembering the song shown when the drag began. Answers
    /// whether it moved, which it does not for the rest of a gesture that was let go.
    pub(crate) fn moved(&mut self, fraction: f32, playback: &Playback, cx: &App) -> bool {
        // a press starts a gesture before any drag does, so one is going on only while the let
        // go gesture still holds the button
        self.move_to(fraction, cx.has_active_drag(), || shown_song(playback, cx))
    }

    /// Lets the drag go without seeking when `seekable` no longer holds or the song shown is no
    /// longer the one it began on. Answers whether it let a drag go.
    pub(crate) fn check(&mut self, seekable: bool, playback: &Playback, cx: &App) -> bool {
        self.let_go_unless(seekable, || shown_song(playback, cx))
    }

    /// Ends the gesture, answering where to seek if a drag was going on and the song shown is
    /// still the one it began on. The caller still asks whether the bar can seek.
    pub(crate) fn release(&mut self, playback: &Playback, cx: &App) -> Option<f32> {
        self.end(|| shown_song(playback, cx))
    }

    fn move_to(
        &mut self,
        fraction: f32,
        dragging: bool,
        song: impl FnOnce() -> Option<TrackId>,
    ) -> bool {
        if self.dropped {
            if dragging {
                return false;
            }
            self.dropped = false;
        }
        if self.at.is_none() {
            self.song = song();
        }
        self.at = Some(fraction);
        true
    }

    fn let_go_unless(&mut self, seekable: bool, song: impl FnOnce() -> Option<TrackId>) -> bool {
        if self.at.is_none() || seekable && self.song == song() {
            return false;
        }
        self.at = None;
        self.song = None;
        self.dropped = true;
        true
    }

    fn end(&mut self, song: impl FnOnce() -> Option<TrackId>) -> Option<f32> {
        self.dropped = false;
        let began = self.song.take();
        let at = self.at.take()?;
        (began == song()).then_some(at)
    }
}

/// Whether a fraction moved from `before` to `after` by enough to show, or came or went.
pub(crate) fn moved(before: Option<f32>, after: Option<f32>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => (before - after).abs() > STEP,
        (before, after) => before.is_some() != after.is_some(),
    }
}

/// The song a seek bar shows, which a drag on it seeks through.
fn shown_song(playback: &Playback, cx: &App) -> Option<TrackId> {
    playback.shown_track(cx).and_then(|track| track.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Option<TrackId> {
        Some(TrackId::from(id))
    }

    #[test]
    fn a_drag_seeks_where_it_lets_go_on_the_song_it_began_on() {
        let mut drag = SeekDrag::default();
        assert!(drag.move_to(0.2, false, || song("a")));
        assert!(drag.move_to(0.6, true, || song("b")));
        assert!(!drag.let_go_unless(true, || song("a")));

        assert_eq!(drag.end(|| song("a")), Some(0.6));
        assert_eq!(drag.at(), None);
    }

    #[test]
    fn a_drag_let_go_seeks_nowhere_until_a_fresh_press() {
        let mut drag = SeekDrag::default();
        drag.move_to(0.2, false, || song("a"));

        assert!(drag.let_go_unless(false, || song("a")));
        assert_eq!(drag.at(), None);
        // the rest of the gesture, once seeking is back, moves nothing
        assert!(!drag.move_to(0.7, true, || song("a")));
        assert_eq!(drag.end(|| song("a")), None);
        // a fresh press drags again
        assert!(drag.move_to(0.4, false, || song("a")));
        assert_eq!(drag.end(|| song("a")), Some(0.4));
    }

    #[test]
    fn a_press_after_a_let_go_whose_release_went_unheard_drags_again() {
        let mut drag = SeekDrag::default();
        drag.move_to(0.2, false, || song("a"));
        drag.let_go_unless(false, || song("a"));

        assert!(drag.move_to(0.5, false, || song("a")));
        assert_eq!(drag.at(), Some(0.5));
    }

    #[test]
    fn a_drag_whose_song_changes_seeks_nowhere() {
        let mut drag = SeekDrag::default();
        drag.move_to(0.3, false, || song("a"));
        assert!(drag.let_go_unless(true, || song("b")));

        let mut drag = SeekDrag::default();
        drag.move_to(0.3, false, || song("a"));
        assert_eq!(drag.end(|| song("b")), None);
    }

    #[test]
    fn clock_width_adds_the_sign_only_when_counting_down() {
        let short = Duration::from_secs(225);
        let long = Duration::from_secs(3600);

        assert!((clock_ems(short, false) - CLOCK_SHORT).abs() < 1e-6);
        assert!((clock_ems(short, true) - (CLOCK_SHORT + CLOCK_SIGN)).abs() < 1e-6);
        assert!((clock_ems(long, false) - CLOCK_LONG).abs() < 1e-6);
        assert!((clock_ems(long, true) - (CLOCK_LONG + CLOCK_SIGN)).abs() < 1e-6);
    }

    #[test]
    fn right_clock_counts_down_the_time_still_to_play() {
        let left = clock(Duration::from_secs(160));
        let end = EndClock::of(Duration::from_secs(65), Duration::from_secs(225), true);

        assert_eq!(end.text, t!("player-time-left", time = &left));
        assert_eq!(
            end.spoken,
            Some(t!("player-time-left-spoken", time = &left))
        );
    }

    #[test]
    fn right_clock_shows_the_length_when_not_counting_down() {
        let end = EndClock::of(Duration::from_secs(65), Duration::from_secs(225), false);

        assert_eq!(end.text, clock(Duration::from_secs(225)));
        assert_eq!(end.spoken, None);
    }
}
