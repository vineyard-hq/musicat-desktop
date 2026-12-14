//! Personal playback put aside while the listener is in a listen together session. The session
//! plays through the same engine and queue, so without this the shared songs would replace the
//! listener's own queue for good, and cross-device sync would hand them to the account's other
//! devices as if the listener had chosen them.

use std::collections::HashMap;

use gpui::Context;

use super::{Intent, Lane, Playback};
use crate::queue::Resume;

/// The listener's own queue and place in it, as they were when a session started.
pub(crate) struct Hold {
    resume: Option<Resume>,
    /// The provider and account the queue belongs to. It comes back only to them.
    owner: Owner,
}

/// The provider and account playback here belongs to.
type Owner = (Option<&'static str>, Option<String>);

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
        Hold {
            resume,
            owner: self.owner(cx),
        }
    }

    /// Ends what [`Self::begin_together`] began: the session's songs stop with whatever was under
    /// way for them, and cross-device sync starts over from the server, so nothing the session
    /// played is written to the account's playback state. `hold` comes back paused where it was
    /// only while the provider and account it was put aside from are still the ones here; any
    /// other sign-in leaves it saved for its own account, as a sign-out passes `None`.
    pub(crate) fn end_together(&mut self, hold: Option<Hold>, cx: &mut Context<Self>) {
        if !self.together {
            return;
        }
        // stopped while saving is still held, so the session's queue never replaces the saved one
        self.idle(cx);
        self.together = false;
        self.queue.update(cx, |queue, _| queue.hold_saving(false));
        let owner = self.owner(cx);
        match hold.filter(|hold| hold_returns(&hold.owner, &owner)) {
            Some(Hold {
                resume: Some(resume),
                ..
            }) => self.take_up(resume, HashMap::new(), cx),
            Some(_) => {}
            // after a switch, the provider signed in now picks up its own saved queue
            None if owner.1.is_some() => self.adopt(cx),
            None => {}
        }
        cx.notify();
        self.on_sync_session_change(cx);
    }

    fn owner(&self, cx: &Context<Self>) -> Owner {
        let session = self.session.read(cx);
        (session.playback_slug(), session.saved_account())
    }

    /// Stops what plays on every engine, empties the queue and calls off everything asked for
    /// before, so no start, radio page, file, load or seek meant for the listener's own queue
    /// lands in the session's, and none of the session's lands in the queue put back. History
    /// and scrobbling are left as they are.
    fn idle(&mut self, cx: &mut Context<Self>) {
        self.starts += 1;
        self.collect_token += 1;
        self.forget_queue_work();
        self.forget_track();
        self.pending_open = None;
        self.opening = false;
        self.intent = Intent::Pause;
        self.pressed = None;
        self.stale_positions = 0;
        self.lead_in = None;
        for lane in [Lane::Account, Lane::Local, Lane::Outside] {
            if let Some(engine) = self.engine_of(lane) {
                engine.stop();
            }
        }
        self.queue.update(cx, |queue, cx| {
            queue.reset(cx);
        });
        cx.notify();
    }
}

/// Whether the queue put aside for `held` comes back to playback that belongs to `now`: the same
/// provider and the same account, which a sign-out or another account never is.
fn hold_returns(held: &Owner, now: &Owner) -> bool {
    held.0.is_some() && held.1.is_some() && held == now
}

#[cfg(test)]
mod tests {
    use super::hold_returns;

    /// The queue put aside comes back to the account it was taken from and to no other, so a
    /// sign-out or a switch during a session never hands one account's queue to another.
    #[test]
    fn a_held_queue_returns_only_to_its_owner() {
        let alice = (Some("youtube"), Some("alice".to_owned()));
        assert!(hold_returns(&alice, &alice));
        assert!(!hold_returns(
            &alice,
            &(Some("youtube"), Some("bob".to_owned()))
        ));
        assert!(!hold_returns(&alice, &(Some("youtube"), None)));
        assert!(!hold_returns(
            &alice,
            &(Some("navidrome"), Some("alice".to_owned()))
        ));
        assert!(!hold_returns(
            &(Some("youtube"), None),
            &(Some("youtube"), None)
        ));
    }
}
