//! The comments on the song playing, for the Comments panel of the right sidebar. They load only
//! while the panel is open, a page at a time, and the ones left at a moment of the song are kept
//! in the song's order as well, for the panel to pop up as playback passes them. Replies sit in
//! threads under the comment they answer. Comments are only read: nothing is written, liked or
//! kept, and everything read is let go with the song, the panel's interest or the account.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Entity, Task};
use music::features::{Comments as Reader, GuestCatalog};
use music::{Comment, Pages, Track, TrackId};

use crate::library::Shelf;
use crate::{Io, Playback, Session, SessionEvent, join};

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

/// The replies under one comment.
#[derive(Default)]
struct Thread {
    /// The replies read so far, oldest first.
    replies: Vec<Comment>,
    open: bool,
    /// Whether the service that reads replies apart was asked for these yet.
    asked: bool,
    /// The rest of the replies read apart, when there are more. It is taken while a page is read.
    pages: Option<Pages<Comment>>,
    reading: bool,
    task: Option<Task<()>>,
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
    io: Io,
    /// Whether the panel is open. Comments load only while it is.
    wanted: bool,
    /// The song the comments belong to, as the queue listed it, so the service can tell its
    /// artist apart.
    song: Option<Track>,
    state: CommentsState,
    listing: Listing,
    /// The rest of the listing, when it has more pages. It is taken while a page is read.
    pages: Option<Pages<Comment>>,
    /// Whether a page beyond the first is being read.
    reading: bool,
    task: Option<Task<()>>,
    pinning: Option<Task<()>>,
}

impl Comments {
    pub fn new(
        playback: Entity<Playback>,
        session: Entity<Session>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&playback, |this, _, cx| this.follow(cx))
            .detach();
        // what one account was shown goes with it, and the next account reads afresh
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::SignedOut => {
                this.forget();
                this.song = None;
                this.follow(cx);
                cx.notify();
            }
            SessionEvent::Reconnected | SessionEvent::WentOffline | SessionEvent::LocalChanged => {}
        })
        .detach();
        Self {
            playback,
            session,
            io,
            wanted: false,
            song: None,
            state: CommentsState::Idle,
            listing: Listing::default(),
            pages: None,
            reading: false,
            task: None,
            pinning: None,
        }
    }

    pub fn state(&self) -> &CommentsState {
        &self.state
    }

    /// The song the comments belong to.
    pub fn track(&self) -> Option<&TrackId> {
        self.song.as_ref()?.id.as_ref()
    }

    /// Whether the panel is open and so wants the comments.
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

    /// Whether `comment` has replies its service has not answered yet.
    pub fn thread_has_more(&self, comment: &Comment) -> bool {
        self.listing.threads.get(&comment.id).is_some_and(|thread| {
            thread.pages.is_some() && thread.replies.len() < comment.reply_count
        })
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

    /// Opens or closes the panel's interest. Opening loads the song's comments when they are not
    /// in yet, and closing lets go of everything read.
    pub fn want(&mut self, wanted: bool, cx: &mut Context<Self>) {
        if self.wanted == wanted {
            return;
        }
        self.wanted = wanted;
        if !wanted {
            self.forget();
            cx.notify();
        }
        self.follow(cx);
    }

    /// Reads the next page of the listing, unless one is on its way or none is left.
    pub fn more(&mut self, cx: &mut Context<Self>) {
        if self.reading || self.state != CommentsState::Ready {
            return;
        }
        let Some(mut pages) = self.pages.take() else {
            return;
        };
        self.reading = true;
        let track = self.track().cloned();
        let read = self.io.spawn(async move {
            let page = pages.recv().await;
            (pages, page)
        });
        self.task = Some(cx.spawn(async move |this, cx| {
            let read = read.await;
            this.update(cx, |this, cx| {
                if this.track() != track.as_ref() {
                    return;
                }
                this.reading = false;
                match read {
                    Ok((pages, Some(Ok(page)))) => {
                        this.listing.take(page.items);
                        this.pages = Some(pages);
                    }
                    // the listing broke on a page; what was read stays up
                    Ok((_, Some(Err(error)))) => {
                        log::warn!("comments: cannot read more: {error:#}")
                    }
                    Ok((_, None)) => {}
                    Err(error) => log::warn!("comments: the read stopped: {error}"),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Shows or hides the replies to `comment`. Showing them the first time asks a service that
    /// reads replies apart for them.
    pub fn toggle_thread(&mut self, comment: &Comment, cx: &mut Context<Self>) {
        let thread = self.listing.threads.entry(comment.id.clone()).or_default();
        thread.open = !thread.open;
        let first = thread.open && !thread.asked;
        if let (true, Some(from)) = (first, comment.thread.clone()) {
            thread.asked = true;
            self.read_replies(comment.id.clone(), Some(from), cx);
        }
        cx.notify();
    }

    /// Reads the next page of the replies to `comment`.
    pub fn more_replies(&mut self, comment: &str, cx: &mut Context<Self>) {
        if self.thread_reading(comment) {
            return;
        }
        self.read_replies(comment.to_owned(), None, cx);
    }

    /// Follows the song playing: a new one drops the comments of the last, and the panel being
    /// open loads the new one's.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let playing = self
            .playback
            .read(cx)
            .shown_track(cx)
            .filter(|song| song.id.as_ref().is_some_and(|id| !id.is_station()));
        let id = playing.as_ref().and_then(|song| song.id.clone());
        if id.as_ref() != self.track() {
            self.forget();
            self.song = playing;
            cx.notify();
        }
        if !self.wanted || self.state != CommentsState::Idle {
            return;
        }
        let Some(song) = self.song.clone() else {
            return;
        };
        self.load(song, cx);
    }

    /// Reads the first page of the song's comments, and the ones its service pins along it.
    fn load(&mut self, song: Track, cx: &mut Context<Self>) {
        let reader = song.id.as_ref().and_then(|id| self.reader(id, cx));
        let Some(reader) = reader else {
            self.state = CommentsState::Unsupported;
            cx.notify();
            return;
        };
        self.state = CommentsState::Loading;
        self.pin(&song, reader.clone(), cx);
        let listed = song.clone();
        let read = self.io.spawn(async move {
            let mut pages = reader.comments(&listed).await?;
            let first = pages.recv().await.transpose()?;
            Ok((pages, first))
        });
        let held = song.id;
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(read).await;
            this.update(cx, |this, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                match crate::settled(loaded, cx) {
                    Ok((pages, first)) => {
                        this.state = CommentsState::Ready;
                        if let Some(first) = first {
                            this.listing.take(first.items);
                            this.pages = Some(pages);
                        }
                    }
                    Err(reason) => {
                        log::warn!("comments: cannot load: {reason}");
                        this.state = CommentsState::Failed(reason);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Reads the comments the service pins along `song`, beside the listing, so they pop up as
    /// playback passes them however little of the listing is read.
    fn pin(&mut self, song: &Track, reader: Arc<dyn Reader>, cx: &mut Context<Self>) {
        let listed = song.clone();
        let read = self
            .io
            .spawn(async move { reader.timed_comments(&listed).await });
        let held = song.id.clone();
        self.pinning = Some(cx.spawn(async move |this, cx| {
            let pinned = join(read).await;
            this.update(cx, |this, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                match pinned {
                    Ok(Some(pinned)) => this.listing.pin(pinned),
                    Ok(None) => {}
                    // the timed comments of the listing stand in
                    Err(error) => {
                        log::warn!("comments: cannot read the pinned comments: {error:#}")
                    }
                }
                cx.notify();
            })
            .ok();
        }));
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
        let thread = self.listing.threads.entry(comment.clone()).or_default();
        let pages = thread.pages.take();
        if from.is_none() && pages.is_none() {
            return;
        }
        thread.reading = true;
        let listed = song.clone();
        let read = self.io.spawn(async move {
            let mut pages = match (pages, from) {
                (Some(pages), _) => pages,
                (None, Some(from)) => reader.comment_replies(&listed, &from).await?,
                (None, None) => anyhow::bail!("no replies to read"),
            };
            let page = pages.recv().await.transpose()?;
            Ok((pages, page))
        });
        let held = song.id;
        thread.task = Some(cx.spawn(async move |this, cx| {
            let read = join(read).await;
            this.update(cx, |this, cx| {
                if this.track() != held.as_ref() {
                    return;
                }
                let Some(thread) = this.listing.threads.get_mut(&comment) else {
                    return;
                };
                thread.reading = false;
                match read {
                    Ok((pages, Some(page))) if !page.items.is_empty() => {
                        thread.replies.extend(page.items);
                        thread.pages = Some(pages);
                    }
                    // the replies ended
                    Ok(_) => {}
                    Err(error) => {
                        log::warn!("comments: cannot read replies: {error:#}");
                        // a thread that never opened asks again the next time it opens
                        if thread.replies.is_empty() {
                            thread.asked = false;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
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

    /// Lets go of everything read and every read on its way. Dropping a read's task drops its
    /// listing too, which stops the service's pages.
    fn forget(&mut self) {
        self.state = CommentsState::Idle;
        self.listing = Listing::default();
        self.pages = None;
        self.reading = false;
        self.task = None;
        self.pinning = None;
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
    /// listing shifts while it is read, is kept once.
    fn take(&mut self, page: Vec<Comment>) {
        for comment in page {
            match comment.parent.clone() {
                Some(parent) => {
                    let thread = self.threads.entry(parent).or_default();
                    if thread.replies.iter().all(|held| held.id != comment.id) {
                        thread.replies.push(comment);
                    }
                }
                None if self.comments.iter().any(|held| held.id == comment.id) => {}
                None => {
                    if comment.at.is_some() {
                        self.timed.push(comment.clone());
                    }
                    self.comments.push(comment);
                }
            }
        }
        self.timed
            .sort_by_key(|comment| comment.at.unwrap_or(Duration::ZERO));
    }

    /// Takes the comments the service pins along the song, in the song's order.
    fn pin(&mut self, mut pinned: Vec<Comment>) {
        pinned.sort_by_key(|comment| comment.at.unwrap_or_default());
        self.pinned = Some(pinned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
