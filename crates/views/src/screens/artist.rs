use std::cell::Cell;
use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FontWeight, Pixels, Point, Render, ScrollEvent,
    ScrollHandle, SharedString, Task, WeakEntity, Window, div, point,
};

use crate::chrome::Chrome;
use crate::shared::blend::Joined;
use crate::shared::format;
use i18n::t;
use music::features::{ArtistBios, ArtistDossier, Attributed, Playcounts};
use music::{Artist, ItemId, MediaKind, SavedArtist, Track};
use state::{AppSettings, ArtistDetail, Musicat, Network, Origin, Playback, ProfileCheck, Shelf};
use ui::ActiveTheme as _;
use ui::InSet as _;
use ui::Listing as _;
use ui::{
    Button, Card, Deck, Label, MIN_CONTENT, Modal, Mode, Pending, Picker, Pin, PinKind, Popovers,
    Popup, Scrollbar, Scroller, Steady, TabBar, TableDelegate, TableEvent, TableState, Text,
    scrolled, snapped, table,
};

use crate::chrome::tools;
use crate::chrome::{Tool, Toolbar, Tooled};
use crate::screens::artist_link::ArtistLinkDialog;
use crate::shared::about::{AboutArtist, about_modal, credit_line};
use crate::shared::album_grid::CardGrid;
use crate::shared::banner::Banner;
use crate::shared::card_walk::{CardWalk, Lay};
use crate::shared::cards::{self, ReleaseFilter};
use crate::shared::countdown;
use crate::shared::cover_viewer::CoverViewer;
use crate::shared::hero::{HeroMetaStrip, HeroPlayButton, PageHero};
use crate::shared::menus::{ItemMenu, artist_menu};
use crate::shared::page::{Page, Seat, Span};
use crate::shared::picks::{Picks, Shape};
use crate::shared::shelved::Shelved;
use crate::shared::shelves::CardRail;
use crate::shared::table_memory::TableMemory;
use crate::shared::tracks::{
    PlaybackStatus, TrackSource, TrackTable as _, Tracks, playback_status,
};
use crate::shared::trouble;
use crate::shared::unfold::unfold;

const SECTION: &str = "artist";
const RELEASE_ROWS: usize = 2;
const LISTED: usize = 5;
const LISTED_MAX: usize = 10;
/// The favorites dialog gives two song columns enough room for titles and controls.
const FAVORITES_WIDTH: f32 = 5.;

/// What the button under the about card's status does.
#[derive(Clone, Copy)]
enum Again {
    /// Asks for the profile again after an ask failed.
    Retry,
    /// Opens the owner's dialog for linking the artist to their page on another service.
    Link,
}

/// The popular tracks the list can expand to. The table caps how many show, after sorting, so
/// the collapsed list is the head of the expanded one.
struct ArtistTracks {
    detail: Entity<ArtistDetail>,
}

impl Tracks for ArtistTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        let tracks = self.detail.read(cx).tracks();
        tracks[..LISTED_MAX.min(tracks.len())].into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        self.detail.read(cx).is_loading()
    }

    /// As many rows as the list shows before it is expanded.
    fn pending(&self, cx: &App) -> Option<Pending> {
        self.is_loading(cx).then_some(Pending::Rows(LISTED))
    }
}

pub(crate) struct ArtistView {
    detail: Entity<ArtistDetail>,
    playback: Entity<Playback>,
    playback_status: PlaybackStatus,
    artist_id: Option<ItemId>,
    release_filter: ReleaseFilter,
    releases_expanded: bool,
    release_padding: Pixels,
    release_padding_offset: Pixels,
    width: Steady,
    scrollbar: Entity<Scrollbar>,
    about_bar: Entity<Scrollbar>,
    about_open: bool,
    /// Whether the About dialog shows the credits its sources' licences ask for.
    credits_open: bool,
    /// The owner's dialog for linking the artist to their page on another service.
    link_dialog: Entity<ArtistLinkDialog>,
    favorites_open: bool,
    /// The listener's favorites credited to this artist, read again only when the library or
    /// the artist on show changes.
    favorites: Rc<Vec<Track>>,
    table: Entity<TableState<TrackSource>>,
    /// How many popular tracks the list shows, `LISTED` or `LISTED_MAX`.
    shown: usize,
    mode: Mode,
    popular: Rc<Vec<Track>>,
    popular_page: usize,
    popular_columns: usize,
    track_menu: ItemMenu,
    track_context: Option<(usize, Point<Pixels>)>,
    settings: Entity<AppSettings>,
    toolbar: Entity<Toolbar>,
    me: WeakEntity<Self>,
    popovers: Popovers,
    /// Where the releases grid's leading edge landed last frame, in window coordinates, or
    /// none until it has been laid out once. `hold_releases` needs it to tell how deep the
    /// page is scrolled into the grid.
    release_lead: Rc<Cell<Option<Pixels>>>,
    /// The packing the grid was laid out with last frame, so a change of width can hold its
    /// place rather than slide the cards under the user.
    release_columns: usize,
    release_tile: Pixels,
    cover_viewer: Entity<CoverViewer>,
    countdown_tick: Option<Task<()>>,
}

impl ArtistView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.table.deselect(cx);
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        detail: Entity<ArtistDetail>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        let width = MIN_CONTENT;
        let id = cx.entity_id();
        let scrollbar = cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id));
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(id));
        let settings = Musicat::global(cx).settings.clone();
        let mode = settings.read(cx).view_or(SECTION, Mode::List);
        let columns = crate::shared::tracks::artist_columns(
            Musicat::global(cx)
                .session
                .read(cx)
                .features_of(Shelf::Streaming)
                .has::<Playcounts>(),
        );
        let table = cx.new(|cx| {
            let menu_scrollbar = cx.new(|_| Scrollbar::inset().watching(id));
            crate::shared::tracks::follow_downloads(cx);
            let source = TrackSource::new(
                columns,
                ArtistTracks {
                    detail: detail.clone(),
                },
                playback.clone(),
                menu_scrollbar,
                cx,
            )
            .from({
                let detail = detail.clone();
                move |cx: &App| {
                    let detail = detail.read(cx);
                    let name = detail.artist()?.name.clone();
                    Some(Origin::artist(detail.id()?.clone()).named(name))
                }
            })
            .with_liked(Musicat::global(cx).library.clone())
            .with_artist(detail.clone());
            let source = source.table(cx.weak_entity());
            let mut delegate = TableDelegate::new(source, width, cx);
            TableMemory::of(SECTION).recall(&settings, &mut delegate, cx);
            delegate.set_limit(Some(LISTED), cx);
            TableState::new(delegate, cx).follow(&scrollbar, cx)
        });

        cx.subscribe(&detail, |_, _, event, cx| {
            let (from, to) = match event {
                state::ArtistDetailEvent::Gone(id) => (
                    id,
                    router::Destination::Library(router::LibraryTab::Artists),
                ),
                state::ArtistDetailEvent::Moved { from, to } => {
                    (from, router::Destination::Artist(to.text().into()))
                }
            };
            // only while the page is still the one that changed, so a late answer never moves
            // the listener off wherever they went since
            if router::trail(cx).read(cx).current()
                == router::Destination::Artist(from.text().into())
            {
                router::replace(to, cx);
            }
        })
        .detach();

        cx.observe(&detail, |this, detail, cx| {
            let artist_id = detail.read(cx).id().cloned();
            if this.artist_id != artist_id {
                this.artist_id = artist_id;
                this.release_filter = ReleaseFilter::All;
                this.releases_expanded = false;
                this.release_padding = Pixels::ZERO;
                this.release_padding_offset = Pixels::ZERO;
                this.about_open = false;
                this.favorites_open = false;
                this.freshen_favorites(cx);
                this.show(LISTED, cx);
                this.scrollbar.update(cx, |bar, cx| {
                    bar.set_max_offset(None, cx);
                    bar.scroll().set_offset(gpui::Point::default());
                });
            }
            this.popular = Rc::new(detail.read(cx).tracks().to_vec());
            this.popular_page = 0;
            this.track_menu.reset(cx);
            this.track_context = None;
            this.rebuild(cx);
            cx.notify();
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();

        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |this, _, cx| {
            this.freshen_favorites(cx);
            this.table.update(cx, |table, cx| table.refresh(cx));
            cx.notify();
        })
        .detach();
        let current_playback = playback_status(&playback, cx);
        let artist_id = detail.read(cx).id().cloned();
        let favorites = Rc::new(favorites_of(artist_id.as_ref(), cx));
        cx.observe(&playback, |this, playback, cx| {
            if !this.playback_status.changed(&playback, cx) {
                return;
            }
            this.table.update(cx, |table, cx| table.refresh(cx));
            cx.notify();
        })
        .detach();
        cx.subscribe(&table, |this, _, event, cx| match event {
            TableEvent::DoubleClicked(display) => this.table.play(*display, cx),
            TableEvent::Activated(display) => this.table.play_or_toggle(*display, cx),
            TableEvent::Removed => this.table.drop_picked(cx),
            _ => this.persist(cx),
        })
        .detach();

        let link_dialog = cx.new(|cx| ArtistLinkDialog::new(detail.clone(), cx));
        cx.observe(&link_dialog, |_, _, cx| cx.notify()).detach();
        let me = cx.entity();
        let toolbar = Toolbar::tooled(&me, cx);
        let cover_viewer = cx.new(CoverViewer::new);
        // The hero portrait hides while the viewer shows it, until it lands back on it.
        cx.observe(&cover_viewer, |_, _, cx| cx.notify()).detach();

        Self {
            popular: Rc::new(detail.read(cx).tracks().to_vec()),
            detail,
            playback,
            playback_status: current_playback,
            artist_id,
            release_filter: ReleaseFilter::All,
            releases_expanded: false,
            release_padding: Pixels::ZERO,
            release_padding_offset: Pixels::ZERO,
            width: Steady::new(width),
            scrollbar,
            about_bar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id)),
            about_open: false,
            credits_open: false,
            link_dialog,
            favorites_open: false,
            favorites,
            table,
            shown: LISTED,
            mode,
            popular_page: 0,
            popular_columns: 0,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            track_context: None,
            settings,
            toolbar,
            me: me.downgrade(),
            popovers: Popovers::default(),
            release_lead: Rc::new(Cell::new(None)),
            release_columns: 0,
            release_tile: Pixels::ZERO,
            cover_viewer,
            countdown_tick: None,
        }
    }

    fn persist(&mut self, cx: &mut Context<Self>) {
        TableMemory::of(SECTION).store(&self.settings, &self.table, cx);
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.rebuild(cx);
        });
    }

    fn show(&mut self, count: usize, cx: &mut Context<Self>) {
        self.shown = count;
        self.table.update(cx, |table, cx| {
            table.delegate_mut().set_limit(Some(count), cx);
            cx.notify();
        });
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.mode = mode;
        match mode {
            Mode::List => self.table.clone().set_width(self.width.get(), cx),
            Mode::Grid => self
                .scrollbar
                .update(cx, |bar, cx| bar.clear_table_marker(cx)),
        }
        self.track_context = None;
        self.settings
            .update(cx, |settings, cx| settings.set_view(SECTION, mode, cx));
        cx.notify();
    }

    fn header(&self, cx: &Context<Self>) -> AnyElement {
        let detail = self.detail.read(cx);
        let artist = detail.artist();
        let title = detail
            .title()
            .map(|title| SharedString::from(title.to_owned()))
            .unwrap_or_default();
        let listeners = artist
            .and_then(|artist| artist.monthly_listeners)
            .map(|count| {
                let value = format::count(count);
                t!("artist-monthly-listeners", count = count, value = &value)
            });
        let followers = artist.and_then(|artist| artist.followers).map(|count| {
            let value = format::count(count);
            t!("artist-followers", count = count, value = &value)
        });
        let overflow = self.saved_artist(cx).map(|artist| {
            Picker::icon("artist-overflow", &self.popovers, "icons/ellipsis.svg")
                .tooltip("common-more")
                .large()
                .left()
                .menu(artist_menu(artist, self.playback.clone(), true, cx))
        });
        let actions = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                HeroPlayButton::new(
                    "play-artist",
                    self.popular.as_ref().clone(),
                    self.playback.clone(),
                )
                .load_origin(self.playing_from(cx)),
            )
            .child(
                HeroPlayButton::shuffle(
                    "shuffle-artist",
                    self.popular.as_ref().clone(),
                    self.playback.clone(),
                )
                .load_origin(self.playing_from(cx)),
            )
            .children(self.favorite_button(cx))
            .children(overflow);

        let cover = detail.cover().map(str::to_owned);
        let pin = self.detail.read(cx).id().map(|id| {
            Pin::new(PinKind::Artist, id.to_string(), title.clone()).cover(cover.clone())
        });

        let view_cover = cover.clone().map(|cover| {
            let view = self.me.clone();
            let title = title.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    let owner = this.detail.read(cx).id().map(Shelved::item);
                    this.cover_viewer.update(cx, |viewer, cx| {
                        viewer.open(owner, title.clone(), cover.clone(), true, cx);
                    });
                })
                .ok();
            }
        });

        let banner = Musicat::global(cx).settings.read(cx).backdrops()
            && (artist.is_some_and(|artist| artist.banner.is_some()) || cover.is_some());
        PageHero::new("artist-hero", title)
            .pending(artist.is_none() && self.detail.read(cx).is_loading())
            .pin(pin)
            .when(banner, PageHero::shadowed)
            .cover(cover)
            .cover_away(self.cover_viewer.read(cx).is_open())
            .when_some(view_cover, |hero, on_cover| hero.on_cover_click(on_cover))
            .when(listeners.is_some() || followers.is_some(), |hero| {
                hero.meta(artist_meta(listeners, followers))
            })
            .actions(actions)
            .circle()
            .into_any_element()
    }

    /// The artist's banner behind the hero, `height` tall and bled past the page's `inset` to
    /// its edges, with the hero's top `hero` below its own. It spans the side `margin` of a wide
    /// window too, so its parent has to be as wide as the content area, since its blurs never
    /// reach far past that parent. Without a banner the portrait stands in, washed down to its
    /// colours so it does not repeat the cover beside it. None when the artist has neither, or
    /// with `backdrops` off in settings.toml.
    fn banner(
        &self,
        inset: Pixels,
        margin: Pixels,
        height: Pixels,
        hero: Pixels,
        cx: &App,
    ) -> Option<Banner> {
        if !Musicat::global(cx).settings.read(cx).backdrops() {
            return None;
        }
        let detail = self.detail.read(cx);
        let artist = detail.artist()?;
        let cover = cx.theme().metrics.cover;
        let span = self.width.get() + (inset + margin) * 2.;
        let banner = match &artist.banner {
            Some(banner) => Banner::new(banner.clone(), span, height, hero),
            None => Banner::new(detail.cover()?.to_owned(), span, height, hero).washed(cover),
        };
        Some(banner.absolute().top(-inset).left(-inset).right(-inset))
    }

    fn saved_artist(&self, cx: &App) -> Option<SavedArtist> {
        let detail = self.detail.read(cx);

        Some(SavedArtist {
            id: detail.id()?.to_owned(),
            name: detail.title()?.to_owned(),
            cover: detail.cover().map(str::to_owned),
            ..Default::default()
        })
    }

    fn favorite_button(&self, cx: &App) -> Option<Button> {
        let theme = *cx.theme();
        let target = self.saved_artist(cx)?;
        // Without a provider holding the artist, or one that keeps favorite artists, there is
        // nothing for this to toggle.
        let session = Musicat::global(cx).session.read(cx);
        session.client_of(Shelf::of(&target.id))?;
        if target.id.soundcloud_id().is_some()
            || !session.saves(Shelf::of(&target.id), MediaKind::Artist)
        {
            return None;
        }
        let library = Musicat::global(cx).library.clone();
        let saved = library.read(cx).saved_artist(&target.id);

        let heart = Button::new("artist-toggle-library")
            .reachable()
            .outline()
            .icon(match saved {
                true => "icons/heart-filled.svg",
                false => "icons/heart.svg",
            })
            .tooltip(match saved {
                true => "menu-remove-from-library",
                false => "menu-add-to-library",
            })
            .disabled(library.read(cx).pending_artist(&target.id));

        Some(
            match saved {
                true => heart.tint(theme.primary),
                false => heart,
            }
            .on_click(move |_, _, cx| {
                // Over a catalog the heart only unstars, so it is the way back and needs no toast.
                library.update(cx, |library, cx| {
                    match saved && !library.shape(Shelf::of(&target.id)).is_catalog() {
                        true => library.toggle_artist(target.clone(), cx),
                        false => library.heart_artist(target.clone(), cx),
                    }
                });
            }),
        )
    }

    fn release_height(
        &self,
        filter: ReleaseFilter,
        expanded: bool,
        columns: usize,
        window: &Window,
        cx: &App,
    ) -> Pixels {
        let count = self
            .detail
            .read(cx)
            .albums()
            .iter()
            .filter(|album| filter.matches(album.release_type))
            .count();
        let visible = match expanded {
            true => count,
            false => count.min(columns * RELEASE_ROWS),
        };
        let rows = visible.div_ceil(columns.max(1));
        if rows == 0 {
            return Pixels::ZERO;
        }

        let grid = CardGrid::layout(self.span(window, cx), window);
        let card = Card::tile_height(grid.card, window, cx);
        card * rows as f32 + release_gap(window) * rows.saturating_sub(1) as f32
    }

    fn set_release_view(
        &mut self,
        filter: ReleaseFilter,
        expanded: bool,
        columns: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.release_height(
            self.release_filter,
            self.releases_expanded,
            columns,
            window,
            cx,
        );
        let new = self.release_height(filter, expanded, columns, window, cx);
        let offset = scrolled(self.scrollbar.read(cx).scroll());
        self.release_padding = match old > new {
            true => self.release_padding + (old - new).min(offset),
            false => (self.release_padding - (new - old)).max(Pixels::ZERO),
        };
        self.release_padding_offset = offset;
        self.release_filter = filter;
        self.releases_expanded = expanded;
        cx.notify();
    }

    fn settle_release_padding(&mut self, offset: Pixels) {
        if offset < self.release_padding_offset {
            self.release_padding =
                (self.release_padding - (self.release_padding_offset - offset)).max(Pixels::ZERO);
        }
        self.release_padding_offset = offset;
    }

    fn release_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let upward = event.delta.pixel_delta(window.line_height()).y;
        if upward <= Pixels::ZERO || self.release_padding <= Pixels::ZERO {
            return;
        }
        cx.notify();
    }

    /// How many releases the grid lists at a given packing: every one that passes the filter
    /// while it is expanded, and the first two rows of them while it is not.
    fn shown_releases(&self, columns: usize, cx: &App) -> usize {
        let count = self
            .detail
            .read(cx)
            .albums()
            .iter()
            .filter(|album| self.release_filter.matches(album.release_type))
            .count();

        match self.releases_expanded {
            true => count,
            false => count.min(columns * RELEASE_ROWS),
        }
    }

    /// The width the releases and rails span, held steady at rest.
    fn span(&self, window: &Window, cx: &App) -> Span {
        Page::framed_span(window, cx).held(self.width.get())
    }

    /// Holds the releases grid still when the page changes width. A narrower page packs the
    /// cards into fewer columns and more rows, which slides whatever the user was looking at
    /// down the page; this moves the scroll by as much as the row under the top edge moved,
    /// so the same releases stay where they were. The row heights are uniform here, so the
    /// anchor is the first card of that row and nothing but the packing has to be remembered.
    fn hold_releases(&mut self, window: &Window, cx: &mut Context<Self>) {
        let grid = CardGrid::layout(self.span(window, cx), window);
        let columns = grid.columns.max(1);
        let tile = Card::tile_height(grid.card, window, cx);
        let (was_columns, was_tile) = (self.release_columns, self.release_tile);
        self.release_columns = columns;
        self.release_tile = tile;
        // A slow slide changes the tiles by fractions of a pixel a frame, which add up over
        // the rows above the anchor, so every change is held however small.
        if was_columns == 0 || (was_columns == columns && was_tile == tile) {
            return;
        }
        let Some(lead) = self.release_lead.get() else {
            return;
        };

        let scroll = self.scrollbar.read(cx).scroll().clone();
        if scrolled(&scroll) == Pixels::ZERO {
            return;
        }
        let depth = scroll.bounds().origin.y - lead;
        if depth <= Pixels::ZERO {
            return;
        }
        let was = Packing {
            columns: was_columns,
            tile: was_tile,
            rows: self.shown_releases(was_columns, cx).div_ceil(was_columns),
        };
        let now = Packing {
            columns,
            tile,
            rows: self.shown_releases(columns, cx).div_ceil(columns),
        };
        let moved = was.shift(now, depth, release_gap(window));
        if moved == Pixels::ZERO {
            return;
        }

        let at = (-scroll.offset().y + moved).max(Pixels::ZERO);
        scroll.set_offset(point(Pixels::ZERO, -at));
    }

    /// Links to the album the provider highlights while its countdown is active. Once the
    /// countdown ends the page fetches the artist again, which brings the release into the
    /// discography.
    fn upcoming_release(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let release_at = self
            .detail
            .read(cx)
            .artist()
            .and_then(|artist| artist.upcoming_release.as_ref())
            .map(|release| release.release_at);
        let Some(remaining) = countdown::label(release_at, &mut self.countdown_tick, cx) else {
            if release_at.is_some() {
                let detail = self.detail.clone();
                cx.defer(move |cx| detail.update(cx, |detail, cx| detail.reload_released(cx)));
            }
            return None;
        };
        let release = self
            .detail
            .read(cx)
            .artist()
            .and_then(|artist| artist.upcoming_release.as_ref());
        let album = &release?.album;
        let opened = SharedString::from(album.id.text());
        let id = (gpui::ElementId::from("upcoming-release"), opened.clone());
        Some(
            div()
                .pt_6()
                .child(
                    Label::new(t!("release-countdown-heading"))
                        .title()
                        .heading("artist-countdown-heading", 2)
                        .pb_2(),
                )
                .child(
                    Card::new(id, album.name.clone())
                        .cover(album.cover.clone().or_else(|| album.cover_large.clone()))
                        .description(remaining.clone())
                        .meta(remaining)
                        .press(move |_, _, cx| {
                            router::navigate(router::Destination::Album(opened.clone()), cx)
                        }),
                )
                .into_any_element(),
        )
    }

    /// The Releases grid. The rows go into a `Deck`, so an artist with a long discography
    /// builds only the rows on screen once the list is expanded, and the section still takes
    /// the height `release_height` reports, which is what the collapse padding is measured
    /// against.
    fn releases(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.theme();
        let detail = self.detail.read(cx);
        let albums = detail.albums();
        // A discography still on its way reads as loading only while nothing of it is up.
        let loading = detail.is_loading() || (albums.is_empty() && detail.is_filling());
        if albums.is_empty() && !loading {
            return None;
        }
        let local = detail.id().is_some_and(ItemId::is_local);
        let filters = match loading {
            true => Vec::new(),
            false => cards::release_filters(local, albums.iter().map(|album| album.release_type)),
        };

        let grid = CardGrid::layout(self.span(window, cx), window);
        let gap = release_gap(window);
        let releases = match loading {
            true => div()
                .flex()
                .flex_col()
                .gap(gap)
                .children((0..RELEASE_ROWS).map(|row| {
                    CardGrid::new(grid).children((0..grid.columns).map(move |column| {
                        let index = row * grid.columns + column;
                        Card::skeleton(("artist-release-skeleton", index))
                            .tile(grid.card)
                            .into_any_element()
                    }))
                }))
                .into_any_element(),
            false => {
                let columns = grid.columns.max(1);
                let shown: Rc<[usize]> = albums
                    .iter()
                    .enumerate()
                    .filter(|(_, album)| self.release_filter.matches(album.release_type))
                    .map(|(index, _)| index)
                    .take(match self.releases_expanded {
                        true => usize::MAX,
                        false => columns * RELEASE_ROWS,
                    })
                    .collect();
                let rows = shown.len().div_ceil(columns);
                let height = Card::tile_height(grid.card, window, cx);
                let card = grid.card;
                let opened = cx.entity().downgrade();
                let lead = self.release_lead.clone();
                let count = shown.len();
                // the grid is one stop for Tab, its releases walked with the arrows
                let walk = CardWalk::open("artist-releases-keys", window, cx);
                let top = walk.top(cx);
                let lay = Lay::grid(count, columns, height, gap, &top);
                let caret = walk.caret(&lay, window, cx);

                let deck = Deck::new("artist-releases-deck")
                    .rows(std::iter::repeat_n(height, rows))
                    .gap(gap)
                    .on_measure(move |top, _, _| lead.set(Some(top)))
                    .draw(move |row, _, cx| {
                        let Some(view) = opened.upgrade() else {
                            return div().into_any_element();
                        };
                        let start = row * columns;
                        let end = (start + columns).min(shown.len());
                        // The cards are built straight off the shelf's albums. A row is
                        // rebuilt on every frame a scroll asks for, so cloning a release,
                        // its credits and all of its strings to get here would be the whole
                        // cost of scrolling a long discography.
                        let held = view.read(cx);
                        let listed = held.detail.read(cx).albums();
                        let cards = (start..end).filter_map(|seat| {
                            let album = listed.get(shown[seat])?;
                            let id = SharedString::from(format!("artist-release-{}", album.id));

                            Some(
                                cards::album_card(id, album, &held.playback, cx)
                                    .tile(card)
                                    .flat()
                                    .set_index(seat)
                                    .caret(caret == Some(seat))
                                    .into_any_element(),
                            )
                        });

                        CardGrid::new(grid).children(cards).into_any_element()
                    });
                walk.walked(
                    div()
                        .id("artist-releases-list")
                        .list(t!("artist-releases"), Some(count)),
                    lay,
                    window,
                    cx,
                )
                .w_full()
                .flex_none()
                .child(deck)
                .child(top.measure())
                .into_any_element()
            }
        };

        Some(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .pt_6()
                .child({
                    Label::new(t!("artist-releases"))
                        .heading("artist-releases-heading", 2)
                        .text_size(theme.text(Text::Title))
                        .font_weight(FontWeight::BOLD)
                })
                .when(!filters.is_empty(), |this| {
                    let chosen = self.release_filter;
                    let bar = TabBar::segmented(
                        "artist-release-filters",
                        filters.into_iter().map(|filter| (filter, filter.label())),
                        chosen,
                        cx.listener(move |this, filter: &ReleaseFilter, window, cx| {
                            if this.release_filter == *filter {
                                return;
                            }
                            this.set_release_view(*filter, false, grid.columns, window, cx);
                        }),
                    )
                    .name(t!("artist-releases"))
                    // one stop for Tab, its filters walked with the arrows
                    .reachable()
                    .max_w_full();
                    // The column would stretch the bar to its full width.
                    this.child(div().flex().child(bar))
                })
                .child(releases)
                .children(self.release_toggle(grid.columns, cx))
                .into_any_element(),
        )
    }

    fn release_toggle(&self, columns: usize, cx: &mut Context<Self>) -> Option<Button> {
        let count = self
            .detail
            .read(cx)
            .albums()
            .iter()
            .filter(|album| self.release_filter.matches(album.release_type))
            .count();
        if count <= columns * RELEASE_ROWS {
            return None;
        }
        let expanded = self.releases_expanded;

        Some(
            unfold("artist-releases-more", expanded).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.set_release_view(this.release_filter, !expanded, columns, window, cx);
                },
            )),
        )
    }

    /// The recommendation rail under the releases: what the artist guests on. A rail
    /// still on its way reads as skeletons only while nothing of it is up.
    fn recommended(&self, window: &Window, cx: &mut App) -> Vec<AnyElement> {
        let inset = cx.theme().metrics.inset;
        let detail = self.detail.read(cx);
        let filling = detail.is_filling();
        let appears = detail.appears_on().len();

        vec![match appears {
            0 if filling => Some(
                CardRail::new(
                    "artist-appears",
                    0,
                    t!("artist-appears-on"),
                    self.span(window, cx),
                )
                .into_any_element(),
            ),
            0 => None,
            _ => {
                let opened = self.me.clone();
                Some(
                    CardRail::new(
                        "artist-appears",
                        0,
                        t!("artist-appears-on"),
                        self.span(window, cx),
                    )
                    .subject(&self.artist_id)
                    .cards(appears, move |index, _, cx| {
                        let view = opened.upgrade()?;
                        let held = view.read(cx);
                        let album = held.detail.read(cx).appears_on().get(index)?;
                        let id = SharedString::from(format!("artist-appears-{}", album.id));
                        Some(cards::album_card(id, album, &held.playback, cx))
                    })
                    .into_any_element(),
                )
            }
        }]
        .into_iter()
        .flatten()
        .map(|rail| div().pt_6().mx(-inset).child(rail).into_any_element())
        .collect()
    }

    fn listed(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let expanded = self.shown > LISTED;
        let more = (self.popular.len() > LISTED).then(|| {
            unfold("artist-popular-more", expanded).on_click(cx.listener(move |this, _, _, cx| {
                this.show(
                    match expanded {
                        true => LISTED,
                        false => LISTED_MAX,
                    },
                    cx,
                );
                cx.notify();
            }))
        });

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                table(&self.table)
                    .name(t!("artist-popular"))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border),
            )
            .children(more)
            .into_any_element()
    }

    fn playing_from(&self, cx: &App) -> Option<Origin> {
        let detail = self.detail.read(cx);
        let name = detail.artist()?.name.clone();

        Some(Origin::artist(detail.id()?.clone()).named(name))
    }

    fn popular(&self, cx: &mut Context<Self>) -> AnyElement {
        let tracks = self.popular.clone();
        let from = self.playing_from(cx);
        let pages = Shape::new(self.width.get(), tracks.len()).pages;
        let queued = tracks.clone();
        let playback = self.playback.clone();
        let opened = cx.entity().downgrade();

        Picks::new(
            "artist-popular",
            tracks,
            self.playback.clone(),
            self.width.get(),
            self.popular_page,
        )
        .title("artist-popular")
        .vacancy("artist-popular-empty")
        .detailed()
        .loading(self.detail.read(cx).is_loading())
        .on_previous(cx.listener(|this, _, _, cx| {
            this.popular_page = this.popular_page.saturating_sub(1);
            this.track_context = None;
            cx.notify();
        }))
        .on_next(cx.listener(move |this, _, _, cx| {
            this.popular_page = (this.popular_page + 1).min(pages.saturating_sub(1));
            this.track_context = None;
            cx.notify();
        }))
        .on_context_menu(move |place, event, _, cx| {
            let Some(view) = opened.upgrade() else {
                return;
            };
            view.update(cx, |this, cx| {
                this.track_menu.reset(cx);
                this.track_context = Some((place, event.position));
                cx.notify();
            });
        })
        .on_start(move |place, cx| {
            playback.update(cx, |playback, cx| {
                playback.start(queued.as_ref().clone(), place, from.clone(), cx)
            });
        })
        .into_any_element()
    }

    /// Reads the listener's favorites credited to the artist on show.
    fn freshen_favorites(&mut self, cx: &App) {
        self.favorites = Rc::new(favorites_of(self.artist_id.as_ref(), cx));
    }

    /// Opens the listener's favorites for this artist without adding songs to the page.
    fn favorites_link(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.detail.read(cx).id()?;
        let count = self.favorites.len();
        if count == 0 {
            return None;
        }
        Some(
            div()
                .pb_3()
                .child(
                    Button::new("artist-favorites")
                        .reachable()
                        .icon("icons/heart.svg")
                        .label(t!("artist-favorite-songs-count", count = count))
                        .trailing("icons/chevron-right.svg")
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            Modal::rewind("artist-favorites-dialog", cx);
                            this.favorites_open = true;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// Keeps a large favorites collection in its own scrollable, virtualized list.
    fn favorites_dialog(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.favorites_open {
            return None;
        }
        self.detail.read(cx).id()?;
        let tracks = self.favorites.clone();
        let count = tracks.len();
        let from = self.playing_from(cx);
        let playback = self.playback.clone();
        let queued = tracks.clone();
        let start: crate::shared::track_card::StartHandler = Rc::new(move |place, cx| {
            playback.update(cx, |playback, cx| {
                playback.start(queued.as_ref().clone(), place, from.clone(), cx)
            });
        });
        let library = Musicat::global(cx).library.clone();
        let listed = tracks.clone();
        let remove: crate::shared::track_card::RemoveHandler = Rc::new(move |place, cx| {
            let Some(track) = listed.get(place).cloned() else {
                return;
            };
            library.update(cx, |library, cx| {
                library.save_tracks(vec![track], false, cx)
            });
        });
        let row_playback = self.playback.clone();
        let height = snapped(cx.theme().metrics.list_row, window);
        let columns = match Chrome::room(window, cx).fits(ui::Room::Roomy) {
            true => 2,
            false => 1,
        };
        let rows = Deck::new("artist-favorite-songs")
            .rows(std::iter::repeat_n(height, count.div_ceil(columns)))
            .draw(move |row, _, cx| {
                div()
                    .flex()
                    .gap_2()
                    .children((0..columns).map(|column| {
                        let place = row * columns + column;
                        div().flex_1().min_w_0().when(place < count, |this| {
                            this.child(
                                crate::shared::track_card::TrackCard::new(
                                    "artist-favorite-song",
                                    place,
                                    tracks.clone(),
                                    row_playback.clone(),
                                )
                                .detailed(true)
                                .start(Some(start.clone()))
                                .remove("menu-remove-from-library", remove.clone())
                                .render(cx),
                            )
                        })
                    }))
                    .into_any_element()
            });
        Some(
            Modal::new("artist-favorites-dialog", t!("artist-favorite-songs"))
                .w(cx.theme().metrics.cover * FAVORITES_WIDTH)
                .child(
                    div()
                        .id("artist-favorite-songs-list")
                        .list(t!("artist-favorite-songs"), Some(count))
                        .w_full()
                        .child(rows),
                )
                .when(count == 0, |modal| {
                    modal.child(Label::new(t!("library-no-songs")).vacant())
                })
                .close_button()
                .on_dismiss(cx.listener(|this, _, _, cx| {
                    this.favorites_open = false;
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// The About the artist card, left out when the artist's provider keeps no biographies and
    /// neither native nor enriched information or actions are available.
    fn about(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.read(cx);
        let shelf = Shelf::of(detail.id()?);
        let has_bios = Musicat::global(cx)
            .session
            .read(cx)
            .features_of(shelf)
            .has::<ArtistBios>();
        let artist = detail.artist()?;
        let profiled = detail.biography();
        // The profile's portrait is of the artist, where the songs only lend a cover.
        let portrait = detail.portrait();
        let dossier = detail.dossier();
        let check = detail.profile_check(cx);
        let can_link = detail.can_link(cx);
        let presence = AboutPresence {
            has_bios,
            artist,
            profiled,
            portrait,
            dossier,
            check,
            can_link,
        };
        if !presence.is_visible() {
            return None;
        }
        let biography = artist
            .biography
            .clone()
            .or_else(|| profiled.map(|biography| biography.value.clone()));
        let cover = detail.cover().map(str::to_owned);
        // Say so when what the card shows from the profile came through a best-guess match.
        let guessed = portrait.is_some_and(|portrait| portrait.tentative)
            || (artist.biography.is_none() && profiled.is_some_and(|bio| bio.tentative));
        // With no biography to show, the card says why in a line: still on its way, the ask
        // failed, or the artist is linked to no public profile. Asking again only means
        // something while there is a network to ask over, and linking is the owner's.
        let lost = Network::lost(cx);
        let owner = can_link && !detail.is_linking();
        let (status, again) = match check {
            ProfileCheck::Asking => (Some(t!("artist-about-looking")), None),
            ProfileCheck::Failed => (
                Some(t!("artist-about-failed")),
                (!lost).then(|| (t!("artist-about-retry"), Again::Retry)),
            ),
            ProfileCheck::Unlinked => (
                Some(t!("artist-about-unlinked")),
                owner.then(|| (t!("artist-link-open"), Again::Link)),
            ),
            ProfileCheck::Settled => (None, None),
        };
        let card = AboutArtist::new("artist-about", detail.title()?.to_owned())
            .cover(cover)
            .status(status)
            .when_some(again, |card, (label, again)| {
                let detail = self.detail.clone();
                let dialog = self.link_dialog.clone();
                card.again(label, move |_, _, cx| {
                    cx.stop_propagation();
                    match again {
                        Again::Retry => detail.update(cx, |detail, cx| detail.check_profile(cx)),
                        Again::Link => dialog.update(cx, |dialog, cx| dialog.show(cx)),
                    }
                })
            })
            .note(guessed.then(|| t!("artist-about-tentative")))
            .biography(biography)
            .on_open(cx.listener(|this, _, _, cx| {
                this.about_open = true;
                this.credits_open = false;
                cx.notify();
            }));

        Some(div().pt_6().child(card).into_any_element())
    }

    /// Closes the open artist dialog and says whether one was dismissed.
    pub(crate) fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.link_dialog.read(cx).is_open() {
            self.link_dialog.update(cx, |dialog, cx| dialog.hide(cx));
            return true;
        }
        if self.favorites_open {
            self.favorites_open = false;
            cx.notify();
            return true;
        }
        if !self.about_open {
            return false;
        }
        self.about_open = false;
        cx.notify();
        true
    }

    fn about_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.about_open {
            return None;
        }
        let detail = self.detail.read(cx);
        let artist = detail.artist()?;
        let dossier = detail.dossier();
        let profiled = artist
            .biography
            .is_none()
            .then(|| detail.biography())
            .flatten();
        let biography = artist
            .biography
            .clone()
            .or_else(|| profiled.map(|biography| biography.value.clone()));
        let open = self.credits_open;
        let toggle = cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.credits_open = !open;
            cx.notify();
        });

        Some(
            about_modal(
                detail.title()?.to_owned().into(),
                biography,
                None,
                &self.about_bar,
                cx,
            )
            .when_some(dossier, |modal, dossier| {
                modal.child(profile_details(dossier, profiled, cx))
            })
            .when_some(
                credits(
                    dossier.and_then(|dossier| dossier.portrait.as_ref()),
                    profiled.or(artist.biography_credit.as_ref()),
                    self.credits_open,
                    toggle,
                    cx,
                ),
                |modal, credits| modal.child(credits),
            )
            .when(detail.can_link(cx) && !detail.is_linking(), |modal| {
                modal.action(
                    Button::new("artist-about-link")
                        .reachable()
                        .label(t!("artist-link-open"))
                        .outline()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.about_open = false;
                            this.link_dialog.update(cx, |dialog, cx| dialog.show(cx));
                            cx.notify();
                        })),
                )
            })
            .action(
                Button::new("artist-about-close")
                    .reachable()
                    .label(t!("common-dismiss"))
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.about_open = false;
                        cx.notify();
                    })),
            )
            .on_dismiss(cx.listener(|this, _, _, cx| {
                this.about_open = false;
                cx.notify();
            }))
            .into_any_element(),
        )
    }

    /// The page an artist shows instead of its hero and its tables when it cannot be read: the
    /// No connection state as soon as the network is gone, whatever this page happens to hold,
    /// and the failure of its own load otherwise. Opening the same artist again is the retry.
    fn failure(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.detail.read(cx).id()?.to_owned();
        let reason = match trouble::unreachable(Shelf::of(&id), cx) {
            true => None,
            false => Some(self.detail.read(cx).error()?.to_owned()),
        };
        let detail = self.detail.clone();

        Some(
            trouble::lost(
                "artist-lost",
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| {
                    let id = id.clone();
                    detail.update(cx, |detail, cx| detail.open(&id, cx));
                },
                cx,
            )
            .size_full()
            .into_any_element(),
        )
    }
}

impl Tooled for ArtistView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, _cx: &App) -> Vec<Tool> {
        let viewed = self.me.clone();

        vec![tools::views(&self.popovers, self.mode, move |mode, cx| {
            viewed.update(cx, |view, cx| view.set_mode(mode, cx)).ok();
        })]
    }
}

impl Render for ArtistView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let artist = self.detail.read(cx);
        let owner = artist.id().map(Shelved::item);
        let cover = artist.cover().map(str::to_owned);
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.close_if_stale(owner.as_ref(), cover.as_deref(), window, cx)
        });
        if let Some(failure) = self.failure(cx) {
            CoverViewer::unseen(&self.cover_viewer, cx);
            return div()
                .id("artist-failure")
                .role(Role::Alert)
                .relative()
                .size_full()
                .child(failure)
                .into_any_element();
        }

        let theme = *cx.theme();
        let inset = theme.metrics.inset;
        // the artist draws its own scroller, so it says it is the page on show
        Page::show(&self.scrollbar, cx);
        let span = Page::framed_span(window, cx);
        let width = span.now();
        let resized = self.width.glide(width, span.sliding());
        if resized {
            self.table.set_width(width, cx);
        }

        let scroll = self.scrollbar.read(cx).scroll().clone();
        self.settle_release_padding(scrolled(&scroll));
        self.hold_releases(window, cx);
        if resized {
            self.scrollbar
                .update(cx, |bar, cx| bar.set_max_offset(None, cx));
        }
        let columns = Shape::new(self.width.get(), self.popular.len()).columns;
        if self.popular_columns != columns {
            self.popular_columns = columns;
            self.popular_page = 0;
        }
        if self.mode == Mode::List {
            // The popular songs open the second child, under the hero.
            let seat = Seat {
                place: 1,
                lead: inset,
                framed: true,
            };
            seat.follow(&self.table, &self.scrollbar, window, cx);
        }

        let picked = self.track_context.and_then(|(place, position)| {
            self.popular
                .get(place)
                .cloned()
                .map(|track| (track, position))
        });
        let track_menu = picked.map(|(track, position)| {
            Popup::new(position, self.track_menu.for_track(&track, cx)).on_close(cx.listener(
                |this, _, _, cx| {
                    this.track_context = None;
                    cx.notify();
                },
            ))
        });

        let listed = self.mode == Mode::List;
        let release_padding = self.release_padding;
        let head = self.header(cx);
        let cover = theme.metrics.cover;
        let banner_shown = self
            .detail
            .read(cx)
            .artist()
            .is_some_and(|artist| artist.banner.is_some());
        let margin = crate::chrome::Chrome::margin(window, cx);
        let sides = crate::chrome::Chrome::sides(Pixels::ZERO, window, cx);
        // Without backdrops the hero stands at the top of the page, as an album's does.
        let rise = match Musicat::global(cx).settings.read(cx).backdrops() {
            true => Banner::rise(
                self.width.get() + (inset + margin) * 2.,
                inset,
                cover,
                !banner_shown,
            ),
            false => Pixels::ZERO,
        };
        let rise = snapped(rise, window);
        let banner = self.banner(inset, margin, inset + rise + cover, inset + rise, cx);
        let tracks = match self.mode {
            Mode::Grid => self.popular(cx),
            Mode::List => self.listed(cx),
        };
        let favorites = self.favorites_link(cx);
        let upcoming = self.upcoming_release(cx);
        let grid = self.releases(window, cx);
        let about = self.about(cx);
        let rails = self.recommended(window, cx);
        let page = Scroller::new("artist-page", &self.scrollbar)
            .bottom_inset(crate::chrome::Chrome::track_bottom(cx))
            .top_inset(crate::chrome::Chrome::sheet_corners(cx).top_right)
            .px(inset)
            .pt(inset)
            .pb(inset)
            .on_scroll(cx.listener(Self::release_scroll))
            .child(
                div()
                    .relative()
                    .map(|this| sides.pad(this))
                    .pt(rise)
                    .children(banner)
                    .child(head)
                    .children(favorites)
                    .when(listed, |this| {
                        this.child(
                            Label::new(t!("artist-popular"))
                                .heading("artist-popular-heading", 2)
                                .pb_3()
                                .text_size(theme.text(Text::Title))
                                .font_weight(FontWeight::BOLD),
                        )
                    }),
            )
            .child(
                div()
                    .map(|this| sides.pad(this))
                    .child(tracks)
                    .children(upcoming)
                    .children(grid)
                    .children(rails)
                    .children(about),
            )
            .when(release_padding > Pixels::ZERO, |this| {
                this.child(div().h(release_padding).flex_none())
            });

        div()
            .relative()
            .size_full()
            .child(page)
            .when_some(track_menu, |this, menu| this.child(menu))
            .children(self.about_dialog(cx))
            .child(self.link_dialog.clone())
            .children(self.favorites_dialog(window, cx))
            .child(self.cover_viewer.clone())
            .into_any_element()
    }
}

/// The facts under the artist's name: the listener count, then the follower count. The follower
/// count takes its own id, so it keeps the same id whether or not a listener count is shown.
/// One packing of the releases grid: the cards a row holds, how tall each row stands and how
/// many rows there are.
#[derive(Clone, Copy)]
struct Packing {
    columns: usize,
    tile: Pixels,
    rows: usize,
}

impl Packing {
    /// How far the scroll moves to keep the release `depth` below the top of the grid where it
    /// was when the grid repacks from this packing to `now`, its rows `gap` apart.
    fn shift(self, now: Packing, depth: Pixels, gap: Pixels) -> Pixels {
        let (row, into) = Deck::at(&vec![self.tile; self.rows], gap, depth);
        let share = match self.tile > Pixels::ZERO {
            true => into / self.tile,
            false => 0.,
        };
        let landed = (row * self.columns / now.columns.max(1)).min(now.rows.saturating_sub(1));
        let top = Deck::tops(&vec![now.tile; now.rows], gap)
            .get(landed)
            .copied()
            .unwrap_or_default();
        top + now.tile * share - depth
    }
}

fn artist_meta(listeners: Option<SharedString>, followers: Option<SharedString>) -> HeroMetaStrip {
    let strip = HeroMetaStrip::new();
    let strip = match listeners {
        Some(listeners) => strip.text(listeners),
        None => strip,
    };
    match followers {
        Some(followers) => strip.item(Label::new(followers).spoken("artist-followers")),
        None => strip,
    }
}

fn release_gap(window: &Window) -> Pixels {
    snapped(window.rem_size() * 1.5, window)
}

fn chevron(expanded: bool) -> &'static str {
    match expanded {
        true => "icons/chevron-up.svg",
        false => "icons/chevron-down.svg",
    }
}

/// The credit a biography's licence asks for: its source, who to credit when the source names
/// someone, and the licence when it names one.
fn biography_credit(biography: &Attributed) -> SharedString {
    let source = biography.source.clone();
    let author = biography
        .attribution
        .clone()
        .filter(|author| !author.trim().is_empty());
    match (author, biography.license.clone()) {
        (Some(author), Some(license)) => t!(
            "artist-about-credit-author-license",
            source = source,
            author = author,
            license = license
        ),
        (Some(author), None) => t!(
            "artist-about-credit-author",
            source = source,
            author = author
        ),
        (None, Some(license)) => t!(
            "artist-about-credit-license",
            source = source,
            license = license
        ),
        (None, None) => t!("artist-about-credit", source = source),
    }
}

/// What the profile adds under the biography in the About dialog: the artist's kind, place and
/// years, and its pages elsewhere.
fn profile_details(
    dossier: &ArtistDossier,
    biography: Option<&Attributed>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let facts: Vec<String> = [
        dossier.kind.clone(),
        dossier.area.clone(),
        dossier.active.as_ref().map(|(begin, end)| match end {
            Some(end) => format!("{begin} – {end}"),
            None => begin.clone(),
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let portrait = dossier
        .portrait
        .as_ref()
        .filter(|portrait| portrait.license.is_some());
    let count = dossier.links.len();
    let guessed = dossier.tentative
        || biography.is_some_and(|bio| bio.tentative)
        || portrait.is_some_and(|portrait| portrait.tentative);

    div()
        .flex()
        .flex_col()
        .gap_2()
        .pt(theme.metrics.pad)
        .when(guessed, |this| {
            this.child(credit_line(
                "artist-about-tentative",
                t!("artist-about-tentative"),
                cx,
            ))
        })
        .when(!facts.is_empty(), |this| {
            this.child(credit_line(
                "artist-about-facts",
                facts.join(" · ").into(),
                cx,
            ))
        })
        .when(count > 0, |this| {
            this.child(
                div()
                    .id("artist-about-links")
                    .role(Role::List)
                    .aria_label(t!("artist-about-links"))
                    .set_size(count)
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(dossier.links.iter().enumerate().map(|(at, link)| {
                        let url = link.url.clone();
                        // Keyed by the address, so a link the profile gains later never takes
                        // over the identity of one already shown.
                        div()
                            .id(SharedString::from(format!("artist-about-link-item-{url}")))
                            .role(Role::ListItem)
                            .set_index(at)
                            .child(
                                Button::new(SharedString::from(format!("artist-about-link-{url}")))
                                    .reachable()
                                    .label(link_label(&link.kind, &link.url))
                                    .ghost()
                                    .small()
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                    })),
            )
        })
        .into_any_element()
}

/// The credits the licences of the biography and the profile's portrait ask for, behind one small
/// toggle, so the dialog shows no source labels of its own until asked. Each credit links the
/// page it was read from and its licence when the source gives them. Nothing shows when neither
/// carries a licence.
fn credits(
    portrait: Option<&Attributed>,
    biography: Option<&Attributed>,
    open: bool,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let biography = biography
        .filter(|biography| biography.license.is_some())
        .map(|biography| ("bio", biography_credit(biography), biography));
    let portrait = portrait
        .filter(|portrait| portrait.license.is_some())
        .map(|portrait| {
            let credit = t!(
                "artist-about-portrait-credit",
                author = portrait
                    .attribution
                    .clone()
                    .unwrap_or_else(|| portrait.source.clone()),
                license = portrait.license.clone().unwrap_or_default(),
                source = portrait.source.clone()
            );
            ("portrait", credit, portrait)
        });
    let credited: Vec<_> = biography.into_iter().chain(portrait).collect();
    if credited.is_empty() {
        return None;
    }
    let theme = cx.theme();

    Some(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pt(theme.metrics.pad)
            .child(
                div().child(
                    Button::new("artist-about-credits")
                        .reachable()
                        .label(t!("artist-about-credits"))
                        .trailing(chevron(open))
                        .small()
                        .ghost()
                        .expanded(open)
                        .on_click(toggle),
                ),
            )
            .when(open, |this| {
                this.children(credited.into_iter().map(|(kind, credit, piece)| {
                    let page = piece.page.clone();
                    let license = piece.license_url.clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        // Shown whole once asked for, since a credit cut short credits no one.
                        .child(
                            div()
                                .id(SharedString::from(format!("artist-about-{kind}-credit")))
                                .role(Role::Label)
                                .aria_label(credit.clone())
                                .text_size(theme.text(ui::Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(credit),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .when_some(page, |row, page| {
                                    row.child(
                                        Button::new(SharedString::from(format!(
                                            "artist-about-{kind}-page"
                                        )))
                                        .reachable()
                                        .label(t!("artist-about-credit-page"))
                                        .ghost()
                                        .small()
                                        .on_click(move |_, _, cx| cx.open_url(&page)),
                                    )
                                })
                                .when_some(license, |row, license| {
                                    row.child(
                                        Button::new(SharedString::from(format!(
                                            "artist-about-{kind}-license"
                                        )))
                                        .reachable()
                                        .label(t!("artist-about-credit-license-link"))
                                        .ghost()
                                        .small()
                                        .on_click(move |_, _, cx| cx.open_url(&license)),
                                    )
                                }),
                        )
                }))
            })
            .into_any_element(),
    )
}

/// A link's name on its button: the kind of page when the source says it, its host otherwise.
fn link_label(kind: &str, url: &str) -> SharedString {
    match kind {
        "official" => t!("artist-link-official"),
        "bandcamp" => t!("artist-link-bandcamp"),
        "soundcloud" => t!("artist-link-soundcloud"),
        "youtube" => t!("artist-link-youtube"),
        _ => url
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .map(|host| host.trim_start_matches("www.").to_owned())
            .unwrap_or_default()
            .into(),
    }
}

/// What determines whether the artist page's About the artist card has anything to show.
struct AboutPresence<'a> {
    has_bios: bool,
    artist: &'a Artist,
    profiled: Option<&'a Attributed>,
    portrait: Option<&'a Attributed>,
    dossier: Option<&'a ArtistDossier>,
    check: ProfileCheck,
    can_link: bool,
}

impl AboutPresence<'_> {
    /// Whether the card should show: the provider keeps biographies, or native or enriched
    /// information, attribution, lookup status or an owner linking action is available.
    fn is_visible(&self) -> bool {
        if self.has_bios {
            return true;
        }
        let has_native_bio = self
            .artist
            .biography
            .as_deref()
            .is_some_and(|biography| !biography.trim().is_empty());
        let has_profiled_bio = self
            .profiled
            .is_some_and(|bio| !bio.value.trim().is_empty());
        let has_portrait = self
            .portrait
            .is_some_and(|portrait| !portrait.value.trim().is_empty());
        let has_credit = self
            .artist
            .biography_credit
            .as_ref()
            .is_some_and(|credit| credit.license.is_some());
        let has_dossier_info = self.dossier.is_some_and(|dossier| {
            dossier.kind.is_some()
                || dossier.area.is_some()
                || dossier.active.is_some()
                || !dossier.links.is_empty()
                || dossier
                    .portrait
                    .as_ref()
                    .is_some_and(|portrait| portrait.license.is_some())
                || dossier
                    .biography
                    .as_ref()
                    .is_some_and(|bio| !bio.value.trim().is_empty() || bio.license.is_some())
        });
        has_native_bio
            || has_profiled_bio
            || has_portrait
            || has_credit
            || has_dossier_info
            || self.check != ProfileCheck::Settled
            || self.can_link
    }
}

/// The listener's favorites credited to `artist`, collaborations included.
fn favorites_of(artist: Option<&ItemId>, cx: &App) -> Vec<Track> {
    let Some(artist) = artist else {
        return Vec::new();
    };
    Musicat::global(cx)
        .library
        .read(cx)
        .favorites_by_artist(artist)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use gpui::px;
    use music::features::ArtistLink;

    use super::*;

    #[test]
    fn releases_hold_their_place_through_a_fraction_of_a_pixel() {
        // Ten rows down, a slow slide grows each tile by a third of a pixel. The rows above
        // the anchor add that up to more than three pixels the scroll has to follow.
        let gap = px(24.);
        let was = Packing {
            columns: 5,
            tile: px(200.),
            rows: 20,
        };
        let now = Packing {
            tile: px(200.3),
            ..was
        };
        let depth = (was.tile + gap) * 10. + px(50.);
        let moved = was.shift(now, depth, gap);
        assert!((moved - px(3.075)).abs() < px(0.01), "{moved:?}");
        assert_eq!(was.shift(was, depth, gap), Pixels::ZERO);
    }

    fn empty_artist() -> Artist {
        Artist {
            name: "Local Artist".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn hides_about_for_local_artist_without_enrichment_or_actions() {
        let artist = empty_artist();
        let presence = AboutPresence {
            has_bios: false,
            artist: &artist,
            profiled: None,
            portrait: None,
            dossier: None,
            check: ProfileCheck::Settled,
            can_link: false,
        };
        assert!(!presence.is_visible());
    }

    #[test]
    fn shows_about_when_provider_has_artist_bios() {
        let artist = empty_artist();
        let presence = AboutPresence {
            has_bios: true,
            artist: &artist,
            profiled: None,
            portrait: None,
            dossier: None,
            check: ProfileCheck::Settled,
            can_link: false,
        };
        assert!(presence.is_visible());
    }

    #[test]
    fn preserves_about_for_linked_profile_without_native_biography() {
        let artist = empty_artist();
        let portrait = Attributed {
            value: "https://example.test/portrait.jpg".to_owned(),
            source: "Wikimedia Commons".to_owned(),
            license: Some("CC BY-SA 4.0".to_owned()),
            ..Default::default()
        };
        let dossier = ArtistDossier {
            id: "artist-1".to_owned(),
            name: "Linked Artist".to_owned(),
            area: Some("Reykjavik".to_owned()),
            links: vec![ArtistLink {
                kind: "official".to_owned(),
                url: "https://example.test".to_owned(),
            }],
            portrait: Some(portrait.clone()),
            ..Default::default()
        };
        let presence = AboutPresence {
            has_bios: false,
            artist: &artist,
            profiled: None,
            portrait: Some(&portrait),
            dossier: Some(&dossier),
            check: ProfileCheck::Settled,
            can_link: false,
        };
        assert!(presence.is_visible());
    }

    #[test]
    fn preserves_about_for_failed_lookup() {
        let artist = empty_artist();
        let presence = AboutPresence {
            has_bios: false,
            artist: &artist,
            profiled: None,
            portrait: None,
            dossier: None,
            check: ProfileCheck::Failed,
            can_link: false,
        };
        assert!(presence.is_visible());
    }

    #[test]
    fn preserves_about_for_unlinked_owner() {
        let artist = empty_artist();
        let presence = AboutPresence {
            has_bios: false,
            artist: &artist,
            profiled: None,
            portrait: None,
            dossier: None,
            check: ProfileCheck::Unlinked,
            can_link: true,
        };
        assert!(presence.is_visible());
    }

    #[test]
    fn hides_about_for_empty_settled_dossier_without_actions() {
        let artist = empty_artist();
        let dossier = ArtistDossier {
            id: "artist-empty".to_owned(),
            name: "Empty Dossier".to_owned(),
            ..Default::default()
        };
        let presence = AboutPresence {
            has_bios: false,
            artist: &artist,
            profiled: None,
            portrait: None,
            dossier: Some(&dossier),
            check: ProfileCheck::Settled,
            can_link: false,
        };
        assert!(!presence.is_visible());
    }
}
