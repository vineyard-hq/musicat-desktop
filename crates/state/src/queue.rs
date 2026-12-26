use std::cell::RefCell;
use std::ops::Deref;
use std::rc::{Rc, Weak};

use gpui::{App, Context, Entity};
use logic::queue::{Order, QueueEntry, Removed};
use logic::station::Station;
use music::connect::{QueuedTrack, Shuffle};
use music::{ItemId, Track, TrackId};

use crate::{AppSettings, Origin, Outcome, Session, SessionEvent, Toast, Toasts, Whence};

mod view;
pub(crate) use logic::queue::{Closed, Reach, gap_target};
pub use logic::queue::{QueueKind, QueuePlacement, QueuePosition, QueueSections, QueueSlot, Stub};
pub use view::{QueueView, RemoteQueuePick};

/// A queue as it is saved for the next launch.
pub type Resume = logic::queue::Resume<Origin>;

/// What was taken out of the queue: songs, and any station a clear let go of.
type Taken = logic::queue::Taken<Origin>;

/// What an Undo on a queue toast puts back. The toast's handler holds the only strong
/// reference, so the tracks are let go once the toast is, and taking them empties it.
type Snapshot<T> = Rc<RefCell<Option<T>>>;

/// A toast the queue posted with an Undo, and a weak handle on what that Undo puts back.
struct Reported<T> {
    toast: usize,
    undo: Weak<RefCell<Option<T>>>,
}

impl<T> Reported<T> {
    /// What the toast's Undo puts back, while the toast is still up and its Undo unused, so a
    /// change made meanwhile can join it.
    fn live(&self, cx: &mut App) -> Option<Snapshot<T>> {
        let shown = Toasts::entity(cx)
            .read(cx)
            .shown()
            .iter()
            .any(|toast| toast.id == self.toast);
        let snapshot = self.undo.upgrade().filter(|_| shown)?;
        let unused = snapshot.borrow().is_some();
        unused.then_some(snapshot)
    }
}

/// The play order as the app holds it. [`Order`] decides what plays when, and this entity adds
/// what an edit owes the rest of the app: a redraw, the queue saved for the next launch and the
/// Undo toasts. Reading goes straight through to the order.
pub struct Queue {
    order: Order<Origin>,
    /// The toast counting tracks removed one by one while it may still be up.
    removed: Option<Reported<Taken>>,
    /// The toasts of the clears whose Undo may still be on offer.
    cleared: Vec<Reported<Taken>>,
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    /// Whether a listen together session plays through the queue, so what it holds is not saved
    /// for the next launch over the listener's own queue.
    held: bool,
    /// Counts the times a listen together session took the queue over or gave it back, so an
    /// Undo posted for one queue never puts its songs into the other.
    era: u64,
}

impl Deref for Queue {
    type Target = Order<Origin>;

    fn deref(&self) -> &Self::Target {
        &self.order
    }
}

impl Queue {
    pub fn new(
        session: Entity<Session>,
        settings: Entity<AppSettings>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => {
                // the account's queue waits for its return, and the next account starts with
                // none of it, its local files included
                let shelved = this
                    .settings
                    .update(cx, |settings, cx| settings.shelve_resume(cx));
                match shelved {
                    true => this.edit(cx, Order::empty),
                    false => this.edit(cx, Order::purge),
                }
            }
            SessionEvent::LocalChanged => this.refresh_local(cx),
            SessionEvent::SignedIn | SessionEvent::Reconnected | SessionEvent::WentOffline => {}
        })
        .detach();

        // an Undo stops being on offer when its toast goes, used, expired or dismissed
        let toasts = Toasts::entity(cx);
        cx.observe(&toasts, |this, _, cx| this.keep_pause(cx))
            .detach();

        let shuffle = settings.read(cx).shuffle();

        Self {
            order: Order::new(shuffle),
            removed: None,
            cleared: Vec::new(),
            session,
            settings,
            held: false,
            era: 0,
        }
    }

    /// Stops saving the queue for the next launch while a listen together session plays through
    /// it, and saves it again from the next edit once the session is over. Either way the queue
    /// now belongs to someone else, so the Undo of every toast posted before goes dead.
    pub(crate) fn hold_saving(&mut self, held: bool) {
        self.held = held;
        self.era += 1;
        self.forget_offers();
    }

    /// Lets go of every Undo posted so far, which goes dead with the queue it was posted for,
    /// so smart shuffle's mixing stops waiting for them.
    fn forget_offers(&mut self) {
        self.removed = None;
        self.cleared.clear();
        self.order.set_paused(false);
    }

    /// Whether an Undo of rows taken out of the queue is still on offer: its toast is up and
    /// its Undo unused.
    fn offering(&mut self, cx: &mut App) -> bool {
        self.cleared.retain(|reported| reported.live(cx).is_some());
        let removed = self.removed.as_ref();
        !self.cleared.is_empty() || removed.is_some_and(|reported| reported.live(cx).is_some())
    }

    /// Makes smart shuffle's mixing wait for as long as an Undo is on offer, and lets it go on
    /// once none is. It asks the toasts each time, rather than keeping count of the offers made
    /// and ended, so no way an offer ends, be it Undo, the toast expiring or being dismissed,
    /// a sign-out or a session, can leave mixing waiting. Every edit of the queue asks again.
    fn keep_pause(&mut self, cx: &mut Context<Self>) {
        let paused = self.offering(cx);
        if self.order.set_paused(paused) {
            cx.notify();
        }
    }

    /// A copy of the whole order, history and suggestions included, to give back later with
    /// [`Self::take_back`].
    pub(crate) fn hold(&self) -> Order<Origin> {
        self.order.clone()
    }

    /// Puts back an order [`Self::hold`] copied, whole. One that shuffled smartly comes back
    /// doing so, which is remembered for the next launch like any other change of shuffle.
    pub(crate) fn take_back(&mut self, held: Order<Origin>, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.take_back(held));
        let mode = self.order.shuffle_mode();
        if self.settings.read(cx).shuffle() != mode {
            self.settings
                .update(cx, |settings, cx| settings.set_shuffle(mode, cx));
        }
    }

    /// Forgets the collection of every song queued from one `gone` names: in the queue, in the
    /// queue saved for the next launch and in the ones shelved for other accounts. Nothing
    /// stops playing. The Undo of every removal posted before goes dead, whether or not the
    /// queue holds such a song now: the row it would put back may be the only one that does.
    pub(crate) fn forget_origins(&mut self, gone: fn(&Origin) -> bool, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.forget_origins(gone));
        self.era += 1;
        self.forget_offers();
        cx.notify();
        // while a listen together session holds the queue the saved one is not written again,
        // and a shelved one is never looked at until its account is back
        self.settings
            .update(cx, |settings, cx| settings.forget_resume_origins(gone, cx));
    }

    /// Empties the queue: history, the current song and everything after it.
    pub(crate) fn empty(&mut self, cx: &mut Context<Self>) {
        self.edit(cx, Order::empty);
    }

    /// The name of the connection stored for `owner`, the account a saved queue belongs to,
    /// which the queue carries for every song it holds from one of that connection's playlists.
    /// The owner is the one the queue itself names, already established by whoever saves or
    /// restores it, so nothing here asks the session who is signed in.
    fn connection(&self, owner: Option<&str>, cx: &App) -> Option<String> {
        let linked = cx.try_global::<crate::Musicat>()?.linked.read(cx);
        linked.stored_connection(owner?)
    }

    /// Runs `edit` on the order. When it changed anything, the queue is saved and redrawn.
    fn edit<T>(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Order<Origin>) -> T) -> T {
        let before = self.order.revision();
        let answer = edit(&mut self.order);
        if self.order.revision() != before {
            self.remember(cx);
            cx.notify();
        }
        self.keep_pause(cx);
        answer
    }

    /// Swaps in the rescanned tags of every local song in the queue, keeping its place.
    fn refresh_local(&mut self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let session = session.read(cx);
        let before = self.order.revision();
        self.order.refresh(|id| session.refreshed_local_track(id));
        if self.order.revision() != before {
            self.remember(cx);
            cx.notify();
        }
    }

    fn remember(&mut self, cx: &mut Context<Self>) {
        if self.held {
            return;
        }
        let session = self.session.read(cx);
        let account = session.saved_account();
        let mut resume = session
            .playback_slug()
            .and_then(|slug| self.order.record(slug))
            .map(|resume| Resume { account, ..resume });
        if let Some(resume) = resume.as_mut().filter(|resume| holds_linked(resume)) {
            let connection = self.connection(resume.account.as_deref(), cx);
            name_linked(resume, connection);
        }
        self.settings
            .update(cx, |settings, cx| settings.set_resume(resume, cx));
    }

    /// Turns shuffle on or off. A queue that already shuffles keeps the way it does, so a
    /// control that knows no smart shuffle never ends it by asking for shuffle.
    pub fn set_shuffle(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.order.shuffle() != on {
            self.set_shuffle_mode(on.into(), cx);
        }
    }

    /// Switches how the queue shuffles and remembers it for the next launch.
    pub fn set_shuffle_mode(&mut self, mode: Shuffle, cx: &mut Context<Self>) {
        if self.order.shuffle_mode() == mode {
            return;
        }
        self.settings
            .update(cx, |settings, cx| settings.set_shuffle(mode, cx));
        self.edit(cx, |order| order.set_shuffle_mode(mode));
    }

    /// Mixes `tracks` into what is ahead as smart shuffle's recommendations from `origin` and
    /// says how many went in.
    pub(crate) fn recommend(
        &mut self,
        tracks: Vec<Track>,
        origin: Origin,
        cx: &mut Context<Self>,
    ) -> usize {
        self.edit(cx, |order| order.recommend(tracks, origin))
    }

    /// Closes the queue to smart shuffle's recommendations for the reason `why`, or opens it
    /// to them as far as that reason goes, leaving the mode as it is. A listen together session
    /// closes it for as long as it plays through the queue, and so does playback being on
    /// another device, since either is given what is ahead here.
    pub(crate) fn set_closed(&mut self, why: Closed, closed: bool, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.set_closed(why, closed));
    }

    /// Remove only automatic occurrences, even if the same ID was also queued by hand.
    pub(crate) fn filter_radio(&mut self, cx: &mut Context<Self>) {
        self.edit(cx, filter_radio_order);
    }

    /// Restores a saved queue. A queue saved by an older version has one origin for all of it,
    /// which goes to every track except the ones queued by hand.
    /// Files kept by id alone take their tags from the library at once.
    ///
    /// A song queued from a playlist of the connected account comes back as that playlist's
    /// only when the queue was saved under the connection stored now. Under any other, or under
    /// none, the song comes back and its origin does not: the same id may name another
    /// channel's playlist by now, as when a run ended between a new sign-in and the next save.
    pub(crate) fn revive(&mut self, mut resume: Resume, cx: &mut Context<Self>) -> Option<Track> {
        if holds_linked(&resume) {
            // the queue names the account it is restored for, so the session is not asked again
            let stored = self.connection(resume.account.as_deref(), cx);
            forget_foreign(&mut resume, stored.as_deref());
        }
        let revived = self.edit(cx, |order| order.revive(resume));
        self.refresh_local(cx);
        revived
    }

    /// Restores an exact synced playback queue (`past`, `current`, `upcoming`) in order without
    /// reshuffling, leaving local origins unset.
    pub(crate) fn restore_synced(
        &mut self,
        past: Vec<Track>,
        current: Track,
        upcoming: Vec<Track>,
        cx: &mut Context<Self>,
    ) -> Option<Track> {
        let current = sync_stub(current)?;
        let resume = Resume {
            current: Some(current),
            past: past.into_iter().filter_map(sync_stub).collect(),
            upcoming: upcoming.into_iter().filter_map(sync_stub).collect(),
            ..Resume::default()
        };
        self.revive(resume, cx)
    }

    /// Replaces the suggestions with `tracks` from the radio `origin`.
    pub fn suggest(&mut self, tracks: Vec<Track>, origin: Origin, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.suggest(tracks, origin));
    }

    /// Adds suggestions after the ones already there, for a station topped up before the queue
    /// has played through it.
    pub fn extend_similar(&mut self, tracks: Vec<Track>, origin: Origin, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.extend_similar(tracks, origin));
    }

    pub fn clear_similar(&mut self, cx: &mut Context<Self>) {
        self.edit(cx, Order::clear_similar);
    }

    /// Swaps in the copy `fresh` gives for each track it knows, keeping every entry's place.
    pub(crate) fn refresh<'a>(
        &mut self,
        fresh: impl Fn(&TrackId) -> Option<&'a Track>,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| order.refresh(fresh));
    }

    /// Drops what is still to come of `ids`, keeping the current track and what already played.
    pub(crate) fn remove_upcoming(&mut self, ids: &[TrackId], cx: &mut Context<Self>) {
        self.edit(cx, |order| order.remove_upcoming(ids));
    }

    /// Drops the upcoming rows whose uid `rows` names, leaving every other row as it was.
    pub(crate) fn remove_upcoming_rows(
        &mut self,
        rows: &std::collections::HashSet<&str>,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| order.remove_upcoming_rows(rows));
    }

    /// Drops every occurrence of `ids` and says whether the current track was one of them.
    pub fn remove_tracks(&mut self, ids: &[TrackId], cx: &mut Context<Self>) -> bool {
        self.edit(cx, |order| order.remove_tracks(ids))
    }

    /// Follows `station` from here on, which is the one the queue was started from.
    pub(crate) fn follow(&mut self, station: Station<Origin>, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.follow(station));
    }

    /// Advances the attached station after a stretch fetched from `asked` settles.
    pub(crate) fn advance_station(
        &mut self,
        asked: &Station<Origin>,
        next: Option<Station<Origin>>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.edit(cx, |order| order.advance_station(asked, next))
    }

    /// Lets go of the station keeping the queue going so no further stretch is fetched.
    pub(crate) fn leave_station(&mut self, cx: &mut Context<Self>) {
        self.edit(cx, Order::leave_station);
    }

    /// Drops everything queued and lets go of any station keeping the queue going, keeping the
    /// suggestions, and returns what was removed without posting a toast yet.
    pub(crate) fn clear_upcoming_taken(&mut self, cx: &mut Context<Self>) -> Taken {
        self.edit(cx, Order::clear_upcoming)
    }

    /// Posts the cleared-queue toast for `taken`, attaching Undo only while at least one song or
    /// the detached station can still be restored.
    pub(crate) fn report_cleared(&mut self, taken: Taken, cx: &mut Context<Self>) {
        if taken.is_empty() {
            return;
        }
        let restorable = taken.has_songs() || self.order.can_restore_station(&taken);
        if !restorable {
            Toasts::post(Toast::new(Outcome::Plain, "toast-queue-cleared"), cx);
            return;
        }
        let snapshot = Rc::new(RefCell::new(Some(taken)));
        let undo = Rc::downgrade(&snapshot);
        let toast = self.undo_toast(
            Toast::new(Outcome::Plain, "toast-queue-cleared"),
            snapshot,
            cx,
        );
        let toast = Toasts::post(toast, cx);
        self.cleared.push(Reported { toast, undo });
        self.keep_pause(cx);
    }

    /// Drops everything queued and lets go of any station keeping the queue going, keeping the
    /// suggestions, and posts a toast whose Undo puts them back. Every clear gets a toast and an
    /// Undo of its own.
    pub fn clear_upcoming(&mut self, cx: &mut Context<Self>) {
        let taken = self.clear_upcoming_taken(cx);
        self.report_cleared(taken, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) -> Option<Track> {
        self.edit(cx, Order::reset)
    }

    /// Makes `tracks` the queue, all of them queued from `origin`, and plays the one at `index`.
    pub fn start(
        &mut self,
        tracks: Vec<Track>,
        index: usize,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) -> Option<Track> {
        self.edit(cx, |order| order.start(tracks, index, origin))
    }

    /// Starts `tracks` in their given order without reshuffling or changing the shuffle setting,
    /// for hand-queued or dropped songs starting playback from an idle queue.
    pub(crate) fn start_ordered(
        &mut self,
        tracks: Vec<Track>,
        origin: Option<Origin>,
        cx: &mut Context<Self>,
    ) -> Option<Track> {
        self.edit(cx, |order| start_order_in_place(order, tracks, origin))
    }

    /// Applies a remote queue window while keeping the current entry and playback position.
    /// `reach` says how much of this queue the window stands for, so what lies beyond it stays.
    /// The suggestions are reported like any other song, so one the window no longer names is
    /// gone like any other too.
    pub(crate) fn replace_remote(
        &mut self,
        past: Vec<(Track, QueuedTrack)>,
        current: Option<QueuedTrack>,
        upcoming: Vec<(Track, QueuedTrack)>,
        reach: Reach,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| {
            order.replace_remote(past, current, upcoming, reach)
        });
    }

    /// Makes `tracks` what plays after the current track, as a listen-together session shares it, each
    /// with whether it was queued by hand. The rest of the collection here plays on after them.
    pub(crate) fn share_upcoming(&mut self, tracks: Vec<(Track, bool)>, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.share_upcoming(tracks));
    }

    /// Inserts hand-queued tracks at `placement`, keeping their order and provenance.
    pub fn insert(
        &mut self,
        tracks: impl IntoIterator<Item = Track>,
        origin: Option<Origin>,
        placement: QueuePlacement,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| order.insert(tracks, origin, placement));
    }

    /// Adds the next stretch of the station the queue was started from, both to the source and
    /// after what is queued.
    pub(crate) fn extend_context(
        &mut self,
        tracks: Vec<Track>,
        origin: Origin,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| order.extend_context(tracks, origin));
    }

    /// Moves a song to `gap`. Landing inside or right after the hand-queued run joins it and
    /// leaving that run leaves it, and a suggestion dragged ahead of the queue's end becomes part
    /// of the queue, so the next radio refill keeps it.
    pub fn move_upcoming_to_gap(&mut self, from: usize, gap: usize, cx: &mut Context<Self>) {
        self.edit(cx, |order| order.move_upcoming_to_gap(from, gap));
    }

    /// Moves the songs at `rows` together to `gap`, keeping their order, for a drag that
    /// carries several picked rows.
    pub fn move_upcoming_to_gap_many(
        &mut self,
        rows: &[usize],
        gap: usize,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |order| order.move_upcoming_to_gap_many(rows, gap));
    }

    /// Removes a played or upcoming song or suggestion, retaining its position for Undo.
    pub fn remove(&mut self, position: QueuePosition, cx: &mut Context<Self>) {
        let Some(taken) = self.edit(cx, |order| order.remove(position)) else {
            return;
        };
        self.report_removal(taken, cx);
    }

    /// Adds a removed track to the toast that reports removals, or posts a new one once the
    /// last has gone. Every removal restarts its clock.
    fn report_removal(&mut self, taken: Removed<Origin>, cx: &mut Context<Self>) {
        let live = self
            .removed
            .as_ref()
            .and_then(|reported| Some((reported.toast, reported.live(cx)?)));
        match live {
            Some((id, snapshot)) => {
                if let Some(removed) = snapshot.borrow_mut().as_mut() {
                    removed.push(taken);
                }
                let toast = self.removal_toast(snapshot, cx);
                Toasts::settle(id, toast, cx);
            }
            None => {
                let snapshot = Rc::new(RefCell::new(Some(Taken::one(taken))));
                let undo = Rc::downgrade(&snapshot);
                let toast = self.removal_toast(snapshot, cx);
                let toast = Toasts::post(toast, cx);
                self.removed = Some(Reported { toast, undo });
            }
        }
        self.keep_pause(cx);
    }

    /// The toast for tracks removed one by one, naming one and counting several. Its Undo hands
    /// `snapshot` back to the queue once.
    fn removal_toast(&self, snapshot: Snapshot<Taken>, cx: &mut Context<Self>) -> Toast {
        let toast = match snapshot.borrow().as_ref().and_then(Taken::only_name) {
            Some(name) => {
                Toast::new(Outcome::Plain, "toast-queue-removed-track").name(name.to_owned())
            }
            None => Toast::new(Outcome::Plain, "toast-queue-removed-tracks")
                .count(snapshot.borrow().as_ref().map_or(0, Taken::len)),
        };
        self.undo_toast(toast, snapshot, cx)
    }

    /// Builds the same one-shot Undo for clearing a queue and removing individual songs. It does
    /// nothing once a listen together session took the queue over or gave it back.
    fn undo_toast(&self, toast: Toast, snapshot: Snapshot<Taken>, cx: &mut Context<Self>) -> Toast {
        let queue = cx.entity().downgrade();
        let era = self.era;
        toast.undo(move |cx| {
            let Some(removed) = snapshot.borrow_mut().take() else {
                return;
            };
            queue
                .update(cx, |queue, cx| {
                    if queue.era == era {
                        queue.put_back(removed, cx);
                    }
                    // the offer is used up, whether or not it still had a queue to act on
                    queue.keep_pause(cx);
                })
                .ok();
        })
    }

    /// Restores removals newest first, clamping positions to today's queue. Occurrences already
    /// played, recommendations from a replaced batch, and upcoming automatic radio videos when
    /// music videos are disabled are not restored.
    fn put_back(&mut self, removed: Taken, cx: &mut Context<Self>) {
        let include_videos = self.settings.read(cx).include_music_videos();
        self.edit(cx, |order| put_back_order(order, removed, include_videos));
    }

    pub fn next(&mut self, cx: &mut Context<Self>) -> Option<Track> {
        self.edit(cx, Order::advance)
    }

    /// Puts the last song in history when the queue runs out, leaving nothing as now playing.
    pub fn finish(&mut self, cx: &mut Context<Self>) {
        self.edit(cx, Order::finish);
    }

    /// Starts the queue over from its first song, for repeat all. What was queued by hand joins
    /// the collection it played in, so the next loop has no stale hand-queued run.
    pub fn rewind(&mut self, cx: &mut Context<Self>) -> Option<Track> {
        self.edit(cx, Order::rewind)
    }

    pub fn previous(&mut self, cx: &mut Context<Self>) -> Option<Track> {
        self.edit(cx, Order::previous)
    }

    /// Selects a song in play order. Replaying history queues the interrupted songs first;
    /// selecting the collection preserves manual additions, while selecting a suggestion skips them.
    pub fn select(&mut self, position: QueuePosition, cx: &mut Context<Self>) -> Option<Track> {
        self.edit(cx, |order| order.select(position))
    }
}

/// Filters automatic radio videos out of `order` while keeping history, current playback,
/// explicit radio seeds, manual entries and tracks from unclassified providers.
pub(crate) fn filter_radio_order(order: &mut Order<Origin>) {
    order.filter_matching(is_filtered_radio_entry);
}

/// Restores removed entries into `order`, omitting upcoming automatic radio videos and marking
/// restored automatic radio history entries as filtered when `include_videos` is `false`.
fn put_back_order(order: &mut Order<Origin>, removed: impl Into<Taken>, include_videos: bool) {
    match include_videos {
        true => order.put_back(removed),
        false => order.put_back_excluding(removed, is_filtered_radio_entry),
    }
}

/// Whether a queue entry is an automatic radio video or unclassified recommendation candidate
/// that `filter_radio` excludes from future playback. Smart shuffle's recommendations come from
/// the radio too, whatever collection they are mixed into.
fn is_filtered_radio_entry(entry: QueueEntry<'_, Origin>) -> bool {
    if entry.manual {
        return false;
    }
    let automatic = match entry.kind {
        QueueKind::Queued => false,
        QueueKind::Suggested => true,
        QueueKind::Context => {
            entry.recommended
                || entry
                    .origin
                    .is_some_and(|origin| origin.is_radio() && !is_radio_seed(entry.track, origin))
        }
    };
    automatic && !logic::station::automatic(entry.track, false)
}

/// Whether `track` is the explicit seed of a track radio `origin`.
fn is_radio_seed(track: &Track, origin: &Origin) -> bool {
    origin.whence == Whence::Radio
        && track.id.as_ref().and_then(ItemId::of_track).as_ref() == Some(&origin.id)
}

/// Turns a synced catalog track into a [`Stub`] for [`Order::revive`], preserving its display
/// fields without local provenance.
fn sync_stub(track: Track) -> Option<Stub> {
    Some(Stub {
        id: track.id?,
        content_kind: track.content_kind,
        name: track.name,
        artists: track.artists,
        credited: track.artist_refs,
        album: track.album,
        album_artist: track.album_artist,
        album_id: track.album_id,
        cover: track.cover,
        seconds: track.duration.as_secs_f32(),
        explicit: track.explicit,
        from: None,
        kind: QueueKind::Context,
        manual: false,
        recommended: false,
        occurrence: None,
        released: track.release_date,
        ai: track.meta.ai,
        // none today: playback sync's song has no field for it, so a synced track carries no
        // ISRC until the Musicat API does
        isrc: track.meta.isrc.clone(),
        bare: false,
        ordinal: None,
    })
}

/// Replaces `order` with `tracks` in their exact order without changing `order.shuffle()`.
/// Leaves `order` untouched when `tracks` has no playable or identifiable opener.
/// Whether a saved queue holds a song from a playlist of the connected account.
fn holds_linked(resume: &Resume) -> bool {
    resume
        .origin
        .iter()
        .chain(&resume.origins)
        .any(Origin::is_linked)
}

/// Writes the name of the connection a queue is saved under into every origin of it that is a
/// playlist of the connected account.
fn name_linked(resume: &mut Resume, connection: Option<String>) {
    for origin in resume.origin.iter_mut().chain(&mut resume.origins) {
        if origin.is_linked() {
            origin.connection.clone_from(&connection);
        }
    }
}

/// Forgets, in a saved queue, every origin that is a playlist of the connected account and was
/// not saved under `stored`, the connection there is now, and reports whether there was one.
/// One saved under no name, or checked when no connection is stored, is forgotten too.
fn forget_foreign(resume: &mut Resume, stored: Option<&str>) -> bool {
    resume.forget_origins(|origin| {
        origin.is_linked() && (stored.is_none() || origin.connection.as_deref() != stored)
    })
}

fn start_order_in_place(
    order: &mut Order<Origin>,
    tracks: Vec<Track>,
    origin: Option<Origin>,
) -> Option<Track> {
    let included = |track: &Track| track.playable || track.id.is_some();
    if !tracks.first().is_some_and(included) {
        return None;
    }
    order.empty();
    order.insert(
        tracks.into_iter().filter(included),
        origin,
        QueuePlacement::End,
    );
    order.advance()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui::AppContext as _;
    use music::{ContentKind, ItemId, RadioSeed, Track, TrackId};

    use super::{
        Order, Origin, QueuePlacement, QueuePosition, Reported, filter_radio_order, forget_foreign,
        holds_linked, name_linked, put_back_order, start_order_in_place,
    };
    use crate::{Outcome, Toast, Toasts};

    /// Posts a toast with an Undo the way the queue does, and answers the queue's handle on it.
    fn offer(cx: &mut gpui::TestAppContext) -> Reported<Vec<u8>> {
        cx.update(|cx| {
            let snapshot = Rc::new(RefCell::new(Some(vec![1])));
            let undo = Rc::downgrade(&snapshot);
            let toast = Toast::new(Outcome::Plain, "toast-queue-cleared").undo(move |_| {
                snapshot.borrow_mut().take();
            });
            Reported {
                toast: Toasts::post(toast, cx),
                undo,
            }
        })
    }

    /// Whether the Undo behind `reported` is still on offer, which is what makes smart
    /// shuffle's mixing wait.
    fn on_offer(reported: &Reported<Vec<u8>>, cx: &mut gpui::TestAppContext) -> bool {
        cx.update(|cx| reported.live(cx).is_some())
    }

    #[gpui::test]
    fn an_undo_is_on_offer_until_it_is_used_dismissed_or_runs_out(cx: &mut gpui::TestAppContext) {
        // used: the handler takes what it puts back, though the toast may still be up
        let used = offer(cx);
        assert!(on_offer(&used, cx));
        cx.update(|cx| {
            let toasts = Toasts::entity(cx);
            let shown = toasts.read(cx).shown().to_vec();
            let toast = shown.iter().find(|toast| toast.id == used.toast).unwrap();
            toast.action.as_ref().unwrap().run(cx);
        });
        assert!(!on_offer(&used, cx));

        // dismissed by the listener
        let dismissed = offer(cx);
        assert!(on_offer(&dismissed, cx));
        cx.update(|cx| Toasts::discard(dismissed.toast, cx));
        assert!(!on_offer(&dismissed, cx));

        // taken down with every toast of the account as it signs out
        let signed_out = offer(cx);
        cx.update(Toasts::clear_account);
        assert!(!on_offer(&signed_out, cx));

        // left alone until its time is up
        let expired = offer(cx);
        cx.executor().advance_clock(Duration::from_secs(9));
        cx.run_until_parked();
        assert!(on_offer(&expired, cx));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(!on_offer(&expired, cx));

        // held by the stack of a window that then closes: the offer stands for as long as it
        // is held, and runs out on its own once the stack is gone
        let held = offer(cx);
        let stack = cx.new(|_| ());
        let holder = gpui::AnyWeakEntity::from(stack.downgrade());
        let toasts = cx.update(Toasts::entity);
        toasts.update(cx, |toasts, cx| toasts.hold(&holder, &[held.toast], cx));
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert!(on_offer(&held, cx));
        drop(stack);
        toasts.update(cx, |toasts, cx| toasts.hold(&holder, &[], cx));
        cx.executor().advance_clock(Duration::from_secs(9));
        cx.run_until_parked();
        assert!(on_offer(&held, cx));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(!on_offer(&held, cx));
    }

    fn track(id: &str, content_kind: ContentKind) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: id.to_owned(),
            playable: true,
            content_kind,
            ..Default::default()
        }
    }

    /// Every channel's Liked Music carries one id. A queue started from the first channel's
    /// keeps playing through a disconnect or a switch to another channel, but it is no longer
    /// "that playlist": a play button for the second channel's Liked Music compares equal to
    /// nothing in the queue, so a press on it loads the playlist rather than resuming this one.
    #[test]
    fn a_queue_from_a_connected_playlist_stops_being_that_playlist_when_the_account_changes() {
        let liked = Origin::playlist(ItemId::linked("LM"));
        let album = Origin::album(ItemId::provider("MPREb_album"));
        let mut order: Order<Origin> = Order::new(false);
        order.start(
            vec![named_track("a", "First"), named_track("b", "Second")],
            0,
            Some(liked),
        );
        order.insert(
            [named_track("c", "Third")],
            Some(album.clone()),
            QueuePlacement::End,
        );
        // the button of the second channel's Liked Music is the same origin, as ids go
        let button = Origin::playlist(ItemId::linked("LM"));
        assert_eq!(order.origin(), Some(&button));
        let saved = order.record("musicat-account").unwrap();

        let playing: Vec<_> = order.tracks().cloned().collect();
        assert!(order.forget_origins(Origin::is_linked));
        assert_eq!(order.origin(), None);
        assert_eq!(order.context_origin(), None);
        // not a song is dropped, moved or stopped
        assert_eq!(order.tracks().cloned().collect::<Vec<_>>(), playing);
        assert_eq!(
            order.current().map(|track| track.name.as_str()),
            Some("First")
        );
        // what came from the public catalogue is still its album's
        assert_eq!(
            order.record("musicat-account").unwrap().origins,
            std::slice::from_ref(&album)
        );

        // the queue as it was saved, or put aside for a listen together session, the same
        let mut resumed = saved;
        assert!(resumed.forget_origins(Origin::is_linked));
        assert_eq!(resumed.origins, std::slice::from_ref(&album));
        let mut held: Order<Origin> = Order::new(false);
        held.revive(resumed);
        assert_eq!(held.origin(), None);

        // a queue from the public catalogue alone is left as it is
        let mut public: Order<Origin> = Order::new(false);
        public.start(vec![named_track("c", "Third")], 0, Some(album.clone()));
        assert!(!public.forget_origins(Origin::is_linked));
        assert_eq!(public.origin(), Some(&album));
    }

    /// A saved queue says under which connection a song was queued from a connected playlist.
    /// A run can end after a new sign-in reached the disk and before the queue was saved again:
    /// the next launch then finds the first channel's queue beside the second channel's
    /// connection, and only that name tells them apart.
    #[test]
    fn a_saved_queue_keeps_a_connected_origin_only_under_the_connection_it_was_saved_under() {
        let liked = Origin::playlist(ItemId::linked("LM"));
        let album = Origin::album(ItemId::provider("MPREb_album"));
        let saved = |connection: Option<&str>| {
            let mut order: Order<Origin> = Order::new(false);
            order.start(
                vec![named_track("a", "First"), named_track("b", "Second")],
                0,
                Some(liked.clone()),
            );
            order.insert(
                [named_track("c", "Third")],
                Some(album.clone()),
                QueuePlacement::End,
            );
            let mut resume = order.record("musicat-account").unwrap();
            assert!(holds_linked(&resume));
            name_linked(&mut resume, connection.map(str::to_owned));
            resume
        };
        let named = |resume: &super::Resume| {
            let of = |origin: &Origin| (origin.id.clone(), origin.connection.clone());
            resume.origins.iter().map(of).collect::<Vec<_>>()
        };

        // only the connected playlist is named, and the name is written with the queue
        let resume = saved(Some("first"));
        assert_eq!(
            named(&resume),
            [
                (liked.id.clone(), Some("first".to_owned())),
                (album.id.clone(), None)
            ]
        );
        let written = serde_json::to_string(&resume).unwrap();
        let mut read: super::Resume = serde_json::from_str(&written).unwrap();
        assert_eq!(named(&read), named(&resume));

        // restored under the same connection, the queue is still that playlist's
        assert!(!forget_foreign(&mut read, Some("first")));
        let mut order: Order<Origin> = Order::new(false);
        order.revive(read);
        assert_eq!(order.origin(), Some(&liked));
        let playing: Vec<_> = order.tracks().map(|track| track.name.clone()).collect();
        assert_eq!(playing.len(), 3);

        // under another connection, under none, or saved with no name, the songs come back and
        // the playlist does not
        for (saved_under, stored) in [
            (Some("first"), Some("second")),
            (Some("first"), None),
            (None, Some("first")),
            (None, None),
        ] {
            let mut resume = saved(saved_under);
            assert!(forget_foreign(&mut resume, stored));
            assert!(!holds_linked(&resume));
            assert_eq!(named(&resume), [(album.id.clone(), None)]);
            let mut order: Order<Origin> = Order::new(false);
            order.revive(resume);
            assert_eq!(order.origin(), None);
            // every song is where it was
            let names: Vec<_> = order.tracks().map(|track| track.name.clone()).collect();
            assert_eq!(names, playing);
        }

        // a queue with nothing from a connected playlist is never looked at
        let mut public: Order<Origin> = Order::new(false);
        public.start(vec![named_track("c", "Third")], 0, Some(album.clone()));
        let mut resume = public.record("musicat-account").unwrap();
        assert!(!holds_linked(&resume));
        assert!(!forget_foreign(&mut resume, None));
    }

    fn named_track(id: &str, name: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.into())),
            name: name.into(),
            playable: true,
            ..Track::default()
        }
    }

    #[test]
    fn filter_radio_preserves_seed_manual_unrelated_and_history_while_blocking_reappearance() {
        let seed_id = TrackId::from("seed-video");
        let origin = Origin::radio(&seed_id);

        let build = || {
            let mut order = Order::new(false);
            order.start(
                vec![
                    track("seed-video", ContentKind::Video),
                    track("heard-video", ContentKind::Video),
                    track("current-video", ContentKind::Video),
                    track("upcoming-video", ContentKind::Video),
                    track("radio-audio", ContentKind::Song),
                    track("unrelated-provider", ContentKind::Unspecified),
                ],
                0,
                Some(origin.clone()),
            );
            order.advance();
            order.advance();
            order.insert(
                [track("manual-video", ContentKind::Video)],
                Some(origin.clone()),
                QueuePlacement::Next,
            );
            order.suggest(
                vec![track("suggested-video", ContentKind::Video)],
                origin.clone(),
            );
            filter_radio_order(&mut order);
            order
        };

        // History and current remain visible, while upcoming automatic videos are dropped.
        let mut shuffled = build();
        let past: Vec<_> = shuffled.past().map(|t| t.name.as_str()).collect();
        assert_eq!(past, ["seed-video", "heard-video"]);
        assert_eq!(shuffled.current().unwrap().name, "current-video");
        let upcoming: Vec<_> = shuffled.upcoming().map(|t| t.name.as_str()).collect();
        assert_eq!(
            upcoming,
            ["manual-video", "radio-audio", "unrelated-provider"]
        );

        // Shuffle does not bring back heard-video or current-video.
        shuffled.set_shuffle(true);
        let mut after_shuffle: Vec<_> = shuffled.upcoming().map(|t| t.name.as_str()).collect();
        after_shuffle.sort();
        assert_eq!(
            after_shuffle,
            [
                "manual-video",
                "radio-audio",
                "seed-video",
                "unrelated-provider"
            ]
        );
        shuffled.set_shuffle(false);
        let mut after_unshuffle: Vec<_> = shuffled.upcoming().map(|t| t.name.as_str()).collect();
        after_unshuffle.sort();
        assert_eq!(
            after_unshuffle,
            [
                "manual-video",
                "radio-audio",
                "seed-video",
                "unrelated-provider"
            ]
        );

        // Reset keeps the explicit seed, audio and unrelated provider without heard-video.
        let mut reset_order = build();
        reset_order.reset();
        let all: Vec<_> = reset_order.tracks().map(|t| t.name.as_str()).collect();
        assert!(!all.contains(&"heard-video"));
        assert!(!all.contains(&"upcoming-video"));
        assert!(all.contains(&"seed-video"));
        assert!(all.contains(&"radio-audio"));
        assert!(all.contains(&"unrelated-provider"));

        // Repeat (rewind) omits heard-video and current-video while keeping seed and manual entry.
        let mut repeated = build();
        assert_eq!(repeated.rewind().unwrap().name, "seed-video");
        let looped: Vec<_> = repeated.tracks().map(|t| t.name.as_str()).collect();
        assert_eq!(
            looped,
            [
                "seed-video",
                "manual-video",
                "radio-audio",
                "unrelated-provider"
            ]
        );
    }

    #[test]
    fn filter_radio_keeps_non_radio_origins_and_filters_collection_radio_videos() {
        let mut album = Order::new(false);
        album.start(
            vec![
                track("album-video-1", ContentKind::Video),
                track("album-video-2", ContentKind::Video),
            ],
            0,
            Some(Origin::album(ItemId::provider("alb1"))),
        );
        filter_radio_order(&mut album);
        assert_eq!(album.tracks().count(), 2);

        let mut collection_radio = Order::new(false);
        collection_radio.start(
            vec![
                track("audio", ContentKind::Song),
                track("pl1", ContentKind::Video),
            ],
            0,
            Some(Origin::collection_radio(
                RadioSeed::Playlist,
                ItemId::provider("pl1"),
            )),
        );
        filter_radio_order(&mut collection_radio);
        let names: Vec<_> = collection_radio.tracks().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["audio"]);
    }

    #[test]
    fn filter_radio_takes_out_smart_shuffle_video_picks_and_keeps_the_playlists_own_videos() {
        let playlist = Origin::playlist(ItemId::provider("pl1"));
        let mut order = Order::new(crate::Shuffle::Smart);
        let mut songs = vec![
            track("own-0", ContentKind::Song),
            track("own-video", ContentKind::Video),
        ];
        songs.extend((1..=8).map(|index| track(&format!("own-{index}"), ContentKind::Song)));
        order.start(songs, 0, Some(playlist.clone()));
        let picks = vec![
            track("pick-video", ContentKind::Video),
            track("pick-song", ContentKind::Song),
            track("pick-undone", ContentKind::Video),
        ];
        assert_eq!(order.recommend(picks, playlist), 3);
        let at = |order: &Order<Origin>, name: &str| {
            order.upcoming().position(|track| track.name == name)
        };
        let undone = at(&order, "pick-undone").unwrap();
        let removed = order.remove(QueuePosition::Upcoming(undone)).unwrap();

        // videos are switched off: the picks that are videos go, the playlist's own stay
        filter_radio_order(&mut order);
        assert_eq!(at(&order, "pick-video"), None);
        assert!(at(&order, "pick-song").is_some());
        assert!(at(&order, "own-video").is_some());

        // and an Undo does not bring back the one removed before
        put_back_order(&mut order, vec![removed], false);
        assert_eq!(at(&order, "pick-undone"), None);
    }

    #[test]
    fn filter_radio_preserves_manual_videos_after_shuffle_and_record_revive() {
        let seed_id = TrackId::from("seed-video");
        let origin = Origin::radio(&seed_id);

        let mut order = Order::new(false);
        order.start(
            vec![
                track("seed-video", ContentKind::Video),
                track("auto-video", ContentKind::Video),
                track("radio-audio", ContentKind::Song),
            ],
            0,
            Some(origin.clone()),
        );
        order.insert(
            [track("manual-next", ContentKind::Video)],
            Some(origin.clone()),
            QueuePlacement::Next,
        );
        order.insert(
            [track("manual-last", ContentKind::Video)],
            Some(origin),
            QueuePlacement::Last,
        );

        // Shuffle demotes hand-queued entries to Context, but manual intent must survive.
        order.set_shuffle(true);
        let mut revived = Order::new(true);
        revived.revive(order.record("test").unwrap());

        filter_radio_order(&mut order);
        let mut names: Vec<_> = order.upcoming().map(|t| t.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["manual-last", "manual-next", "radio-audio"]);

        // Saving and reviving while shuffled also preserves manual videos across filtering.
        filter_radio_order(&mut revived);
        let mut revived_names: Vec<_> = revived.upcoming().map(|t| t.name.as_str()).collect();
        revived_names.sort();
        assert_eq!(revived_names, ["manual-last", "manual-next", "radio-audio"]);
    }

    #[test]
    fn undo_omits_automatic_radio_videos_when_videos_are_disabled() {
        let seed_id = TrackId::from("seed-video");
        let origin = Origin::radio(&seed_id);

        // Removing an upcoming automatic video then disabling videos blocks Undo from restoring it.
        let mut order = Order::new(false);
        order.start(
            vec![
                track("seed-video", ContentKind::Video),
                track("auto-video", ContentKind::Video),
                track("radio-audio", ContentKind::Song),
            ],
            0,
            Some(origin.clone()),
        );
        order.insert(
            [track("manual-video", ContentKind::Video)],
            Some(origin.clone()),
            QueuePlacement::Next,
        );
        order.set_shuffle(true);

        let cleared = order.clear_upcoming();
        filter_radio_order(&mut order);
        put_back_order(&mut order, cleared, false);

        let mut restored: Vec<_> = order.upcoming().map(|t| t.name.as_str()).collect();
        restored.sort();
        assert_eq!(restored, ["manual-video", "radio-audio"]);

        // Re-enabling videos allows Undo to restore removed automatic videos.
        let mut enabled = Order::new(false);
        enabled.start(
            vec![
                track("seed-video", ContentKind::Video),
                track("auto-video", ContentKind::Video),
            ],
            0,
            Some(origin.clone()),
        );
        let removed = enabled.remove(QueuePosition::Upcoming(0)).unwrap();
        put_back_order(&mut enabled, vec![removed], true);
        let upcoming: Vec<_> = enabled.upcoming().map(|t| t.name.as_str()).collect();
        assert_eq!(upcoming, ["auto-video"]);

        // Undo of a removed history automatic video keeps history intact without replaying it.
        let mut history = Order::new(false);
        history.start(
            vec![
                track("seed-video", ContentKind::Video),
                track("heard-auto-video", ContentKind::Video),
                track("radio-audio", ContentKind::Song),
            ],
            2,
            Some(origin),
        );
        let removed_past = history.remove(QueuePosition::Past(1)).unwrap();
        filter_radio_order(&mut history);
        put_back_order(&mut history, vec![removed_past], false);
        let past: Vec<_> = history.past().map(|t| t.name.as_str()).collect();
        assert_eq!(past, ["seed-video", "heard-auto-video"]);
        assert_eq!(history.rewind().unwrap().name, "seed-video");
        let looped: Vec<_> = history.tracks().map(|t| t.name.as_str()).collect();
        assert_eq!(looped, ["seed-video", "radio-audio"]);
    }

    #[test]
    fn idle_ordered_start_preserves_displayed_order_with_shuffle_on() {
        let displayed = vec![
            named_track("1", "First"),
            named_track("2", "Second"),
            named_track("3", "Third"),
            named_track("4", "Fourth"),
            named_track("5", "Fifth"),
            named_track("6", "Sixth"),
        ];
        // Repeat so an accidental shuffle cannot pass by chance.
        for _ in 0..16 {
            let mut order = Order::<Origin>::new(true);
            let started = start_order_in_place(&mut order, displayed.clone(), None);
            assert_eq!(started.as_ref().map(|t| t.name.as_str()), Some("First"));
            assert!(order.shuffle());
            assert!(!order.reordered());
            assert_eq!(order.past().len(), 0);
            assert_eq!(order.current().map(|t| t.name.as_str()), Some("First"));
            let upcoming: Vec<&str> = order.upcoming().map(|t| t.name.as_str()).collect();
            assert_eq!(upcoming, ["Second", "Third", "Fourth", "Fifth", "Sixth"]);

            // Turning shuffle off afterwards keeps the dropped songs in order.
            order.set_shuffle(false);
            let after_unshuffle: Vec<&str> = order.upcoming().map(|t| t.name.as_str()).collect();
            assert_eq!(
                after_unshuffle,
                ["Second", "Third", "Fourth", "Fifth", "Sixth"]
            );
        }
    }

    #[test]
    fn idle_ordered_start_replaces_finished_queue_and_rejects_empty_input() {
        let mut order = Order::<Origin>::new(true);
        order.start(
            vec![named_track("old-1", "Old 1"), named_track("old-2", "Old 2")],
            0,
            None,
        );
        order.advance();
        order.finish();
        assert!(order.current().is_none());
        assert_eq!(order.past().len(), 2);

        let rev = order.revision();
        assert!(start_order_in_place(&mut order, Vec::new(), None).is_none());
        assert_eq!(order.revision(), rev);
        assert_eq!(order.past().len(), 2);

        let dropped = vec![
            named_track("a", "Alpha"),
            named_track("b", "Beta"),
            named_track("c", "Gamma"),
        ];
        let started = start_order_in_place(&mut order, dropped, None);
        assert_eq!(started.as_ref().map(|t| t.name.as_str()), Some("Alpha"));
        assert!(order.shuffle());
        assert_eq!(order.past().len(), 0);
        let upcoming: Vec<&str> = order.upcoming().map(|t| t.name.as_str()).collect();
        assert_eq!(upcoming, ["Beta", "Gamma"]);
    }
}
