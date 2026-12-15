//! A preview: one song heard on its own, as the import review offers, while whatever the
//! listener had loaded waits aside. The queue never moves for it, nothing hears of it as a listen,
//! and once it is over the listener's own track comes back where it stood.

use std::time::Duration;

use music::{Track, TrackId};

/// What the player held when a preview began, to put back when it is over.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Held {
    /// Nothing was loaded, so the player is left empty again.
    Nothing,
    /// A track was loaded at `at` as the play `taken`, and `playing` says whether the listener
    /// wanted it playing.
    Track {
        track: Box<Track>,
        at: Duration,
        playing: bool,
        taken: Taken,
    },
}

/// The play a held track was taken up as: its queue occurrence and the number lyrics tell its
/// hearings apart by. Loading the preview takes up a play of its own, so these come back with the
/// track and the play it was is the same play afterwards, never a new one to scrobble again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Taken {
    pub(super) occurrence: Option<String>,
    pub(super) play: u64,
}

/// The preview under way: the song it plays and what it put aside.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Preview {
    pub(super) id: TrackId,
    pub(super) held: Held,
}

/// Why a preview is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// The listener stopped it, or the review it belonged to went away.
    Stopped,
    /// It played out to its end.
    Ended,
    /// It could not be loaded or played.
    Failed,
    /// Another device took playback over, a listen together session began, the account was
    /// signed out or it turned playback down, so nothing starts here again.
    Halted,
    /// The listener asked for their own track back, which plays whether or not it played.
    Resumed,
    /// The listener chose something else to hear, which takes the player.
    Overridden,
}

/// What becomes of the held track once a preview is over.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PutBack {
    /// The listener's own choice has the player, and what was held is let go.
    Leave,
    /// The player is emptied, as it was before the preview.
    Empty,
    /// `track` is loaded again at `at` as the play `taken` it was, playing when `resume` says
    /// so and paused otherwise.
    Track {
        track: Box<Track>,
        at: Duration,
        resume: bool,
        taken: Taken,
    },
}

impl Preview {
    /// The preview of `id`. A preview replacing another keeps what the first one put aside, so
    /// the listener's own track is what comes back; otherwise `loaded` says what is held now.
    pub(super) fn begin(earlier: Option<Self>, id: TrackId, loaded: impl FnOnce() -> Held) -> Self {
        let held = match earlier {
            Some(earlier) => earlier.held,
            None => loaded(),
        };
        Self { id, held }
    }

    /// Keeps the held track paused once the preview is over, as a sleep timer running out asks:
    /// what it stopped never starts again by itself.
    pub(super) fn hush(&mut self) {
        if let Held::Track { playing, .. } = &mut self.held {
            *playing = false;
        }
    }

    /// Lets go of the held track when it is one of `ids`, taken out of the queue meanwhile, as a
    /// deletion does, so the preview's end never brings back a song that is gone.
    pub(super) fn forget(&mut self, ids: &[TrackId]) {
        let gone = match &self.held {
            Held::Track { track, .. } => track.id.as_ref().is_some_and(|id| ids.contains(id)),
            Held::Nothing => false,
        };
        if gone {
            self.held = Held::Nothing;
        }
    }

    /// What to put back once the preview is over for `end`. Music that was playing plays on, as
    /// a listener who pressed preview in the middle of a song expects, and a paused track stays
    /// paused. A halted preview never starts anything, and one the listener ended by asking for
    /// their own track always does.
    pub(super) fn finish(self, end: End) -> PutBack {
        if end == End::Overridden {
            return PutBack::Leave;
        }
        match self.held {
            Held::Nothing => PutBack::Empty,
            Held::Track {
                track,
                at,
                playing,
                taken,
            } => PutBack::Track {
                track,
                at,
                resume: match end {
                    End::Halted => false,
                    End::Resumed => true,
                    _ => playing,
                },
                taken,
            },
        }
    }
}

/// Whether playback tells the rest of the app what it does, as a start, pause, seek or end that
/// history, scrobbling, cross-device sync and the saved session follow. A preview is heard by the
/// listener alone, so nothing of it is told.
pub(super) fn told(preview: Option<&Preview>) -> bool {
    preview.is_none()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{Track, TrackId};

    use super::{End, Held, Preview, PutBack, Taken, told};

    fn song(id: &str) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: id.to_owned(),
            ..Default::default()
        }
    }

    fn taken() -> Taken {
        Taken {
            occurrence: Some("own-row".to_owned()),
            play: 7,
        }
    }

    fn held(playing: bool) -> Held {
        Held::Track {
            track: Box::new(song("own")),
            at: Duration::from_secs(42),
            playing,
            taken: taken(),
        }
    }

    /// The listener's own track put back at its place, as the play it was.
    fn back(resume: bool) -> PutBack {
        PutBack::Track {
            track: Box::new(song("own")),
            at: Duration::from_secs(42),
            resume,
            taken: taken(),
        }
    }

    fn preview(held: Held) -> Preview {
        Preview::begin(None, TrackId::from("candidate"), || held)
    }

    #[test]
    fn a_preview_started_over_playing_music_resumes_it_where_it_was() {
        for end in [End::Stopped, End::Ended, End::Failed] {
            assert_eq!(preview(held(true)).finish(end), back(true));
        }
    }

    #[test]
    fn a_preview_started_over_a_paused_track_leaves_it_paused() {
        for end in [End::Stopped, End::Ended, End::Failed, End::Halted] {
            assert_eq!(preview(held(false)).finish(end), back(false));
        }
    }

    #[test]
    fn a_preview_started_with_nothing_loaded_leaves_the_player_empty() {
        for end in [End::Stopped, End::Ended, End::Failed, End::Halted] {
            assert_eq!(preview(Held::Nothing).finish(end), PutBack::Empty);
        }
    }

    #[test]
    fn another_device_taking_over_puts_the_track_back_paused() {
        assert_eq!(preview(held(true)).finish(End::Halted), back(false));
    }

    #[test]
    fn a_session_beginning_puts_the_track_back_paused_where_it_stood() {
        // joining or starting a session settles a preview as a halt before the queue and its
        // place are put aside, so the place held is the listener's own and nothing plays on
        assert_eq!(preview(held(true)).finish(End::Halted), back(false));
        assert_eq!(preview(Held::Nothing).finish(End::Halted), PutBack::Empty);
    }

    #[test]
    fn asking_for_the_own_track_back_plays_it_even_if_it_was_paused() {
        assert_eq!(preview(held(false)).finish(End::Resumed), back(true));
    }

    #[test]
    fn the_listeners_own_choice_lets_the_held_track_go() {
        assert_eq!(preview(held(true)).finish(End::Overridden), PutBack::Leave);
        assert_eq!(
            preview(Held::Nothing).finish(End::Overridden),
            PutBack::Leave
        );
    }

    #[test]
    fn a_second_preview_keeps_what_the_first_put_aside() {
        let first = preview(held(true));
        let second = Preview::begin(Some(first), TrackId::from("other"), || {
            panic!("a replacing preview never reads the player again")
        });
        assert_eq!(second.id, TrackId::from("other"));
        assert_eq!(second.held, held(true));
        assert_eq!(second.finish(End::Stopped), back(true));
    }

    #[test]
    fn the_held_play_comes_back_as_the_same_play() {
        // the preview's own load took up a play, so the held one's occurrence and number come
        // back with it, and scrobbling and lyrics see the interrupted play carry on
        for end in [
            End::Stopped,
            End::Ended,
            End::Failed,
            End::Halted,
            End::Resumed,
        ] {
            let PutBack::Track { taken: back, .. } = preview(held(true)).finish(end) else {
                panic!("the held track comes back");
            };
            assert_eq!(back, taken());
        }
    }

    #[test]
    fn a_sleep_timer_running_out_keeps_the_held_track_paused() {
        let mut hushed = preview(held(true));
        hushed.hush();
        assert_eq!(hushed.clone().finish(End::Stopped), back(false));
        // asking for it back still plays it
        assert_eq!(hushed.finish(End::Resumed), back(true));
    }

    #[test]
    fn a_held_track_taken_out_of_the_queue_never_comes_back() {
        let mut held_back = preview(held(true));
        held_back.forget(&[TrackId::from("another")]);
        assert_eq!(held_back.clone().finish(End::Stopped), back(true));
        held_back.forget(&[TrackId::from("own")]);
        assert_eq!(held_back.finish(End::Stopped), PutBack::Empty);
    }

    #[test]
    fn nothing_of_a_preview_is_told_as_a_listen() {
        assert!(told(None));
        assert!(!told(Some(&preview(held(true)))));
        assert!(!told(Some(&preview(Held::Nothing))));
    }
}
