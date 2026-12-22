//! The comments on the song playing, for the Comments panel of the right sidebar. They load only
//! while the panel is open, a page at a time, and the ones left at a moment of the song are kept
//! in the song's order as well, for the panel to pop up as playback passes them. Replies sit in
//! threads under the comment they answer. Comments are only read: nothing is written, liked or
//! kept, and everything read is let go with the song, the panel's interest or the account.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use gpui::{App, Context, Entity, Task};
use music::features::{CommentPages, Comments as Reader, GuestCatalog};
use music::{Comment, Track, TrackId};
use tokio::task::AbortHandle;

use crate::library::Shelf;
use crate::{Io, Network, Playback, Reconnected, Session, SessionEvent};

/// How many pages in a row may bring no comment before a listing counts as read to its end. A
/// service can answer a page of nothing with a way on, as YouTube does, and this keeps one that
/// never stops from being read for ever.
const BARREN: usize = 3;

/// What the panel has to show for the song playing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentsState {
    /// Nothing asked yet, or nothing playing.
    Idle,
    /// The song's service keeps no comments Musicat can read.
    Unsupported,
    Loading,
    Ready,
    Failed(String),
}

/// A read on its way: the work on tokio and the task that hands its answer to the entity.
/// Dropping it aborts the work, which drops the service's request with it, so a read let go of
/// never reaches the network again and never lands.
struct Read {
    work: AbortHandle,
    _apply: Task<()>,
}

/// The replies under one comment.
#[derive(Default)]
struct Thread {
    /// The replies read so far, oldest first.
    replies: Vec<Comment>,
    open: bool,
    /// Whether the service that reads replies apart was asked for these yet.
    asked: bool,
    /// The rest of the replies read apart, when there are more. It is taken while a page is read.
    pages: Option<CommentPages>,
    reading: bool,
    read: Option<Read>,
}

/// What was read of one song's comments, apart from how it was read.
#[derive(Default)]
struct Listing {
    /// Every comment read so far that answers none, in the order the service ranks them.
    comments: Vec<Comment>,
    /// The replies, by the comment they answer.
    threads: HashMap<String, Thread>,
    /// The ones left at a moment of the song, in the song's order.
    timed: Vec<Comment>,
    /// The comments the service's own player pins along the song, in the song's order, where
    /// it keeps them apart from the listing. They stand in for the timed comments read so far.
    pinned: Option<Vec<Comment>>,
}

pub struct Comments {
    playback: Entity<Playback>,
    session: Entity<Session>,
    network: Entity<Network>,
    io: Io,
    /// Whether the panel shows. Comments load only while it does.
    wanted: bool,
    /// The song the comments belong to, as the queue listed it, so the service can tell its
    /// artist apart.
    song: Option<Track>,
    /// A song a page asked for in place of the one playing, until the panel closes or the song
    /// comes to play.
    chosen: Option<Track>,
    /// The song that was playing when the account signed out. Its comments are not read again,
    /// so nothing of the last account's listening reaches a service after it left.
    signed_out: Option<TrackId>,
    state: CommentsState,
    listing: Listing,
    /// The rest of the listing, when it has more pages. It is taken while a page is read.
    pages: Option<CommentPages>,
    /// Whether a page beyond the first is being read.
    reading: bool,
    /// How many pages in a row added nothing to the listing. At `BARREN` the listing ends.
    barren: usize,
    /// Which reading of the song's comments this is. It moves on whenever what was read is let
    /// go, so the panel tells a listing read afresh from one read on.
    edition: usize,
    /// Whether the pinned comments are on their way.
    pinning: bool,
    /// Whether the network went away while something was on its way, so what shows is short of
    /// what was asked and is read again once the network is back.
    stale: bool,
    /// The threads that showed when the network's return read the song afresh, opened again as
    /// their comments come back.
    reopen: Vec<String>,
    load: Option<Read>,
    more: Option<Read>,
    pin: Option<Read>,
}

impl Comments {
    pub fn new(
        playback: Entity<Playback>,
        session: Entity<Session>,
        network: Entity<Network>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&playback, |this, _, cx| this.follow(cx))
            .detach();
        // what one account was shown goes with it, and the next account reads afresh
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => {
                this.forget();
                this.song = None;
                this.chosen = None;
                this.signed_out = None;
                this.follow(cx);
                cx.notify();
            }
            SessionEvent::SignedOut => {
                this.signed_out = this.track().cloned();
                this.forget();
                this.song = None;
                this.chosen = None;
                this.follow(cx);
                cx.notify();
            }
            SessionEvent::WentOffline => this.halt(cx),
            SessionEvent::Reconnected => this.resume(cx),
            SessionEvent::LocalChanged => {}
        })
        .detach();
        // offline mode or a lost connection stops every read on its way, and its return picks
        // up what was cut short
        cx.observe(&network, |this, _, cx| {
            if this.cut_off(cx) {
                this.halt(cx);
            }
        })
        .detach();
        cx.subscribe(&network, |this, _, _: &Reconnected, cx| this.resume(cx))
            .detach();
        Self {
            playback,
            session,
            network,
            io,
            wanted: false,
            song: None,
            chosen: None,
            signed_out: None,
            state: CommentsState::Idle,
            listing: Listing::default(),
            pages: None,
            reading: false,
            barren: 0,
            edition: 0,
            pinning: false,
            stale: false,
            reopen: Vec::new(),
            load: None,
            more: None,
            pin: None,
        }
    }

    pub fn state(&self) -> &CommentsState {
        &self.state
    }

    /// The song the comments belong to.
    pub fn track(&self) -> Option<&TrackId> {
        self.song.as_ref()?.id.as_ref()
    }

    /// The song the comments belong to, as the queue or the page that asked for it lists it.
    pub fn song(&self) -> Option<&Track> {
        self.song.as_ref()
    }

    /// Whether the comments are of the song playing, so a comment's moment seeks it and timed
    /// comments pop up as playback passes them. A song's page may ask for those of another.
    pub fn of_playing(&self) -> bool {
        self.chosen.is_none()
    }

    /// Shows the comments of `song` in place of the playing song's, as its page asks. The panel
    /// goes back to the song playing once it closes, or once `song` itself comes to play.
    pub fn choose(&mut self, song: Track, cx: &mut Context<Self>) {
        if song.id.is_none() {
            return;
        }
        self.chosen = Some(song);
        self.follow(cx);
    }

    /// Which reading of the song's comments the panel shows. It changes whenever what was read
    /// is let go, as on a new song, another account or the network's return, and stays while
    /// pages are read on.
    pub fn edition(&self) -> usize {
        self.edition
    }

    /// Whether the panel shows and so wants the comments.
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// Every comment read so far that answers none, in the order the service ranks them.
    pub fn comments(&self) -> &[Comment] {
        &self.listing.comments
    }

    /// The replies to `comment` read so far, oldest first.
    pub fn replies(&self, comment: &str) -> &[Comment] {
        self.listing.replies(comment)
    }

    /// How many replies `comment` has, as far as anyone can tell yet.
    pub fn reply_count(&self, comment: &Comment) -> usize {
        comment.reply_count.max(self.replies(&comment.id).len())
    }

    /// Whether the replies to `comment` show.
    pub fn thread_open(&self, comment: &str) -> bool {
        self.listing
            .threads
            .get(comment)
            .is_some_and(|thread| thread.open)
    }

    /// Whether replies to `comment` are on their way.
    pub fn thread_reading(&self, comment: &str) -> bool {
        self.listing
            .threads
            .get(comment)
            .is_some_and(|thread| thread.reading)
    }

    /// Whether `comment` has replies its service has not answered yet: the service offers
    /// another page, whatever count it gave, or a read of them broke and can be asked again.
    pub fn thread_has_more(&self, comment: &Comment) -> bool {
        self.listing
            .threads
            .get(&comment.id)
            .is_some_and(|thread| thread.has_more(comment))
    }

    /// The comments left at a moment of the song, in the song's order: the ones the service
    /// pins along the song where it keeps them apart, else the timed ones read so far.
    pub fn timed(&self) -> &[Comment] {
        self.listing.timed()
    }

    /// Whether the listing has pages not read yet.
    pub fn has_more(&self) -> bool {
        self.pages.is_some() || self.reading
    }

    /// Whether the song playing can carry comments, which is what puts the panel's button in
    /// the bars.
    pub fn available(&self, cx: &App) -> bool {
        self.playback
            .read(cx)
            .shown_track(cx)
            .and_then(|song| song.id)
            .is_some_and(|id| self.reader(&id, cx).is_some())
    }

    /// Tells the comments whether their panel shows. Showing loads the song's comments when they
    /// are not in yet, and hiding stops every read on its way and lets go of everything read.
    pub fn want(&mut self, wanted: bool, cx: &mut Context<Self>) {
        if self.wanted == wanted {
            return;
        }
        self.wanted = wanted;
        if !wanted {
            self.forget();
            self.chosen = None;
            cx.notify();
        }
        self.follow(cx);
    }

    /// Reads the next page of the listing, unless one is on its way, none is left or the
    /// network is out of reach.
    pub fn more(&mut self, cx: &mut Context<Self>) {
        if self.reading || self.state != CommentsState::Ready || self.cut_off(cx) {
            return;
        }
        let Some(pages) = self.pages.take() else {
            return;
        };
        self.reading = true;
        let held = self.track().cloned();
        self.more = Some(Read::start(
            &self.io,
            filled(pages),
            move |this: &mut Self, read, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                this.reading = false;
                match read {
                    // a page of comments read already, as when a listing shifts while it is
                    // read, adds nothing, and enough of those in a row end the listing
                    Ok(Ok((pages, items))) => {
                        this.barren = match this.listing.take(items) {
                            0 => this.barren + 1,
                            _ => 0,
                        };
                        this.pages = pages.filter(|_| this.barren < BARREN);
                        this.reopen_threads(cx);
                    }
                    // the listing broke on a page; what was read stays up, and a lost
                    // connection reads the song again once it is back
                    Ok(Err(error)) => {
                        let reason = crate::blamed(&error, cx);
                        this.stale |= music::trouble::offline(&reason);
                        log::warn!("comments: cannot read more: {reason}");
                    }
                    Err(error) => log::warn!("comments: the read stopped: {error}"),
                }
                cx.notify();
            },
            cx,
        ));
        cx.notify();
    }

    /// Shows or hides the replies to `comment`. Showing them the first time asks a service that
    /// reads replies apart for them.
    pub fn toggle_thread(&mut self, comment: &Comment, cx: &mut Context<Self>) {
        let thread = self.listing.threads.entry(comment.id.clone()).or_default();
        thread.open = !thread.open;
        // a thread opened while the network is out of reach is read once it is back
        if !self.cut_off(cx) {
            self.ask_open(cx);
        }
        cx.notify();
    }

    /// Reads the next page of the replies to `comment`, or reads them again from the first
    /// where a read of them broke.
    pub fn more_replies(&mut self, comment: &Comment, cx: &mut Context<Self>) {
        if self.thread_reading(&comment.id) || self.cut_off(cx) {
            return;
        }
        let Some(thread) = self.listing.threads.get_mut(&comment.id) else {
            return;
        };
        let from = match (thread.pages.is_some(), thread.asked, &comment.thread) {
            (true, _, _) => None,
            (false, false, Some(from)) => Some(from.clone()),
            _ => return,
        };
        thread.asked = true;
        self.read_replies(comment.id.clone(), from, cx);
    }

    /// Asks for the first page of replies of every thread that shows and was not read yet.
    fn ask_open(&mut self, cx: &mut Context<Self>) {
        let unread: Vec<(String, String)> = self
            .listing
            .comments
            .iter()
            .filter(|comment| {
                self.listing
                    .threads
                    .get(&comment.id)
                    .is_some_and(|thread| thread.open && !thread.asked && !thread.reading)
            })
            .filter_map(|comment| Some((comment.id.clone(), comment.thread.clone()?)))
            .collect();
        for (comment, from) in unread {
            if let Some(thread) = self.listing.threads.get_mut(&comment) {
                thread.asked = true;
            }
            self.read_replies(comment, Some(from), cx);
        }
    }

    /// Opens again the threads that showed before the song was read afresh, as their comments
    /// come back, and reads their replies.
    fn reopen_threads(&mut self, cx: &mut Context<Self>) {
        if self.reopen.is_empty() {
            return;
        }
        let listing = &mut self.listing;
        self.reopen.retain(|id| {
            if !listing.comments.iter().any(|comment| comment.id == *id) {
                return true;
            }
            listing.threads.entry(id.clone()).or_default().open = true;
            false
        });
        self.ask_open(cx);
    }

    /// Follows the song playing, or the one a page chose while it is not playing: a new one
    /// drops the comments of the last, and the panel showing loads the new one's.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let playing = self
            .playback
            .read(cx)
            .shown_track(cx)
            .filter(|song| song.id.as_ref().is_some_and(|id| !id.is_station()));
        let was_chosen = self.chosen.is_some();
        let (chosen, shown) = followed(self.chosen.take(), playing);
        // a chosen song that came to play is the song playing from then on
        if was_chosen != chosen.is_some() {
            cx.notify();
        }
        self.chosen = chosen;
        let id = shown.as_ref().and_then(|song| song.id.clone());
        if id.as_ref() != self.track() {
            self.forget();
            self.song = shown;
            cx.notify();
        }
        if self.signed_out.is_some() && self.signed_out != id {
            self.signed_out = None;
        }
        if !self.wanted || self.state != CommentsState::Idle {
            return;
        }
        let Some(song) = self.song.clone() else {
            return;
        };
        if self.signed_out.is_some() {
            return;
        }
        // nothing is asked while the network is out of reach; its return reads the song then
        if self.cut_off(cx) {
            self.state = CommentsState::Failed("offline".into());
            cx.notify();
            return;
        }
        self.start(song, cx);
    }

    /// Reads the first page of the song's comments, and the ones its service pins along it.
    fn start(&mut self, song: Track, cx: &mut Context<Self>) {
        let reader = song.id.as_ref().and_then(|id| self.reader(id, cx));
        let Some(reader) = reader else {
            self.state = CommentsState::Unsupported;
            cx.notify();
            return;
        };
        self.state = CommentsState::Loading;
        self.read_pinned(&song, reader.clone(), cx);
        let held = song.id.clone();
        self.load = Some(Read::start(
            &self.io,
            first_page(reader, song),
            move |this: &mut Self, loaded, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                let loaded = loaded.map_err(anyhow::Error::from).and_then(|read| read);
                match crate::settled(loaded, cx) {
                    Ok((pages, first)) => {
                        this.state = CommentsState::Ready;
                        this.listing.take(first);
                        this.pages = pages;
                        this.reopen_threads(cx);
                    }
                    Err(reason) => {
                        log::warn!("comments: cannot load: {reason}");
                        this.state = CommentsState::Failed(reason);
                    }
                }
                cx.notify();
            },
            cx,
        ));
        cx.notify();
    }

    /// Reads the comments the service pins along `song`, beside the listing, so they pop up as
    /// playback passes them however little of the listing is read.
    fn read_pinned(&mut self, song: &Track, reader: Arc<dyn Reader>, cx: &mut Context<Self>) {
        let listed = song.clone();
        let held = song.id.clone();
        self.pinning = true;
        self.pin = Some(Read::start(
            &self.io,
            async move { reader.timed_comments(&listed).await },
            move |this: &mut Self, pinned, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                this.pinning = false;
                match pinned {
                    Ok(Ok(Some(pinned))) => this.listing.pin(pinned),
                    Ok(Ok(None)) => {}
                    // the timed comments of the listing stand in, and a lost connection reads
                    // the song again once it is back
                    Ok(Err(error)) => {
                        let reason = crate::blamed(&error, cx);
                        this.stale |= music::trouble::offline(&reason);
                        log::warn!("comments: cannot read the pinned comments: {reason}");
                    }
                    Err(error) => log::warn!("comments: the pinned read stopped: {error}"),
                }
                cx.notify();
            },
            cx,
        ));
    }

    /// Reads a page of replies to `comment`: the first from `from`, or the next of those already
    /// asked for.
    fn read_replies(&mut self, comment: String, from: Option<String>, cx: &mut Context<Self>) {
        let Some(song) = self.song.clone() else {
            return;
        };
        let Some(reader) = song.id.as_ref().and_then(|id| self.reader(id, cx)) else {
            return;
        };
        let io = self.io.clone();
        let thread = self.listing.threads.entry(comment.clone()).or_default();
        let pages = thread.pages.take();
        if from.is_none() && pages.is_none() {
            return;
        }
        thread.reading = true;
        let held = song.id.clone();
        thread.read = Some(Read::start(
            &io,
            replies_page(reader, song, pages, from),
            move |this: &mut Self, read, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                let Some(thread) = this.listing.threads.get_mut(&comment) else {
                    return;
                };
                thread.reading = false;
                match read.map_err(anyhow::Error::from).and_then(|read| read) {
                    // the replies end where no more pages are left
                    Ok((pages, items)) => {
                        let read = items.len();
                        let added = thread.take(items);
                        thread.pages = pages;
                        // a thread read again from its first page after a break passes over
                        // the replies it holds already on its own, once this read has landed
                        if read > 0 && added == 0 && thread.pages.is_some() {
                            let me = cx.entity();
                            cx.defer(move |cx| {
                                me.update(cx, |this, cx| this.read_replies(comment, None, cx));
                            });
                        }
                    }
                    // the replies read stay, and the thread offers to read on from its first
                    // page, which a lost connection does on its own once it is back
                    Err(error) => {
                        thread.asked = false;
                        let reason = crate::blamed(&error, cx);
                        this.stale |= music::trouble::offline(&reason);
                        log::warn!("comments: cannot read replies: {reason}");
                    }
                }
                cx.notify();
            },
            cx,
        ));
        cx.notify();
    }

    /// What reads the comments on the song `track`, where its service keeps any: the signed-in
    /// catalogue's for one of its own songs, and the guest catalogue's for an outside song of
    /// that service. A file or a station carries none.
    fn reader(&self, track: &TrackId, cx: &App) -> Option<Arc<dyn Reader>> {
        let session = self.session.read(cx);
        let features = session.features_of(Shelf::Streaming);
        match track {
            TrackId::Provider(_) => features.get::<dyn Reader>(),
            TrackId::Outside(song) => features
                .get::<dyn GuestCatalog>()
                .filter(|guest| guest.service() == song.service)
                .and_then(|guest| guest.comments()),
            TrackId::Local(_) | TrackId::Station(_) => None,
        }
    }

    /// Whether the network is out of reach or offline mode is on, so nothing is asked of it.
    fn cut_off(&self, cx: &App) -> bool {
        self.network.read(cx).cut_off()
    }

    /// Stops every read on its way as the network goes away, keeping what was read on screen.
    /// What was cut short is noted, so the network's return reads it again.
    fn halt(&mut self, cx: &mut Context<Self>) {
        let threads = self.listing.threads.values().any(|thread| thread.reading);
        if !(self.state == CommentsState::Loading || self.reading || self.pinning || threads) {
            return;
        }
        log::debug!("comments: the network went away, stopping the reads on their way");
        self.stale = true;
        self.load = None;
        self.more = None;
        self.pin = None;
        self.reading = false;
        self.pinning = false;
        for thread in self.listing.threads.values_mut() {
            if thread.reading {
                thread.read = None;
                thread.reading = false;
                thread.asked = false;
            }
        }
        if self.state == CommentsState::Loading {
            self.state = CommentsState::Failed("offline".into());
        }
        cx.notify();
    }

    /// Reads the song again once the network is back, while the panel shows and only where
    /// the last read failed or was cut short. A listing read in full is left as it is.
    fn resume(&mut self, cx: &mut Context<Self>) {
        if !self.wanted || self.cut_off(cx) {
            return;
        }
        // a thread opened while the network was away is read now
        if !(self.stale || matches!(self.state, CommentsState::Failed(_))) {
            self.ask_open(cx);
            return;
        }
        let open: Vec<String> = self
            .listing
            .threads
            .iter()
            .filter(|(_, thread)| thread.open)
            .map(|(id, _)| id.clone())
            .collect();
        self.forget();
        self.reopen = open;
        self.follow(cx);
        cx.notify();
    }

    /// Lets go of everything read and every read on its way, whose work stops where it is.
    fn forget(&mut self) {
        self.state = CommentsState::Idle;
        self.listing = Listing::default();
        self.pages = None;
        self.reading = false;
        self.barren = 0;
        self.edition += 1;
        self.pinning = false;
        self.stale = false;
        self.reopen.clear();
        self.load = None;
        self.more = None;
        self.pin = None;
    }
}

impl Thread {
    /// Whether the replies to `comment`, which this thread holds, go on: the service offers
    /// another page, or a read of them broke and its thread can be read again from the first.
    fn has_more(&self, comment: &Comment) -> bool {
        self.pages.is_some()
            || (self.open && !self.asked && !self.reading && comment.thread.is_some())
    }

    /// Adds a page of replies, keeping once any read already, and answers how many were new.
    fn take(&mut self, page: Vec<Comment>) -> usize {
        let before = self.replies.len();
        for reply in page {
            if self.replies.iter().all(|held| held.id != reply.id) {
                self.replies.push(reply);
            }
        }
        self.replies.len() - before
    }
}

impl Read {
    /// Starts `work` on tokio and has `apply` take its answer on the entity's thread, unless the
    /// read is dropped first.
    fn start<E: 'static, T: Send + 'static>(
        io: &Io,
        work: impl Future<Output = T> + Send + 'static,
        apply: impl FnOnce(&mut E, Result<T, tokio::task::JoinError>, &mut Context<E>) + 'static,
        cx: &mut Context<E>,
    ) -> Self {
        let work = io.spawn(work);
        let abort = work.abort_handle();
        let apply = cx.spawn(async move |this, cx| {
            let done = work.await;
            this.update(cx, |this, cx| apply(this, done, cx)).ok();
        });
        Self::new(abort, apply)
    }

    fn new(work: AbortHandle, apply: Task<()>) -> Self {
        Self {
            work,
            _apply: apply,
        }
    }
}

impl Drop for Read {
    fn drop(&mut self) {
        self.work.abort();
    }
}

impl Listing {
    fn replies(&self, comment: &str) -> &[Comment] {
        self.threads
            .get(comment)
            .map_or(&[], |thread| thread.replies.as_slice())
    }

    fn timed(&self) -> &[Comment] {
        self.pinned.as_deref().unwrap_or(&self.timed)
    }

    /// Adds a page to what was read: a reply to its thread, any other comment to the list, and
    /// the timed ones among those to the song's order as well. A comment read twice, as when a
    /// listing shifts while it is read, is kept once. Answers how many comments were new.
    fn take(&mut self, page: Vec<Comment>) -> usize {
        let mut added = 0;
        for comment in page {
            match comment.parent.clone() {
                Some(parent) => {
                    let thread = self.threads.entry(parent).or_default();
                    if thread.replies.iter().all(|held| held.id != comment.id) {
                        thread.replies.push(comment);
                        added += 1;
                    }
                }
                None if self.comments.iter().any(|held| held.id == comment.id) => {}
                None => {
                    if comment.at.is_some() {
                        self.timed.push(comment.clone());
                    }
                    self.comments.push(comment);
                    added += 1;
                }
            }
        }
        self.timed
            .sort_by_key(|comment| comment.at.unwrap_or(Duration::ZERO));
        added
    }

    /// Takes the comments the service pins along the song, in the song's order.
    fn pin(&mut self, mut pinned: Vec<Comment>) {
        pinned.sort_by_key(|comment| comment.at.unwrap_or_default());
        self.pinned = Some(pinned);
    }
}

/// What one read of a listing brought: the comments of the next page that holds any, and the
/// listing to read on from, which is gone once it ended.
type Filled = (Option<CommentPages>, Vec<Comment>);

/// The first page of `song`'s comments that holds any, and the listing to read the rest from.
async fn first_page(reader: Arc<dyn Reader>, song: Track) -> anyhow::Result<Filled> {
    filled(reader.comments(&song).await?).await
}

/// Reads `pages` on to the next page that holds comments. A page of none reads the one after
/// it, up to `BARREN` of them in a row, after which the listing counts as ended.
async fn filled(mut pages: CommentPages) -> anyhow::Result<Filled> {
    for _ in 0..BARREN {
        match pages.next().await.transpose()? {
            None => return Ok((None, Vec::new())),
            Some(page) if page.items.is_empty() => {}
            Some(page) => return Ok((Some(pages), page.items)),
        }
    }
    log::debug!("comments: {BARREN} pages in a row held nothing, so the listing ends");
    Ok((None, Vec::new()))
}

/// A page of replies to a comment on `song`: the next of `pages`, or else the first of those
/// `from` opens.
async fn replies_page(
    reader: Arc<dyn Reader>,
    song: Track,
    pages: Option<CommentPages>,
    from: Option<String>,
) -> anyhow::Result<Filled> {
    let pages = match (pages, from) {
        (Some(pages), _) => pages,
        (None, Some(from)) => reader.comment_replies(&song, &from).await?,
        (None, None) => anyhow::bail!("no replies to read"),
    };
    filled(pages).await
}

/// What the panel follows: the song a page `chosen`, kept while it is not the one `playing`,
/// and the song whose comments show, which is the chosen one, else the one playing.
fn followed(chosen: Option<Track>, playing: Option<Track>) -> (Option<Track>, Option<Track>) {
    let chosen = chosen.filter(|song| {
        song.id.is_some() && song.id != playing.as_ref().and_then(|playing| playing.id.clone())
    });
    let shown = chosen.clone().or(playing);
    (chosen, shown)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Instant;

    use async_trait::async_trait;
    use music::Page;

    use super::*;

    /// How many requests a stalled service was asked and how many of them were dropped on
    /// their way.
    #[derive(Default)]
    struct Marks {
        asked: AtomicUsize,
        dropped: AtomicUsize,
    }

    /// Notes that the request it travels with was dropped before it was answered.
    struct Dropped(Arc<Marks>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.dropped.fetch_add(1, SeqCst);
        }
    }

    /// A service whose every request stays on its way until it is dropped, apart from the first
    /// page of a listing where `first` answers it at once.
    struct Stalled {
        first: bool,
        marks: Arc<Marks>,
    }

    impl Stalled {
        fn new(first: bool) -> (Arc<Self>, Arc<Marks>) {
            let marks = Arc::new(Marks::default());
            let reader = Arc::new(Self {
                first,
                marks: marks.clone(),
            });
            (reader, marks)
        }
    }

    /// Asks a request that is never answered.
    async fn stall(marks: Arc<Marks>) {
        marks.asked.fetch_add(1, SeqCst);
        let _held = Dropped(marks);
        futures::future::pending::<()>().await;
    }

    /// A lazy listing that answers its first page at once when `first` is set, and stalls on
    /// every page after.
    fn stalled_pages(first: bool, marks: Arc<Marks>) -> CommentPages {
        futures::stream::unfold(0, move |read| {
            let marks = marks.clone();
            async move {
                if read == 0 && first {
                    marks.asked.fetch_add(1, SeqCst);
                    let page = Page {
                        total: None,
                        items: vec![said("a", Some(5), None)],
                    };
                    return Some((Ok(page), 1));
                }
                stall(marks).await;
                None
            }
        })
        .boxed()
    }

    #[async_trait]
    impl Reader for Stalled {
        async fn comments(&self, _track: &Track) -> anyhow::Result<CommentPages> {
            Ok(stalled_pages(self.first, self.marks.clone()))
        }

        async fn timed_comments(&self, _track: &Track) -> anyhow::Result<Option<Vec<Comment>>> {
            stall(self.marks.clone()).await;
            Ok(None)
        }

        async fn comment_replies(
            &self,
            _track: &Track,
            _thread: &str,
        ) -> anyhow::Result<CommentPages> {
            Ok(stalled_pages(false, self.marks.clone()))
        }
    }

    fn song() -> Track {
        Track {
            id: Some(TrackId::Provider("song".into())),
            ..Track::default()
        }
    }

    /// Waits until `done` holds, failing the test when it never does.
    fn until(what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(5), "never {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Starts `work` the way a read does, with nothing to apply it to.
    fn read<T: Send + 'static>(
        io: &Io,
        work: impl Future<Output = T> + Send + 'static,
    ) -> (Read, tokio::task::JoinHandle<T>) {
        let work = io.spawn(work);
        (Read::new(work.abort_handle(), Task::ready(())), work)
    }

    /// Drops `read` while its request is on its way, and checks the request stopped there and
    /// nothing more was asked.
    fn stops_on_drop<T: Send + 'static>(
        io: &Io,
        marks: &Marks,
        asked: usize,
        (read, work): (Read, tokio::task::JoinHandle<T>),
    ) {
        until("asked", || marks.asked.load(SeqCst) == asked);
        assert_eq!(marks.dropped.load(SeqCst), 0);
        drop(read);
        until("dropped", || marks.dropped.load(SeqCst) == 1);
        assert!(io.handle().block_on(work).err().unwrap().is_cancelled());
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(marks.asked.load(SeqCst), asked, "nothing more is asked");
    }

    fn titled(id: &str) -> Track {
        Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, id)),
            name: id.to_owned(),
            ..Track::default()
        }
    }

    #[test]
    fn a_chosen_song_shows_until_it_comes_to_play() {
        let (chosen, shown) = followed(Some(titled("page")), Some(titled("playing")));
        assert_eq!(chosen.map(|song| song.name), Some("page".to_owned()));
        assert_eq!(shown.map(|song| song.name), Some("page".to_owned()));

        // the chosen song starting to play makes it the song playing from then on
        let (chosen, shown) = followed(Some(titled("page")), Some(titled("page")));
        assert!(chosen.is_none());
        assert_eq!(shown.map(|song| song.name), Some("page".to_owned()));

        // nothing chosen follows playback, and nothing playing shows nothing
        let (chosen, shown) = followed(None, Some(titled("playing")));
        assert!(chosen.is_none());
        assert_eq!(shown.map(|song| song.name), Some("playing".to_owned()));
        assert_eq!(followed(None, None), (None, None));
    }

    #[test]
    fn a_chosen_song_shows_with_nothing_playing() {
        let (chosen, shown) = followed(Some(titled("page")), None);
        assert!(chosen.is_some());
        assert_eq!(shown.map(|song| song.name), Some("page".to_owned()));
    }

    #[test]
    fn dropping_a_read_stops_the_first_page_on_its_way() {
        let io = Io::new().unwrap();
        let (reader, marks) = Stalled::new(false);
        let started = read(&io, first_page(reader, song()));
        stops_on_drop(&io, &marks, 1, started);
    }

    #[test]
    fn dropping_a_read_stops_the_pinned_comments_on_their_way() {
        let io = Io::new().unwrap();
        let (reader, marks) = Stalled::new(false);
        let listed = song();
        let started = read(&io, async move { reader.timed_comments(&listed).await });
        stops_on_drop(&io, &marks, 1, started);
    }

    #[test]
    fn dropping_a_read_stops_the_next_page_and_reads_none_ahead() {
        let io = Io::new().unwrap();
        let (reader, marks) = Stalled::new(true);
        let (pages, first) = io
            .handle()
            .block_on(io.spawn(first_page(reader, song())))
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 1);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(marks.asked.load(SeqCst), 1, "no page is read ahead");
        let started = read(&io, filled(pages.unwrap()));
        stops_on_drop(&io, &marks, 2, started);
    }

    #[test]
    fn dropping_a_read_stops_the_replies_on_their_way() {
        let io = Io::new().unwrap();
        let (reader, marks) = Stalled::new(false);
        let started = read(
            &io,
            replies_page(reader, song(), None, Some("thread".into())),
        );
        stops_on_drop(&io, &marks, 1, started);
    }

    #[test]
    fn a_read_started_again_stops_the_one_it_replaces() {
        let io = Io::new().unwrap();
        let (reader, marks) = Stalled::new(false);
        let (first, first_work) = read(&io, first_page(reader.clone(), song()));
        let mut slot = Some(first);
        until("asked", || marks.asked.load(SeqCst) == 1);
        // the panel opens again on the same song before the first read answered
        let (again, again_work) = read(&io, first_page(reader, song()));
        drop(slot.replace(again));
        until("dropped", || marks.dropped.load(SeqCst) == 1);
        assert!(
            io.handle()
                .block_on(first_work)
                .err()
                .unwrap()
                .is_cancelled()
        );
        until("asked again", || marks.asked.load(SeqCst) == 2);
        assert!(!again_work.is_finished(), "the new read carries on");
        drop(slot);
        until("dropped", || marks.dropped.load(SeqCst) == 2);
        assert!(
            io.handle()
                .block_on(again_work)
                .err()
                .unwrap()
                .is_cancelled()
        );
    }

    fn said(id: &str, at: Option<u64>, parent: Option<&str>) -> Comment {
        Comment {
            id: id.to_owned(),
            body: format!("comment {id}"),
            at: at.map(Duration::from_secs),
            parent: parent.map(str::to_owned),
            ..Comment::default()
        }
    }

    #[test]
    fn threads_replies_and_orders_timed_comments_by_moment() {
        let mut listing = Listing::default();
        listing.take(vec![
            said("a", Some(30), None),
            said("b", None, None),
            said("c", Some(10), None),
            said("r", Some(30), Some("a")),
        ]);
        let ids = |comments: &[Comment]| -> Vec<String> {
            comments.iter().map(|comment| comment.id.clone()).collect()
        };
        assert_eq!(ids(&listing.comments), ["a", "b", "c"]);
        assert_eq!(ids(listing.timed()), ["c", "a"]);
        assert_eq!(ids(listing.replies("a")), ["r"]);
        assert!(listing.replies("b").is_empty());
    }

    #[test]
    fn keeps_a_comment_read_twice_once() {
        let mut listing = Listing::default();
        listing.take(vec![said("a", Some(5), None), said("r", None, Some("a"))]);
        listing.take(vec![said("a", Some(5), None), said("r", None, Some("a"))]);
        assert_eq!(listing.comments.len(), 1);
        assert_eq!(listing.timed().len(), 1);
        assert_eq!(listing.replies("a").len(), 1);
    }

    #[test]
    fn a_reply_read_again_from_the_first_page_is_kept_once() {
        let mut thread = Thread::default();
        assert_eq!(thread.take(vec![said("r1", None, Some("a"))]), 1);
        assert_eq!(
            thread.take(vec![
                said("r1", None, Some("a")),
                said("r2", None, Some("a"))
            ]),
            1
        );
        assert_eq!(thread.replies.len(), 2);
    }

    #[test]
    fn a_thread_with_a_way_on_has_more_whatever_count_it_gave() {
        let mut comment = said("a", None, None);
        comment.thread = Some("token".into());
        comment.reply_count = 1;
        let mut thread = Thread {
            open: true,
            asked: true,
            ..Thread::default()
        };
        thread.take(vec![said("r1", None, Some("a"))]);
        assert!(!thread.has_more(&comment), "the service offered no page on");
        thread.pages = Some(scripted(Vec::new(), false, Arc::default()));
        assert!(thread.has_more(&comment), "a page on outweighs the count");
        comment.reply_count = 0;
        assert!(thread.has_more(&comment), "a count left out hides no page");
    }

    #[test]
    fn a_broken_reply_read_can_be_asked_again() {
        let mut comment = said("a", None, None);
        let mut thread = Thread {
            open: true,
            ..Thread::default()
        };
        thread.take(vec![said("r1", None, Some("a"))]);
        assert!(
            !thread.has_more(&comment),
            "replies listed inline have no thread to read"
        );
        comment.thread = Some("token".into());
        assert!(thread.has_more(&comment));
        thread.reading = true;
        assert!(
            !thread.has_more(&comment),
            "nothing is offered while a read is on its way"
        );
        thread.reading = false;
        thread.open = false;
        assert!(!thread.has_more(&comment), "a closed thread offers nothing");
    }

    /// A listing that answers `pages` in turn and then, when `endless`, empty pages for ever,
    /// counting each page it was asked for.
    fn scripted(pages: Vec<Vec<Comment>>, endless: bool, asked: Arc<AtomicUsize>) -> CommentPages {
        let mut pages = pages.into_iter();
        futures::stream::poll_fn(move |_| {
            asked.fetch_add(1, SeqCst);
            let items = match (pages.next(), endless) {
                (Some(items), _) => items,
                (None, true) => Vec::new(),
                (None, false) => return std::task::Poll::Ready(None),
            };
            std::task::Poll::Ready(Some(Ok(Page { total: None, items })))
        })
        .boxed()
    }

    #[test]
    fn empty_pages_with_a_way_on_read_on_to_the_comments() {
        let io = Io::new().unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let pages = scripted(
            vec![Vec::new(), Vec::new(), vec![said("a", None, None)]],
            false,
            asked.clone(),
        );
        let (rest, items) = io.handle().block_on(filled(pages)).unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            rest.is_some(),
            "the listing reads on past the comments found"
        );
        assert_eq!(asked.load(SeqCst), 3);
    }

    #[test]
    fn a_listing_of_nothing_but_empty_pages_ends() {
        let io = Io::new().unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let pages = scripted(Vec::new(), true, asked.clone());
        let (rest, items) = io.handle().block_on(filled(pages)).unwrap();
        assert!(items.is_empty());
        assert!(
            rest.is_none(),
            "an endless run of empty pages ends the listing"
        );
        assert_eq!(asked.load(SeqCst), BARREN);

        // a listing that runs out on an empty page ends there
        let asked = Arc::new(AtomicUsize::new(0));
        let pages = scripted(vec![Vec::new()], false, asked.clone());
        let (rest, items) = io.handle().block_on(filled(pages)).unwrap();
        assert!(items.is_empty() && rest.is_none());
        assert_eq!(asked.load(SeqCst), 2);
    }

    #[test]
    fn a_page_read_again_adds_nothing() {
        let mut listing = Listing::default();
        let page = || vec![said("a", Some(5), None), said("r", None, Some("a"))];
        assert_eq!(listing.take(page()), 2);
        assert_eq!(listing.take(page()), 0);
        assert_eq!(listing.take(vec![said("b", None, None)]), 1);
    }

    #[test]
    fn pinned_comments_stand_in_for_the_timed_ones_read() {
        let mut listing = Listing::default();
        listing.take(vec![said("a", Some(5), None)]);
        listing.pin(vec![said("p2", Some(20), None), said("p1", Some(2), None)]);
        let pinned: Vec<&str> = listing.timed().iter().map(|it| it.id.as_str()).collect();
        assert_eq!(pinned, ["p1", "p2"]);
        // the list itself still shows what the listing read
        assert_eq!(listing.comments.len(), 1);
    }
}
