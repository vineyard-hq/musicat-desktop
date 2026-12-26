mod deck;

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{App, Context, Entity, Task};
use logic::home::{
    RECENT_LIMIT, blank, composed, editors_shelf, library_mix, played_shelf, pruned, quick_picks,
};
use music::features::{AiMarks, EditorsPicks, Radio, ShelfPicks};
use music::{Album, GenreItem, GenreSection, HomeFeed, MusicApi, SectionLink, Track};
use serde::{Deserialize, Serialize};
use tokio::task::JoinError;

use self::deck::{Deck, Pick, Shelved, continues, marked, sent};
use crate::ai_filter::drop_marked;
use crate::kept_pages::Kept;
use crate::releases::account;
use crate::{
    Halt, History, Io, Library, LibraryPart, LibraryState, Musicat, Network, Releases, Session,
    SessionEvent, SessionState, Shelf, join,
};

/// How long to wait before asking for the feed again after nothing of it arrived, per try;
/// a provider that answers 503 for a moment is usually back by the second one.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How long the stored editors' picks stand in for the provider's own at the start of a run.
const KEEP_EDITORS: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct Home {
    library: Entity<Library>,
    session: Entity<Session>,
    io: Io,
    /// What the provider listed as played lately, as it came.
    recent: Rc<Vec<GenreItem>>,
    /// What follows the recent items: the provider's Quick picks, or a mix of the library when
    /// the provider has none. It holds the rows on the page, the ones waiting for it to go out
    /// of sight and the mix the next run starts from.
    deck: Deck,
    /// `recent` and then the deck's rows, up to `PICKS_LIMIT`, which is what the page draws as
    /// Quick picks.
    quick_picks: Rc<Vec<GenreItem>>,
    /// Mixes picks from the library and the radio of its songs. Dropping it stops the radio
    /// being asked, and nothing of the mix lands after.
    mixing: Option<Task<()>>,
    /// The provider's shelves, as its feed listed them.
    sections: Rc<Vec<GenreSection>>,
    /// The shelves every page opens with, then the rest of `sections`, which is what the page
    /// draws.
    page: Rc<Vec<GenreSection>>,
    history: Entity<History>,
    /// What the history lists as played lately.
    played: Option<GenreSection>,
    releases: Entity<Releases>,
    /// The newest releases last put on the page, to tell when the feed of them lists others.
    released: Rc<Vec<Album>>,
    /// The shelf of editors' picks: the stored one until the provider's page of them answers.
    editors: Option<GenreSection>,
    cache: storage::Cache,
    /// Reads the editors' picks.
    picking: Option<Task<()>>,
    /// Whether the last read of the editors' picks failed, so the next load reads them again.
    unpicked: bool,
    /// Whether a fetch of the feed is on its way, and which connection the last one ended
    /// under.
    gate: Gate,
    /// Why the last fetch brought nothing, kept until a lot lands.
    error: Option<String>,
    /// How many fetches have ended with no feed at all since the last sign-in.
    failures: usize,
    /// Whether the home page is on screen. While it is, a lot may add to the page but never
    /// change what is already drawn, so nothing jumps under the user's eyes.
    visible: bool,
    /// The last lot that would have changed something on screen, kept whole for the moment
    /// the page is out of sight.
    pending: Option<HomeFeed>,
    task: Option<Task<()>>,
    naming: Option<Task<()>>,
    /// Where this account's feed is kept between runs, from the moment a fetch started for it.
    kept: Option<Kept>,
    /// The provider and account whose pages were last in use, signed in, signing back in or
    /// offline, which is what signing out drops even when no fetch ever started for it.
    owner: Owner,
    /// Reads the kept feed while the provider's is on its way.
    restoring: Option<Task<()>>,
    /// Whether the page shows the kept feed. The provider's then lands whole once it has all
    /// come, so a first lot of one shelf never stands in for a page of many.
    restored: bool,
    /// The provider's feed so far, held while the page shows the kept one.
    fresh: Option<HomeFeed>,
    /// The provider and account the kept feed on the page belongs to.
    primed: Option<String>,
    /// Reads the feed kept last while the stored account is not known yet.
    priming: Option<Task<()>>,
    /// The feed this run kept whole and where, so Quick picks mixed from the library are kept
    /// with it.
    whole: Option<(Kept, KeptFeed)>,
    /// What was last written with `whole` for the mix, so the same is not written twice.
    written: Option<Keep>,
    /// Orders the writes of the kept feed, so the one asked for last is the one that stays.
    turns: Turns,
    /// The mix this run last settled on for the account's kept feed, which outlives a reload
    /// of the page.
    settled: Settled,
}

/// What is kept with the feed for the next run's Quick picks.
#[derive(Clone)]
enum Keep {
    /// This mix.
    Mix(Rc<Vec<Pick>>),
    /// None: the picks are the provider's, which its feed keeps, or songs off the shelves,
    /// which the kept shelves bring back, or the library left nothing of the mix kept before.
    Nothing,
    /// Whatever mix was kept before, since this page load has not come to its picks yet: the
    /// one this run last settled on, or else the one on disk.
    AsItWas,
}

impl Keep {
    /// What the next run should find kept with `feed` for its Quick picks, as `deck` has it
    /// now. A feed with picks of the provider's own is kept without a mix.
    fn of(feed: &KeptFeed, deck: &Deck) -> Self {
        match (feed.picks.is_some(), deck.kept()) {
            (true, _) => Self::Nothing,
            (false, Some(mix)) => Self::Mix(mix.clone()),
            (false, None) if deck.undecided() => Self::AsItWas,
            (false, None) => Self::Nothing,
        }
    }

    /// Whether writing `self` again after `written` would change nothing.
    fn same(&self, written: &Self) -> bool {
        match (self, written) {
            (Self::Mix(mix), Self::Mix(written)) => Rc::ptr_eq(mix, written),
            (Self::Nothing, Self::Nothing) | (Self::AsItWas, Self::AsItWas) => true,
            _ => false,
        }
    }
}

/// Which account's pages [`Home`] currently holds, and whether a new session scope belongs to
/// the same owner. Moving off an established owner drops the drawn page, plays, releases and
/// pending lots so the in-view keep rule never carries one account's shelves onto another.
#[derive(Default)]
struct Owner(Option<String>);

/// What [`Home`] must drop when the session reports a new owner state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ownership {
    /// Same owner, or adopting the first owner while nothing is drawn.
    Same,
    /// Moved to another account or lost an established owner while offline: drop the old page,
    /// plays, releases, kept handle and settled mix before priming or loading the new scope.
    Changed,
    /// The session signed out or failed to restore: drop any drawn page, plays and releases, while
    /// keeping the recorded owner until `SessionEvent::SignedOut` forgets its kept pages.
    Ended,
}

impl Owner {
    fn new(scope: Option<String>) -> Self {
        Self(scope)
    }

    fn scope(&self) -> Option<&str> {
        self.0.as_deref()
    }

    fn take(&mut self) -> Option<String> {
        self.0.take()
    }

    /// Reconciles the recorded owner with the session's current `scope` and returns what [`Home`]
    /// must drop. `drawn` is true when shelves are currently held on the page (such as a local
    /// page before adopting a streaming owner).
    fn update(
        &mut self,
        scope: Option<&str>,
        ended: bool,
        authorizing: bool,
        drawn: bool,
    ) -> Ownership {
        if ended {
            return Ownership::Ended;
        }
        let changed = match (self.0.as_deref(), scope) {
            (Some(old), Some(new)) => old != new,
            (Some(_), None) => !authorizing,
            (None, Some(_)) => drawn,
            (None, None) => false,
        };
        match scope {
            Some(scope) if self.0.as_deref() != Some(scope) => self.0 = Some(scope.to_owned()),
            None if changed => self.0 = None,
            _ => {}
        }
        match changed {
            true => Ownership::Changed,
            false => Ownership::Same,
        }
    }
}

/// The mix this run last settled on for one account's kept feed, a mix or none. It outlives
/// the pages being dropped, so a reload that has not come to its picks yet keeps what was
/// settled before it. What is on disk may be older than that: the write that put it there can
/// still be waiting behind the reload's own.
#[derive(Default)]
struct Settled(Option<(String, Option<Rc<Vec<Pick>>>)>);

impl Settled {
    /// Notes that the kept feed of the account `scope` goes with `mix` from now on.
    fn set(&mut self, scope: &str, mix: Option<Rc<Vec<Pick>>>) {
        self.0 = Some((scope.to_owned(), mix));
    }

    /// The mix settled on for the account `scope`, or none at all. `None` when this run
    /// settled nothing for it, so that only what is kept on disk can tell.
    fn of(&self, scope: &str) -> Option<Option<Vec<Pick>>> {
        let (settled, mix) = self.0.as_ref()?;
        (settled == scope).then(|| mix.as_ref().map(|mix| mix.as_ref().clone()))
    }
}

/// Whether the feed leaves a mix of the library free to be made, and which fetch's end counts.
///
/// A run with a provider to ask waits until a fetch of its feed has ended, with a feed or with
/// a failure: the provider's own picks come with the feed, and a session says it is signed in
/// before it tells Home to fetch, so a mix made in between would ask the radio only to be
/// dropped by the fetch and asked for again after it.
///
/// A fetch counts only for the connection it was started under, which the session numbers anew
/// at every sign-in. So the gate is shut from the moment an account signs in until the fetch
/// that sign-in starts has ended, whatever ended before. Dropping the pages or letting go of the
/// account offline cuts the gate, and a fetch stamped before the cut ends without opening it.
#[derive(Default)]
struct Gate {
    /// The connection the fetch that is out was started under.
    feeding: Option<u64>,
    /// The connection the fetch that ended last was started under.
    fed: Option<u64>,
    cuts: u64,
}

impl Gate {
    /// Whether a fetch is on its way.
    fn feeding(&self) -> bool {
        self.feeding.is_some()
    }

    /// Notes that a fetch started under `connection`, and stamps it.
    fn start(&mut self, connection: u64) -> u64 {
        self.feeding = Some(connection);
        self.cuts
    }

    /// Whether the fetch stamped `stamp` is still the one the gate waits for.
    fn current(&self, stamp: u64) -> bool {
        self.feeding() && stamp == self.cuts
    }

    /// Notes that the fetch stamped `stamp` ended, and says whether that counts.
    fn end(&mut self, stamp: u64) -> bool {
        if !self.current(stamp) {
            return false;
        }
        self.fed = self.feeding.take();
        true
    }

    /// Lets go of whatever fetch is out and of the one that ended, for pages that were dropped
    /// or an account that was let go of offline.
    fn cut(&mut self) {
        self.cuts += 1;
        self.feeding = None;
        self.fed = None;
    }

    /// Whether the fetch that is out was started under another connection than the session has
    /// now, so its end would open nothing and the feed has to be asked for again.
    fn outdated(&self, connection: Option<u64>) -> bool {
        self.feeding.is_some_and(|under| Some(under) != connection)
    }

    /// Whether a mix may be made, under the `connection` the session has to ask for a feed.
    /// With none, signed out or offline, there is no feed to wait for.
    fn open(&self, connection: Option<u64>) -> bool {
        !self.feeding() && connection.is_none_or(|connection| self.fed == Some(connection))
    }
}

/// Orders the writes of the kept feed. Each is asked for on the main thread and lands later on
/// another, in any order, so each takes its turn as it is asked for, and one that finds a later
/// turn already written leaves the page as that one wrote it. The turns are never started over:
/// a write asked for before the pages were dropped is turned away by the pages themselves.
#[derive(Default)]
struct Turns {
    asked: u64,
    written: Arc<Mutex<u64>>,
}

impl Turns {
    /// The turn of a write asked for now, after every turn taken before.
    fn next(&mut self) -> Turn {
        self.asked += 1;
        Turn {
            at: self.asked,
            written: self.written.clone(),
        }
    }
}

/// The place of one write among the writes of the kept feed.
struct Turn {
    at: u64,
    written: Arc<Mutex<u64>>,
}

impl Turn {
    /// Runs `write` unless a later turn has written already, and says whether it ran. It holds
    /// the other turns back meanwhile, so call it where blocking is allowed.
    fn take(self, write: impl FnOnce()) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if self.at < *written {
            return false;
        }
        write();
        *written = self.at;
        true
    }
}

/// Home's feed as `cache.sqlite` keeps it between runs.
#[derive(Clone, Serialize, Deserialize)]
struct KeptFeed {
    recent: Vec<GenreItem>,
    picks: Option<Vec<Track>>,
    sections: Vec<GenreSection>,
    /// The mix as builds kept it that mixed the library's songs alone. It is read, so a feed
    /// one of them kept still opens with its Quick picks, and never written.
    #[serde(default, skip_serializing)]
    mixed: Option<Vec<Track>>,
    /// The Quick picks mixed from the library, for a provider with no picks of its own, so the
    /// next run shows them before its library is ready. It has a name of its own because an
    /// older build reads `mixed` as songs, and would draw these rows as songs without a name.
    #[serde(default)]
    mix: Option<Vec<Pick>>,
}

impl KeptFeed {
    /// A feed that came whole as it is kept, with no mix yet. An empty list of the provider's
    /// picks is kept as none, see [`sent`], so the next run does not start from a list that
    /// holds the library's mix back.
    fn of(feed: HomeFeed) -> Self {
        Self {
            recent: feed.listen_again,
            picks: sent(feed.quick_picks),
            sections: feed.sections,
            mixed: None,
            mix: None,
        }
    }

    /// The provider's picks kept with the feed, where there are any. A feed kept with an empty
    /// list has none.
    fn take_picks(&mut self) -> Option<Vec<Track>> {
        sent(self.picks.take())
    }

    /// The mix kept with the feed, whichever build kept it. An older build's is the library's
    /// songs alone.
    fn take_mix(&mut self) -> Option<Vec<Pick>> {
        let songs = self.mixed.take().map(|songs| {
            songs
                .into_iter()
                .map(|song| Pick {
                    item: GenreItem::Track(song),
                    own: true,
                })
                .collect()
        });
        self.mix.take().or(songs)
    }
}

/// The shelf of editors' picks as `cache.sqlite` keeps it.
#[derive(Serialize, Deserialize)]
struct Stored {
    saved: u64,
    shelf: GenreSection,
}

impl Home {
    pub fn new(
        library: Entity<Library>,
        session: Entity<Session>,
        releases: Entity<Releases>,
        history: Entity<History>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            // a feed put up while the account signed back in stays when it is the account's,
            // and the provider's takes its place once it has all come
            SessionEvent::SignedIn => {
                let scope = Kept::home(this.session.read(cx)).map(|kept| kept.scope().to_owned());
                let outcome = this.sync_owner(this.session.read(cx));
                this.played = match outcome {
                    Ownership::Same => played_shelf(this.history.read(cx).tracks()),
                    Ownership::Changed | Ownership::Ended => None,
                };
                match this.restored && this.primed.is_some() && this.primed == scope {
                    true => this.fetch(true, cx),
                    false => this.reload(cx),
                }
            }
            SessionEvent::SignedOut => {
                // what the account kept goes with it, and nothing still on its way lands after
                let kept = this.kept.take().map(|kept| kept.scope().to_owned());
                if let Some(scope) = this.owner.take().or(kept) {
                    let forget = crate::kept_pages::forget(Some(scope));
                    drop(this.io.spawn_blocking(forget));
                }
                this.played = None;
                this.released = Rc::new(Vec::new());
                this.settled = Settled::default();
                this.clear();
                cx.notify();
            }
            SessionEvent::LocalChanged => {
                if this.is_local(cx) {
                    this.reload(cx);
                }
            }
            // The fetch that is out was started under the connection just let go of, so it is
            // dropped and counts for nothing once the account signs in again. A mix still on its
            // way may be asking the radio, so it is made again without it.
            SessionEvent::WentOffline => {
                this.sync_owner(this.session.read(cx));
                this.task = None;
                this.gate.cut();
                this.mixing = None;
                this.prime(cx);
                this.mix(cx);
                cx.notify();
            }
            SessionEvent::Reconnected => {}
        })
        .detach();

        cx.observe(&library, |this, _, cx| this.mix(cx)).detach();
        cx.observe(&releases, |this, releases, cx| {
            let latest = releases.read(cx).latest_for(this.owner.scope());
            if Rc::ptr_eq(&latest, &this.released)
                || (latest.is_empty() && this.released.is_empty())
            {
                return;
            }
            this.released = latest;
            let before = this.page.clone();
            this.compose();
            if this.page != before {
                cx.notify();
            }
        })
        .detach();
        cx.observe(&history, |this, history, cx| {
            let played = played_shelf(history.read(cx).tracks());
            if played == this.played {
                return;
            }
            this.played = played;
            let before = this.page.clone();
            this.compose();
            // A page in view keeps its shelf as songs change, and a notice would close its menus.
            if this.page != before {
                cx.notify();
            }
        })
        .detach();
        // A restore that ends offline sends no event of its own, and Quick picks wait for it.
        // While the stored account signs back in, or carries on offline, the feed it kept goes
        // up; one that fails to sign back in takes it down again. Deferred so a `SignedOut`
        // emitted in the same session update (as on a provider switch) consumes the previous
        // owner before this adopts and primes the next one.
        cx.observe(&session, |_, _, cx| {
            let home = cx.weak_entity();
            cx.defer(move |cx| {
                home.update(cx, |this, cx| {
                    this.sync_owner(this.session.read(cx));
                    this.prime(cx);
                    this.mix(cx);
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();

        let owner = Owner::new(Kept::home(session.read(cx)).map(|kept| kept.scope().to_owned()));
        let played = played_shelf(history.read(cx).tracks());
        let released = releases.read(cx).latest_for(owner.scope());
        let mut home = Self {
            library,
            session,
            io,
            recent: Rc::new(Vec::new()),
            deck: Deck::default(),
            quick_picks: Rc::new(Vec::new()),
            mixing: None,
            sections: Rc::new(Vec::new()),
            page: Rc::new(Vec::new()),
            history,
            played,
            releases,
            released,
            editors: None,
            cache: storage::Cache::standard(),
            picking: None,
            unpicked: false,
            gate: Gate::default(),
            error: None,
            failures: 0,
            visible: false,
            pending: None,
            task: None,
            naming: None,
            kept: None,
            owner,
            restoring: None,
            restored: false,
            fresh: None,
            primed: None,
            priming: None,
            whole: None,
            written: None,
            turns: Turns::default(),
            settled: Settled::default(),
        };
        home.feed(cx);
        home.prime(cx);
        home
    }

    /// The shelves the page draws: what was played lately, the new releases and the editors'
    /// picks, then the provider's other ones.
    pub fn sections(&self) -> Rc<Vec<GenreSection>> {
        self.page.clone()
    }

    pub fn is_feeding(&self) -> bool {
        self.gate.feeding()
    }

    /// Why the page is empty, when the feed failed rather than came back empty. Nothing while
    /// a fetch or a mix of the library is in flight or the page has anything to draw, Quick picks
    /// mixed from the library included, so the failure only shows where there is nothing else.
    pub fn error(&self) -> Option<&str> {
        let filling = self.gate.feeding() || self.mixing.is_some();
        match filling || !self.sections.is_empty() || !self.quick_picks.is_empty() {
            true => None,
            false => self.error.as_deref(),
        }
    }

    /// Asks for the feed again after a failure, with the pauses between tries started over.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.failures = 0;
        self.task = None;
        self.feed(cx);
    }

    fn client(&self, cx: &App) -> Option<Arc<dyn MusicApi>> {
        self.session.read(cx).browsing_client()
    }

    fn shelf(&self, cx: &App) -> Shelf {
        self.session.read(cx).primary_shelf()
    }

    /// The connection a feed is asked for under: the one the session numbers at every sign-in,
    /// or a fixed one for a run on local files, whose every change reloads the page. `None`
    /// while there is no provider to ask.
    fn connection(&self, cx: &App) -> Option<u64> {
        let session = self.session.read(cx);
        match session.primary_shelf() {
            Shelf::Streaming => session.streaming_epoch(),
            Shelf::Local => session.browsing_client().map(|_| 0),
        }
    }

    pub fn is_local(&self, cx: &App) -> bool {
        self.shelf(cx) == Shelf::Local
    }

    /// Drops anything held for a previous owner when the session moves off it, so the in-view keep
    /// rule never carries one account's drawn shelves onto another.
    fn sync_owner(&mut self, session: &Session) -> Ownership {
        let scope = Kept::home(session);
        let ended = matches!(
            session.state(),
            SessionState::Failed(_) | SessionState::SignedOut
        );
        let authorizing = matches!(session.state(), SessionState::Authorizing(_));
        let drawn = !self.page.is_empty()
            || !self.sections.is_empty()
            || !self.recent.is_empty()
            || !self.quick_picks.is_empty();
        let outcome = self
            .owner
            .update(scope.as_ref().map(Kept::scope), ended, authorizing, drawn);
        match outcome {
            Ownership::Same => {}
            Ownership::Changed => {
                self.kept = None;
                self.played = None;
                self.released = Rc::new(Vec::new());
                self.settled = Settled::default();
                self.clear();
            }
            Ownership::Ended => {
                self.played = None;
                self.released = Rc::new(Vec::new());
                if self.primed.is_some() || drawn {
                    self.clear();
                }
            }
        }
        outcome
    }

    fn clear(&mut self) {
        self.task = None;
        self.naming = None;
        self.mixing = None;
        self.picking = None;
        self.unpicked = false;
        self.recent = Rc::new(Vec::new());
        self.deck.clear();
        self.quick_picks = Rc::new(Vec::new());
        self.sections = Rc::new(Vec::new());
        self.page = Rc::new(Vec::new());
        self.editors = None;
        self.gate.cut();
        self.error = None;
        self.failures = 0;
        self.pending = None;
        self.restoring = None;
        self.restored = false;
        self.fresh = None;
        self.primed = None;
        self.priming = None;
        self.whole = None;
        self.written = None;
    }

    /// Drops the feed and asks the provider for it again, showing the loading shelves meanwhile.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.clear();
        self.feed(cx);
        cx.notify();
    }

    /// Fetches the feed again and refreshes the library it mixes Quick picks from. Local folders
    /// are rescanned first, so files added outside Musicat appear too.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let shelf = self.shelf(cx);
        self.library.update(cx, |library, cx| match shelf.local() {
            true => library.reload(shelf, cx),
            false => library.refresh(shelf, cx),
        });
        self.clear();
        self.fetch(false, cx);
        cx.notify();
    }

    /// Fetches the feed unless one is on its way or already on the page, showing the one kept
    /// from an earlier run meanwhile.
    pub fn feed(&mut self, cx: &mut Context<Self>) {
        self.fetch(true, cx);
    }

    /// Fetches the feed. With `restore`, the feed kept for the account goes up first and the
    /// provider's takes its place once it has all come.
    fn fetch(&mut self, restore: bool, cx: &mut Context<Self>) {
        let connection = self.connection(cx);
        // a fetch started before the account signed in again ends for nobody
        if self.gate.outdated(connection) {
            self.task = None;
            self.gate.cut();
        }
        if self.gate.feeding() || (!self.sections.is_empty() && !self.restored) {
            return;
        }
        let (Some(client), Some(connection)) = (self.client(cx), connection) else {
            return;
        };

        let stamp = self.gate.start(connection);
        self.error = None;
        let kept = Kept::home(self.session.read(cx));
        if restore
            && self.recent.is_empty()
            && let Some(kept) = kept.clone()
        {
            self.restore(kept, cx);
        }
        self.kept = kept.clone();
        self.pick(cx);
        let scope = kept.as_ref().map(Kept::scope);
        self.released = self.releases.update(cx, |releases, cx| {
            releases.peek(cx);
            releases.latest_for(scope)
        });
        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let opened = join(io.spawn(async move { client.home_paged().await })).await;
            let mut feed = match opened {
                Ok(feed) => feed,
                Err(error) => {
                    log::warn!("home: cannot load the feed: {error:#}");
                    this.update(cx, |this, cx| {
                        if !this.gate.current(stamp) {
                            return;
                        }
                        this.error = Some(crate::blamed(&error, cx));
                        this.fed(stamp, cx);
                    })
                    .ok();
                    return;
                }
            };

            // Every lot is the whole feed so far, so each one replaces the last on the page.
            let mut whole = None;
            while let Some(lot) = feed.recv().await {
                let landed = this.update(cx, |this, cx| {
                    if !this.gate.current(stamp) {
                        return false;
                    }
                    // a shelf of picks with no song on it is no picks, here and from here on
                    let lot = lot.map(|mut feed| {
                        feed.quick_picks = sent(feed.quick_picks.take());
                        feed
                    });
                    match lot {
                        Ok(feed) if this.restored => {
                            this.error = None;
                            whole = Some(feed.clone());
                            this.fresh = Some(feed);
                        }
                        Ok(feed) => {
                            whole = Some(feed.clone());
                            this.land(feed, cx);
                        }
                        Err(error) => {
                            log::warn!("home: cannot load the feed: {error:#}");
                            this.error = Some(crate::blamed(&error, cx));
                            whole = None;
                        }
                    }
                    cx.notify();
                    true
                });
                // a fetch started under a connection since let go of lands nothing more
                if !matches!(landed, Ok(true)) {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                if !this.gate.current(stamp) {
                    return;
                }
                // Only a feed that came whole is kept, so a later run never starts from part
                // of one.
                if let (Some(feed), Some(kept)) = (whole, kept) {
                    let feed = KeptFeed::of(feed);
                    // a provider that answered with nothing replaces what was kept, so the
                    // next run does not start from a feed the account no longer has
                    match feed.sections.is_empty()
                        && feed.recent.is_empty()
                        && feed.picks.as_ref().is_none_or(Vec::is_empty)
                    {
                        true => {
                            this.whole = None;
                            drop(this.io.spawn_blocking(kept.forget()));
                        }
                        false => {
                            this.whole = Some((kept, feed));
                            this.write();
                        }
                    }
                }
                this.fed(stamp, cx);
            })
            .ok();
        }));
    }

    /// Puts the feed kept for the account on the page, unless the provider's started landing
    /// first or pages were dropped since it was asked for.
    fn restore(&mut self, kept: Kept, cx: &mut Context<Self>) {
        let io = self.io.clone();
        self.restoring = Some(cx.spawn(async move |this, cx| {
            let read = {
                let kept = kept.clone();
                io.spawn_blocking(move || kept.read::<KeptFeed>()).await
            };
            let Ok(Some((_, feed))) = read else {
                return;
            };
            this.update(cx, |this, cx| {
                // a fetch that already failed leaves the kept feed to stand in for it
                let landed = !this.sections.is_empty() || !this.recent.is_empty();
                let given_up = !this.gate.feeding() && this.error.is_none();
                if given_up || landed || !kept.current() {
                    return;
                }
                this.show_kept(feed, kept.scope().to_owned());
                if !this.gate.feeding() {
                    this.error = None;
                    this.failures = 0;
                }
                this.mix(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts up the feed kept for the stored account while it signs back in or carries on
    /// offline. A provider that cannot tell which account is stored puts up none.
    fn prime(&mut self, cx: &mut Context<Self>) {
        let landed = !self.sections.is_empty() || !self.recent.is_empty();
        if landed || self.priming.is_some() || self.gate.feeding() {
            return;
        }
        let Some(kept) = Kept::stored_home(self.session.read(cx)) else {
            return;
        };
        let io = self.io.clone();
        self.priming = Some(cx.spawn(async move |this, cx| {
            let read = io
                .spawn_blocking({
                    let kept = kept.clone();
                    move || kept.read::<KeptFeed>()
                })
                .await;
            let Ok(Some((_, feed))) = read else {
                return;
            };
            this.update(cx, |this, cx| {
                let landed = !this.sections.is_empty() || !this.recent.is_empty();
                if this.gate.feeding() || landed || !kept.current() {
                    return;
                }
                // still the stored account, still not signed in
                let now = Kept::stored_home(this.session.read(cx));
                if now.as_ref().map(Kept::scope) != Some(kept.scope()) {
                    return;
                }
                this.show_kept(feed, kept.scope().to_owned());
                this.mix(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts a kept feed on the page as it was, marking it kept, so the provider's lands whole
    /// in its place.
    fn show_kept(&mut self, mut feed: KeptFeed, scope: String) {
        self.restored = true;
        self.primed = Some(scope);
        let (picks, mix) = (feed.take_picks(), feed.take_mix());
        let mut recent = feed.recent;
        recent.truncate(RECENT_LIMIT);
        self.recent = Rc::new(recent);
        self.deck.restore(picks, mix);
        self.merge();
        self.sections = Rc::new(pruned(&feed.sections));
        self.compose();
    }

    /// Puts a lot on the page. With the page in view only what is missing lands: a shelf
    /// already drawn keeps its rows even when the lot has other ones for it, Quick picks may
    /// only grow at their end, and the lot is kept whole to land once the page is out of
    /// sight. Out of sight, the lot lands as it is.
    fn land(&mut self, feed: HomeFeed, cx: &mut Context<Self>) {
        self.error = None;
        Network::reached(cx);
        // picks of the provider's own, landing now or waiting for the page to go out of sight,
        // leave a mix nothing to do, so one on its way is not let run to be thrown away
        if self.deck.promise(feed.quick_picks.as_deref()) {
            self.mixing = None;
        }
        if !self.visible {
            self.pending = None;
            self.take(feed, cx);
            return;
        }

        let mut held = false;
        let mut sections = pruned(&feed.sections);
        for section in &mut sections {
            let shown = self
                .sections
                .iter()
                .find(|shown| shown.title == section.title);
            if let Some(shown) = shown.filter(|shown| shown.items != section.items) {
                *section = shown.clone();
                held = true;
            }
        }
        let grown = feed.listen_again.starts_with(&self.recent);
        let listen_again = match grown {
            true => feed.listen_again.clone(),
            false => self.recent.as_ref().clone(),
        };
        let quick_picks = feed
            .quick_picks
            .clone()
            .filter(|picks| continues(picks, self.deck.shown()));
        held |= !grown || (feed.quick_picks.is_some() && quick_picks.is_none());

        self.pending = held.then_some(feed);
        self.take(
            HomeFeed {
                listen_again,
                quick_picks,
                sections,
            },
            cx,
        );
    }

    /// Puts a lot on the page as it is.
    fn take(&mut self, feed: HomeFeed, cx: &mut Context<Self>) {
        let mut recent = feed.listen_again;
        recent.truncate(RECENT_LIMIT);
        self.recent = Rc::new(recent);
        if let Some(quick_picks) = sent(feed.quick_picks) {
            // the provider's picks are not a kept mix to check against the library, and no mix
            // of the library takes their place
            self.deck.provide(quick_picks);
            self.mixing = None;
        }
        self.sections = Rc::new(pruned(&feed.sections));
        self.refresh_shelf_picks();
        self.merge();
        self.compose();
        self.name_playlists(feed.sections, cx);
    }

    /// Replace temporary picks only after the new shelves are accepted and out of view.
    fn refresh_shelf_picks(&mut self) {
        let sections = &self.sections;
        self.deck.reshelve(|| shelf_tracks(sections));
    }

    /// Reads the editors' picks for a shelf of them, where the provider has such a page: the
    /// ones stored by an earlier run at once, then the provider's, which take their place and
    /// are stored for the next run.
    fn pick(&mut self, cx: &mut Context<Self>) {
        if self.picking.is_some() && !self.unpicked {
            return;
        }
        let session = self.session.read(cx);
        if session.local_only() {
            return;
        }
        let picks = session
            .features_of(Shelf::Streaming)
            .get::<dyn EditorsPicks>();
        let (Some(picks), Some(slug), Some(account)) =
            (picks, session.provider_slug(), account(session))
        else {
            return;
        };
        let key = editors_key(slug, &account);
        self.unpicked = false;

        let io = self.io.clone();
        let cache = self.cache.clone();
        self.picking = Some(cx.spawn(async move |this, cx| {
            let stored = {
                let cache = cache.clone();
                let key = key.clone();
                io.spawn_blocking(move || remembered(&cache, &key)).await
            };
            if let Ok(Some(shelf)) = stored {
                let kept = this.update(cx, |this, cx| {
                    this.editors = Some(shelf);
                    let before = this.page.clone();
                    this.compose();
                    if this.page != before {
                        cx.notify();
                    }
                });
                if kept.is_err() {
                    return;
                }
            }

            let read = join(io.spawn(async move { picks.editors_picks().await })).await;
            let shelf = match read {
                Ok(detail) => editors_shelf(detail),
                Err(error) => {
                    log::warn!("home: cannot load the editors' picks: {error:#}");
                    this.update(cx, |this, _| this.unpicked = true).ok();
                    return;
                }
            };
            if let Some(shelf) = shelf.clone() {
                io.spawn_blocking(move || remember(&cache, &key, shelf))
                    .await
                    .ok();
            }
            this.update(cx, |this, cx| {
                this.editors = shelf;
                let before = this.page.clone();
                this.compose();
                if this.page != before {
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Rebuilds what the page draws: what was played lately, the new releases and the editors'
    /// picks, then the provider's shelves of anything else. With the page in view a shelf already
    /// drawn stays where it is with the cards it has, and one that only arrives now goes to the
    /// end, so nothing moves under the listener's eyes, and one whose cards are gone stays as it
    /// was drawn. Out of sight each goes to its place at the top. While the feed is still on its
    /// way and has brought no shelf yet, the added ones wait for it rather than be pushed aside
    /// when it lands.
    fn compose(&mut self) {
        if self.sections.is_empty() && (self.gate.feeding() || self.recent.is_empty()) {
            self.page = Rc::new(Vec::new());
            return;
        }
        let drawn = (self.visible && !self.page.is_empty()).then(|| self.page.as_slice());
        self.page = Rc::new(composed(
            &self.sections,
            self.played.as_ref(),
            &self.released,
            self.editors.as_ref(),
            drawn,
        ));
    }

    /// Rebuilds what the page draws as Quick picks: the recent items, then the picks that are
    /// not among them already, up to `PICKS_LIMIT`.
    fn merge(&mut self) {
        let picks = self.deck.shown().iter().map(|pick| &pick.item);
        self.quick_picks = Rc::new(quick_picks(&self.recent, picks));
    }

    /// Tells the feed whether the home page is on screen. Leaving it lands whatever was held
    /// back while it was, so the page comes back changed rather than changing in view.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        // out of sight, the deck puts up what it held back from the rows in view
        self.deck.set_visible(visible);
        if visible {
            return;
        }
        match self.pending.take() {
            Some(pending) => self.take(pending, cx),
            None => {
                self.refresh_shelf_picks();
                self.merge();
                self.compose();
            }
        }
        self.mix(cx);
        cx.notify();
    }

    /// The end of a fetch. One that failed and brought nothing is tried again after a `RETRIES`
    /// pause, since a provider's home is the kind of call that fails for a moment and then works.
    /// One that answered with an empty feed is left alone: asking again brings the same nothing.
    fn fed(&mut self, stamp: u64, cx: &mut Context<Self>) {
        if !self.gate.end(stamp) {
            return;
        }
        // The kept feed stands until the provider's has all come, and stays when it failed.
        if self.restored
            && let Some(fresh) = self.fresh.take()
            && self.error.is_none()
        {
            self.restored = false;
            self.land(fresh, cx);
        }
        if self.restored {
            self.error = None;
        }
        self.compose();
        self.mix(cx);
        if self.sections.is_empty() && self.recent.is_empty() && self.error.is_some() {
            if let Some(&after) = RETRIES.get(self.failures) {
                self.failures += 1;
                self.task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(after).await;
                    this.update(cx, |this, cx| this.feed(cx)).ok();
                }));
            }
        } else {
            self.failures = 0;
        }
        // A feed with no shelf of new releases of its own gets one from the followed artists'
        // feed, which is then read again once it is half a day old.
        let arrived = !self.sections.is_empty() || !self.recent.is_empty();
        let lacking = arrived
            && !self
                .sections
                .iter()
                .any(|section| section.more == Some(SectionLink::Releases));
        if lacking {
            self.releases
                .update(cx, |releases, cx| releases.freshen(cx));
        }
        cx.notify();
    }

    fn name_playlists(&mut self, sections: Vec<GenreSection>, cx: &mut Context<Self>) {
        if !sections
            .iter()
            .any(|section| section.items.iter().any(blank))
        {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };

        let io = self.io.clone();
        self.naming = Some(cx.spawn(async move |this, cx| {
            let named = io
                .spawn(async move { client.name_home_playlists(sections).await })
                .await;
            let Ok(named) = named else {
                return;
            };

            this.update(cx, |this, cx| {
                this.sections = Rc::new(named);
                this.compose();
                cx.notify();
            })
            .ok();
        }));
    }

    /// What the page draws as Quick picks: what the provider listed as played lately, mixed,
    /// tracks beside albums, playlists and artists in the provider's own order, and after
    /// them the provider's picks, up to `PICKS_LIMIT` rows in all.
    pub fn quick_picks(&self) -> Rc<Vec<GenreItem>> {
        self.quick_picks.clone()
    }

    /// Whether Quick picks are still on their way: the account is still being restored with no
    /// kept picks to show meanwhile, the feed is in flight and nothing of it has landed yet, the
    /// library the picks would otherwise be mixed from is still arriving, or the mix itself is.
    pub fn is_loading(&self, cx: &App) -> bool {
        let shelf = self.shelf(cx);
        let waiting = self.quick_picks.is_empty();
        let library = self.library.read(cx);
        (self.session.read(cx).is_pending() && waiting)
            || (self.gate.feeding() && waiting)
            || library.loading(shelf, LibraryPart::Tracks)
            || (waiting && (self.mixing.is_some() || library.filling(shelf)))
    }

    /// Mixes picks from the library, but only in place of a provider's that never came: not
    /// while the account is still being restored, not before the feed of a provider has come or
    /// failed (see [`Gate`]), and never over picks the provider sent or a mix this run already
    /// made. The mix is made once, off this thread, since it asks the radio of a few of the
    /// library's songs for songs like them, so the songs and albums of the library have to be in
    /// first: the last run's while this run's are read behind them, never a first sync that is
    /// still arriving page by page. A signed-out run has no feed, so it mixes as soon as the
    /// library is ready.
    ///
    /// A mix kept from an earlier run stands until this run has listed the library. Then it is
    /// checked against it, and this run's mix takes its place. What the [`Deck`] keeps for the
    /// next run follows at once and is written here. What it shows follows only once the page is
    /// out of sight, or where no picks were.
    fn mix(&mut self, cx: &mut Context<Self>) {
        if !self.gate.open(self.connection(cx)) || self.session.read(cx).is_pending() {
            return;
        }
        let shelf = self.shelf(cx);
        let shelf_picks = self.session.read(cx).features_of(shelf).has::<ShelfPicks>();
        let before = self.deck.shown().clone();
        let rows = {
            let library = self.library.read(cx);
            if !library.owns(shelf, self.owner.scope()) {
                return;
            }
            let LibraryState::Ready(ready) = library.state(shelf) else {
                return;
            };
            let shelved = Shelved {
                songs: ready.tracks.as_slice(),
                albums: ready.albums.as_slice(),
                songs_listed: library.listed(shelf, LibraryPart::Tracks),
                albums_listed: library.listed(shelf, LibraryPart::Albums),
                albums_awaited: library.loading(shelf, LibraryPart::Albums),
                // rows shared while pages still land are copied whole by every page
                whole: !library.filling(shelf),
            };
            self.deck.check(&shelved);
            let sections = &self.sections;
            let shelves = || match shelf_picks {
                true => shelf_tracks(sections),
                false => Vec::new(),
            };
            self.deck
                .plan(&shelved, self.mixing.is_some(), shelves)
                .then(|| (ready.tracks.share(), ready.albums.share()))
        };
        if !Rc::ptr_eq(&before, self.deck.shown()) {
            self.merge();
            cx.notify();
        }
        self.keep();
        let Some((songs, albums)) = rows else {
            return;
        };

        let features = self.session.read(cx).features_of(shelf);
        let radio = match Network::lost(cx) {
            true => None,
            false => features.get::<dyn Radio>(),
        };
        let settings = Musicat::global(cx).settings.read(cx);
        let include_videos = settings.include_music_videos();
        let marks = settings
            .skip_ai_music()
            .then(|| features.get::<dyn AiMarks>())
            .flatten();
        let work = self.io.spawn(async move {
            // the same sift a station's songs go through before they reach the queue
            let sift = move |mut tracks: Vec<Track>| {
                let marks = marks.clone();
                async move {
                    drop_marked(marks, &mut tracks).await;
                    tracks
                }
            };
            let mix = library_mix(&songs, &albums, radio.as_deref(), include_videos, sift).await;
            marked(mix, &songs, &albums)
        });
        let halt = Halt::of(&work);
        self.mixing = Some(cx.spawn(async move |this, cx| {
            let _halt = halt;
            let mix = work.await;
            this.update(cx, |this, cx| this.mixed(mix, cx)).ok();
        }));
        cx.notify();
    }

    /// Hands the deck the mix `mixing` made, and keeps it for the next run whether or not it
    /// could go on the page yet.
    fn mixed(&mut self, mix: Result<Vec<Pick>, JoinError>, cx: &mut Context<Self>) {
        self.mixing = None;
        cx.notify();
        let mix = match mix {
            Ok(mix) => mix,
            Err(error) => {
                log::warn!("home: cannot mix the library: {error}");
                return;
            }
        };
        if mix.is_empty() {
            log::warn!("home: a library with something to mix gave an empty mix");
        }
        let before = self.deck.shown().clone();
        self.deck.mixed(mix);
        if !Rc::ptr_eq(&before, self.deck.shown()) {
            self.merge();
        }
        self.keep();
    }

    /// Keeps what the deck has for the next run with the feed this run kept whole, as soon as
    /// it is known and whatever the page is doing, unless it is what was written already.
    fn keep(&mut self) {
        let Some((_, feed)) = self.whole.as_ref() else {
            return;
        };
        let keeping = Keep::of(feed, &self.deck);
        if !self
            .written
            .as_ref()
            .is_some_and(|written| keeping.same(written))
        {
            self.write();
        }
    }

    /// Writes the feed this run kept whole with what the deck has for the next run's Quick
    /// picks. Each write takes its turn, so the one asked for last is the one that stays.
    fn write(&mut self) {
        let Some((kept, feed)) = self.whole.as_ref() else {
            return;
        };
        let keeping = Keep::of(feed, &self.deck);
        let (kept, mut feed) = (kept.clone(), feed.clone());
        self.written = Some(keeping.clone());
        let turn = self.turns.next();
        // the mix to write, or `None` to carry over the one on disk, which is read only where
        // this run settled nothing: a write of what it settled may still be waiting its turn
        let settled = match keeping {
            Keep::Mix(mix) => {
                self.settled.set(kept.scope(), Some(mix.clone()));
                Some(Some(mix.as_ref().clone()))
            }
            Keep::Nothing => {
                self.settled.set(kept.scope(), None);
                Some(None)
            }
            Keep::AsItWas => self.settled.of(kept.scope()),
        };
        let write = move || {
            feed.mix = settled.unwrap_or_else(|| {
                kept.read::<KeptFeed>()
                    .and_then(|(_, mut before)| before.take_mix())
            });
            kept.keep(&feed);
        };
        drop(self.io.spawn_blocking(move || turn.take(write)));
    }
}

/// The playable songs on the shelves, in the order the page shows them, each once.
fn shelf_tracks(sections: &[GenreSection]) -> Vec<Track> {
    let mut seen = HashSet::new();
    sections
        .iter()
        .flat_map(|section| &section.items)
        .filter_map(|item| match item {
            GenreItem::Track(track) => Some(track),
            _ => None,
        })
        .filter(|track| track.playable && track.id.as_ref().is_some_and(|id| seen.insert(id)))
        .cloned()
        .collect()
}

/// The shelf of editors' picks stored under `key` within `KEEP_EDITORS`. This blocks on
/// sqlite.
fn remembered(cache: &storage::Cache, key: &str) -> Option<GenreSection> {
    let stored = cache.read(key, |text| serde_json::from_str::<Stored>(text).ok());
    match stored {
        Ok(stored) => stored
            .flatten()
            .filter(|stored| now().saturating_sub(stored.saved) < KEEP_EDITORS.as_secs())
            .map(|stored| stored.shelf),
        Err(error) => {
            log::warn!("home: {error:#}");
            None
        }
    }
}

/// Stores the shelf of editors' picks under `key`, replacing the one kept before. This blocks
/// on sqlite.
fn remember(cache: &storage::Cache, key: &str, shelf: GenreSection) {
    let saved = now();
    let written = serde_json::to_string(&Stored { saved, shelf })
        .map_err(anyhow::Error::from)
        .and_then(|value| cache.write(key, &value, saved as i64));
    if let Err(error) = written {
        log::warn!("home: cannot store the editors' picks: {error:#}");
    }
}

/// Where the editors' picks of one account are kept. A provider picks them by the account's
/// country, so another account on the same provider never reads them.
fn editors_key(slug: &str, account: &str) -> String {
    format!("home-editors-v2/{slug}/{account}")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{Album, GenreItem, GenreSection, ItemId, Track, TrackId};
    use serde::{Deserialize, Serialize};

    use std::rc::Rc;

    use music::HomeFeed;

    use super::deck::{Deck, Shelved};
    use super::{Gate, Keep, KeptFeed, Owner, Ownership, Pick, Settled, Turns, shelf_tracks};

    fn track(index: usize, playable: bool) -> Track {
        Track {
            id: Some(TrackId::from(format!("track-{index}"))),
            name: format!("Track {index}"),
            playable,
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    fn album(index: usize) -> Album {
        Album {
            id: ItemId::provider(format!("album-{index}")),
            name: format!("Album {index}"),
            ..Album::default()
        }
    }

    fn shelf(items: Vec<GenreItem>) -> GenreSection {
        GenreSection {
            title: "Shelf".to_owned(),
            items,
            more: None,
        }
    }

    /// The feed as the build before this one kept it, with a mix of the library's songs alone.
    #[derive(Serialize, Deserialize)]
    struct Before {
        recent: Vec<GenreItem>,
        picks: Option<Vec<Track>>,
        sections: Vec<GenreSection>,
        #[serde(default)]
        mixed: Option<Vec<Track>>,
    }

    #[test]
    fn a_feed_kept_before_mixes_held_albums_still_reads() {
        let before = Before {
            recent: vec![GenreItem::Album(album(9))],
            picks: None,
            sections: vec![shelf(vec![GenreItem::Track(track(7, true))])],
            mixed: Some(vec![track(1, true), track(2, true)]),
        };
        let text = serde_json::to_string(&before).unwrap();

        let mut feed: KeptFeed = serde_json::from_str(&text).unwrap();
        assert_eq!(feed.recent, before.recent);
        assert_eq!(feed.sections, before.sections);
        assert!(feed.picks.is_none());
        let mix = feed.take_mix().unwrap();
        let songs: Vec<Track> = mix
            .iter()
            .filter_map(|pick| match &pick.item {
                GenreItem::Track(track) => Some(track.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(songs, [track(1, true), track(2, true)]);
        assert!(
            mix.iter().all(|pick| pick.own),
            "every row of an older mix is the library's, so each is checked against it"
        );
    }

    #[test]
    fn a_kept_mix_of_songs_and_albums_comes_back_as_it_was_kept() {
        let mix = vec![
            Pick {
                item: GenreItem::Track(track(1, true)),
                own: true,
            },
            Pick {
                item: GenreItem::Album(album(2)),
                own: true,
            },
            Pick::beyond(track(3, true)),
            Pick {
                item: GenreItem::Album(album(4)),
                own: false,
            },
        ];
        let feed = KeptFeed {
            recent: vec![GenreItem::Track(track(8, true))],
            picks: None,
            sections: vec![shelf(vec![GenreItem::Album(album(5))])],
            // a mix of the older shape is carried in memory until the feed is kept again
            mixed: Some(vec![track(6, true)]),
            mix: Some(mix.clone()),
        };
        let text = serde_json::to_string(&feed).unwrap();

        let mut read: KeptFeed = serde_json::from_str(&text).unwrap();
        assert!(read.mixed.is_none(), "the older shape is never written");
        assert_eq!(read.take_mix(), Some(mix));

        // the build before this one finds no mix it could misread, and keeps the feed
        let before: Before = serde_json::from_str(&text).unwrap();
        assert!(before.mixed.is_none());
        assert_eq!(before.recent, feed.recent);
        assert_eq!(before.sections, feed.sections);
    }

    #[test]
    fn an_empty_list_of_provider_picks_is_kept_and_read_as_none() {
        let feed = |quick_picks| HomeFeed {
            listen_again: vec![GenreItem::Album(album(9))],
            quick_picks,
            sections: vec![shelf(vec![GenreItem::Track(track(7, true))])],
        };

        // the provider named the shelf and put no song on it
        let kept = KeptFeed::of(feed(Some(Vec::new())));
        assert!(kept.picks.is_none());
        assert_eq!(kept.recent.len(), 1);
        assert_eq!(kept.sections.len(), 1);
        let text = serde_json::to_string(&kept).unwrap();
        let mut read: KeptFeed = serde_json::from_str(&text).unwrap();
        assert!(read.take_picks().is_none());

        // picks that are there are kept as they came
        let mut kept = KeptFeed::of(feed(Some(vec![track(1, true)])));
        assert_eq!(kept.take_picks(), Some(vec![track(1, true)]));

        // a feed an earlier build kept with an empty list reads as none, and its mix goes up
        let before = Before {
            recent: Vec::new(),
            picks: Some(Vec::new()),
            sections: Vec::new(),
            mixed: Some(vec![track(2, true)]),
        };
        let text = serde_json::to_string(&before).unwrap();
        let mut read: KeptFeed = serde_json::from_str(&text).unwrap();
        assert!(read.take_picks().is_none());
        assert_eq!(read.take_mix().map(|mix| mix.len()), Some(1));
    }

    #[test]
    fn a_refresh_over_an_emptied_library_writes_no_mix_instead_of_the_one_kept_before() {
        let feed = KeptFeed::of(HomeFeed {
            listen_again: Vec::new(),
            quick_picks: None,
            sections: vec![shelf(vec![GenreItem::Album(album(5))])],
        });
        let library = |listed| Shelved {
            songs: &[],
            albums: &[],
            songs_listed: listed,
            albums_listed: listed,
            albums_awaited: !listed,
            whole: true,
        };
        let none = Vec::new;

        // the page was refreshed: the deck starts over with nothing to check
        let mut deck = Deck::default();
        deck.clear();
        assert!(matches!(Keep::of(&feed, &deck), Keep::AsItWas));
        // while the library is still on its way, the mix kept before stays
        assert!(!deck.plan(&library(false), false, none));
        assert!(matches!(Keep::of(&feed, &deck), Keep::AsItWas));
        // listed whole and empty: no mix is written, and none is carried on by a later reload
        assert!(!deck.plan(&library(true), false, none));
        assert!(matches!(Keep::of(&feed, &deck), Keep::Nothing));

        let mut settled = Settled::default();
        settled.set(
            "youtube/ada",
            Some(Rc::new(vec![Pick::beyond(track(1, true))])),
        );
        settled.set("youtube/ada", None);
        assert_eq!(settled.of("youtube/ada"), Some(None));

        // a feed with picks of the provider's own never goes with a mix
        let mut provided = feed;
        provided.picks = Some(vec![track(1, true)]);
        assert!(matches!(
            Keep::of(&provided, &Deck::default()),
            Keep::Nothing
        ));
    }

    #[test]
    fn a_reload_carries_the_mix_this_run_settled_on_and_not_an_older_one_on_disk() {
        let mut settled = Settled::default();
        // nothing settled yet: only the disk can tell what was kept
        assert_eq!(settled.of("youtube/ada"), None);

        let checked = Rc::new(vec![Pick::beyond(track(1, true))]);
        settled.set("youtube/ada", Some(checked.clone()));
        assert_eq!(settled.of("youtube/ada"), Some(Some((*checked).clone())));

        // no mix at all is settled too, and is carried as none rather than read from disk
        settled.set("youtube/ada", None);
        assert_eq!(settled.of("youtube/ada"), Some(None));

        // another account never gets it
        assert_eq!(settled.of("youtube/grace"), None);
        settled.set("youtube/grace", Some(checked));
        assert_eq!(settled.of("youtube/ada"), None);
    }

    #[test]
    fn a_run_with_a_provider_mixes_only_after_its_feed_came_or_failed() {
        let mut gate = Gate::default();
        // signed out or offline there is no feed to wait for
        assert!(gate.open(None));
        // signed in, the session has said so, and Home has not been told to fetch yet
        assert!(!gate.open(Some(1)));

        let fetch = gate.start(1);
        assert!(gate.feeding());
        assert!(!gate.open(Some(1)), "the fetch is on its way");
        assert!(!gate.open(None));
        assert!(gate.end(fetch), "it ended, with a feed or with a failure");
        assert!(gate.open(Some(1)));

        // one asked for again after a failure holds the next mix back until it ends too
        let again = gate.start(1);
        assert!(!gate.open(Some(1)));
        assert!(gate.end(again));
        assert!(gate.open(Some(1)));
    }

    #[test]
    fn a_fetch_cut_off_by_going_offline_opens_nothing_when_it_ends() {
        let mut gate = Gate::default();
        let before = gate.start(1);

        // offline mode goes on while the fetch is out, and off again
        gate.cut();
        assert!(gate.open(None), "offline, a mix needs no feed");

        // the old fetch ends while the account signs back in: it opens nothing
        assert!(!gate.current(before));
        assert!(!gate.end(before));
        assert!(
            !gate.open(Some(2)),
            "the sign-in's own fetch is still to come"
        );

        let after = gate.start(2);
        assert!(!gate.end(before), "nor does it end the fetch that follows");
        assert!(!gate.open(Some(2)));
        assert!(gate.end(after));
        assert!(gate.open(Some(2)));

        // dropping the pages forgets the fetch that ended, too
        gate.cut();
        assert!(!gate.open(Some(2)));
        assert!(!gate.end(after));
    }

    #[test]
    fn a_fetch_counts_only_for_the_connection_it_was_started_under() {
        let mut gate = Gate::default();
        let fetch = gate.start(1);
        assert!(gate.end(fetch));
        assert!(gate.open(Some(1)));

        // the account signs in again without the pages being dropped: the session says so
        // before it tells Home to fetch, and what ended under the old connection opens nothing
        assert!(!gate.open(Some(2)));
        assert!(!gate.outdated(Some(2)), "no fetch is out to ask again for");
        let fetch = gate.start(2);
        assert!(gate.end(fetch));
        assert!(gate.open(Some(2)));

        // a fetch still out when the connection changes is asked for again
        let old = gate.start(2);
        assert!(!gate.outdated(Some(2)));
        assert!(gate.outdated(Some(3)));
        assert!(gate.outdated(None));
        gate.cut();
        let new = gate.start(3);
        assert!(!gate.end(old));
        assert!(gate.end(new));
        assert!(gate.open(Some(3)));
    }

    #[test]
    fn the_write_asked_for_last_is_the_one_that_stays() {
        let mut turns = Turns::default();
        let mut page = Vec::new();

        // in the order they were asked for, each write lands
        let (first, second) = (turns.next(), turns.next());
        assert!(first.take(|| page.push("checked")));
        assert!(second.take(|| page.push("made")));
        assert_eq!(page, ["checked", "made"]);

        // the other way round, the older one finds the newer already there and stays out
        let (first, second) = (turns.next(), turns.next());
        assert!(second.take(|| page.push("made again")));
        assert!(!first.take(|| page.push("checked again")));
        assert_eq!(page.last(), Some(&"made again"));

        // a turn taken after that still lands
        assert!(turns.next().take(|| page.push("later")));
    }

    #[test]
    fn shelf_tracks_take_each_playable_song_once_in_page_order() {
        let sections = [
            shelf(vec![
                GenreItem::Album(Album::default()),
                GenreItem::Track(track(1, true)),
                GenreItem::Track(track(2, false)),
            ]),
            shelf(vec![
                GenreItem::Track(track(3, true)),
                GenreItem::Track(track(1, true)),
            ]),
        ];

        let ids: Vec<_> = shelf_tracks(&sections)
            .into_iter()
            .filter_map(|track| track.id)
            .collect();

        assert_eq!(ids, [TrackId::from("track-1"), TrackId::from("track-3")]);
    }

    #[test]
    fn switching_owners_without_sign_out_drops_the_previous_accounts_page() {
        let mut owner = Owner::default();
        // Adopting the first owner on an empty cold start drops nothing.
        assert_eq!(
            owner.update(Some("musicat/a"), false, false, false),
            Ownership::Same
        );
        assert_eq!(
            owner.update(Some("musicat/a"), false, false, true),
            Ownership::Same
        );

        // Going offline onto another stored account drops the drawn page before priming.
        assert_eq!(
            owner.update(Some("musicat/b"), false, false, true),
            Ownership::Changed
        );
        assert_eq!(owner.scope(), Some("musicat/b"));
        // Once switched, repeating the same scope is a no-op.
        assert_eq!(
            owner.update(Some("musicat/b"), false, false, false),
            Ownership::Same
        );

        // Authorizing does not discard the established owner yet; losing it offline does.
        assert_eq!(owner.update(None, false, true, true), Ownership::Same);
        assert_eq!(owner.scope(), Some("musicat/b"));
        assert_eq!(owner.update(None, false, false, true), Ownership::Changed);
        assert_eq!(owner.scope(), None);

        // Moving from a drawn local page onto a streaming account drops the local page.
        assert_eq!(
            owner.update(Some("musicat/c"), false, false, true),
            Ownership::Changed
        );

        // Sign-out or failed restore ends the page while leaving `owner` for `kept_pages::forget`.
        assert_eq!(owner.update(None, true, false, true), Ownership::Ended);
        assert_eq!(owner.take().as_deref(), Some("musicat/c"));
    }
}
