//! Personal playback put aside while the listener is in a listen together session. The session
//! plays through the same engine and queue, so without this the shared songs would replace the
//! listener's own queue for good, and cross-device sync would hand them to the account's other
//! devices as if the listener had chosen them.

use std::collections::HashMap;
use std::time::Duration;

use gpui::Context;

use super::Playback;
use crate::queue::Resume;

/// The listener's own queue and place in it, as they were when a session started.
pub(crate) struct Hold {
    resume: Option<Resume>,
}

impl Playback {
    /// Whether a listen together session drives playback here, which keeps cross-device sync
    /// out of it.
    pub fn together(&self) -> bool {
        self.together
    }

    /// Puts personal playback aside for a session: remembers the queue and where it was, and
    /// stops cross-device sync from reading or writing until the session is over. History and
    /// scrobbling carry on as the listener set them. With `clear`, as on joining someone else's
    /// session, playback here stops and the queue empties, so nothing of the listener's own can
    /// be shared by a later skip or pause.
    pub(crate) fn begin_together(&mut self, clear: bool, cx: &mut Context<Self>) -> Hold {
        let position = self.live_position();
        let resume = self.queue.read(cx).record(cx).map(|resume| Resume {
            position: position.as_secs_f32(),
            ..resume
        });
        self.together = true;
        self.queue.update(cx, |queue, _| queue.hold_saving(true));
        self.clear_sync(cx);
        if clear {
            self.idle(cx);
        }
        Hold { resume }
    }

    /// Ends what [`Self::begin_together`] began: the session's songs stop, the listener's own
    /// queue comes back paused where it was, and cross-device sync starts over from the server,
    /// so nothing the session played is written to the account's playback state.
    pub(crate) fn end_together(&mut self, hold: Option<Hold>, cx: &mut Context<Self>) {
        if !self.together {
            return;
        }
        self.together = false;
        self.queue.update(cx, |queue, _| queue.hold_saving(false));
        if let Some(Hold { resume }) = hold {
            self.idle(cx);
            if let Some(resume) = resume {
                self.take_up(resume, HashMap::new(), cx);
            }
            cx.notify();
        }
        self.on_sync_session_change(cx);
    }

    /// Stops what plays and empties the queue.
    fn idle(&mut self, cx: &mut Context<Self>) {
        self.halt();
        self.queue.update(cx, |queue, cx| {
            queue.reset(cx);
        });
        self.track = None;
        self.state = super::PlaybackState::Idle;
        self.position = Duration::ZERO;
        cx.notify();
    }
}
