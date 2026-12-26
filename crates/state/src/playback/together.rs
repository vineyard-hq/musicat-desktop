//! Personal playback put aside while the listener is in a listen together session. The session
//! plays through the same engine and queue, so without this the shared songs would replace the
//! listener's own queue for good, and cross-device sync would hand them to the account's other
//! devices as if the listener had chosen them.

use std::time::Duration;

use gpui::Context;
use logic::queue::Order;
use music::TrackId;

use super::preview::End;
use super::{Intent, Lane, Playback, PlaybackState};
use crate::Origin;
use crate::queue::{Closed, filter_radio_order};

/// The listener's own queue and place in it, as they were when a session started.
pub(crate) struct Hold {
    /// The whole queue: history, suggestions and every upcoming song, beyond what a queue saved
    /// for the next launch keeps.
    order: Order<Origin>,
    position: Duration,
    /// The provider and account the queue belongs to. It comes back only to them.
    owner: Owner,
    /// Whether the account had yet to vouch for the queue when it was put aside, so it is
    /// checked before its song is prepared once it comes back.
    unvetted: bool,
    /// The song held when the session began and the occurrence it was taken up as, which it
    /// plays as again when it comes back, whatever a queue edit renamed its row to.
    taken: Option<(TrackId, String)>,
}

impl Hold {
    /// Forgets the collection of every song in the queue put aside that was queued from one
    /// `gone` names, as the live queue does, so it comes back naming none of them.
    pub(crate) fn forget_origins(&mut self, gone: fn(&Origin) -> bool) {
        self.order.forget_origins(gone);
    }
}

/// The provider and account playback here belongs to.
pub(super) type Owner = (Option<&'static str>, Option<String>);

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
        // a preview is heard by the listener alone, so their own track comes back paused where
        // it stood before the queue and the place in it are put aside, never the preview's
        self.end_preview(End::Halted, cx);
        let position = self.live_position();
        let order = self.queue.read(cx).hold();
        // read before `clear` stops what plays
        let held = self.track.as_ref().and_then(|track| track.id.clone());
        let taken = held.zip(self.loaded.clone());
        self.together = true;
        self.together_deleted.clear();
        // a check of the saved queue still out is kept, as its request runs on whether or not it
        // is waited for, and its answer is not applied during the session; the queue it was
        // checking is checked again once it comes back
        let vetting = self.vetting.is_some();
        let unvetted = self.unvetted || vetting;
        self.queue.update(cx, |queue, cx| {
            queue.hold_saving(true);
            // the room hears what plays here, so nothing smart shuffle picked for the listener
            // stays ahead in a queue that goes on playing as the room's, or gets there again
            queue.set_closed(Closed::Session, true, cx);
        });
        self.clear_sync(cx);
        if clear {
            self.idle(cx);
        }
        self.unvetted = unvetted;
        // nothing is looked up during the session, so a play waiting on a lookup goes ahead
        // with the track as it was saved
        self.play_bare_current(cx);
        Hold {
            order,
            position,
            owner: self.owner(cx),
            unvetted,
            taken,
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
        self.queue.update(cx, |queue, cx| {
            // the queue is the listener's alone again, whichever one comes back to it below
            queue.set_closed(Closed::Session, false, cx);
            queue.hold_saving(false);
        });
        let owner = self.owner(cx);
        let deleted = std::mem::take(&mut self.together_deleted);
        match hold.filter(|hold| hold_returns(&hold.owner, &owner)) {
            // a queue that never showed, as when its songs could not be checked, stays saved
            // for the account to pick up again rather than be saved over as empty
            Some(hold) if hold.order.is_empty() && hold.order.past().len() == 0 => self.adopt(cx),
            Some(hold) => {
                // the stop above forgot the check still owed, which the queue brings back
                self.unvetted = hold.unvetted;
                self.take_back(hold, &deleted, cx);
            }
            // after a switch, the provider signed in now picks up its own saved queue
            None if owner.1.is_some() => self.adopt(cx),
            None => {}
        }
        self.vet(cx);
        cx.notify();
        self.on_sync_session_change(cx);
    }

    /// Notes local files the owner `owner` confirmed deleted while a session plays here, so the
    /// queue put aside comes back without them.
    pub(super) fn deleted_together(&mut self, owner: Owner, ids: &[TrackId]) {
        if self.together && !ids.is_empty() {
            self.together_deleted.push((owner, ids.to_vec()));
        }
    }

    /// Puts `hold` back paused where it was, without the files its owner deleted meanwhile. When
    /// the song that played went with its file, the next one waits paused at its beginning.
    fn take_back(&mut self, hold: Hold, deleted: &[(Owner, Vec<TrackId>)], cx: &mut Context<Self>) {
        let mut order = hold.order;
        let taken = hold.taken;
        let include_videos = self.include_music_videos;
        let at = restore_order(
            &mut order,
            hold.position,
            deleted,
            &hold.owner,
            include_videos,
        );
        let revived = self.queue.update(cx, |queue, cx| {
            queue.take_back(order, cx);
            if !include_videos {
                queue.filter_radio(cx);
            }
            queue.current().cloned()
        });
        let Some(track) = revived else {
            return;
        };
        match taken {
            Some((id, uid)) if track.id.as_ref() == Some(&id) => self.loaded = Some(uid),
            _ => self.take_up_occurrence(&track, cx),
        }
        self.track = Some(track);
        self.state = PlaybackState::Paused;
        self.position = at;
        self.clock.reset(at, false);
        self.stored = at;
        self.resume_at = Some(at);
        self.prepare_resume(cx);
    }

    fn owner(&self, cx: &Context<Self>) -> Owner {
        let session = self.session.read(cx);
        (session.playback_slug(), session.saved_account())
    }

    /// Stops what plays on every engine, empties the queue and calls off everything asked for
    /// before, so no start, radio page, file, load or seek meant for the listener's own queue
    /// lands in the session's, and none of the session's lands in the queue put back. History
    /// and scrobbling are left as they are. A check or lookup of the restored queue still out
    /// is kept, since its request runs to the end regardless and it applies nothing during a
    /// session, so a later one waits for it rather than run alongside it.
    fn idle(&mut self, cx: &mut Context<Self>) {
        self.starts += 1;
        self.collect_token += 1;
        let vetting = self.vetting.take();
        let looking_up = self.looking_up.take();
        self.forget_queue_work();
        self.vetting = vetting;
        self.looking_up = looking_up;
        self.forget_track(cx);
        self.pending_open = None;
        self.opening = false;
        self.intent = Intent::Pause;
        self.pressed = None;
        self.stale_positions = 0;
        self.lead_in = None;
        // every engine stops below, so a preview has nothing left to play it, and what it put
        // aside is the session's or was settled as the session began
        self.preview = None;
        for lane in [Lane::Account, Lane::Local, Lane::Outside] {
            if let Some(engine) = self.engine_of(lane) {
                engine.stop();
            }
        }
        self.queue.update(cx, |queue, cx| queue.empty(cx));
        cx.notify();
    }
}

/// Readies the held `order` to come back: without the automatic videos turned off meanwhile,
/// unless `include_videos`, and without the files its owner deleted. The videos go first, so
/// none of them becomes the song that waits paused when the one that played went with its file.
fn restore_order(
    order: &mut Order<Origin>,
    position: Duration,
    deleted: &[(Owner, Vec<TrackId>)],
    owner: &Owner,
    include_videos: bool,
) -> Duration {
    if !include_videos {
        filter_radio_order(order);
    }
    take_out_deleted(order, position, deleted, owner)
}

/// Takes out of `order` the files its owner `owner` deleted, and answers where playback picks up:
/// at `position` while the current song is still there, or at the beginning of the next one,
/// which becomes current, when it went.
fn take_out_deleted<O: Clone + PartialEq>(
    order: &mut Order<O>,
    position: Duration,
    deleted: &[(Owner, Vec<TrackId>)],
    owner: &Owner,
) -> Duration {
    let mut current_removed = false;
    for (_, ids) in deleted.iter().filter(|(by, _)| by == owner) {
        current_removed |= order.remove_tracks(ids);
    }
    match current_removed {
        true => {
            if order.current().is_none() {
                order.advance();
            }
            Duration::ZERO
        }
        false => position,
    }
}

/// Whether the queue put aside for `held` comes back to playback that belongs to `now`: the same
/// provider and the same account, which a sign-out or another account never is.
fn hold_returns(held: &Owner, now: &Owner) -> bool {
    held.0.is_some() && held.1.is_some() && held == now
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use logic::queue::Order;
    use music::{Track, TrackId};

    use music::{ContentKind, ItemId, RadioSeed};

    use super::{hold_returns, restore_order, take_out_deleted};
    use crate::Origin;

    fn file(name: &str) -> Track {
        Track {
            id: Some(TrackId::Local(format!("C:/music/{name}.flac").into())),
            name: name.to_owned(),
            playable: true,
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    /// A held song whose file was deleted during a session gives way to the next one, which
    /// waits paused at its beginning; a song that survives keeps its place.
    #[test]
    fn a_deleted_current_file_hands_over_to_the_next() {
        let owner = (Some("youtube"), Some("alice".to_owned()));
        let (a, b) = (file("a"), file("b"));
        let deleted = vec![(owner.clone(), vec![a.id.clone().unwrap()])];
        let mut order: Order<()> = Order::new(false);
        order.start(vec![a.clone(), b.clone()], 0, None);
        let at = take_out_deleted(&mut order, Duration::from_secs(42), &deleted, &owner);
        assert_eq!(at, Duration::ZERO);
        assert_eq!(order.current().and_then(|track| track.id.clone()), b.id);

        let mut order: Order<()> = Order::new(false);
        order.start(vec![b.clone(), a], 0, None);
        let at = take_out_deleted(&mut order, Duration::from_secs(42), &deleted, &owner);
        assert_eq!(at, Duration::from_secs(42));
        assert_eq!(order.current().and_then(|track| track.id.clone()), b.id);
    }

    /// With videos turned off during the session, the song after a deleted held file is the next
    /// one still allowed, never an automatic video that was waiting behind it.
    #[test]
    fn a_deleted_current_file_skips_videos_turned_off_meanwhile() {
        let owner = (Some("youtube"), Some("alice".to_owned()));
        let a = file("a");
        let kind = |name: &str, content_kind| Track {
            id: Some(TrackId::Provider(name.to_owned())),
            name: name.to_owned(),
            playable: true,
            content_kind,
            ..Default::default()
        };
        let (b, c) = (kind("b", ContentKind::Video), kind("c", ContentKind::Song));
        let deleted = vec![(owner.clone(), vec![a.id.clone().unwrap()])];
        let held = || {
            let mut order = Order::new(false);
            let radio = Origin::collection_radio(RadioSeed::Playlist, ItemId::provider("pl"));
            order.start(vec![a.clone(), b.clone(), c.clone()], 0, Some(radio));
            order
        };
        let mut order = held();
        let at = restore_order(&mut order, Duration::from_secs(42), &deleted, &owner, false);
        assert_eq!(at, Duration::ZERO);
        assert_eq!(order.current().and_then(|track| track.id.clone()), c.id);

        let mut order = held();
        restore_order(&mut order, Duration::from_secs(42), &deleted, &owner, true);
        assert_eq!(order.current().and_then(|track| track.id.clone()), b.id);
    }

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
