//! Reads an album or playlist page while the pointer rests on a link to it, so a press opens
//! the page from what was already read.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{App, Context, Entity, Task};
use music::features::{PlaylistAhead, ReadsAhead};
use music::{ItemId, MediaKind};
use tokio::task::AbortHandle;

use crate::catalog::CatalogSource;
use crate::{AppSettings, Io, Library, Musicat, Network, Session, SessionEvent, Shelf};

/// How long the pointer rests on a link before its page is read. A pointer passing over a row of
/// cards on its way somewhere else stays on each for less.
const DWELL: Duration = Duration::from_millis(180);
/// How many pages are read ahead within [`WINDOW`], so sweeping the pointer over a page of links
/// spends a bounded share of the provider's requests.
const BUDGET: usize = 30;
const WINDOW: Duration = Duration::from_secs(60);
/// The most rows a playlist may have and still be read ahead. A playlist whose size the app does
/// not know is not read, since only reading it would tell, and the read itself stops past it.
const ROWS: u32 = 500;
/// How close together two pointer events come within the one pointer move that sends them, which
/// tells a link the pointer only now came to from one it rested on before.
const SAME_MOVE: Duration = Duration::from_millis(10);

/// A page a link opens, as the pointer resting on the link names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Peek {
    Album(ItemId),
    Artist(ItemId),
    /// A playlist and how many rows it says it has, `0` when the link does not know.
    Playlist(ItemId, u32),
}

/// What the pointer rests on: a card, or a link in a line of text, which can sit inside a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    Card,
    Link,
}

/// Reads ahead the page of the link the pointer rests on, one page at a time, only while the
/// listener allows it and only for the kinds of page the provider registered [`ReadsAhead`] for.
/// What it reads goes into the catalog of the sign-in it started under and nowhere else: never
/// to disk, and never into a later sign-in's catalog, which is a catalog of its own.
pub struct Ahead {
    session: Entity<Session>,
    library: Entity<Library>,
    settings: Entity<AppSettings>,
    io: Io,
    /// The card the pointer is over.
    card: Option<Peek>,
    /// The link the pointer is over and when it came to it. It wins over the card it sits in.
    link: Option<(Peek, Instant)>,
    /// The page the pointer rests on, while it waits out the dwell.
    resting: Option<(Peek, Task<()>)>,
    /// The read on its way.
    reading: Option<Reading>,
    /// The page the pointer rested on while another was read, read as soon as that one ends.
    next: Option<Peek>,
    /// When each read within the last [`WINDOW`] started, oldest first.
    spent: VecDeque<Instant>,
}

/// A read ahead on its way: the page, the read itself and the task that hears it end.
struct Reading {
    peek: Peek,
    read: AbortHandle,
    _heard: Task<()>,
}

impl Peek {
    fn id(&self) -> &ItemId {
        match self {
            Peek::Album(id) | Peek::Artist(id) | Peek::Playlist(id, _) => id,
        }
    }

    pub(crate) fn kind(&self) -> MediaKind {
        match self {
            Peek::Album(_) => MediaKind::Album,
            Peek::Artist(_) => MediaKind::Artist,
            Peek::Playlist(..) => MediaKind::Playlist,
        }
    }
}

impl Ahead {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        settings: Entity<AppSettings>,
        cx: &mut Context<Self>,
    ) -> Self {
        // a new sign-in, a sign-out or going offline leaves nothing for a read to be made for
        cx.subscribe(&session, |this, _, event: &SessionEvent, _| {
            if matches!(
                event,
                SessionEvent::SignedIn | SessionEvent::SignedOut | SessionEvent::WentOffline
            ) {
                this.stop();
            }
        })
        .detach();
        cx.observe(&settings, |this, settings, cx| {
            if !settings.read(cx).read_ahead() {
                this.stop();
            }
        })
        .detach();
        // a playlist changed or gone, here or elsewhere, lets go of what was read of it ahead,
        // whether or not any page of it was ever made
        cx.subscribe(&library, |this, _, event, cx| {
            if let Some(id) = crate::detail::edited(event)
                && let Some(catalog) = this.session.read(cx).catalog(Shelf::of(id))
            {
                catalog.forget_ahead(id);
            }
        })
        .detach();
        Self {
            session,
            library,
            settings,
            io: Io::global(cx),
            card: None,
            link: None,
            resting: None,
            reading: None,
            next: None,
            spent: VecDeque::new(),
        }
    }

    /// The app's one reader ahead.
    pub fn global(cx: &App) -> Entity<Self> {
        Musicat::global(cx).ahead.clone()
    }

    /// Tells it the pointer came to a `spot` leading to `peek`'s page, or left it when `resting`
    /// is false. The page is read once the pointer stayed for [`DWELL`].
    pub fn rest(&mut self, peek: Peek, spot: Spot, resting: bool, cx: &mut Context<Self>) {
        if !self.settings.read(cx).read_ahead() {
            self.stop();
            return;
        }
        let now = Instant::now();
        // a link entered in an earlier pointer move than this one is one the pointer has left,
        // though it may have gone without saying so, as a link does when its screen goes
        let left = |link: &Option<(Peek, Instant)>| {
            link.as_ref()
                .is_some_and(|(_, at)| now.duration_since(*at) > SAME_MOVE)
        };
        match (spot, resting) {
            (Spot::Card, true) => {
                if left(&self.link) {
                    self.link = None;
                }
                self.card = Some(peek);
            }
            (Spot::Card, false) if self.card.as_ref() == Some(&peek) => self.card = None,
            (Spot::Card, false) => {}
            (Spot::Link, true) => self.link = Some((peek, now)),
            // a link that leads elsewhere now than when the pointer came to it says it is left
            // with its new page, so any other link it names is let go, unless the pointer only
            // now came to that one on its way from this
            (Spot::Link, false)
                if self.link.as_ref().is_some_and(|(held, _)| *held == peek)
                    || left(&self.link) =>
            {
                self.link = None;
            }
            (Spot::Link, false) => {}
        }
        self.aim(cx);
    }

    /// Lets go of what the pointer was over and of the read waiting on it, for a screen that
    /// went away under the pointer without its links hearing it leave. A read on its way goes
    /// on, since it reads a page that is still there.
    pub fn release(&mut self) {
        self.card = None;
        self.link = None;
        self.resting = None;
        self.next = None;
    }

    /// Waits out the dwell on what the pointer is over, a link before the card around it. Once
    /// the pointer is over nothing, or over another page, the wait and the page queued behind a
    /// slow read are dropped, so only a page the pointer still rests on is ever read.
    fn aim(&mut self, cx: &mut Context<Self>) {
        let over = self
            .link
            .as_ref()
            .map(|(peek, _)| peek.clone())
            .or_else(|| self.card.clone());
        if self.next.is_some() && self.next != over {
            self.next = None;
        }
        let Some(peek) = over else {
            self.resting = None;
            return;
        };
        if self.resting.as_ref().is_some_and(|(at, _)| *at == peek) {
            return;
        }
        let read = self.reading.as_ref().map(|reading| &reading.peek);
        if read == Some(&peek) || self.next.as_ref() == Some(&peek) {
            self.resting = None;
            return;
        }
        let dwelt = cx.spawn({
            let peek = peek.clone();
            async move |this, cx| {
                cx.background_executor().timer(DWELL).await;
                this.update(cx, |this, cx| {
                    this.resting = None;
                    this.read(peek, cx);
                })
                .ok();
            }
        });
        self.resting = Some((peek, dwelt));
    }

    /// The catalog to read `peek` into, with the provider's bounded read for a playlist, or why
    /// it is not read: the listener turned reading ahead off, the network is gone, the provider
    /// does not read the kind ahead, the page is read already, or a playlist is too long or of a
    /// size nobody knows yet.
    fn source(&self, peek: &Peek, cx: &App) -> Result<Source, &'static str> {
        let id = peek.id();
        if !self.settings.read(cx).read_ahead() {
            return Err("turned off");
        }
        if id.is_local() || Network::lost(cx) {
            return Err("a file or no network");
        }
        // a playlist of the connected account is read whole and through its sign-in, which a
        // pointer resting on a link is no reason for
        if id.is_linked() {
            return Err("read through the connected account");
        }
        let session = self.session.read(cx);
        let shelf = Shelf::of(id);
        let allowed = session
            .features_of(shelf)
            .get::<ReadsAhead>()
            .is_some_and(|reads| reads.covers(peek.kind()));
        if !allowed {
            return Err("the provider reads none ahead");
        }
        let catalog = session.catalog(shelf).ok_or("signed out")?;
        match peek {
            Peek::Album(id) if catalog.peek_album(id.as_str()).is_some() => Err("cached"),
            Peek::Playlist(id, _) if catalog.holds_ahead(id) => Err("already read"),
            Peek::Playlist(id, rows) => {
                let reader = session
                    .features_of(shelf)
                    .get::<dyn PlaylistAhead>()
                    .ok_or("the provider reads no playlist within bounds")?;
                let listed = self
                    .library
                    .read(cx)
                    .playlist(id)
                    .map_or(0, |row| row.track_count);
                match (*rows).max(listed) {
                    0 => Err("of unknown size"),
                    rows if rows > ROWS => Err("too many rows"),
                    _ => Ok(Source::Playlist(catalog, reader)),
                }
            }
            Peek::Album(_) | Peek::Artist(_) => Ok(Source::Page(catalog)),
        }
    }

    /// Reads `peek`'s page when [`Self::source`] allows it and the budget for the window is not
    /// spent. While another read runs it waits as the next one, in place of any page that
    /// waited before it.
    fn read(&mut self, peek: Peek, cx: &mut Context<Self>) {
        // the kind of page only: a page's id can carry the names of a private library
        let kind = peek.kind();
        let source = match self.source(&peek, cx) {
            Ok(source) => source,
            Err(reason) => {
                log::debug!("ahead: skip a {kind:?}, {reason}");
                return;
            }
        };
        if self.reading.is_some() {
            self.next = Some(peek);
            return;
        }
        if !self.afford() {
            return;
        }

        let started = Instant::now();
        let read = self.io.spawn({
            let peek = peek.clone();
            async move {
                let read = match (&peek, source) {
                    (Peek::Album(id), Source::Page(catalog)) => {
                        catalog.album(id.as_str()).await.map(|_| true)
                    }
                    (Peek::Playlist(id, _), Source::Playlist(catalog, reader)) => {
                        catalog.read_playlist_ahead(id, &*reader, ROWS).await
                    }
                    _ => Ok(false),
                };
                // an error can name the page too, so only that the read failed is told
                match read {
                    Ok(true) => log::debug!(
                        "ahead: read a {kind:?} in {} ms",
                        started.elapsed().as_millis()
                    ),
                    Ok(false) => log::debug!(
                        "ahead: let a {kind:?} go: it changed while read, outgrew the limit or \
                         needed a fresh sign-in"
                    ),
                    Err(_) => log::debug!("ahead: cannot read a {kind:?}"),
                }
            }
        });
        let abort = read.abort_handle();
        let heard = cx.spawn(async move |this, cx| {
            read.await.ok();
            this.update(cx, |this, cx| this.done(cx)).ok();
        });
        self.reading = Some(Reading {
            peek,
            read: abort,
            _heard: heard,
        });
    }

    /// Takes the end of the read on its way and reads the page that waited.
    fn done(&mut self, cx: &mut Context<Self>) {
        self.reading = None;
        if let Some(next) = self.next.take() {
            self.read(next, cx);
        }
    }

    /// Counts one more read against [`BUDGET`], or says no when the window has spent it.
    fn afford(&mut self) -> bool {
        let afforded = afford(&mut self.spent, Instant::now());
        if !afforded {
            log::debug!("ahead: budget spent, reading nothing ahead for now");
        }
        afforded
    }

    /// Drops the wait, the read on its way and the page that waited.
    fn stop(&mut self) {
        self.card = None;
        self.link = None;
        self.resting = None;
        self.next = None;
        if let Some(reading) = self.reading.take() {
            reading.read.abort();
        }
    }
}

/// Where a read ahead goes: the catalog of the page's sign-in, and for a playlist the provider's
/// bounded read.
enum Source {
    Page(Arc<CatalogSource>),
    Playlist(Arc<CatalogSource>, Arc<dyn PlaylistAhead>),
}

/// Counts a read starting `now` against [`BUDGET`] within the last [`WINDOW`] of `spent`, the
/// start times of earlier reads oldest first, or answers false and counts nothing.
fn afford(spent: &mut VecDeque<Instant>, now: Instant) -> bool {
    while spent
        .front()
        .is_some_and(|at| now.duration_since(*at) >= WINDOW)
    {
        spent.pop_front();
    }
    if spent.len() >= BUDGET {
        return false;
    }
    spent.push_back(now);
    true
}
