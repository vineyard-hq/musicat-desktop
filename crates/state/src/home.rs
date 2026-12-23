use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{App, Context, Entity, Task};
use logic::home::{library_mix, quick_picks};
use music::features::{AiMarks, EditorsPicks, Radio, ShelfPicks};
use music::{
    Album, GenreDetail, GenreItem, GenreSection, HomeFeed, ItemId, MusicApi, SectionLink, Track,
    TrackId,
};
use serde::{Deserialize, Serialize};
use tokio::task::{AbortHandle, JoinError};

use crate::ai_filter::drop_marked;
use crate::kept_pages::Kept;
use crate::releases::account;
use crate::{
    Io, Library, LibraryPart, LibraryState, Musicat, Network, Releases, Session, SessionEvent,
    SessionState, Shelf, join,
};

/// How long to wait before asking for the feed again after nothing of it arrived, per try;
/// a provider that answers 503 for a moment is usually back by the second one.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How many of the provider's recent items lead Quick picks at most, whatever the provider
/// lists.
const RECENT_LIMIT: usize = 10;

/// How many cards a shelf holds that Musicat adds to the provider's feed.
const ADDED_LIMIT: usize = 20;

/// Where an added shelf goes when the feed has no shelf to follow: after the provider's first.
const ADDED_PLACE: usize = 1;

/// How long the stored editors' picks stand in for the provider's own at the start of a run.
const KEEP_EDITORS: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The Fluent keys the added shelves are titled with, the names of the pages they open.
const RELEASES_TITLE: &str = "nav-releases";
const EDITORS_TITLE: &str = "nav-new";

pub struct Home {
    library: Entity<Library>,
    session: Entity<Session>,
    io: Io,
    /// What the provider listed as played lately, as it came.
    recent: Rc<Vec<GenreItem>>,
    /// What follows the recent items: the provider's Quick picks, or a mix of the library when
    /// the provider has none.
    picks: Rc<Vec<Pick>>,
    /// `recent` and then `picks`, up to `PICKS_LIMIT`, which is what the page draws as Quick
    /// picks.
    quick_picks: Rc<Vec<GenreItem>>,
    /// Mixes picks from the library and the radio of its songs. Dropping it stops the radio
    /// being asked, and nothing of the mix lands after.
    mixing: Option<Task<()>>,
    /// The mix this run made while other picks were in view, held for the moment the page is
    /// out of sight.
    made: Option<Rc<Vec<Pick>>>,
    /// How many songs and albums the library held when a mix of it came out empty, so the same
    /// library is not mixed over and over.
    barren: Option<(usize, usize)>,
    /// The provider's shelves, as its feed listed them.
    sections: Rc<Vec<GenreSection>>,
    /// `sections` with the shelves Musicat adds among them, which is what the page draws.
    page: Rc<Vec<GenreSection>>,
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
    feeding: bool,
    /// Whether a fetch of the feed has ended, with a feed or with a failure, since the pages
    /// were last dropped or the account was let go of offline. A run with a provider to ask
    /// mixes nothing before that.
    fed: bool,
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
    owner: Option<String>,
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
    /// The mix last kept with the feed, so the same one is not written twice.
    mix_kept: Rc<Vec<Pick>>,
    /// Orders the writes of the mix to the kept feed, so the one asked for last is the one that
    /// stays.
    turns: Turns,
    /// The picks last taken from the feed's own shelves, which are never kept as a mix since
    /// the kept shelves bring them back.
    from_shelves: Rc<Vec<Pick>>,
    /// Whether Quick picks are a mix kept from an earlier run that the library has not been
    /// checked against yet.
    kept_mix: bool,
    /// Whether Quick picks are a mix kept from an earlier run that this run's mix takes the
    /// place of, once it is made and the page is out of sight, so the kept one does not change
    /// under the listener's eyes.
    remix: bool,
}

/// One row of Quick picks after the recent ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Pick {
    item: GenreItem,
    /// Whether the library held the row itself when a mix took it: one of its songs, or one of
    /// its saved albums. A later run checks such a row against the library. Any other row, a
    /// song the radio brought or an album one of the mix's songs is on, stands until that run's
    /// own mix takes its place.
    #[serde(default)]
    own: bool,
}

impl Pick {
    /// A song the library does not vouch for: one the provider picked, one off its shelves or
    /// one a radio brought.
    fn beyond(track: Track) -> Self {
        Self {
            item: GenreItem::Track(track),
            own: false,
        }
    }
}

/// Stops the work of a mix on the runtime when the task waiting for it is dropped, so a mix
/// nobody waits for any more asks the radio nothing further.
struct Halt(AbortHandle);

impl Drop for Halt {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Orders the writes of one feed's mix. Each is asked for on the main thread and lands later on
/// another, in any order, so each takes its turn as it is asked for, and one that finds a later
/// turn already written leaves the page as that one wrote it.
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

/// The place of one write among the writes of a feed's mix.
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
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            // a feed put up while the account signed back in stays when it is the account's,
            // and the provider's takes its place once it has all come
            SessionEvent::SignedIn => {
                let scope = Kept::home(this.session.read(cx)).map(|kept| kept.scope().to_owned());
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
                this.clear();
                cx.notify();
            }
            SessionEvent::LocalChanged => {
                if this.is_local(cx) {
                    this.reload(cx);
                }
            }
            // A mix still on its way may be asking the radio, so it is made again without it.
            // The account signs in again before its next fetch, which a mix then waits for.
            SessionEvent::WentOffline => {
                this.fed = false;
                if this.mixing.take().is_some() {
                    this.mix(cx);
                    cx.notify();
                }
            }
            SessionEvent::Reconnected => {}
        })
        .detach();

        cx.observe(&library, |this, _, cx| this.mix(cx)).detach();
        cx.observe(&releases, |this, releases, cx| {
            let latest = releases.read(cx).latest();
            if Rc::ptr_eq(&latest, &this.released) {
                return;
            }
            this.released = latest;
            this.compose();
            cx.notify();
        })
        .detach();
        // A restore that ends offline sends no event of its own, and Quick picks wait for it.
        // While the stored account signs back in, or carries on offline, the feed it kept goes
        // up; one that fails to sign back in takes it down again.
        cx.observe(&session, |this, session, cx| {
            if let Some(kept) = Kept::home(session.read(cx)) {
                this.owner = Some(kept.scope().to_owned());
            }
            if this.primed.is_some()
                && matches!(
                    session.read(cx).state(),
                    SessionState::Failed(_) | SessionState::SignedOut
                )
            {
                this.clear();
            }
            this.prime(cx);
            this.mix(cx);
            cx.notify();
        })
        .detach();

        let mut home = Self {
            library,
            session,
            io,
            recent: Rc::new(Vec::new()),
            picks: Rc::new(Vec::new()),
            quick_picks: Rc::new(Vec::new()),
            mixing: None,
            made: None,
            barren: None,
            sections: Rc::new(Vec::new()),
            page: Rc::new(Vec::new()),
            releases,
            released: Rc::new(Vec::new()),
            editors: None,
            cache: storage::Cache::standard(),
            picking: None,
            unpicked: false,
            feeding: false,
            fed: false,
            error: None,
            failures: 0,
            visible: false,
            pending: None,
            task: None,
            naming: None,
            kept: None,
            owner: None,
            restoring: None,
            restored: false,
            fresh: None,
            primed: None,
            priming: None,
            whole: None,
            mix_kept: Rc::new(Vec::new()),
            turns: Turns::default(),
            from_shelves: Rc::new(Vec::new()),
            kept_mix: false,
            remix: false,
        };
        home.feed(cx);
        home.prime(cx);
        home
    }

    /// The shelves the page draws: the provider's, and among them the new releases and the
    /// editors' picks where the provider has those pages but no shelf of its own for them.
    pub fn sections(&self) -> Rc<Vec<GenreSection>> {
        self.page.clone()
    }

    pub fn is_feeding(&self) -> bool {
        self.feeding
    }

    /// Why the page is empty, when the feed failed rather than came back empty. Nothing while
    /// a fetch or a mix of the library is in flight or the page has anything to draw, Quick picks
    /// mixed from the library included, so the failure only shows where there is nothing else.
    pub fn error(&self) -> Option<&str> {
        let filling = self.feeding || self.mixing.is_some();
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

    pub fn is_local(&self, cx: &App) -> bool {
        self.shelf(cx) == Shelf::Local
    }

    fn clear(&mut self) {
        self.task = None;
        self.naming = None;
        self.mixing = None;
        self.made = None;
        self.barren = None;
        self.picking = None;
        self.unpicked = false;
        self.recent = Rc::new(Vec::new());
        self.picks = Rc::new(Vec::new());
        self.quick_picks = Rc::new(Vec::new());
        self.sections = Rc::new(Vec::new());
        self.page = Rc::new(Vec::new());
        self.editors = None;
        self.feeding = false;
        self.fed = false;
        self.error = None;
        self.failures = 0;
        self.pending = None;
        self.restoring = None;
        self.restored = false;
        self.fresh = None;
        self.primed = None;
        self.priming = None;
        self.whole = None;
        self.mix_kept = Rc::new(Vec::new());
        self.turns = Turns::default();
        self.from_shelves = Rc::new(Vec::new());
        self.kept_mix = false;
        self.remix = false;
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
        if self.feeding || (!self.sections.is_empty() && !self.restored) {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };

        self.feeding = true;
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
        self.released = self.releases.update(cx, |releases, cx| {
            releases.peek(cx);
            releases.latest()
        });
        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let opened = join(io.spawn(async move { client.home_paged().await })).await;
            let mut feed = match opened {
                Ok(feed) => feed,
                Err(error) => {
                    log::warn!("home: cannot load the feed: {error:#}");
                    this.update(cx, |this, cx| {
                        this.error = Some(crate::blamed(&error, cx));
                        this.fed(cx);
                    })
                    .ok();
                    return;
                }
            };

            // Every lot is the whole feed so far, so each one replaces the last on the page.
            let mut whole = None;
            while let Some(lot) = feed.recv().await {
                let landed = this.update(cx, |this, cx| {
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
                });
                if landed.is_err() {
                    return;
                }
            }
            // Only a feed that came whole is kept, so a later run never starts from part of one.
            if let (Some(feed), Some(kept)) = (whole, kept) {
                let feed = KeptFeed {
                    recent: feed.listen_again,
                    picks: feed.quick_picks,
                    sections: feed.sections,
                    mixed: None,
                    mix: None,
                };
                // a provider that answered with nothing replaces what was kept, so the next run
                // does not start from a feed the account no longer has
                match feed.sections.is_empty()
                    && feed.recent.is_empty()
                    && feed.picks.as_ref().is_none_or(Vec::is_empty)
                {
                    true => {
                        io.spawn_blocking(kept.forget()).await.ok();
                    }
                    false => {
                        let whole = (kept.clone(), feed.clone());
                        io.spawn_blocking(move || kept.keep(&feed)).await.ok();
                        this.update(cx, |this, _| this.whole = Some(whole)).ok();
                    }
                }
            }
            this.update(cx, |this, cx| this.fed(cx)).ok();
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
                let given_up = !this.feeding && this.error.is_none();
                if given_up || landed || !kept.current() {
                    return;
                }
                this.show_kept(feed, kept.scope().to_owned());
                if !this.feeding {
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
        if landed || self.priming.is_some() || self.feeding {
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
                if this.feeding || landed || !kept.current() {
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
        let mix = feed.take_mix();
        let mut recent = feed.recent;
        recent.truncate(RECENT_LIMIT);
        self.recent = Rc::new(recent);
        match (feed.picks, mix) {
            (Some(picks), _) => self.picks = Rc::new(beyond(picks)),
            (None, Some(mix)) if !mix.is_empty() => {
                self.picks = Rc::new(mix);
                self.kept_mix = true;
            }
            (None, _) => {}
        }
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
            .filter(|picks| continues(picks, &self.picks));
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
        if let Some(quick_picks) = feed.quick_picks {
            self.picks = Rc::new(beyond(quick_picks));
            // the provider's picks are not a kept mix to check against the library, and no mix
            // of the library takes their place
            self.kept_mix = false;
            self.remix = false;
            self.mixing = None;
            self.made = None;
        }
        self.sections = Rc::new(pruned(&feed.sections));
        self.refresh_shelf_picks();
        self.merge();
        self.compose();
        self.name_playlists(feed.sections, cx);
    }

    /// Replace temporary picks only after the new shelves are accepted and out of view.
    fn refresh_shelf_picks(&mut self) {
        if !self.visible && provisional(&self.picks, &self.from_shelves) {
            self.picks = Rc::new(beyond(shelf_tracks(&self.sections)));
            self.from_shelves = self.picks.clone();
        }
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
                    this.compose();
                    cx.notify();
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
                this.compose();
                cx.notify();
            })
            .ok();
        }));
    }

    /// Rebuilds what the page draws: the provider's shelves, with the new releases and the
    /// editors' picks among them unless the provider has a shelf of its own that opens their
    /// page. With the page in view a shelf already drawn stays where it is with the cards it
    /// has, and one that only arrives now goes to the end, so nothing moves under the
    /// listener's eyes, and one whose cards are gone stays as it was drawn. Out of sight each
    /// goes to its place near the top. While the feed is still on its way and has brought no
    /// shelf yet, the added ones wait for it rather than be pushed aside when it lands.
    fn compose(&mut self) {
        let mut page = self.sections.as_ref().clone();
        if page.is_empty() && (self.feeding || self.recent.is_empty()) {
            self.page = Rc::new(page);
            return;
        }
        let held = self.visible && !self.page.is_empty();
        let releases = (!self.released.is_empty()).then(|| GenreSection {
            title: RELEASES_TITLE.to_owned(),
            items: self
                .released
                .iter()
                .take(ADDED_LIMIT)
                .cloned()
                .map(GenreItem::Album)
                .collect(),
            more: Some(SectionLink::Releases),
        });

        let drawn = |link: &SectionLink| {
            self.page
                .iter()
                .position(|section| section.more.as_ref() == Some(link))
                .filter(|_| held)
        };
        // The drawn ones go back first and from the top down, so each lands where it was.
        let mut added = [
            (SectionLink::Releases, releases),
            (SectionLink::Picks, self.editors.clone()),
        ]
        .map(|(link, added)| (drawn(&link), link, added));
        added.sort_by_key(|(drawn, ..)| drawn.unwrap_or(usize::MAX));
        for (drawn, link, added) in added {
            let link = Some(link);
            if page.iter().any(|section| section.more == link) {
                continue;
            }
            match (drawn, added) {
                (Some(at), _) => page.insert(at.min(page.len()), self.page[at].clone()),
                (None, None) => {}
                (None, Some(added)) if held => page.push(added),
                (None, Some(added)) => {
                    // The editors' picks follow the new releases, whichever of the two put
                    // that shelf on the page.
                    let at = page
                        .iter()
                        .position(|section| section.more == Some(SectionLink::Releases))
                        .map_or(ADDED_PLACE, |at| at + 1);
                    page.insert(at.min(page.len()), added);
                }
            }
        }
        self.page = Rc::new(page);
    }

    /// Rebuilds what the page draws as Quick picks: the recent items, then the picks that are
    /// not among them already, up to `PICKS_LIMIT`.
    fn merge(&mut self) {
        let picks = self.picks.iter().map(|pick| &pick.item);
        self.quick_picks = Rc::new(quick_picks(&self.recent, picks));
    }

    /// Tells the feed whether the home page is on screen. Leaving it lands whatever was held
    /// back while it was, so the page comes back changed rather than changing in view.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            return;
        }
        if let Some(mix) = self.made.take() {
            // picks the provider sent since are not a mix's to take the place of
            if self.mixable() {
                self.place(mix);
            }
            self.keep_mix();
        }
        match self.pending.take() {
            Some(pending) => self.take(pending, cx),
            None => {
                self.refresh_shelf_picks();
                self.merge();
                self.compose();
            }
        }
        // what a mix held back from rows in view can go ahead now
        self.mix(cx);
        cx.notify();
    }

    /// The end of a fetch. One that failed and brought nothing is tried again after a `RETRIES`
    /// pause, since a provider's home is the kind of call that fails for a moment and then works.
    /// One that answered with an empty feed is left alone: asking again brings the same nothing.
    fn fed(&mut self, cx: &mut Context<Self>) {
        self.feeding = false;
        self.fed = true;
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
            || (self.feeding && waiting)
            || library.loading(shelf, LibraryPart::Tracks)
            || (waiting && (self.mixing.is_some() || library.filling(shelf)))
    }

    /// Mixes picks from the library, but only in place of a provider's that never came: not
    /// while the account is still being restored, not before the feed of a provider has come or
    /// failed (see [`settled`]), and never over picks the provider sent or a mix this run
    /// already made. The mix is made once, off this thread,
    /// since it asks the radio of a few of the library's songs for songs like them, so the songs
    /// and albums of the library have to be in first: the last run's while this run's are read
    /// behind them, never a first sync that is still arriving page by page. A signed-out run has
    /// no feed, so it mixes as soon as the library is ready.
    ///
    /// A mix kept from an earlier run stands until the library is ready. Then the songs and saved
    /// albums the library no longer holds leave it, and this run's mix takes its place once it is
    /// made and the page is out of sight. Once the library has no song left, what the radio
    /// brought to a kept mix leaves it too, out of sight, and the saved albums it still holds
    /// stay. A provider with [`ShelfPicks`] whose library has no song to mix has its picks taken
    /// from the playable songs on its own shelves, which stand in the same way until saved songs
    /// arrive.
    fn mix(&mut self, cx: &mut Context<Self>) {
        let asks = self.client(cx).is_some();
        if !settled(asks, self.feeding, self.fed) || self.session.read(cx).is_pending() {
            return;
        }
        let shelf = self.shelf(cx);
        let checked = {
            let library = self.library.read(cx);
            let LibraryState::Ready(ready) = library.state(shelf) else {
                return;
            };
            // a kept mix is checked only against songs the provider listed whole this run, and
            // once its saved albums have come or failed
            let listed = library.listed(shelf, LibraryPart::Tracks)
                && !library.loading(shelf, LibraryPart::Albums);
            if self.kept_mix && !listed {
                return;
            }
            self.kept_mix.then(|| {
                // saved albums that failed to list say nothing about the ones kept
                let albums = library
                    .listed(shelf, LibraryPart::Albums)
                    .then(|| ready.albums.as_slice());
                standing(&self.picks, ready.tracks.as_slice(), albums)
            })
        };
        if let Some(standing) = checked {
            self.kept_mix = false;
            if standing.len() != self.picks.len() {
                self.picks = Rc::new(standing);
                self.merge();
                cx.notify();
            }
            self.remix = !self.picks.is_empty();
        }
        if !self.mixable() {
            self.keep_mix();
            return;
        }
        if self.mixing.is_some() || self.made.is_some() {
            return;
        }
        let (songs, albums) = {
            let library = self.library.read(cx);
            let LibraryState::Ready(ready) = library.state(shelf) else {
                return;
            };
            // rows shared while pages still land are copied whole by every page
            if library.filling(shelf) {
                return;
            }
            (ready.tracks.share(), ready.albums.share())
        };
        let features = self.session.read(cx).features_of(shelf);
        let shelf_picks = features.has::<ShelfPicks>();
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

        if !songs.iter().any(|song| song.playable && song.id.is_some()) {
            let mut changed = false;
            if self.remix {
                // rows in view stay until the page is out of sight, which asks again
                let Some(rooted) = rooted(&self.picks, self.visible) else {
                    return;
                };
                if rooted.len() != self.picks.len() {
                    self.picks = Rc::new(rooted);
                    changed = true;
                }
                self.remix = !self.picks.is_empty();
            }
            if self.picks.is_empty() && shelf_picks {
                let found = shelf_tracks(&self.sections);
                if !found.is_empty() {
                    self.picks = Rc::new(beyond(found));
                    self.from_shelves = self.picks.clone();
                    changed = true;
                }
            }
            if changed {
                self.merge();
                cx.notify();
            }
            // saved albums alone make a mix where no picks are and the shelves have no songs
            // either, and in place of the albums a kept mix still holds
            let wanted = self.picks.is_empty() || self.remix;
            if !wanted || albums.is_empty() {
                self.keep_mix();
                return;
            }
        }
        if self.barren == Some((songs.len(), albums.len())) {
            return;
        }

        // a kept mix stays kept, without what left it, until this run's mix is made
        self.keep_mix();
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
            let mixed = (songs.len(), albums.len());
            (marked(mix, &songs, &albums), mixed)
        });
        let halt = Halt(work.abort_handle());
        self.mixing = Some(cx.spawn(async move |this, cx| {
            let _halt = halt;
            let mix = work.await;
            this.update(cx, |this, cx| this.mixed(mix, cx)).ok();
        }));
        cx.notify();
    }

    /// Takes the mix `mixing` made, with how many songs and albums it was made from. It goes on
    /// the page at once where no picks are, and when the page is out of sight. Picks already in
    /// view stay until it is, and picks the provider sent meanwhile stay for good.
    fn mixed(
        &mut self,
        mix: Result<(Vec<Pick>, (usize, usize)), JoinError>,
        cx: &mut Context<Self>,
    ) {
        self.mixing = None;
        cx.notify();
        let (mix, from) = match mix {
            Ok(mix) => mix,
            Err(error) => {
                log::warn!("home: cannot mix the library: {error}");
                return;
            }
        };
        if mix.is_empty() {
            self.barren = Some(from);
            return;
        }
        if !self.mixable() {
            return;
        }
        let mix = Rc::new(mix);
        match self.visible && !self.picks.is_empty() {
            true => self.made = Some(mix),
            false => self.place(mix),
        }
        self.keep_mix();
    }

    /// Whether a mix of the library may take the place of the picks on the page: there are
    /// none, they are a mix an earlier run kept, or they were taken from the feed's shelves.
    /// Picks the provider sent and a mix this run made stay.
    fn mixable(&self) -> bool {
        self.picks.is_empty() || self.remix || provisional(&self.picks, &self.from_shelves)
    }

    /// Puts the mix this run made on the page.
    fn place(&mut self, mix: Rc<Vec<Pick>>) {
        self.picks = mix;
        self.remix = false;
        self.merge();
    }

    /// Keeps the mix of the library with the feed this run kept whole, so the next run starts
    /// from it: the one this run made, even while it still waits for the page to go out of
    /// sight, so a listener who never leaves the page sees it on the next run, or else the one
    /// on the page. Picks the provider sent are kept with its feed already, a kept mix is not
    /// kept again before the library was checked against it, and picks taken from the shelves
    /// come back with the kept shelves.
    fn keep_mix(&mut self) {
        let Some((kept, feed)) = self.whole.as_ref() else {
            return;
        };
        let stand_in = self.kept_mix || Rc::ptr_eq(&self.picks, &self.from_shelves);
        let mix = match (&self.made, stand_in) {
            (Some(made), _) => made,
            (None, false) => &self.picks,
            (None, true) => return,
        };
        if feed.picks.is_some()
            || self.restored
            || mix.is_empty()
            || Rc::ptr_eq(mix, &self.mix_kept)
        {
            return;
        }
        self.mix_kept = mix.clone();
        let kept = kept.clone();
        let feed = KeptFeed {
            mix: Some(mix.as_ref().clone()),
            ..feed.clone()
        };
        let turn = self.turns.next();
        drop(
            self.io
                .spawn_blocking(move || turn.take(|| kept.keep(&feed))),
        );
    }
}

fn blank(item: &GenreItem) -> bool {
    match item {
        GenreItem::Playlist(playlist) => playlist.name.is_empty(),
        _ => false,
    }
}

/// Whether `held` are the picks last taken from the feed's own shelves, which saved tracks
/// replace when they arrive. Picks the provider sent are another list and never are.
fn provisional(held: &Rc<Vec<Pick>>, from_shelves: &Rc<Vec<Pick>>) -> bool {
    !held.is_empty() && Rc::ptr_eq(held, from_shelves)
}

/// Whether the feed leaves a mix of the library free to be made. A run with a provider to ask
/// (`asks`) waits until a fetch of its feed has ended, with a feed or with a failure (`fed`):
/// the provider's own picks come with the feed, and a session says it is signed in before it
/// tells Home to fetch, so a mix made in between would ask the radio only to be dropped by the
/// fetch and asked for again after it. A run with no provider to ask, signed out or offline, has
/// no feed to wait for.
fn settled(asks: bool, feeding: bool, fed: bool) -> bool {
    !feeding && (fed || !asks)
}

/// What stays of a kept mix once the library has no song left: the rows the library held
/// itself, its saved albums, while what the radio brought has nothing left to be like and
/// leaves. `None` while the page is `visible`, since no row leaves under the listener's eyes
/// for this, and the mix is asked about again once the page is out of sight.
fn rooted(picks: &[Pick], visible: bool) -> Option<Vec<Pick>> {
    (!visible).then(|| picks.iter().filter(|pick| pick.own).cloned().collect())
}

/// Songs as picks the library does not vouch for.
fn beyond(tracks: Vec<Track>) -> Vec<Pick> {
    tracks.into_iter().map(Pick::beyond).collect()
}

/// Whether the provider's `tracks` go on from the `picks` on the page, so putting them there
/// only adds rows at the end.
fn continues(tracks: &[Track], picks: &[Pick]) -> bool {
    tracks.len() >= picks.len()
        && picks
            .iter()
            .zip(tracks)
            .all(|(pick, track)| matches!(&pick.item, GenreItem::Track(shown) if shown == track))
}

/// The rows of a `mix`, each marked with whether the library it was mixed from holds it: one of
/// its `songs`, or one of its saved `albums`.
fn marked(mix: Vec<GenreItem>, songs: &[Track], albums: &[Album]) -> Vec<Pick> {
    let songs: HashSet<&TrackId> = songs.iter().filter_map(|song| song.id.as_ref()).collect();
    let albums: HashSet<&ItemId> = albums.iter().map(|album| &album.id).collect();
    mix.into_iter()
        .map(|item| {
            let own = match &item {
                GenreItem::Track(track) => track.id.as_ref().is_some_and(|id| songs.contains(id)),
                GenreItem::Album(album) => albums.contains(&album.id),
                _ => false,
            };
            Pick { item, own }
        })
        .collect()
}

/// The rows of a kept mix that still stand now that the library is in. A row the library held
/// when the mix was made leaves once the library no longer holds it: a song against `songs`, a
/// saved album against `albums`, which is `None` when this run did not list them whole and so
/// cannot tell. Every other row stands until this run's mix takes the place of the kept one:
/// the radio brought it, and the library never held it to drop it.
fn standing(picks: &[Pick], songs: &[Track], albums: Option<&[Album]>) -> Vec<Pick> {
    let songs: HashSet<&TrackId> = songs.iter().filter_map(|song| song.id.as_ref()).collect();
    let albums: Option<HashSet<&ItemId>> =
        albums.map(|albums| albums.iter().map(|album| &album.id).collect());
    picks
        .iter()
        .filter(|pick| match (&pick.item, pick.own) {
            (_, false) => true,
            (GenreItem::Track(track), true) => {
                track.id.as_ref().is_some_and(|id| songs.contains(id))
            }
            (GenreItem::Album(album), true) => albums
                .as_ref()
                .is_none_or(|albums| albums.contains(&album.id)),
            (_, true) => true,
        })
        .cloned()
        .collect()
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

fn pruned(sections: &[GenreSection]) -> Vec<GenreSection> {
    sections
        .iter()
        .filter_map(|section| {
            let items: Vec<GenreItem> = section
                .items
                .iter()
                .filter(|item| !blank(item))
                .cloned()
                .collect();

            (!items.is_empty()).then(|| GenreSection {
                title: section.title.clone(),
                items,
                more: section.more.clone(),
            })
        })
        .collect()
}

/// The shelf of editors' picks a provider's page of them makes: what the page leads with, or
/// its first shelf when it leads with nothing. `None` for a page with neither.
fn editors_shelf(detail: GenreDetail) -> Option<GenreSection> {
    let mut items: Vec<GenreItem> = detail
        .featured
        .into_iter()
        .map(|featured| featured.item)
        .collect();
    if items.is_empty() {
        items = detail
            .sections
            .into_iter()
            .find(|section| !section.items.is_empty())?
            .items;
    }
    items.truncate(ADDED_LIMIT);

    Some(GenreSection {
        title: EDITORS_TITLE.to_owned(),
        items,
        more: Some(SectionLink::Picks),
    })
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
    use std::rc::Rc;
    use std::time::Duration;

    use music::{Album, ArtistRef, GenreItem, GenreSection, ItemId, Track, TrackId};
    use serde::{Deserialize, Serialize};

    use super::{
        Halt, KeptFeed, Pick, Turns, beyond, continues, marked, provisional, rooted, settled,
        shelf_tracks, standing,
    };

    fn track(index: usize, artist: usize, playable: bool) -> Track {
        Track {
            id: Some(TrackId::from(format!("track-{index}"))),
            name: format!("Track {index}"),
            playable,
            artists: format!("Artist {artist}").into(),
            artist_refs: std::sync::Arc::from([ArtistRef {
                name: format!("Artist {artist}"),
                id: Some(ItemId::provider(format!("artist-{artist}"))),
                channel: false,
            }]),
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
    fn only_picks_taken_from_the_shelves_give_way_to_saved_tracks() {
        let shelf = Rc::new(beyond(vec![track(0, 0, true)]));
        let same = shelf.clone();
        // the provider's own picks, equal in content but another list
        let provider = Rc::new(beyond(vec![track(0, 0, true)]));
        let none = Rc::new(Vec::new());

        assert!(provisional(&same, &shelf));
        assert!(!provisional(&provider, &shelf));
        assert!(!provisional(&none, &none));
    }

    #[test]
    fn a_feed_kept_before_mixes_held_albums_still_reads() {
        let before = Before {
            recent: vec![GenreItem::Album(album(9))],
            picks: None,
            sections: vec![shelf(vec![GenreItem::Track(track(7, 7, true))])],
            mixed: Some(vec![track(1, 1, true), track(2, 2, true)]),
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
        assert_eq!(songs, [track(1, 1, true), track(2, 2, true)]);
        assert!(
            mix.iter().all(|pick| pick.own),
            "every row of an older mix is the library's, so each is checked against it"
        );
    }

    #[test]
    fn a_kept_mix_of_songs_and_albums_comes_back_as_it_was_kept() {
        let mix = vec![
            Pick {
                item: GenreItem::Track(track(1, 1, true)),
                own: true,
            },
            Pick {
                item: GenreItem::Album(album(2)),
                own: true,
            },
            Pick::beyond(track(3, 3, true)),
            Pick {
                item: GenreItem::Album(album(4)),
                own: false,
            },
        ];
        let feed = KeptFeed {
            recent: vec![GenreItem::Track(track(8, 8, true))],
            picks: None,
            sections: vec![shelf(vec![GenreItem::Album(album(5))])],
            // a mix of the older shape is carried in memory until the feed is kept again
            mixed: Some(vec![track(6, 6, true)]),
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
    fn a_mix_marks_what_the_library_holds() {
        let songs = [track(1, 1, true), track(2, 2, true)];
        let saved = [album(1)];
        let mix = vec![
            GenreItem::Track(track(1, 1, true)),
            GenreItem::Track(track(50, 50, true)),
            GenreItem::Album(album(1)),
            GenreItem::Album(album(60)),
        ];

        let own: Vec<bool> = marked(mix, &songs, &saved)
            .into_iter()
            .map(|pick| pick.own)
            .collect();
        assert_eq!(own, [true, false, true, false]);
    }

    #[test]
    fn a_kept_mix_loses_what_the_library_dropped_and_keeps_what_the_radio_brought() {
        let own = |item| Pick { item, own: true };
        let kept = vec![
            own(GenreItem::Track(track(1, 1, true))),
            own(GenreItem::Track(track(2, 2, true))),
            own(GenreItem::Album(album(1))),
            own(GenreItem::Album(album(2))),
            // a song the radio brought and the album it is on, which the library never held
            Pick::beyond(track(50, 50, true)),
            Pick {
                item: GenreItem::Album(album(60)),
                own: false,
            },
        ];
        // song 2 was unliked and album 2 unsaved since the mix was made
        let songs = [track(1, 1, true), track(3, 3, true)];
        let saved = [album(1)];
        let names = |picks: &[Pick]| -> Vec<String> {
            picks
                .iter()
                .map(|pick| match &pick.item {
                    GenreItem::Track(track) => track.name.clone(),
                    GenreItem::Album(album) => album.name.clone(),
                    _ => String::new(),
                })
                .collect()
        };

        let checked = standing(&kept, &songs, Some(&saved));
        assert_eq!(
            names(&checked),
            ["Track 1", "Album 1", "Track 50", "Album 60"]
        );

        // albums that were not listed whole this run cannot tell which were unsaved
        let unlisted = standing(&kept, &songs, None);
        assert_eq!(
            names(&unlisted),
            ["Track 1", "Album 1", "Album 2", "Track 50", "Album 60"]
        );

        // an emptied library leaves only what it never held, which then goes with the mix
        let emptied = standing(&kept, &[], Some(&[]));
        assert_eq!(names(&emptied), ["Track 50", "Album 60"]);
    }

    #[test]
    fn the_provider_picks_only_grow_what_is_on_the_page() {
        let shown = beyond(vec![track(1, 1, true), track(2, 2, true)]);
        let longer = [track(1, 1, true), track(2, 2, true), track(3, 3, true)];
        let other = [track(2, 2, true), track(1, 1, true), track(3, 3, true)];

        assert!(continues(&longer, &shown));
        assert!(continues(&longer, &[]));
        assert!(!continues(&other, &shown));
        assert!(!continues(&longer[..1], &shown));
        // a mix with an album in it is never what the provider sent
        let mixed = [
            Pick::beyond(track(1, 1, true)),
            Pick {
                item: GenreItem::Album(album(1)),
                own: true,
            },
        ];
        assert!(!continues(&longer, &mixed));
    }

    #[test]
    fn a_run_with_a_provider_mixes_only_after_its_feed_came_or_failed() {
        // signed in, the session has said so, and Home has not been told to fetch yet
        assert!(!settled(true, false, false));
        // the fetch is on its way
        assert!(!settled(true, true, false));
        // it ended, with a feed or with a failure
        assert!(settled(true, false, true));
        // one asked for again after a failure holds the next mix back until it ends too
        assert!(!settled(true, true, true));
        // signed out or offline there is no feed to wait for
        assert!(settled(false, false, false));
    }

    #[test]
    fn saved_albums_outlast_an_emptied_song_list() {
        let own = |item| Pick { item, own: true };
        let kept = vec![
            own(GenreItem::Track(track(1, 1, true))),
            own(GenreItem::Album(album(1))),
            Pick::beyond(track(50, 50, true)),
            own(GenreItem::Album(album(2))),
            Pick {
                item: GenreItem::Album(album(60)),
                own: false,
            },
        ];
        let albums = |picks: &[Pick]| -> Vec<Pick> {
            picks
                .iter()
                .filter(|pick| matches!(pick.item, GenreItem::Album(_)))
                .cloned()
                .collect()
        };

        // the songs came whole and there are none, and the albums could not be listed
        let checked = standing(&kept, &[], None);
        assert_eq!(checked.len(), 4, "only the library's own song is gone");
        // in view nothing more leaves, neither the radio's rows nor the albums
        assert_eq!(rooted(&checked, true), None);
        // out of sight what the radio brought goes, and the saved albums stay
        let left = rooted(&checked, false).unwrap();
        assert_eq!(left, [kept[1].clone(), kept[3].clone()]);
        assert_eq!(left, albums(&left));

        // with the albums listed, the one unsaved since leaves as well
        let listed = rooted(&standing(&kept, &[], Some(&[album(1)])), false);
        assert_eq!(listed, Some(vec![kept[1].clone()]));

        // a mix of nothing but what the radio brought goes whole
        let brought = [Pick::beyond(track(50, 50, true))];
        assert_eq!(rooted(&standing(&brought, &[], None), false), Some(vec![]));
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

    #[tokio::test]
    async fn a_mix_nobody_waits_for_is_stopped() {
        let work = tokio::spawn(std::future::pending::<()>());
        let halt = Halt(work.abort_handle());

        drop(halt);

        assert!(work.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn shelf_tracks_take_each_playable_song_once_in_page_order() {
        let sections = [
            shelf(vec![
                GenreItem::Album(Album::default()),
                GenreItem::Track(track(1, 1, true)),
                GenreItem::Track(track(2, 2, false)),
            ]),
            shelf(vec![
                GenreItem::Track(track(3, 3, true)),
                GenreItem::Track(track(1, 1, true)),
            ]),
        ];

        let ids: Vec<_> = shelf_tracks(&sections)
            .into_iter()
            .filter_map(|track| track.id)
            .collect();

        assert_eq!(ids, [TrackId::from("track-1"), TrackId::from("track-3")]);
    }
}
