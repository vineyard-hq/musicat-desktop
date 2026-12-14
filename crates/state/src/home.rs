use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{App, Context, Entity, Task};
use music::features::{EditorsPicks, ShelfPicks};
use music::{
    Album, GenreDetail, GenreItem, GenreSection, HomeFeed, ItemId, MusicApi, SectionLink, Track,
    TrackId,
};
use serde::{Deserialize, Serialize};

use crate::kept_pages::Kept;
use crate::releases::account;
use crate::{
    Io, Library, LibraryPart, LibraryState, Network, Releases, Session, SessionEvent, SessionState,
    Shelf, join,
};

const GROUP_SIZE: usize = 10;
const LIMIT: usize = GROUP_SIZE * 3;
/// How long to wait before asking for the feed again after nothing of it arrived, per try;
/// a provider that answers 503 for a moment is usually back by the second one.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How many rows Quick picks holds at most: the provider's own recent items first, then its
/// picks up to here.
const PICKS_LIMIT: usize = 30;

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
    /// The tracks that follow the recent ones: the provider's Quick picks, or a mix from the
    /// library when the provider has none.
    picks: Rc<Vec<Track>>,
    /// `recent` and then `picks`, up to `PICKS_LIMIT`, which is what the page draws as Quick
    /// picks.
    quick_picks: Rc<Vec<GenreItem>>,
    picks_seed: u64,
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
    mix_kept: Rc<Vec<Track>>,
    /// The picks last taken from the feed's own shelves, which are never kept as a mix since
    /// the kept shelves bring them back.
    from_shelves: Rc<Vec<Track>>,
    /// Whether Quick picks are a mix kept from an earlier run that the library has not been
    /// checked against yet.
    kept_mix: bool,
    /// Whether a new mix waits for the page to go out of sight, so the kept one does not change
    /// under the listener's eyes.
    remix: bool,
}

/// Home's feed as `cache.sqlite` keeps it between runs.
#[derive(Clone, Serialize, Deserialize)]
struct KeptFeed {
    recent: Vec<GenreItem>,
    picks: Option<Vec<Track>>,
    sections: Vec<GenreSection>,
    /// The Quick picks mixed from the library, for a provider with no picks of its own, so the
    /// next run shows the same ones before its library is ready.
    #[serde(default)]
    mixed: Option<Vec<Track>>,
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
        let picks_seed = fastrand::u64(..);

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
            SessionEvent::Reconnected | SessionEvent::WentOffline => {}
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
            picks_seed,
            sections: Rc::new(Vec::new()),
            page: Rc::new(Vec::new()),
            releases,
            released: Rc::new(Vec::new()),
            editors: None,
            cache: storage::Cache::standard(),
            picking: None,
            unpicked: false,
            feeding: false,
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
    /// a fetch is in flight or the page has anything to draw, Quick picks mixed from the library
    /// included, so the failure only shows where there is nothing else.
    pub fn error(&self) -> Option<&str> {
        match self.feeding || !self.sections.is_empty() || !self.quick_picks.is_empty() {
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
        self.picking = None;
        self.unpicked = false;
        self.recent = Rc::new(Vec::new());
        self.picks = Rc::new(Vec::new());
        self.quick_picks = Rc::new(Vec::new());
        self.sections = Rc::new(Vec::new());
        self.page = Rc::new(Vec::new());
        self.editors = None;
        self.feeding = false;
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
    fn show_kept(&mut self, feed: KeptFeed, scope: String) {
        self.restored = true;
        self.primed = Some(scope);
        let mut recent = feed.recent;
        recent.truncate(RECENT_LIMIT);
        self.recent = Rc::new(recent);
        match (feed.picks, feed.mixed) {
            (Some(picks), _) => self.picks = Rc::new(picks),
            (None, Some(mixed)) if !mixed.is_empty() => {
                self.picks = Rc::new(mixed);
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
            .filter(|picks| picks.starts_with(&self.picks));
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
            self.picks = Rc::new(quick_picks);
            // the provider's picks are not a kept mix to check against the library
            self.kept_mix = false;
            self.remix = false;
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
            self.picks = Rc::new(shelf_tracks(&self.sections));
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
        let mut quick_picks = self.recent.as_ref().clone();
        let played: HashSet<&TrackId> = self
            .recent
            .iter()
            .filter_map(|item| match item {
                GenreItem::Track(track) => track.id.as_ref(),
                _ => None,
            })
            .collect();
        let room = PICKS_LIMIT.saturating_sub(quick_picks.len());
        let picks: Vec<GenreItem> = self
            .picks
            .iter()
            .filter(|track| track.id.as_ref().is_none_or(|id| !played.contains(id)))
            .take(room)
            .cloned()
            .map(GenreItem::Track)
            .collect();
        quick_picks.extend(picks);
        quick_picks.truncate(PICKS_LIMIT);
        self.quick_picks = Rc::new(quick_picks);
    }

    /// Tells the feed whether the home page is on screen. Leaving it lands whatever was held
    /// back while it was, so the page comes back changed rather than changing in view.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            return;
        }
        if std::mem::take(&mut self.remix) {
            let shelf = self.shelf(cx);
            // a library with nothing left to mix leaves the picks held as they are
            let mixed = picks(&self.library, shelf, self.picks_seed, cx);
            if !mixed.is_empty() {
                self.picks = mixed;
            }
            self.merge();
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
        cx.notify();
    }

    /// The end of a fetch. One that failed and brought nothing is tried again after a `RETRIES`
    /// pause, since a provider's home is the kind of call that fails for a moment and then works.
    /// One that answered with an empty feed is left alone: asking again brings the same nothing.
    fn fed(&mut self, cx: &mut Context<Self>) {
        self.feeding = false;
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
    /// kept picks to show meanwhile, the feed is in flight and nothing of it has landed yet, or
    /// the library the picks would otherwise be mixed from is.
    pub fn is_loading(&self, cx: &App) -> bool {
        let shelf = self.shelf(cx);
        let waiting = self.quick_picks.is_empty();
        (self.session.read(cx).is_pending() && waiting)
            || (self.feeding && waiting)
            || self.library.read(cx).loading(shelf, LibraryPart::Tracks)
    }

    /// Mixes picks from the library, but only in place of a provider's that never came: not
    /// while the account is still being restored or the feed is in flight, and never over picks
    /// already there. A signed-out run has no feed, so it mixes as soon as the library is ready.
    ///
    /// A mix kept from an earlier run stands until the library is ready. Then songs the library
    /// no longer holds leave it, and a new mix takes its place once the page is out of sight.
    /// A provider with [`ShelfPicks`] whose library has nothing to mix either has its picks
    /// taken from the playable songs on its own shelves.
    fn mix(&mut self, cx: &mut Context<Self>) {
        if self.feeding || self.session.read(cx).is_pending() {
            return;
        }
        let shelf = self.shelf(cx);
        let ready = matches!(self.library.read(cx).state(shelf), LibraryState::Ready(_));
        if !ready {
            return;
        }
        // a kept mix is checked only against songs the provider listed whole this run
        if self.kept_mix && !self.library.read(cx).listed(shelf, LibraryPart::Tracks) {
            return;
        }
        let checking = std::mem::take(&mut self.kept_mix);
        if !checking && !self.picks.is_empty() {
            // picks taken from the shelves stand in until saved tracks arrive, and then give way
            // to a mix of them, once the page is out of sight when it is in view
            if !provisional(&self.picks, &self.from_shelves) {
                self.keep_mix();
                return;
            }
            let mixed = picks(&self.library, shelf, self.picks_seed, cx);
            if mixed.is_empty() {
                return;
            }
            if self.visible {
                self.remix = true;
                return;
            }
            self.picks = mixed;
        }
        if checking {
            let held: HashSet<&TrackId> = self
                .library
                .read(cx)
                .state(shelf)
                .tracks()
                .iter()
                .filter_map(|track| track.id.as_ref())
                .collect();
            let kept: Vec<Track> = self
                .picks
                .iter()
                .filter(|track| track.id.as_ref().is_some_and(|id| held.contains(id)))
                .cloned()
                .collect();
            if kept.len() != self.picks.len() {
                self.picks = Rc::new(kept);
            }
            self.remix = self.visible && !self.picks.is_empty();
            if !self.remix {
                self.picks = Rc::new(Vec::new());
            }
        }
        if self.picks.is_empty() {
            self.picks = picks(&self.library, shelf, self.picks_seed, cx);
        }
        if self.picks.is_empty() && self.session.read(cx).features_of(shelf).has::<ShelfPicks>() {
            let found = shelf_tracks(&self.sections);
            if !found.is_empty() {
                self.picks = Rc::new(found);
                self.from_shelves = self.picks.clone();
            }
        }
        self.merge();
        self.keep_mix();
        cx.notify();
    }

    /// Keeps Quick picks mixed from the library with the feed this run kept whole, so the next
    /// run starts from them. Picks the provider sent are kept with its feed already.
    fn keep_mix(&mut self) {
        let Some((kept, feed)) = self.whole.as_ref() else {
            return;
        };
        if feed.picks.is_some()
            || self.restored
            || self.picks.is_empty()
            || Rc::ptr_eq(&self.picks, &self.mix_kept)
            || Rc::ptr_eq(&self.picks, &self.from_shelves)
        {
            return;
        }
        self.mix_kept = self.picks.clone();
        let kept = kept.clone();
        let feed = KeptFeed {
            mixed: Some(self.picks.as_ref().clone()),
            ..feed.clone()
        };
        drop(self.io.spawn_blocking(move || kept.keep(&feed)));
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
fn provisional(held: &Rc<Vec<Track>>, from_shelves: &Rc<Vec<Track>>) -> bool {
    !held.is_empty() && Rc::ptr_eq(held, from_shelves)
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

fn picks(library: &Entity<Library>, shelf: Shelf, seed: u64, cx: &App) -> Rc<Vec<Track>> {
    let tracks = library.read(cx).state(shelf).tracks();
    Rc::new(mixed_tracks(tracks, seed))
}

fn mixed_tracks(tracks: &[Track], seed: u64) -> Vec<Track> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut selected = tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.playable && track.id.is_some())
        .map(|(index, _)| index)
        .take(GROUP_SIZE)
        .collect::<Vec<_>>();
    let recent = selected.iter().copied().collect::<HashSet<_>>();
    let mut remaining = tracks
        .iter()
        .enumerate()
        .filter(|(index, track)| track.playable && track.id.is_some() && !recent.contains(index))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    random.shuffle(&mut remaining);

    let random_count = GROUP_SIZE.min(remaining.len());
    selected.extend(remaining.drain(..random_count));

    let mut artists = selected
        .iter()
        .map(|index| artist_key(&tracks[*index]))
        .collect::<HashSet<_>>();
    let mut fallback = Vec::new();
    let mut diverse_count = 0;
    for index in remaining {
        if diverse_count < GROUP_SIZE && artists.insert(artist_key(&tracks[index])) {
            selected.push(index);
            diverse_count += 1;
        } else {
            fallback.push(index);
        }
    }

    selected.extend(fallback.into_iter().take(LIMIT - selected.len()));
    let mut mixed = selected
        .into_iter()
        .map(|index| tracks[index].clone())
        .collect::<Vec<_>>();
    random.shuffle(&mut mixed);
    mixed
}

fn artist_key(track: &Track) -> &str {
    track
        .artist_refs
        .first()
        .map(|artist| {
            artist
                .id
                .as_ref()
                .map(ItemId::as_str)
                .unwrap_or(&artist.name)
        })
        .unwrap_or(&track.artists)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use music::{Album, ArtistRef, GenreItem, GenreSection, ItemId, Track, TrackId};

    use std::rc::Rc;

    use super::{GROUP_SIZE, LIMIT, mixed_tracks, provisional, shelf_tracks};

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

    #[test]
    fn only_picks_taken_from_the_shelves_give_way_to_saved_tracks() {
        let shelf = Rc::new(vec![track(0, 0, true)]);
        let same = shelf.clone();
        // the provider's own picks, equal in content but another list
        let provider = Rc::new(vec![track(0, 0, true)]);
        let none = Rc::new(Vec::new());

        assert!(provisional(&same, &shelf));
        assert!(!provisional(&provider, &shelf));
        assert!(!provisional(&none, &none));
    }

    #[test]
    fn mixed_selection_is_stable_and_has_no_duplicates() {
        let tracks = (0..60)
            .map(|index| track(index, index, true))
            .collect::<Vec<_>>();

        let first = mixed_tracks(&tracks, 42);
        let second = mixed_tracks(&tracks, 42);
        let ids = first
            .iter()
            .filter_map(|track| track.id.as_ref())
            .collect::<HashSet<_>>();

        assert_eq!(first, second);
        assert_eq!(first.len(), LIMIT);
        assert_eq!(ids.len(), LIMIT);
        for index in 0..GROUP_SIZE {
            let expected = format!("track-{index}");
            assert!(first.iter().any(|track| track.has_id(&expected)));
        }
    }

    #[test]
    fn mixed_selection_excludes_unavailable_tracks() {
        let tracks = (0..50)
            .map(|index| track(index, index, index % 2 == 0))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 7);

        assert_eq!(selected.len(), 25);
        assert!(selected.iter().all(|track| track.playable));
    }

    #[test]
    fn mixed_selection_adds_artist_variety() {
        let tracks = (0..64)
            .map(|index| track(index, index.saturating_sub(23), true))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 99);
        let artists = selected
            .iter()
            .map(|track| &track.artists)
            .collect::<HashSet<_>>();

        assert!(artists.len() > GROUP_SIZE);
    }

    #[test]
    fn shelf_tracks_take_each_playable_song_once_in_page_order() {
        let shelf = |items: Vec<GenreItem>| GenreSection {
            title: String::new(),
            items,
            more: None,
        };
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
