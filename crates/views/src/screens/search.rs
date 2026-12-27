use std::ops::Range;
use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight,
    MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, WeakEntity, Window, div, px,
    relative,
};
use i18n::t;
use input::{SEARCH_CONTEXT, SearchQueue};
use music::{Album, Playlist, SavedArtist, Track};
use state::{
    AlbumHit, Answer, ArtistHit, Genres, Hit, Kind, Musicat, Network, Outside, Playback,
    PlaylistHit, Search, Section,
};
use ui::ActiveTheme as _;
use ui::InSet as _;
use ui::{
    Activate, Button, Card, ClippedText, Deck, Deselect, InlineLinks, Label, Pinnable, Popup, Room,
    Scrollbar, Scroller, SelectLeft, SelectNext, SelectPrevious, SelectRight, TabBar, Text, clock,
    snapped, tabular,
};

use crate::chrome::{Chrome, Sides};
use crate::shared::ahead::CardAhead as _;
use crate::shared::album_grid::{CardGrid, CardLayout};
use crate::shared::artist_links::ArtistLinks as _;
use crate::shared::cards;
use crate::shared::hits::{HitActions as _, HitCard as _, KindName as _};
use crate::shared::menus::{Item, ItemMenu};
use crate::shared::page::Page;
use crate::shared::pins::Pinned as _;
use crate::shared::powerbar::Powerbar;
use crate::shared::shelves;
use crate::shared::tracks::{PlaybackStatus, playback_status};
use crate::shared::trouble;

/// How tall the band is where results fade out as they scroll up under what sits above them.
const FADE: Pixels = px(12.);
/// How many songs the All tab lists beside or under the best match.
const ALL_SONGS: usize = 3;
/// How much of the top band the best match takes beside the songs on a wide page.
const BEST_SHARE: f32 = 0.4;
/// The cover size of the best match card on wide and narrow pages, as a share of `metrics.cover`.
const BEST_ART_WIDE: f32 = 0.85;
const BEST_ART: f32 = 0.5;
const ROW_GAP: f32 = 0.25;

type Play = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// Which kind of search results the page shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Songs,
    Artists,
    Albums,
    Playlists,
}

impl Filter {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Songs,
        Self::Artists,
        Self::Albums,
        Self::Playlists,
    ];

    fn label(self) -> SharedString {
        match self {
            Self::All => t!("search-filter-all"),
            Self::Songs => t!("nav-songs"),
            Self::Artists => t!("search-artists"),
            Self::Albums => t!("nav-albums"),
            Self::Playlists => t!("nav-playlists"),
        }
    }

    fn matches(self, kind: Kind) -> bool {
        match self {
            Self::All => true,
            Self::Songs => kind == Kind::Song,
            Self::Artists => kind == Kind::Artist,
            Self::Albums => kind == Kind::Album,
            Self::Playlists => kind == Kind::Playlist,
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|&filter| filter == self)
            .unwrap_or(0)
    }

    fn step(self, delta: isize) -> Option<Self> {
        let next = self.index().checked_add_signed(delta)?;
        Self::ALL.get(next).copied()
    }
}

#[derive(Clone)]
enum HitMenu {
    Song(Box<Track>),
    Album(AlbumHit),
    Playlist(PlaylistHit),
    Artist(ArtistHit),
}

impl HitMenu {
    /// The menu target of `hit`.
    fn of(hit: &Hit) -> Option<Self> {
        match hit {
            Hit::Song(track) => Some(Self::Song(track.clone())),
            Hit::Album(album) => Some(Self::Album(album.clone())),
            Hit::Playlist(list) => Some(Self::Playlist(list.clone())),
            Hit::Artist(artist) if artist.id.is_some() => Some(Self::Artist(artist.clone())),
            Hit::Artist(_) => None,
        }
    }
}

/// Where a result stands in its list, which screen readers announce, and whether the
/// keyboard cursor is on it.
#[derive(Clone, Copy)]
struct ListSeat {
    index: usize,
    chosen: bool,
}

impl ListSeat {
    fn new(index: usize, chosen: bool) -> Self {
        Self { index, chosen }
    }
}

/// The grouped results shown on the All tab, ordered with best match and songs first and
/// playlists last.
struct AllGroups {
    best: Option<Hit>,
    songs: Vec<Hit>,
    artists: Vec<Hit>,
    albums: Vec<Hit>,
    playlists: Vec<Hit>,
    more_songs: bool,
    more_artists: bool,
    more_albums: bool,
    more_playlists: bool,
}

impl AllGroups {
    /// Collects the visible groups for the All tab from `search`, sizing each tile row to
    /// `columns`.
    fn from_search(search: &Search, columns: usize) -> Self {
        Self::from_parts(search.best(), search.column_hits(), columns)
    }

    fn from_parts(best: Option<&Hit>, rest: &[Hit], columns: usize) -> Self {
        let (mut songs, mut artists, mut albums, mut playlists) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut total_songs, mut total_artists, mut total_albums, mut total_playlists) =
            (0usize, 0usize, 0usize, 0usize);

        // The preview can place the page's best match anywhere in its own ranking.
        let best_key = best.map(Hit::key);
        for hit in rest {
            if best_key.as_ref().is_some_and(|key| hit.key() == *key) {
                continue;
            }
            let (bucket, total, cap) = match hit.kind() {
                Kind::Song => (&mut songs, &mut total_songs, ALL_SONGS),
                Kind::Artist => (&mut artists, &mut total_artists, columns),
                Kind::Album => (&mut albums, &mut total_albums, columns),
                Kind::Playlist => (&mut playlists, &mut total_playlists, columns),
            };
            *total += 1;
            if bucket.len() < cap {
                bucket.push(hit.clone());
            }
        }

        let extra =
            |filter: Filter| usize::from(best.is_some_and(|hit| filter.matches(hit.kind())));

        Self {
            best: best.cloned(),
            more_songs: total_songs + extra(Filter::Songs) > songs.len(),
            more_artists: total_artists + extra(Filter::Artists) > artists.len(),
            more_albums: total_albums + extra(Filter::Albums) > albums.len(),
            more_playlists: total_playlists + extra(Filter::Playlists) > playlists.len(),
            songs,
            artists,
            albums,
            playlists,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.best.is_some())
            + self.songs.len()
            + self.artists.len()
            + self.albums.len()
            + self.playlists.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn songs_start(&self) -> usize {
        usize::from(self.best.is_some())
    }

    fn artists_start(&self) -> usize {
        self.songs_start() + self.songs.len()
    }

    fn albums_start(&self) -> usize {
        self.artists_start() + self.artists.len()
    }

    fn playlists_start(&self) -> usize {
        self.albums_start() + self.albums.len()
    }

    fn hits(&self) -> impl Iterator<Item = &Hit> {
        self.best
            .iter()
            .chain(&self.songs)
            .chain(&self.artists)
            .chain(&self.albums)
            .chain(&self.playlists)
    }

    fn hit(&self, index: usize) -> Option<&Hit> {
        self.hits().nth(index)
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.hits().position(|hit| hit.key() == key)
    }

    /// One range per visible tile shelf, in display order. A missing category takes no slot.
    fn shelves(&self) -> impl DoubleEndedIterator<Item = Range<usize>> {
        [
            self.artists_start()..self.albums_start(),
            self.albums_start()..self.playlists_start(),
            self.playlists_start()..self.len(),
        ]
        .into_iter()
        .filter(|row| !row.is_empty())
    }

    /// The best match and each song are individual stops. Across shelves keep the same column,
    /// stopping at the last tile of a shorter row.
    fn move_down(&self, cursor: Option<usize>) -> Option<usize> {
        let Some(index) = cursor.filter(|&index| index < self.len()) else {
            return (!self.is_empty()).then_some(0);
        };
        if index < self.artists_start() {
            return Some((index + 1).min(self.len() - 1));
        }
        let mut rows = self.shelves();
        let row = rows.find(|row| row.contains(&index))?;
        Some(match rows.next() {
            Some(next) => (next.start + (index - row.start)).min(next.end - 1),
            None => index,
        })
    }

    fn move_up(&self, cursor: Option<usize>) -> Option<usize> {
        let index = cursor?;
        if index < self.artists_start() {
            return index.checked_sub(1);
        }
        let mut rows = self.shelves().rev();
        let row = rows.find(|row| row.contains(&index))?;
        match rows.next() {
            Some(prev) => Some((prev.start + (index - row.start)).min(prev.end - 1)),
            None => row.start.checked_sub(1),
        }
    }

    fn move_right(&self, cursor: usize, wide: bool) -> Option<usize> {
        if wide && cursor == 0 && self.best.is_some() && !self.songs.is_empty() {
            return Some(self.songs_start());
        }
        let row = self.shelves().find(|row| row.contains(&cursor))?;
        (cursor + 1 < row.end).then_some(cursor + 1)
    }

    fn move_left(&self, cursor: usize, wide: bool) -> Option<usize> {
        if wide
            && self.best.is_some()
            && (self.songs_start()..self.artists_start()).contains(&cursor)
        {
            return Some(0);
        }
        let row = self.shelves().find(|row| row.contains(&cursor))?;
        (cursor > row.start).then(|| cursor - 1)
    }

    /// On wide pages the best match and songs share a single child of the scroller.
    fn scroller_slot(&self, index: usize, wide: bool) -> Option<usize> {
        let split = !wide && self.best.is_some() && !self.songs.is_empty();
        if index < self.artists_start() {
            return Some(usize::from(split && index >= self.songs_start()));
        }
        let before = usize::from(self.artists_start() > 0) + usize::from(split);
        self.shelves()
            .position(|row| row.contains(&index))
            .map(|i| before + i)
    }
}

/// Browse genres before a search and show the submitted results by category.
pub(crate) struct SearchView {
    search: Entity<Search>,
    field: Entity<Powerbar>,
    genres: Entity<Genres>,
    playback: Entity<Playback>,
    playback_status: PlaybackStatus,
    filter: Filter,
    results: Entity<Scrollbar>,
    browsing: Entity<Scrollbar>,
    track_menu: ItemMenu,
    context_menu: Option<(HitMenu, Point<Pixels>)>,
    focus: FocusHandle,
    /// The results as one stop for Tab, inside the page's own focus, where the arrows walk the
    /// results as they do from anywhere on the page.
    results_focus: FocusHandle,
    cursor: Option<String>,
    columns: usize,
    /// Whether the results' own stop held the focus when the page last drew, so Tab arriving
    /// on it marks the first result once.
    results_held: bool,
    /// Whether the page was just reached again through history, so the result the mark stands
    /// on is brought into view once the results are laid out.
    returning: bool,
}

impl SearchView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.cursor = None;
        self.reset_scroll(cx);
        self.browsing
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        search: Entity<Search>,
        field: Entity<Powerbar>,
        genres: Entity<Genres>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&genres, |_, _, cx| cx.notify()).detach();
        cx.observe(&search, |this, _, cx| {
            this.track_menu.reset(cx);
            this.context_menu = None;
            this.reconcile_cursor(this.columns, cx);
            cx.notify();
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        let current_playback = playback_status(&playback, cx);
        cx.observe(&playback, |this, playback, cx| {
            if this.playback_status.changed(&playback, cx) {
                cx.notify();
            }
        })
        .detach();

        let me = cx.entity_id();
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(me));

        Self {
            search,
            field,
            genres,
            playback,
            playback_status: current_playback,
            filter: Filter::All,
            results: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(me)),
            browsing: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(me)),
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            context_menu: None,
            focus: cx.focus_handle(),
            results_focus: cx.focus_handle().tab_stop(true),
            cursor: None,
            columns: 1,
            results_held: false,
            returning: false,
        }
    }

    /// Focuses the search page so arrow keys, Enter and Escape walk the results.
    pub(crate) fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Gives the keyboard to the page reached again through history: to the results, where the
    /// mark stays on the result last opened, or while it browses to the page's first stop once it
    /// is drawn.
    pub(crate) fn come_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.query(cx).trim().is_empty() {
            window.focus(&self.focus, cx);
            window.on_next_frame(|window, cx| {
                ui::enter_region(ui::Region::Page, false, window, cx);
            });
            return;
        }
        log::debug!(
            target: "focus",
            "focus: back on the search results, mark on {:?}",
            self.cursor
        );
        // the results held the keyboard as the result opened, so they take it afresh: the mark
        // stays on that result, or marks the first when it is gone
        self.results_held = false;
        self.returning = true;
        window.focus(&self.results_focus, cx);
        cx.notify();
    }

    /// Takes the keyboard from the title bar's field once Escape leaves it: the results when
    /// the mark stands on one of them, and otherwise the page's first stop.
    pub(crate) fn take_from_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let marked = !self.query(cx).trim().is_empty()
            && self.cursor.is_some()
            && self.results_focus.is_rendered(window);
        log::debug!(target: "focus", "focus: from the search field, results marked {marked}");
        if marked {
            window.focus(&self.results_focus, cx);
        } else if !ui::enter_region(ui::Region::Page, false, window, cx) {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// Focuses the title bar field for an explicit search.
    pub(crate) fn focus_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.field
            .update(cx, |field, cx| field.focus_field(window, cx));
    }

    /// Clears the submitted search and returns to the genre browser.
    fn browse_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_for("", None, cx);
        self.focus_field(window, cx);
    }

    /// The query currently submitted to this search page, or empty while browsing.
    fn query<'a>(&self, cx: &'a App) -> &'a str {
        self.search.read(cx).query()
    }

    /// Runs the full search for `query`, adopting completed results from `quick` when available
    /// and otherwise querying immediately without typing debounce. A new query resets the filter
    /// back to All and scrolls back to the top; an empty query clears results and returns to
    /// Browse.
    pub(crate) fn search_for(
        &mut self,
        query: &str,
        quick: Option<&Entity<Search>>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = query.trim();
        if self.search.read(cx).query() != trimmed {
            self.filter = Filter::All;
            self.cursor = None;
            self.reset_scroll(cx);
        }
        self.search
            .update(cx, |search, cx| search.submit(trimmed, quick, cx));
        self.field
            .update(cx, |field, cx| field.set_query(trimmed.to_owned(), cx));
        cx.notify();
    }

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.cursor = None;
        self.context_menu = None;
        self.track_menu.reset(cx);
        self.reset_scroll(cx);
        cx.notify();
    }

    fn reset_scroll(&self, cx: &mut App) {
        self.results.update(cx, |bar, _| bar.place(Pixels::ZERO));
    }

    /// Moves focus onto the results container after playback starts so Space pauses playback
    /// instead of typing into an external input such as the title bar. The results' own stop
    /// keeps the focus it holds.
    fn take_focus(&self, window: &mut Window, cx: &mut App) {
        if !self.focus.is_focused(window) && !self.results_focus.is_focused(window) {
            window.focus(&self.focus, cx);
        }
    }

    fn grid_layout(&self, window: &Window, cx: &App) -> CardLayout {
        let pad = cx.theme().metrics.inset;
        CardGrid::layout(Page::span(window, pad * 2., cx), window)
    }

    /// Every hit matching `filter`, keeping the best match in its category while still picking
    /// up early preview results as they arrive.
    fn filtered_hits(&self, filter: Filter, cx: &App) -> Vec<Hit> {
        let search = self.search.read(cx);
        filtered_hits(filter, search.best(), search.column_hits())
    }

    /// Resolves the keyboard cursor against the currently visible results, clearing it if the
    /// query is empty, failed, or the selected hit is no longer visible.
    fn reconcile_cursor(&mut self, columns: usize, cx: &App) -> Option<usize> {
        if self.query(cx).trim().is_empty() || self.failed(true, cx) {
            self.cursor = None;
            return None;
        }
        let search = self.search.read(cx);
        reconcile_cursor(
            &mut self.cursor,
            self.filter,
            search.best(),
            search.column_hits(),
            columns,
        )
    }

    /// Whether the search or browse failure screen is currently replacing the results.
    fn failed(&self, asked: bool, cx: &App) -> bool {
        if Musicat::global(cx).session.read(cx).local_only() {
            return asked && self.search.read(cx).error().is_some();
        }
        Network::lost(cx)
            || match asked {
                true => self.search.read(cx).error().is_some(),
                false => self.genres.read(cx).error().is_some(),
            }
    }

    pub(crate) fn select_next(
        &mut self,
        _: &SelectNext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.query(cx).trim().is_empty() || self.failed(true, cx) {
            self.cursor = None;
            return;
        }
        let columns = self.grid_layout(window, cx).columns.max(1);
        self.columns = columns;
        let current = self.reconcile_cursor(columns, cx);
        let next = match self.filter {
            Filter::All => {
                let groups = AllGroups::from_search(self.search.read(cx), columns);
                groups
                    .move_down(current)
                    .and_then(|index| groups.hit(index).map(|hit| (index, hit.key())))
            }
            Filter::Songs => {
                let hits = self.filtered_hits(Filter::Songs, cx);
                grid_down(current, hits.len(), 1)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
            filter => {
                let hits = self.filtered_hits(filter, cx);
                grid_down(current, hits.len(), columns)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
        };
        let Some((index, key)) = next else {
            return;
        };
        self.cursor = Some(key);
        self.take_focus(window, cx);
        self.reveal(index, window, cx);
        cx.notify();
    }

    pub(crate) fn select_previous(
        &mut self,
        _: &SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.query(cx).trim().is_empty() || self.failed(true, cx) {
            self.cursor = None;
            return;
        }
        let columns = self.grid_layout(window, cx).columns.max(1);
        self.columns = columns;
        let Some(current) = self.reconcile_cursor(columns, cx) else {
            return;
        };
        let next = match self.filter {
            Filter::All => {
                let groups = AllGroups::from_search(self.search.read(cx), columns);
                groups
                    .move_up(Some(current))
                    .and_then(|index| groups.hit(index).map(|hit| (index, hit.key())))
            }
            Filter::Songs => {
                let hits = self.filtered_hits(Filter::Songs, cx);
                grid_up(Some(current), 1)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
            filter => {
                let hits = self.filtered_hits(filter, cx);
                grid_up(Some(current), columns)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
        };
        self.take_focus(window, cx);
        match next {
            Some((index, key)) => {
                self.cursor = Some(key);
                self.reveal(index, window, cx);
            }
            None => self.cursor = None,
        }
        cx.notify();
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.step_horizontal(false, window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.step_horizontal(true, window, cx);
    }

    /// Steps across filter tabs when no horizontal result is active, or moves across tile rows
    /// and the wide best-match/songs top band otherwise.
    fn step_horizontal(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.query(cx).trim().is_empty() || self.failed(true, cx) {
            self.cursor = None;
            return;
        }
        let columns = self.grid_layout(window, cx).columns.max(1);
        self.columns = columns;
        let current = self.reconcile_cursor(columns, cx);
        let Some(current) = current.filter(|_| self.filter != Filter::Songs) else {
            let delta = match forward {
                true => 1,
                false => -1,
            };
            if let Some(next) = self.filter.step(delta) {
                self.set_filter(next, cx);
            }
            return;
        };
        let next = match (self.filter, forward) {
            (Filter::All, true) => {
                let groups = AllGroups::from_search(self.search.read(cx), columns);
                groups
                    .move_right(current, is_wide(window, cx))
                    .and_then(|index| groups.hit(index).map(|hit| (index, hit.key())))
            }
            (Filter::All, false) => {
                let groups = AllGroups::from_search(self.search.read(cx), columns);
                groups
                    .move_left(current, is_wide(window, cx))
                    .and_then(|index| groups.hit(index).map(|hit| (index, hit.key())))
            }
            (Filter::Songs, _) => None,
            (filter, true) => {
                let hits = self.filtered_hits(filter, cx);
                grid_right(current, hits.len(), columns)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
            (filter, false) => {
                let hits = self.filtered_hits(filter, cx);
                grid_left(current, columns)
                    .and_then(|index| hits.get(index).map(|hit| (index, hit.key())))
            }
        };
        if let Some((index, key)) = next {
            self.cursor = Some(key);
            self.take_focus(window, cx);
            self.reveal(index, window, cx);
            cx.notify();
        }
    }

    /// The hit currently under the keyboard cursor, if any.
    fn selected_hit(&mut self, window: &Window, cx: &App) -> Option<Hit> {
        let columns = self.grid_layout(window, cx).columns.max(1);
        self.columns = columns;
        let index = self.reconcile_cursor(columns, cx)?;
        match self.filter {
            Filter::All => AllGroups::from_search(self.search.read(cx), columns)
                .hit(index)
                .cloned(),
            filter => self.filtered_hits(filter, cx).get(index).cloned(),
        }
    }

    fn activate_hit(&mut self, _: &Activate, window: &mut Window, cx: &mut Context<Self>) {
        if self.failed(true, cx) {
            return;
        }
        if let Some(hit) = self.selected_hit(window, cx) {
            self.open_hit(hit, cx);
        }
    }

    /// Shift+Enter: queues the song under the keyboard cursor.
    fn queue_hit(&mut self, _: &SearchQueue, window: &mut Window, cx: &mut Context<Self>) {
        if self.failed(true, cx) {
            return;
        }
        let Some(hit) = self.selected_hit(window, cx) else {
            return;
        };
        let Hit::Song(track) = &hit else {
            return;
        };
        let track = track.as_ref().clone();
        hit.remember(cx);
        self.playback
            .update(cx, |playback, cx| playback.enqueue(track, cx));
    }

    /// What choosing a hit does: a song pauses and resumes when it is the one loaded and starts
    /// otherwise, and anything else opens its page. Either way the hit moves to the top of the
    /// search history.
    fn open_hit(&mut self, hit: Hit, cx: &mut Context<Self>) {
        match hit {
            Hit::Song(_) => hit.toggle(&self.playback, cx),
            Hit::Artist(_) | Hit::Album(_) | Hit::Playlist(_) => {
                hit.remember(cx);
                hit.open_page(cx);
            }
        }
    }

    fn deselect_hit(&mut self, _: &Deselect, window: &mut Window, cx: &mut Context<Self>) {
        let columns = self.grid_layout(window, cx).columns.max(1);
        self.columns = columns;
        self.reconcile_cursor(columns, cx);
        if self.cursor.take().is_none() {
            cx.propagate();
            return;
        }
        cx.notify();
    }

    /// Scrolls the active results list so the row or group under the keyboard cursor is visible.
    fn reveal(&self, index: usize, window: &Window, cx: &mut App) {
        let grid = self.grid_layout(window, cx);
        let columns = grid.columns.max(1);
        let theme = *cx.theme();
        self.results.update(cx, |bar, cx| {
            let visible = bar.scroll().bounds().size.height - Chrome::track_bottom(cx) - FADE;
            match self.filter {
                Filter::All => {
                    let groups = AllGroups::from_search(self.search.read(cx), columns);
                    if let Some(slot) = groups.scroller_slot(index, is_wide(window, cx)) {
                        bar.place(bar.scroll().offset().y);
                        bar.scroll().scroll_to_item(slot);
                    }
                }
                Filter::Songs => {
                    let height = snapped(theme.metrics.list_row, window);
                    reveal_row(bar, index, height, theme.font_size * ROW_GAP, visible);
                }
                Filter::Artists | Filter::Albums | Filter::Playlists => {
                    let height = Card::tile_height(grid.card, window, cx);
                    reveal_row(
                        bar,
                        index / columns,
                        height,
                        theme.metrics.pad * 2.,
                        visible,
                    );
                }
            }
        });
    }

    /// Builds a result card as either a list row (`tile = None`) or a grid tile (`Some(width)`).
    fn hit_card(
        &self,
        hit: &Hit,
        tile: Option<Pixels>,
        seat: ListSeat,
        me: &WeakEntity<Self>,
        cx: &App,
    ) -> Card {
        let ListSeat { index, chosen } = seat;
        let current = self.current(hit);

        hit.card(index, false, current, cx)
            .when_some(tile, |card, width| {
                card.tile(width).flat().weight(FontWeight::SEMIBOLD).hint()
            })
            .when(opens(hit), |card| card.press(pressed(hit, me)))
            .when_some(self.transport(hit, me, cx), |card, (playing, play)| {
                card.play(playing, play)
            })
            .when_some(HitMenu::of(hit), |card, target| card.menu(menu(target, me)))
            .chosen(chosen)
            .set_index(index)
            .when(chosen, |card| card.aria_active_descendant())
    }

    /// Whether `hit` is the song loaded in the player now, playing or paused.
    fn current(&self, hit: &Hit) -> bool {
        hit.plays()
            .is_some_and(|id| Some(id) == self.playback_status.0)
    }

    /// The play button of a hit. Playing from it files the hit in the search history, as opening
    /// it would, and hands focus to the page.
    fn transport(&self, hit: &Hit, me: &WeakEntity<Self>, cx: &App) -> Option<(bool, Play)> {
        let playing = match hit {
            Hit::Song(_) => self.current(hit) && self.playback_status.1 == Some(true),
            Hit::Artist(_) | Hit::Album(_) | Hit::Playlist(_) => {
                self.playback.read(cx).engaged(&hit.origin()?, cx)
            }
        };
        let me = me.clone();
        let hit = hit.clone();
        let play: Play = Box::new(move |_, window, cx| {
            me.update(cx, |this, cx| {
                hit.toggle(&this.playback, cx);
                this.take_focus(window, cx);
            })
            .ok();
        });

        Some((playing, play))
    }

    /// The filter pill bar shown above submitted search results.
    fn filter_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        TabBar::segmented(
            "search-filters",
            Filter::ALL
                .into_iter()
                .map(|filter| (filter, filter.label())),
            self.filter,
            cx.listener(|this, filter: &Filter, window, cx| {
                // a tab chosen with the keys keeps the focus on the strip
                if !window.last_input_was_keyboard() {
                    this.take_focus(window, cx);
                }
                this.set_filter(*filter, cx);
            }),
        )
        .name(t!("search-filters"))
        .reveal(Some(self.filter.index()))
        .reachable()
        .max_w_full()
        .into_any_element()
    }

    /// The featured best match section on the All tab.
    fn best_section(&self, hit: &Hit, wide: bool, chosen: bool, cx: &Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let (kind, title, artists, fallback) = match hit {
            Hit::Song(track) => (
                Kind::Song,
                track.name.clone(),
                &*track.artist_refs,
                "icons/music.svg",
            ),
            Hit::Artist(artist) => (
                Kind::Artist,
                artist.name.clone(),
                &[][..],
                ui::PinKind::Artist.icon(),
            ),
            Hit::Album(album) => (
                Kind::Album,
                album.name.clone(),
                &album.artist_refs[..],
                "icons/disc-3.svg",
            ),
            Hit::Playlist(list) => (Kind::Playlist, list.name.clone(), &[][..], "icons/list.svg"),
        };
        let art = theme.metrics.cover
            * match wide {
                true => BEST_ART_WIDE,
                false => BEST_ART,
            };
        let me = cx.entity().downgrade();
        let noun = kind.noun();
        let meta = hit.meta(false);
        let song = match hit {
            Hit::Song(track) => Some(track.as_ref()),
            _ => None,
        };
        let card = cards::marked_local(Card::new("best", title), hit.marks_local(cx))
            .art(art)
            .cover(cover(hit))
            .fallback(fallback)
            .when(matches!(kind, Kind::Artist), Card::circle)
            .when(
                matches!(hit, Hit::Song(track) if track.explicit),
                Card::explicit,
            )
            .when_some(song, cards::marked_soundcloud)
            .when(self.current(hit), |card| card.tint(theme.primary))
            .size(Text::Title)
            .weight(FontWeight::BOLD)
            .when(song.is_none() || !meta.is_empty(), |card| {
                card.meta(div().flex().min_w_0().gap_1().map(|line| {
                    if song.is_none() && (meta == noun || meta.is_empty()) {
                        return line.child(noun.clone());
                    }
                    line.when(song.is_none(), |this| {
                        this.child(div().flex_none().child(kind.tag()))
                    })
                    .child(
                        InlineLinks::artists(
                            "best-artist-link",
                            artists,
                            meta,
                            theme.muted_foreground,
                        )
                        .truncate(),
                    )
                }))
            })
            .gap_4()
            .p_4()
            .bg(match chosen {
                true => theme.table_active,
                false => theme.secondary,
            })
            .chosen(chosen)
            .when(chosen, |card| card.aria_active_descendant())
            .when_some(self.transport(hit, &me, cx), |card, (playing, play)| {
                card.play(playing, play)
            })
            .when_some(hit.pin(), Pinnable::pin)
            .when(opens(hit), |card| card.press(pressed(hit, &me)))
            .when_some(hit.peek(), |card, peek| card.reads_ahead(peek))
            .when_some(HitMenu::of(hit), |card, target| {
                card.menu(menu(target, &me))
            })
            .description(noun);

        div()
            .flex()
            .flex_col()
            .gap_3()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_h(theme.metrics.control_small)
                    .child(
                        Label::new(t!("search-best-match"))
                            .title()
                            .heading("search-best-heading", 2),
                    ),
            )
            .child(card)
            .into_any_element()
    }

    /// A section heading paired with an optional Show all button that jumps to `filter`.
    fn group_header(
        &self,
        id: &'static str,
        title: SharedString,
        more: Option<Filter>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let more_name = title.clone();
        div()
            .flex()
            .items_center()
            .justify_between()
            .min_h(cx.theme().metrics.control_small)
            .gap_2()
            .child(Label::new(title).title().heading(id, 2))
            .when_some(more, |this, filter| {
                this.child(
                    Button::new(("search-show-all", filter.index()))
                        .ghost()
                        .small()
                        .label(t!("common-show-all"))
                        .name(t!("common-open-named", name = more_name.as_ref()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.take_focus(window, cx);
                            this.set_filter(filter, cx);
                        })),
                )
            })
            .into_any_element()
    }

    /// The top songs group on the All tab.
    fn all_songs_section(
        &self,
        songs: &[Hit],
        start: usize,
        more: bool,
        cursor: Option<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = t!("nav-songs");
        let me = cx.entity().downgrade();
        let total = songs.len();
        let list = div()
            .id("search-all-songs")
            .role(Role::ListBox)
            .set_size(total)
            .aria_label(title.clone())
            .flex()
            .flex_col()
            .gap(cx.theme().font_size * ROW_GAP)
            .children(songs.iter().enumerate().map(|(index, hit)| {
                let chosen = cursor == Some(start + index);
                self.hit_card(hit, None, ListSeat::new(index, chosen), &me, cx)
            }));

        div()
            .flex()
            .flex_col()
            .gap_3()
            .min_w_0()
            .child(self.group_header(
                "search-songs-heading",
                title,
                more.then_some(Filter::Songs),
                cx,
            ))
            .child(list)
            .into_any_element()
    }

    /// One horizontal tile row (Artists, Albums, or Playlists) on the All tab.
    fn tile_group(
        &self,
        filter: Filter,
        groups: &AllGroups,
        layout: CardLayout,
        cursor: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (hits, start, more, heading_id, list_id) = match filter {
            Filter::Artists => (
                &groups.artists,
                groups.artists_start(),
                groups.more_artists,
                "search-artists-heading",
                "search-all-artists",
            ),
            Filter::Albums => (
                &groups.albums,
                groups.albums_start(),
                groups.more_albums,
                "search-albums-heading",
                "search-all-albums",
            ),
            Filter::Playlists => (
                &groups.playlists,
                groups.playlists_start(),
                groups.more_playlists,
                "search-playlists-heading",
                "search-all-playlists",
            ),
            Filter::All | Filter::Songs => return None,
        };
        if hits.is_empty() {
            return None;
        }
        let title = filter.label();
        let me = cx.entity().downgrade();
        let total = hits.len();
        let cards: Vec<AnyElement> = hits
            .iter()
            .enumerate()
            .map(|(index, hit)| {
                let chosen = cursor == Some(start + index);
                self.hit_card(
                    hit,
                    Some(layout.card),
                    ListSeat::new(index, chosen),
                    &me,
                    cx,
                )
                .into_any_element()
            })
            .collect();

        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_3()
                .child(self.group_header(heading_id, title.clone(), more.then_some(filter), cx))
                .child(
                    div()
                        .id(list_id)
                        .role(Role::ListBox)
                        .set_size(total)
                        .aria_label(title)
                        .child(CardGrid::new(layout).children(cards)),
                )
                .into_any_element(),
        )
    }

    /// The grouped All results view: best match and top songs prominent at the top, followed
    /// by artists, albums, playlists lower, and outside services at the bottom.
    fn all_results(&self, gutter: Sides, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let layout = self.grid_layout(window, cx);
        let wide = is_wide(window, cx);
        let groups = AllGroups::from_search(self.search.read(cx), layout.columns.max(1));
        let outside = self.outside(cx);

        if groups.is_empty() {
            return self.empty_results("search-all", gutter, outside, cx);
        }

        let cursor = self.cursor.as_deref().and_then(|key| groups.position(key));
        let mut children: Vec<AnyElement> = Vec::new();
        let best_chosen = cursor == Some(0);
        match (&groups.best, groups.songs.is_empty(), wide) {
            (Some(best), false, true) => {
                children.push(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .gap_6()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .w(relative(BEST_SHARE))
                                .min_w_0()
                                .child(self.best_section(best, true, best_chosen, cx)),
                        )
                        .child(div().flex().flex_col().flex_1().min_w_0().child(
                            self.all_songs_section(
                                &groups.songs,
                                groups.songs_start(),
                                groups.more_songs,
                                cursor,
                                cx,
                            ),
                        ))
                        .into_any_element(),
                );
            }
            _ => {
                if let Some(best) = &groups.best {
                    children.push(
                        div()
                            .flex_none()
                            .child(self.best_section(best, false, best_chosen, cx))
                            .into_any_element(),
                    );
                }
                if !groups.songs.is_empty() {
                    children.push(
                        div()
                            .flex_none()
                            .child(self.all_songs_section(
                                &groups.songs,
                                groups.songs_start(),
                                groups.more_songs,
                                cursor,
                                cx,
                            ))
                            .into_any_element(),
                    );
                }
            }
        }

        children.extend(
            [Filter::Artists, Filter::Albums, Filter::Playlists]
                .into_iter()
                .filter_map(|filter| self.tile_group(filter, &groups, layout, cursor, cx)),
        );
        if let Some(outside) = outside {
            children.push(div().flex_none().child(outside).into_any_element());
        }

        div()
            .id("search-all-results")
            .flex_1()
            .min_h_0()
            .mt(-FADE)
            .child(
                Scroller::new("search-all", &self.results)
                    .bottom_inset(Chrome::track_bottom(cx))
                    .top_inset(Chrome::sheet_corners(cx).top_right)
                    .fade_top(FADE)
                    .flex()
                    .flex_col()
                    .gap_6()
                    .map(|this| gutter.pad(this))
                    .pb(cx.theme().metrics.inset)
                    .children(children),
            )
            .into_any_element()
    }

    /// The virtualized Songs tab, followed by outside song results.
    fn songs_results(&self, gutter: Sides, window: &Window, cx: &Context<Self>) -> AnyElement {
        let hits = Rc::new(self.filtered_hits(Filter::Songs, cx));
        let outside = self.outside(cx);
        if hits.is_empty() {
            return self.empty_results("search-songs", gutter, outside, cx);
        }

        let label = t!("nav-songs");
        let theme = *cx.theme();
        let row = snapped(theme.metrics.list_row, window);
        let total = hits.len();
        let cursor = self
            .cursor
            .as_deref()
            .and_then(|key| hits.iter().position(|hit| hit.key() == key));
        let me = cx.entity().downgrade();
        let deck = Deck::new("search-songs-deck")
            .rows((0..total).map(|_| row))
            .gap(theme.font_size * ROW_GAP)
            .draw(move |index, _, cx| {
                let Some(view) = me.upgrade() else {
                    return div().into_any_element();
                };
                let Some(hit) = hits.get(index) else {
                    return div().into_any_element();
                };
                let this = view.read(cx);
                this.hit_card(
                    hit,
                    None,
                    ListSeat::new(index, cursor == Some(index)),
                    &view.downgrade(),
                    cx,
                )
                .into_any_element()
            });

        div()
            .id("search-songs-results")
            .role(Role::ListBox)
            .set_size(total)
            .aria_label(label)
            .flex_1()
            .min_h_0()
            .mt(-FADE)
            .child(sheet(
                "search-songs",
                &self.results,
                gutter,
                deck,
                outside,
                cx,
            ))
            .into_any_element()
    }

    /// A virtualized card-grid tab for Artists, Albums, or Playlists.
    fn grid_results(
        &self,
        filter: Filter,
        gutter: Sides,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = match filter {
            Filter::Artists => "search-artists",
            Filter::Albums => "search-albums",
            _ => "search-playlists",
        };
        let hits = Rc::new(self.filtered_hits(filter, cx));
        if hits.is_empty() {
            return self.empty_results(id, gutter, None, cx);
        }

        let layout = self.grid_layout(window, cx);
        let columns = layout.columns.max(1);
        let total = hits.len();
        let rows = total.div_ceil(columns);
        let height = Card::tile_height(layout.card, window, cx);
        let gap = cx.theme().metrics.pad * 2.;
        let cursor = self
            .cursor
            .as_deref()
            .and_then(|key| hits.iter().position(|hit| hit.key() == key));
        let me = cx.entity().downgrade();
        let deck = Deck::new(format!("{id}-deck"))
            .rows(std::iter::repeat_n(height, rows))
            .gap(gap)
            .draw(move |row, _, cx| {
                let Some(view) = me.upgrade() else {
                    return div().into_any_element();
                };
                let this = view.read(cx);
                let holder = view.downgrade();
                let start = row * columns;
                let end = (start + columns).min(total);
                let cards = (start..end).filter_map(|seat| {
                    let hit = hits.get(seat)?;
                    Some(
                        this.hit_card(
                            hit,
                            Some(layout.card),
                            ListSeat::new(seat, cursor == Some(seat)),
                            &holder,
                            cx,
                        )
                        .into_any_element(),
                    )
                });
                CardGrid::new(layout).children(cards).into_any_element()
            });

        div()
            .id(SharedString::from(format!("{id}-results")))
            .role(Role::ListBox)
            .set_size(total)
            .aria_label(filter.label())
            .flex_1()
            .min_h_0()
            .mt(-FADE)
            .child(sheet(id, &self.results, gutter, deck, None, cx))
            .into_any_element()
    }

    /// The empty or searching state for a tab, keeping outside results scrollable underneath
    /// when any are present.
    fn empty_results(
        &self,
        id: &'static str,
        gutter: Sides,
        outside: Option<AnyElement>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let title = match self.search.read(cx).is_loading() {
            true => t!("search-outside-waiting"),
            false => t!("search-no-matches"),
        };
        let empty = Label::new(title)
            .vacant()
            .flex_none()
            .status(SharedString::from(format!("{id}-empty")));
        if outside.is_none() {
            return div()
                .flex_1()
                .min_h_0()
                .map(|this| gutter.pad(this))
                .child(empty)
                .into_any_element();
        }
        div()
            .id(SharedString::from(format!("{id}-only")))
            .flex_1()
            .min_h_0()
            .mt(-FADE)
            .child(sheet(id, &self.results, gutter, empty, outside, cx))
            .into_any_element()
    }

    /// The sections of the services outside the signed-in account, under its own results.
    /// Each loads on its own, so one still waiting or failed leaves the others and the
    /// account's results as they are.
    fn outside(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let sections = self.search.read(cx).sections();
        if sections.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap_6()
                .pt_2()
                .children(sections.iter().map(|section| self.section(section, cx)))
                .into_any_element(),
        )
    }

    /// One outside service's section: its name, then its results or why there are none.
    fn section(&self, section: &Section, cx: &Context<Self>) -> AnyElement {
        let outside = section.outside;
        let label = t!("search-outside", source = outside.name);
        let heading = Label::new(label.clone())
            .eyebrow()
            .heading(
                SharedString::from(format!("search-outside-{}", outside.kind)),
                2,
            )
            .pb_1();
        let status = |words: SharedString| {
            Label::new(words)
                .vacant()
                .status(SharedString::from(format!(
                    "search-outside-{}-status",
                    outside.kind
                )))
                .into_any_element()
        };
        let body = match &section.answer {
            Answer::Waiting => status(t!("search-outside-waiting")),
            Answer::Failed => status(t!("search-outside-failed", source = outside.name)),
            Answer::Found(tracks) if tracks.is_empty() => status(t!("search-no-matches")),
            Answer::Found(tracks) => div()
                .id(SharedString::from(format!(
                    "search-outside-{}-list",
                    outside.kind
                )))
                .role(Role::ListBox)
                .set_size(tracks.len())
                .aria_label(label)
                .flex()
                .flex_col()
                .gap_1()
                .children(
                    tracks
                        .iter()
                        .enumerate()
                        .map(|(place, track)| self.outside_card(outside, track, place, cx)),
                )
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading)
            .child(body)
            .into_any_element()
    }

    /// A song of an outside service. It plays in the player and the queue through the
    /// service's guest engine, by the service's own id, and its menu only queues it, since
    /// nothing else about it can be asked of the signed-in account.
    fn outside_card(
        &self,
        outside: Outside,
        track: &Track,
        place: usize,
        cx: &Context<Self>,
    ) -> Card {
        let theme = cx.theme();
        let me = cx.entity().downgrade();
        let current = track.id.is_some() && track.id == self.playback_status.0;
        let playing = current && self.playback_status.1 == Some(true);
        let artists = SharedString::from(track.artists.clone());
        let start = {
            let me = me.clone();
            let track = track.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                me.update(cx, |this, cx| {
                    this.playback.update(cx, |playback, cx| match current {
                        true => playback.toggle_play(cx),
                        false => playback.play_radio(&track, cx),
                    });
                    this.take_focus(window, cx);
                })
                .ok();
            }
        };
        let start = Rc::new(start);
        let press = start.clone();
        let play: Play = Box::new(move |event, window, cx| start(event, window, cx));
        cards::marked_soundcloud(Card::new((outside.kind, place), track.name.clone()), track)
            .cover(track.cover.as_deref().map(str::to_owned))
            .fallback("icons/music.svg")
            .when(current, |card| card.tint(theme.primary))
            .when(track.explicit, Card::explicit)
            .trailing(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground)
                    .font_features(tabular())
                    .child(clock(track.duration)),
            )
            .meta(ClippedText::new("meta", artists))
            .when(track.playable, |card| {
                card.play(playing, play)
                    .press(move |event, window, cx| press(event, window, cx))
            })
            .menu(menu(HitMenu::Song(Box::new(track.clone())), &me))
            .set_index(place)
            .aria_description(t!("search-outside-plays", source = outside.name))
    }

    /// Local queries can be retried regardless of connectivity. Only streaming needs the
    /// network failure screen or the genre browser.
    fn failure(&self, asked: bool, gutter: Sides, cx: &Context<Self>) -> Option<AnyElement> {
        let local = Musicat::global(cx).session.read(cx).local_only();
        if local && !asked {
            return None;
        }
        let offline = !local && Network::lost(cx);
        let (id, reason, retry) = match asked {
            true => {
                let reason = match offline {
                    true => None,
                    false => Some(self.search.read(cx).error()?.to_owned()),
                };
                let search = self.search.clone();
                let query = search.read(cx).query().to_owned();
                let retry: Box<dyn Fn(&mut App)> = Box::new(move |cx| {
                    search.update(cx, |search, cx| search.submit(&query, None, cx));
                });
                ("search-lost", reason, retry)
            }
            false => {
                let reason = match offline {
                    true => None,
                    false => Some(self.genres.read(cx).error()?.to_owned()),
                };
                let genres = self.genres.clone();
                let retry: Box<dyn Fn(&mut App)> = Box::new(move |cx| {
                    genres.update(cx, |genres, cx| genres.load(cx));
                });
                ("search-browse-lost", reason, retry)
            }
        };

        let vacancy = match local {
            true => trouble::local_failure(id, move |_, _, cx| retry(cx)),
            false if asked => {
                trouble::search_lost(id, reason.as_deref(), move |_, _, cx| retry(cx), cx)
            }
            false => trouble::lost(
                id,
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| retry(cx),
                cx,
            ),
        };
        Some(
            vacancy
                .flex_1()
                .min_h_0()
                .map(|this| gutter.pad(this))
                .into_any_element(),
        )
    }

    /// The genre directory shown while no query is active.
    fn browse(&self, gutter: Sides, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let found = self.genres.read(cx).genres();
        let pad = cx.theme().metrics.inset;
        let width = Page::content_width(window, pad * 2., cx);
        if found.is_empty() {
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .map(|this| gutter.pad(this))
                .into_any_element();
        }
        let plates = shelves::grid(
            "genre",
            t!("search-browse"),
            found,
            width,
            &self.browsing,
            window,
            cx,
        );

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(div().map(|this| gutter.pad(this)).child({
                Label::new(t!("search-browse"))
                    .title()
                    .heading("search-browse-heading", 2)
            }))
            .child(
                Scroller::new("search-browse", &self.browsing)
                    .hold()
                    .bottom_inset(Chrome::track_bottom(cx))
                    .top_inset(Chrome::sheet_corners(cx).top_right)
                    .fade_top(FADE)
                    .map(|this| gutter.pad(this))
                    .pb(pad)
                    .child(plates),
            )
            .into_any_element()
    }
}

impl Focusable for SearchView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pad = cx.theme().metrics.inset;
        let gutter = Chrome::snapped_sides(pad, window, cx);
        let asked = !self.query(cx).trim().is_empty();
        let context_menu = self.context_menu.clone().map(|(target, position)| {
            let menu = match target {
                HitMenu::Song(track) => self.track_menu.for_track(&track, cx),
                HitMenu::Album(hit) => Item::Album(album_of(&hit, cx)).menu(
                    &self.track_menu,
                    self.playback.clone(),
                    false,
                    cx,
                ),
                HitMenu::Playlist(hit) => Item::Playlist(playlist_of(&hit, cx)).menu(
                    &self.track_menu,
                    self.playback.clone(),
                    false,
                    cx,
                ),
                HitMenu::Artist(hit) => Item::Artist(artist_of(&hit, cx)).menu(
                    &self.track_menu,
                    self.playback.clone(),
                    false,
                    cx,
                ),
            };

            Popup::new(position, menu).on_close(cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }))
        });

        let failure = self.failure(asked, gutter, cx);
        let show_filters = asked && failure.is_none();
        if show_filters {
            let columns = self.grid_layout(window, cx).columns.max(1);
            self.columns = columns;
            let marked = self.reconcile_cursor(columns, cx);
            if std::mem::take(&mut self.returning)
                && let Some(index) = marked
            {
                self.reveal(index, window, cx);
            }
        } else {
            self.cursor = None;
        }
        // Tab coming onto the results marks the first of them, as Down from the title bar's
        // field does
        let held = show_filters && self.results_focus.is_focused(window);
        if held && !self.results_held && self.cursor.is_none() && window.last_input_was_keyboard() {
            cx.defer_in(window, |this, window, cx| {
                this.select_next(&SelectNext, window, cx)
            });
        }
        self.results_held = held;
        let body = match failure {
            Some(failure) => failure,
            None if !asked => self.browse(gutter, window, cx),
            None => match self.filter {
                Filter::All => self.all_results(gutter, window, cx),
                Filter::Songs => self.songs_results(gutter, window, cx),
                filter => self.grid_results(filter, gutter, window, cx),
            },
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .pt(pad)
            .key_context(SEARCH_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::activate_hit))
            .on_action(cx.listener(Self::queue_hit))
            .on_action(cx.listener(Self::deselect_hit))
            .when(asked, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .map(|this| gutter.pad(this))
                        .pb(pad)
                        .child(
                            Button::new("search-back-to-browse")
                                .ghost()
                                .icon("icons/chevron-left.svg")
                                .when(Chrome::room(window, cx).fits(Room::Roomy), |button| {
                                    button.label(t!("search-browse"))
                                })
                                .name(t!("search-back-to-browse"))
                                .tooltip("search-back-to-browse")
                                .reachable()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.browse_again(window, cx);
                                })),
                        )
                        .when(show_filters, |row| {
                            row.child(div().flex().min_w_0().child(self.filter_bar(cx)))
                        }),
                )
            })
            .child(self.results(body, show_filters, cx))
            .when_some(context_menu, |this, menu| this.child(menu))
    }
}

impl SearchView {
    /// The results as one stop for Tab, after the back button and the filters, once a search
    /// has any: the arrows walk them from there as they do from the title bar's field, and Enter
    /// opens the one they reached. A press of the pointer gives the focus to the page, as it
    /// always has, rather than to this stop.
    fn results(&self, body: AnyElement, asked: bool, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("search-results")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .when(asked, |this| {
                // a node of its own, so the result the arrows reach reads as the one focused
                this.role(Role::Group)
                    .aria_label(t!("search-results"))
                    .track_focus(&self.results_focus)
                    .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                        window.prevent_default();
                        this.take_focus(window, cx);
                    }))
            })
            .child(body)
            .into_any_element()
    }
}

/// The scrolling body of a filtered search list: the results and optional outside sections
/// below, gliding under the wheel with its scrollbar.
fn sheet(
    id: &'static str,
    bar: &Entity<Scrollbar>,
    gutter: Sides,
    body: impl IntoElement,
    tail: Option<AnyElement>,
    cx: &App,
) -> Scroller {
    Scroller::new(id, bar)
        .bottom_inset(Chrome::track_bottom(cx))
        .top_inset(Chrome::sheet_corners(cx).top_right)
        .fade_top(FADE)
        .map(|this| gutter.pad(this))
        .pb(cx.theme().metrics.inset)
        .child(div().flex().flex_col().gap_6().child(body).children(tail))
}

fn is_wide(window: &Window, cx: &App) -> bool {
    Chrome::room(window, cx).fits(Room::Wide)
}

/// Every hit matching `filter`, keeping `best` in its category without duplicating `rest`.
fn filtered_hits(filter: Filter, best: Option<&Hit>, rest: &[Hit]) -> Vec<Hit> {
    let best = best.filter(|best| {
        filter.matches(best.kind()) && !rest.iter().any(|hit| hit.key() == best.key())
    });
    best.into_iter()
        .chain(rest.iter().filter(|hit| filter.matches(hit.kind())))
        .cloned()
        .collect()
}

/// Resolves the selected hit key to its visible index under `filter`, clearing `cursor` if
/// that hit is no longer visible.
fn reconcile_cursor(
    cursor: &mut Option<String>,
    filter: Filter,
    best: Option<&Hit>,
    rest: &[Hit],
    columns: usize,
) -> Option<usize> {
    let key = cursor.as_deref()?;
    let columns = columns.max(1);
    let index = match filter {
        Filter::All => AllGroups::from_parts(best, rest, columns).position(key),
        filter => filtered_hits(filter, best, rest)
            .iter()
            .position(|hit| hit.key() == key),
    };
    if index.is_none() {
        *cursor = None;
    }
    index
}

fn grid_down(cursor: Option<usize>, len: usize, columns: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(index) = cursor else {
        return Some(0);
    };
    let last = len - 1;
    if index >= last {
        return Some(last);
    }
    if index + columns <= last {
        return Some(index + columns);
    }
    match index / columns < last / columns {
        true => Some(last),
        false => Some(index),
    }
}

fn grid_up(cursor: Option<usize>, columns: usize) -> Option<usize> {
    cursor?.checked_sub(columns)
}

fn grid_left(cursor: usize, columns: usize) -> Option<usize> {
    (!cursor.is_multiple_of(columns)).then(|| cursor - 1)
}

fn grid_right(cursor: usize, len: usize, columns: usize) -> Option<usize> {
    let next = cursor + 1;
    (next < len && !next.is_multiple_of(columns)).then_some(next)
}

/// Stop the wheel glide and keep the selected row between the fade and the player.
fn reveal_row(bar: &mut Scrollbar, row: usize, height: Pixels, gap: Pixels, visible: Pixels) {
    if visible <= Pixels::ZERO {
        return;
    }
    let top = (height + gap) * row as f32;
    let shown = -bar.scroll().offset().y;
    bar.place(-shown.max(top + height - visible).min(top));
}

/// Whether pressing the card of `hit` does anything. Only an artist the provider gave no id
/// has no page to open.
fn opens(hit: &Hit) -> bool {
    !matches!(hit, Hit::Artist(artist) if artist.id.is_none())
}

/// What a press on the card of `hit` does: a song starts its radio, handing focus to the page, and
/// anything else opens its page. The hit moves to the top of the search history.
fn pressed(
    hit: &Hit,
    me: &WeakEntity<SearchView>,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let me = me.clone();
    let hit = hit.clone();

    move |_, window, cx| {
        me.update(cx, |this, cx| {
            hit.enter(&this.playback, cx);
            if matches!(hit, Hit::Song(_)) {
                this.take_focus(window, cx);
            }
        })
        .ok();
    }
}

fn menu(
    target: HitMenu,
    me: &WeakEntity<SearchView>,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let me = me.clone();

    move |event: &MouseDownEvent, window, cx| {
        window.prevent_default();
        me.update(cx, |this, cx| {
            this.track_menu.reset(cx);
            this.context_menu = Some((target.clone(), event.position));
            cx.notify();
        })
        .ok();
    }
}

fn album_of(hit: &AlbumHit, cx: &App) -> Album {
    Musicat::global(cx)
        .library
        .read(cx)
        .album(&hit.id)
        .cloned()
        .unwrap_or_else(|| Album {
            id: hit.id.clone(),
            name: hit.name.clone(),
            artists: hit.artists.clone(),
            artist_refs: hit.artist_refs.clone(),
            cover: hit.cover.clone(),
            cover_large: hit.cover.clone(),
            ..Default::default()
        })
}

fn playlist_of(hit: &PlaylistHit, cx: &App) -> Playlist {
    Musicat::global(cx)
        .library
        .read(cx)
        .playlist(&hit.id)
        .cloned()
        .unwrap_or_else(|| Playlist {
            id: hit.id.clone(),
            name: hit.name.clone(),
            owner: hit.owner.clone(),
            cover: hit.cover.clone(),
            ..Default::default()
        })
}

fn artist_of(hit: &ArtistHit, cx: &App) -> SavedArtist {
    let id = hit.id.clone().unwrap_or_default();
    Musicat::global(cx)
        .library
        .read(cx)
        .artist(&id)
        .cloned()
        .unwrap_or_else(|| SavedArtist {
            id,
            name: hit.name.clone(),
            cover: hit.cover.clone(),
            ..Default::default()
        })
}

fn cover(hit: &Hit) -> Option<String> {
    match hit {
        Hit::Song(track) => track.cover.as_deref().map(str::to_owned),
        Hit::Artist(artist) => artist.cover.clone(),
        Hit::Album(album) => album.cover.clone(),
        Hit::Playlist(list) => list.cover.clone(),
    }
}

#[cfg(test)]
mod tests {
    use music::ItemId;

    use super::*;

    fn song(name: &str) -> Hit {
        Hit::Song(Box::new(Track {
            name: name.to_owned(),
            ..Default::default()
        }))
    }

    fn artist(id: &str) -> Hit {
        Hit::Artist(ArtistHit {
            name: id.to_owned(),
            id: Some(ItemId::local(id)),
            cover: None,
            saved: 0,
        })
    }

    fn album(id: &str) -> Hit {
        Hit::Album(AlbumHit {
            id: ItemId::local(id),
            name: id.to_owned(),
            artists: String::new(),
            artist_refs: Vec::new(),
            cover: None,
            year: 0,
        })
    }

    fn playlist(id: &str) -> Hit {
        Hit::Playlist(PlaylistHit {
            id: ItemId::local(id),
            name: id.to_owned(),
            owner: String::new(),
            cover: None,
        })
    }

    #[test]
    fn resizing_keeps_the_same_result_or_clears_a_hidden_selection() {
        let hits = [artist("a"), artist("b"), album("c"), playlist("d")];
        let mut cursor = Some(hits[1].key());
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, None, &hits, 1),
            None
        );
        assert!(cursor.is_none());
        let mut cursor = Some(hits[2].key());
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, None, &hits, 1),
            Some(1)
        );
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, None, &hits, 2),
            Some(2)
        );
    }

    #[test]
    fn all_groups_cap_sections_and_order_playlists_last() {
        let best = artist("a0");
        let rest = vec![
            song("s1"),
            song("s2"),
            song("s3"),
            song("s4"),
            artist("a1"),
            best.clone(),
            artist("a2"),
            artist("a3"),
            album("al1"),
            album("al2"),
            playlist("p1"),
            playlist("p2"),
            playlist("p3"),
        ];
        let groups = AllGroups::from_parts(Some(&best), &rest, 2);

        assert_eq!(groups.songs.len(), ALL_SONGS);
        assert_eq!(groups.artists.len(), 2);
        assert_eq!(groups.artists[1].key(), artist("a2").key());
        assert_eq!(groups.albums.len(), 2);
        assert_eq!(groups.playlists.len(), 2);
        assert!(groups.more_songs);
        assert!(groups.more_artists);
        assert!(!groups.more_albums);
        assert!(groups.more_playlists);
        assert!(matches!(groups.hit(0), Some(Hit::Artist(_))));
        assert!(matches!(groups.hit(1), Some(Hit::Song(_))));
        assert!(matches!(
            groups.hit(groups.albums_start()),
            Some(Hit::Album(_))
        ));
        assert!(matches!(
            groups.hit(groups.playlists_start()),
            Some(Hit::Playlist(_))
        ));
    }

    #[test]
    fn all_groups_keyboard_walks_sections_and_columns() {
        let best = artist("a0");
        let rest = vec![
            song("s1"),
            song("s2"),
            artist("a1"),
            artist("a2"),
            album("al1"),
            playlist("p1"),
            playlist("p2"),
        ];
        let groups = AllGroups::from_parts(Some(&best), &rest, 2);

        // Down walks Best -> Songs -> Artists -> Albums -> Playlists.
        assert_eq!(groups.move_down(None), Some(0));
        assert_eq!(groups.move_down(Some(0)), Some(1));
        assert_eq!(groups.move_down(Some(1)), Some(2));
        assert_eq!(groups.move_down(Some(2)), Some(3));
        // Move right to second artist, then down clamps to single album, then down lands on first playlist.
        assert_eq!(groups.move_right(3, true), Some(4));
        assert_eq!(groups.move_down(Some(4)), Some(5));
        assert_eq!(groups.move_down(Some(5)), Some(6));
        assert_eq!(groups.move_down(Some(6)), Some(6));
        // Wide right/left hops between Best match and Songs.
        assert_eq!(groups.move_right(0, true), Some(1));
        assert_eq!(groups.move_left(2, true), Some(0));
        assert_eq!(groups.move_right(0, false), None);
        // Up returns cleanly back to Best and then clears selection.
        assert_eq!(groups.move_up(Some(3)), Some(2));
        assert_eq!(groups.move_up(Some(1)), Some(0));
        assert_eq!(groups.move_up(Some(0)), None);
        // Scroller slots match paired (wide) and stacked (narrow) top bands.
        assert_eq!(groups.scroller_slot(0, true), Some(0));
        assert_eq!(groups.scroller_slot(1, true), Some(0));
        assert_eq!(groups.scroller_slot(3, true), Some(1));
        assert_eq!(groups.scroller_slot(5, true), Some(2));
        assert_eq!(groups.scroller_slot(6, true), Some(3));
        assert_eq!(groups.scroller_slot(0, false), Some(0));
        assert_eq!(groups.scroller_slot(1, false), Some(1));
        assert_eq!(groups.scroller_slot(3, false), Some(2));
        assert_eq!(groups.scroller_slot(5, false), Some(3));
        assert_eq!(groups.scroller_slot(6, false), Some(4));
    }

    #[test]
    fn grid_navigation_handles_short_last_row() {
        assert_eq!(grid_down(None, 5, 3), Some(0));
        assert_eq!(grid_down(Some(2), 5, 3), Some(4));
        assert_eq!(grid_down(Some(4), 5, 3), Some(4));
        assert_eq!(grid_up(Some(4), 3), Some(1));
        assert_eq!(grid_up(Some(1), 3), None);
        assert_eq!(grid_right(2, 5, 3), None);
        assert_eq!(grid_right(1, 5, 3), Some(2));
        assert_eq!(grid_left(3, 3), None);
        assert_eq!(grid_left(4, 3), Some(3));
    }

    #[test]
    fn cursor_tracks_hit_identity_across_reranks_and_clears_when_gone() {
        let s1 = song("s1");
        let s2 = song("s2");
        let s3 = song("s3");
        let a0 = artist("a0");
        let a1 = artist("a1");
        let a2 = artist("a2");

        // All tab: selected song moves into best match across an asynchronous rerank.
        let mut cursor = Some(s2.key());
        let initial = [s1.clone(), s2.clone(), a1.clone()];
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, Some(&a0), &initial, 2),
            Some(2)
        );
        let reranked = [s3.clone(), s1.clone(), a1.clone(), a2.clone()];
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, Some(&s2), &reranked, 2),
            Some(0)
        );
        assert_eq!(cursor.as_deref(), Some(s2.key().as_str()));

        // Filtered tab: selected song follows its new rank while visible.
        let filtered = [s3, s1, s2.clone()];
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::Songs, Some(&a0), &filtered, 2),
            Some(2)
        );
        assert_eq!(cursor.as_deref(), Some(s2.key().as_str()));

        // Pushed out of visible All-tab cap: selection clears and stays cleared if it returns.
        cursor = Some(a2.key());
        let cap_pushed = [a0, a1, a2];
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, None, &cap_pushed, 2),
            None
        );
        assert_eq!(cursor, None);
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::All, None, &cap_pushed, 3),
            None
        );
        assert_eq!(cursor, None);

        // Explicit reset (`None`) stays `None` across reranks.
        assert_eq!(
            reconcile_cursor(&mut cursor, Filter::Songs, Some(&s2), &filtered, 2),
            None
        );
        assert_eq!(cursor, None);
    }
}
