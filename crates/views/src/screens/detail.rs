use std::cell::Cell;
use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, FocusHandle, Focusable as _, Hsla,
    Pixels, Point, Render, ScrollHandle, SharedString, Task, WeakEntity, Window, div, point,
};

use i18n::t;
use music::features::PlaylistArrival;
use music::{Album, AlbumDetail, Arrival, ItemId, MediaKind, Playlist, ReleaseType, Track};
use router::{Destination, SettingsPage, navigate};
use state::{
    AppSettings, Collection, Detail, DownloadsChanged, LibraryEvent, Musicat, Origin, Outcome,
    Playback, Progress, Reorder, Shelf, Toasts,
};
use ui::{
    ActiveTheme as _, ArrowRing, Button, InlineLink, InlineLinks, Label, Menu, MenuItem, Picker,
    Popovers, Popup, SortAxis,
};
use ui::{
    ColumnSpec, FilterChange, Listing as _, MIN_CONTENT, Pending, Pin, PinKind, Scrollbar,
    TableDelegate, TableEvent, TableState, Text, Vacancy, runtime,
};

use crate::shared::artist_links::ArtistLinks as _;
use crate::shared::import::{self, ImportLine, PlaylistReview};
use crate::shared::menus::Item;
use crate::shared::trouble;

use crate::chrome::tools::{self, Sliders};
use crate::chrome::{Chrome, Searchable, Tool, Toolbar, Tooled};
use crate::shared::blend::Joined;
use crate::shared::cards;
use crate::shared::countdown;
use crate::shared::cover_viewer::CoverViewer;
use crate::shared::hero::{
    ACTION_GAP, HeroMetaStrip, HeroPlayButton, PageHero, copyright_notices, release_date_label,
};
use crate::shared::page::{Page, Span, keep_in_view};
use crate::shared::playlist_editor::{Edit, PlaylistEditor};
use crate::shared::shelved::Shelved;
use crate::shared::shelves::CardRail;
use crate::shared::stage::Stage;
use crate::shared::table_memory::TableMemory;
use crate::shared::tracks::{
    PlaybackStatus, TrackField, TrackSource, TrackTable as _, Tracks, playback_status,
    playlist_columns,
};

const PINNED: [&str; 3] = ["cover", "title", "name"];

enum Saveable {
    Album(Album),
    Playlist(Playlist),
}

struct DetailTracks(Entity<Detail>);

/// What the song list does as the keyboard leaves the import review that follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeftReview {
    /// The review went away under the focus, its last song accepted or skipped and no note
    /// left, so the list takes the focus and the keyboard carries on there.
    Focus,
    /// Tab or Shift-Tab went from the review to the list, which comes into view with it.
    Show,
}

impl LeftReview {
    /// What the list does, told whether the review held the focus last frame, whether the page
    /// still draws it, whether the list holds the focus now, and whether the focus still rests
    /// on a control of the review as it was last drawn (`kept`). A review that went away after
    /// the focus left it for something else, such as a dialog opened from it, leaves that
    /// focus where it is.
    fn of(held: bool, shown: bool, list_focused: bool, kept: bool) -> Option<Self> {
        match (held, shown, list_focused) {
            (true, false, _) if kept || list_focused => Some(Self::Focus),
            (true, true, true) => Some(Self::Show),
            _ => None,
        }
    }
}

impl Tracks for DetailTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        self.0.read(cx).tracks().into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        self.0.read(cx).is_loading()
    }

    /// As many rows as the header says the album or playlist holds, or a screenful when the
    /// page opened without a header or with a provider that reports no count. See [`skeletons`].
    fn pending(&self, cx: &App) -> Option<Pending> {
        let detail = self.0.read(cx);
        skeletons(
            detail.is_loading(),
            detail.is_reloading(),
            detail.header().map_or(0, |header| header.track_count),
        )
    }

    /// Your own playlist's songs come in the order its provider says. Anyone else's playlist is
    /// in its curator's order, and an album's never by when they were added.
    fn arrival(&self, cx: &App) -> Option<Arrival> {
        let detail = self.0.read(cx);
        if detail.kind() != Some(Collection::Playlist) || !detail.playlist()?.owned {
            return None;
        }
        let shelf = Shelf::of(detail.id()?);
        Musicat::global(cx)
            .session
            .read(cx)
            .features_of(shelf)
            .get::<PlaylistArrival>()
            .map(|arrival| arrival.0)
    }

    /// A provider that lists playlists in the order songs were added dates none of their rows,
    /// so the loading page keeps no room for a Date added column it would drop on arrival.
    fn dates_rows(&self, cx: &App) -> bool {
        let detail = self.0.read(cx);
        if detail.kind() != Some(Collection::Playlist) {
            return true;
        }
        let Some(id) = detail.id() else {
            return true;
        };
        !Musicat::global(cx)
            .session
            .read(cx)
            .features_of(Shelf::of(id))
            .has::<PlaylistArrival>()
    }
}

/// Where an album's or a playlist's download stands, to the whole percent its ring shows.
#[derive(Clone, Copy, PartialEq)]
struct DownloadShown {
    progress: Option<Progress>,
    percent: u8,
}

pub(crate) struct DetailView {
    detail: Entity<Detail>,
    playback: Entity<Playback>,
    playback_status: PlaybackStatus,
    width: Pixels,
    scrollbar: Entity<Scrollbar>,
    table: Entity<TableState<TrackSource>>,
    settings: Entity<AppSettings>,
    section: &'static str,
    sorted: Option<String>,
    /// The first row of the run the listener last moved and the tracks on it, kept picked
    /// across rebuilds.
    moved: Option<(usize, Vec<music::TrackId>)>,
    shown: Option<ItemId>,
    /// The playlist whose import review the page last opened, which is set apart from `shown`
    /// since a playlist's page may show its id before the playlist itself arrives.
    reviewed: Option<ItemId>,
    /// An uncached page has no favorites filter until its first songs arrive.
    filters_pending: bool,
    /// What the download button showed when the page last drew, so download progress redraws
    /// the page only when the button would change.
    download: Option<DownloadShown>,
    context_menu: Option<Point<Pixels>>,
    cover_viewer: Entity<CoverViewer>,
    countdown_tick: Option<Task<()>>,
    toolbar: Entity<Toolbar>,
    popovers: Popovers,
    sliders: Sliders,
    me: WeakEntity<Self>,
    /// Followed over the import review, so the focus returns to the song list when the review's
    /// last song is accepted or skipped and the section goes away.
    review_focus: FocusHandle,
    /// Whether the review held the focus when the page last drew.
    review_held: bool,
    /// Whether the page drew the import review last, so the preview it started ends as the
    /// review goes away.
    review_open: bool,
    /// How far down the page the import review stood when it was last laid out, so a song
    /// added to the list above it while the focus is in it moves the page with it.
    review_top: Rc<Cell<Option<Pixels>>>,
}

impl DetailView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.table.deselect(cx);
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        detail: Entity<Detail>,
        playback: Entity<Playback>,
        columns: &'static [ColumnSpec<TrackField>],
        show_liked: bool,
        section: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Musicat::global(cx).settings.clone();
        let saved = settings.read(cx).table(section);
        let width = MIN_CONTENT;

        let id = cx.entity_id();
        let scrollbar = cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id));
        let table = cx.new(|cx| {
            let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(id));
            crate::shared::tracks::follow_downloads(cx);
            let source = TrackSource::new(
                columns,
                DetailTracks(detail.clone()),
                playback.clone(),
                playlist_scrollbar,
                cx,
            );
            let source = match show_liked {
                true => source.with_liked(Musicat::global(cx).library.clone()),
                false => source,
            };
            let source = match section == "playlist" {
                true => source.with_playlist(detail.clone()),
                false => source,
            };
            let source = match section == "album" {
                true => source.with_album(detail.clone()),
                false => source,
            };
            let source = source.from({
                let detail = detail.clone();
                move |cx: &App| {
                    let detail = detail.read(cx);
                    match (detail.album(), detail.playlist()) {
                        (Some(album), _) => {
                            Some(Origin::album(album.id.clone()).named(album.name.clone()))
                        }
                        (_, Some(list)) => {
                            Some(Origin::playlist(list.id.clone()).named(list.name.clone()))
                        }
                        _ => None,
                    }
                }
            });
            let source = source.table(cx.weak_entity());
            let mut delegate = TableDelegate::new(source, width, cx).with_column_menu(&PINNED);
            delegate.set_layout(saved, cx);
            TableState::new(delegate, cx).follow(&scrollbar, cx)
        });

        cx.observe(&detail, |this, detail, cx| {
            let shown = detail.read(cx).id().cloned();
            if this.shown != shown {
                // the review of the playlist the page showed goes, and its preview with it
                this.close_review(cx);
                this.shown = shown;
                this.moved = None;
                this.scrollbar
                    .read(cx)
                    .scroll()
                    .set_offset(gpui::Point::default());
                this.restore_sorting(cx);
                // The rows belong to another detail now, so its filters and the typed filter
                // text must not leak across.
                this.table.filter(FilterChange::Reset, cx);
                this.table
                    .update(cx, |table, cx| table.delegate_mut().set_query("", cx));
                this.toolbar.update(cx, |toolbar, cx| toolbar.clear(cx));
                this.restore_filters(cx);
            } else if this.filters_pending && !detail.read(cx).tracks().is_empty() {
                this.restore_filters(cx);
            }
            // a playlist an import filled gets a second look at the songs it left out, once the
            // page has the playlist, which may come after its id
            let reviewable = this.review_playlist(cx);
            if this.reviewed != reviewable {
                if let Some(id) = &reviewable {
                    let imports = Musicat::global(cx).imports.clone();
                    imports.update(cx, |imports, cx| {
                        imports.revisit(id, cx);
                        imports.open_review(id, cx);
                    });
                }
                this.reviewed = reviewable;
            }
            this.retune(cx);
            this.rebuild(cx);
            cx.notify();
        })
        .detach();

        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, move |this, _, cx| {
            // A favorites filter has to read the rows again to drop a song just unfavorited. The
            // pick stays on the source rows still shown.
            if show_liked {
                this.table.update(cx, |table, cx| {
                    match table.delegate().source().favorites_only() {
                        true => table.rebuild(cx),
                        false => table.refresh(cx),
                    }
                });
            }
            cx.notify();
        })
        .detach();

        if section == "playlist" {
            let library = Musicat::global(cx).library.clone();
            cx.subscribe(&library, |_, _, event, cx| {
                if let LibraryEvent::PlaylistGone(id) = event {
                    leave_playlist(id, cx);
                }
            })
            .detach();
        }

        cx.subscribe(&detail, |_, _, event, cx| match event {
            state::DetailEvent::AlbumGone(id) => {
                if router::trail(cx).read(cx).current()
                    == router::Destination::Album(id.text().into())
                {
                    router::replace(router::Destination::Library(router::LibraryTab::Albums), cx);
                }
            }
            state::DetailEvent::PlaylistGone(id) => leave_playlist(id, cx),
        })
        .detach();

        // Progress redraws the page only when the download button would change, since the
        // table follows its own rows. A filtered table rebuilds when what it shows may have
        // changed, since a rebuild drops the open menu and the selection.
        let downloads = Musicat::global(cx).downloads.clone();
        cx.observe(&downloads, |this, _, cx| {
            if this.download_shown(cx) != this.download {
                cx.notify();
            }
        })
        .detach();
        // leaving the playlist's page for any other ends the review's preview
        cx.observe(&router::trail(cx), |this, trail, cx| {
            let here = this.review_playlist(cx).is_some_and(|id| {
                trail.read(cx).current() == router::Destination::Playlist(id.text().into())
            });
            if !here {
                this.close_review(cx);
            }
        })
        .detach();
        cx.on_release(|this, cx| {
            if this.review_open {
                PlaylistReview::release(cx);
            }
        })
        .detach();
        cx.observe(&Musicat::global(cx).imports.clone(), |this, imports, cx| {
            // the account's imports may come in after the page opened
            if let Some(id) = this.review_playlist(cx) {
                imports.update(cx, |imports, cx| imports.review(&id, cx));
            }
            cx.notify()
        })
        .detach();
        cx.subscribe(&downloads, |this, _, _: &DownloadsChanged, cx| {
            if this.table.narrowed(cx) {
                this.rebuild(cx);
            }
            cx.notify();
        })
        .detach();

        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();

        let current_playback = playback_status(&playback, cx);
        cx.observe(&playback, |this, playback, cx| {
            if !this.playback_status.changed(&playback, cx) {
                return;
            }
            this.table.update(cx, |table, cx| table.refresh(cx));
            cx.notify();
        })
        .detach();

        cx.subscribe(&table, |this, _, event, cx| match event {
            TableEvent::DoubleClicked(display) => {
                if !this.detail.read(cx).previewing_playlist() {
                    this.table.play(*display, cx);
                }
            }
            TableEvent::Activated(display) => {
                if !this.detail.read(cx).previewing_playlist() {
                    this.table.play_or_toggle(*display, cx);
                }
            }
            TableEvent::Removed => this.table.drop_picked(cx),
            TableEvent::Moved { from, to } => this.move_track(*from, *to, cx),
            TableEvent::MovedMany { rows, gap } => this.move_tracks(rows, *gap, cx),
            TableEvent::MoveRefused => {
                let key = match this.detail.read(cx).reorder(cx) {
                    Reorder::Ruled => "toast-playlist-reorder-ruled",
                    _ => "toast-playlist-reorder-unsupported",
                };
                Toasts::show(Outcome::Info, key, cx)
            }
            _ => this.persist(cx),
        })
        .detach();

        let cover_viewer = cx.new(CoverViewer::new);
        // The hero cover hides while the viewer shows it, until the cover lands back on it.
        cx.observe(&cover_viewer, |_, _, cx| cx.notify()).detach();

        let me = cx.entity();
        let toolbar = Toolbar::searchable(&me, cx);

        let mut view = Self {
            detail,
            playback,
            playback_status: current_playback,
            width,
            scrollbar,
            table,
            settings,
            section,
            sorted: None,
            moved: None,
            shown: None,
            reviewed: None,
            filters_pending: false,
            download: None,
            context_menu: None,
            cover_viewer,
            countdown_tick: None,
            toolbar,
            popovers: Popovers::default(),
            sliders: Sliders::default(),
            me: me.downgrade(),
            review_focus: cx.focus_handle(),
            review_held: false,
            review_open: false,
            review_top: Rc::default(),
        };
        view.restore_filters(cx);
        view
    }

    fn retune(&mut self, cx: &mut Context<Self>) {
        if self.section != "playlist" {
            return;
        }

        let detail = self.detail.read(cx);
        let blend = detail.playlist().is_some_and(|list| list.blend);
        let shared = detail
            .tracks()
            .iter()
            .any(|track| track.meta.added_by.is_some());
        let columns = playlist_columns(blend, shared);

        self.table.update(cx, |table, cx| {
            if table.delegate_mut().source_mut().set_columns(columns) {
                table.rebuild(cx);
            }
        });
    }

    /// Rebuilds the rows with nothing picked, except the rows the listener just moved, which
    /// stay picked while the pick and the tracks are still on them, so the next Alt+arrow or
    /// drag moves them on.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let tracks = self.detail.read(cx).tracks();
        let picked = self.table.read(cx).delegate().picked();
        let moved = self.moved.take().filter(|(at, ids)| {
            picked.iter().copied().eq(*at..at + ids.len())
                && ids.iter().enumerate().all(|(offset, id)| {
                    tracks.get(at + offset).and_then(|track| track.id.as_ref()) == Some(id)
                })
        });
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.clear_selection();
            if let Some((at, ids)) = &moved {
                delegate.select_span(*at, at + ids.len() - 1);
            }
            table.rebuild(cx);
        });
        self.moved = moved;
    }

    /// Moves a playlist row, and picks it at its new place once the move has started.
    fn move_track(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let started = self
            .detail
            .update(cx, |detail, cx| detail.move_track(from, to, cx));
        if started {
            self.keep_moved(to, 1, cx);
        }
    }

    /// Moves picked playlist rows together, and picks them at their new place once the move
    /// has started.
    fn move_tracks(&mut self, rows: &[usize], gap: usize, cx: &mut Context<Self>) {
        let landed = self
            .detail
            .update(cx, |detail, cx| detail.move_tracks(rows, gap, cx));
        if let Some(at) = landed {
            self.keep_moved(at, rows.len(), cx);
        }
    }

    /// Picks the `count` rows that landed at `at` and remembers their tracks, so a rebuild keeps
    /// them picked.
    fn keep_moved(&mut self, at: usize, count: usize, cx: &mut Context<Self>) {
        if count == 0 {
            return;
        }
        let tracks = self.detail.read(cx).tracks();
        let ids = (at..at + count)
            .map(|row| tracks.get(row).and_then(|track| track.id.clone()))
            .collect::<Option<Vec<_>>>();
        self.moved = ids.map(|ids| (at, ids));
        self.table.update(cx, |table, cx| {
            table.delegate_mut().select_span(at, at + count - 1);
            cx.notify();
        });
    }

    fn sort_key(&self, cx: &App) -> String {
        match self.detail.read(cx).id() {
            Some(id) if self.section == "playlist" => format!("{}:{id}", self.section),
            _ => self.section.to_owned(),
        }
    }

    fn restore_sorting(&mut self, cx: &mut Context<Self>) {
        let key = self.sort_key(cx);
        if self.sorted.as_deref() == Some(key.as_str()) {
            return;
        }
        self.sorted = Some(key.clone());

        let sorting = TableMemory::of(&key).sorting(&self.settings, cx);
        self.table.clone().set_sorting(sorting, cx);
    }

    fn persist(&mut self, cx: &mut Context<Self>) {
        let key = self.sort_key(cx);
        let memory = TableMemory {
            layout: self.section,
            sort: &key,
        };
        memory.store(&self.settings, &self.table, cx);
    }

    fn sift(&mut self, change: FilterChange, cx: &mut Context<Self>) {
        if matches!(change, FilterChange::Reset) {
            // Reset also clears saved filters that the current rows no longer offer.
            self.filters_pending = false;
            let key = self.sort_key(cx);
            self.settings.update(cx, |settings, cx| {
                settings.set_filters(&key, Default::default(), cx);
            });
        }
        self.table.filter(change, cx);
        self.persist(cx);
        cx.notify();
    }

    /// Fills filter axes the storage names for the detail on show. See `LibraryView::restore`.
    fn restore_filters(&mut self, cx: &mut Context<Self>) {
        // Apply available filters now and look up the latest saved choices again once loaded.
        self.filters_pending = self.detail.read(cx).tracks().is_empty();
        let key = self.sort_key(cx);
        TableMemory::of(&key).restore(&self.settings, &self.table, cx);
    }

    fn header(&self, window: &Window, cx: &Context<Self>) -> PageHero {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let header = self.detail.read(cx).header();
        let kind = header
            .map(|header| header.kind)
            .or_else(|| self.detail.read(cx).kind())
            .unwrap_or(Collection::Album);
        let release = header
            .and_then(|header| header.release)
            .unwrap_or(ReleaseType::Album);
        let title = header
            .map(|header| SharedString::from(header.title.clone()))
            .unwrap_or_default();
        let description = header
            .and_then(|header| header.description.clone())
            .map(SharedString::from);
        let artist = header.and_then(|header| header.artist.clone());
        let artist_refs = header
            .map(|header| header.artist_refs.clone())
            .unwrap_or_default();
        let owner = header.and_then(|header| header.owner.clone());
        let release_date = header.and_then(|header| header.release_date);
        let owner_name = header.and_then(|header| header.owner_name.clone());
        let track_count = header.map(|header| header.track_count).unwrap_or(0);
        let listed = self.detail.read(cx).tracks();
        let duration: std::time::Duration = listed.iter().map(|track| track.duration).sum();
        let eyebrow = match kind {
            Collection::Playlist => t!("kind-playlist"),
            Collection::Album => i18n::lookup(cards::release_key(release), None),
        };

        let mut strip = HeroMetaStrip::new();
        if let Some(artist) = artist {
            // the header's links are stops for Tab, as the player bar's are
            strip = strip.item(
                InlineLinks::artists("detail-artist", &artist_refs, artist, muted).reachable(cx),
            );
        }
        if let Some(owner) = owner {
            strip = strip.item(
                InlineLinks::new(
                    SharedString::new_static("detail-owner"),
                    [InlineLink::new(owner.name.clone(), Some(owner.id.into()))],
                    owner.name,
                    muted,
                )
                .on_click(|id, cx| navigate(Destination::User(id), cx))
                .reachable(cx)
                .truncate(),
            );
        }
        if let Some(release_date) = release_date {
            strip = strip.text(release_date_label(release_date));
        }
        if let Some(owner_name) = owner_name {
            strip = strip.text(owner_name);
        }
        if track_count > 0 {
            strip = strip.text(t!("count-songs", count = track_count));
        }
        if !duration.is_zero() {
            strip = strip.text(runtime(duration));
        }

        let mut play = HeroPlayButton::listed("play-detail", &self.table, self.playback.clone());
        let mut shuffle =
            HeroPlayButton::shuffle_listed("shuffle-detail", &self.table, self.playback.clone());
        if self.detail.read(cx).previewing_playlist() {
            play = play.load_origin(None);
            shuffle = shuffle.load_origin(None);
        }
        let menu = self.menu(cx);
        // Buttons whose action the overflow menu also offers fold into it from the right when
        // the row runs out of room, Download first and Shuffle last. Play and More always show.
        let mut spare = match menu.is_some() {
            true => {
                let gap = ACTION_GAP.to_pixels(window.rem_size());
                let step = Button::width(std::iter::empty::<SharedString>(), window, cx) + gap;
                let room = PageHero::room(self.width - theme.metrics.inset * 2., window, cx);
                ((room - play.width(window, cx) - step) / step)
                    .floor()
                    .max(0.) as usize
            }
            false => usize::MAX,
        };
        let mut fits = || match spare {
            0 => false,
            _ => {
                spare -= 1;
                true
            }
        };
        let (shuffle, folded) = match fits() {
            true => (Some(shuffle), None),
            false => (None, Some(shuffle.shuffle_item(cx))),
        };
        let library = self.library_button(cx).filter(|_| fits());
        let download = self.download_button(cx).filter(|_| fits());
        let import = (library.is_none()
            && self
                .detail
                .read(cx)
                .id()
                .is_some_and(|id| id.soundcloud_id().is_some())
            && !self.detail.read(cx).tracks().is_empty())
        .then(|| {
            let detail = self.detail.clone();
            MenuItem::new("import-soundcloud", t!("playlist-create-title"))
                .icon("icons/square-plus.svg")
                .on_click(move |_, window, cx| Self::import(&detail, window, cx))
        });
        let overflow = menu.map(|menu| {
            Picker::icon("detail-overflow", &self.popovers, "icons/ellipsis.svg")
                .tooltip("common-more")
                .large()
                .left()
                .menu(menu.lead(folded.into_iter().chain(import)))
        });
        // While an import fills the playlist, its progress and Stop import stand with the
        // buttons, in their shortest words so the row keeps to one line.
        let importing = self
            .detail
            .read(cx)
            .id()
            .filter(|id| kind == Collection::Playlist && ImportLine::spoken(id, None, cx).is_some())
            .map(|id| ImportLine::new(id.clone()).stoppable().compact());

        let cover = header.and_then(|header| header.cover.clone());
        let detail = self.detail.read(cx);
        let pin = match kind {
            Collection::Album => detail.album().map(|album| &album.id),
            Collection::Playlist => detail.id(),
        }
        // a playlist of the connected account is not pinned, so its hero is not dragged either
        .filter(|id| !id.is_linked())
        .map(|id| {
            let kind = match kind {
                Collection::Album => PinKind::Album,
                Collection::Playlist => PinKind::Playlist,
            };
            Pin::new(kind, id.to_string(), title.clone()).cover(cover.clone())
        });

        let view = self.me.clone();
        let view_cover = cover.clone().map(|cover| {
            let view = self.me.clone();
            let title = title.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    this.open_cover_viewer(title.clone(), cover.clone(), cx);
                })
                .ok();
            }
        });
        PageHero::new("detail-hero", title)
            .pending(header.is_none() && self.detail.read(cx).is_loading())
            .pin(pin)
            .when(cover.is_some() && Stage::shown(cx), PageHero::shadowed)
            .cover(cover)
            .cover_preview(header.and_then(|header| header.cover_preview.clone()))
            .cover_away(self.cover_viewer.read(cx).is_open())
            .when_some(view_cover, |hero, on_cover| hero.on_cover_click(on_cover))
            .eyebrow(eyebrow)
            .when_some(description, PageHero::description)
            .meta(strip)
            .action(play)
            .actions(shuffle)
            .actions(library)
            .actions(download)
            .actions(overflow)
            .actions(importing)
            .drag_start(move |event, window, cx| {
                window.prevent_default();
                view.update(cx, |this, cx| {
                    this.context_menu = Some(event.position);
                    cx.notify();
                })
                .ok();
            })
    }

    /// Opens the album's or the playlist's `large` cover in the viewer.
    fn open_cover_viewer(&mut self, title: SharedString, large: String, cx: &mut Context<Self>) {
        let owner = self.detail.read(cx).id().map(Shelved::item);
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.open(owner, title, large, false, cx);
        });
    }

    /// Copy the loaded public collection into a new Musicat playlist.
    fn import(detail: &Entity<Detail>, window: &mut Window, cx: &mut App) {
        let songs = detail.read(cx).tracks().to_vec();
        PlaylistEditor::open(
            Edit::Create {
                addition: state::Addition::Songs(songs),
                shelf: Shelf::Streaming,
            },
            window,
            cx,
        );
    }

    fn library_button(&self, cx: &App) -> Option<Button> {
        let theme = *cx.theme();
        let library = Musicat::global(cx).library.clone();
        let detail = self.detail.read(cx);
        let id = detail.id()?.to_owned();

        let session = Musicat::global(cx).session.read(cx);
        if id.soundcloud_id().is_some() {
            let detail = self.detail.clone();
            let empty = detail.read(cx).tracks().is_empty();
            return Some(
                Button::new("import-soundcloud")
                    .reachable()
                    .outline()
                    .icon("icons/square-plus.svg")
                    .tooltip("playlist-create-title")
                    .disabled(empty)
                    .on_click(move |_, window, cx| Self::import(&detail, window, cx)),
            );
        }
        let (target, saved, busy) = match detail.header()?.kind {
            Collection::Album => {
                let album = detail.album()?.clone();
                if !session.saves(Shelf::of(&album.id), MediaKind::Album) {
                    return None;
                }
                let saved = library.read(cx).saved_album(&album.id);
                let busy = library.read(cx).pending_album(&album.id);
                (Saveable::Album(album), saved, busy)
            }
            Collection::Playlist => {
                let known = library.read(cx).playlist(&id).cloned();
                let playlist = known.clone().or_else(|| detail.playlist().cloned())?;
                if playlist.owned || !session.saves(Shelf::of(&playlist.id), MediaKind::Playlist) {
                    return None;
                }
                (Saveable::Playlist(playlist), known.is_some(), false)
            }
        };

        let heart = Button::new("detail-toggle-library")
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
            .disabled(busy);

        Some(
            match saved {
                true => heart.tint(theme.primary),
                false => heart,
            }
            .on_click(move |_, _, cx| {
                library.update(cx, |library, cx| match &target {
                    // Over a catalog the heart only unstars, so it is the way back and needs no
                    // toast.
                    Saveable::Album(album)
                        if saved && !library.shape(Shelf::of(&album.id)).is_catalog() =>
                    {
                        library.toggle_album(album.clone(), cx)
                    }
                    Saveable::Album(album) => library.heart_album(album.clone(), cx),
                    Saveable::Playlist(playlist) if saved => {
                        library.remove_playlist_from_library(playlist.id.clone(), cx)
                    }
                    Saveable::Playlist(playlist) => {
                        library.add_playlist_to_library(playlist.clone(), cx)
                    }
                });
            }),
        )
    }

    /// Where this page's own download stands, as the download button shows it.
    fn download_shown(&self, cx: &App) -> Option<DownloadShown> {
        let detail = self.detail.read(cx);
        let id = detail.id()?;
        let kind = detail.header()?.kind;
        let downloads = Musicat::global(cx).downloads.read(cx);
        Some(DownloadShown {
            progress: downloads.set(kind, id),
            percent: (downloads.share(kind, id) * 100.).round() as u8,
        })
    }

    /// Downloads the album or playlist for offline play, or removes its download. It shows for a
    /// provider whose tracks can be downloaded, and for one that is offline with this page
    /// downloaded.
    fn download_button(&self, cx: &App) -> Option<Button> {
        let theme = *cx.theme();
        let musicat = Musicat::global(cx);
        let downloads = musicat.downloads.clone();
        let detail = self.detail.read(cx);
        let id = detail.id()?.clone();
        // A playlist of the connected account is not downloaded whole: its songs download one by
        // one like any other, and a copy saved to Musicat downloads as a playlist.
        if id.is_local() || id.soundcloud_id().is_some() || id.is_linked() {
            return None;
        }
        let kind = detail.header()?.kind;
        let progress = downloads.read(cx).set(kind, &id);
        if progress.is_none() && !musicat.session.read(cx).downloads() {
            return None;
        }
        let album = detail.album().cloned();
        let playlist = detail.playlist().cloned();
        let page = self.detail.clone();
        let share = downloads.read(cx).share(kind, &id);
        let ring = |done: f32, color: Hsla| {
            ArrowRing::new("detail-download-ring", Some(done)).color(color)
        };
        let button = Button::new("detail-download").reachable().outline();
        Some(
            match progress {
                None => button.icon("icons/download.svg").tooltip("menu-download"),
                Some(Progress::Failed) => button
                    .leading(ring(share, theme.danger))
                    .tooltip("menu-download"),
                Some(Progress::Waiting | Progress::Running) => button
                    .leading(ring(share, theme.primary))
                    .tooltip("menu-downloading"),
                Some(Progress::Done) => button
                    .leading(ring(1., theme.primary))
                    .tooltip("menu-remove-download"),
            }
            .on_click(move |_, _, cx| {
                downloads.update(cx, |downloads, cx| match (progress, &album, &playlist) {
                    (None | Some(Progress::Failed), Some(_), _) => {
                        // Both come from the page as it is now, so a render never copies the
                        // whole track list and the album always goes with its own tracks.
                        let page = page.read(cx);
                        let Some(album) = page.album().cloned() else {
                            return;
                        };
                        let tracks = page.tracks().to_vec();
                        downloads.download_album(
                            AlbumDetail {
                                album,
                                tracks,
                                release_at: None,
                            },
                            cx,
                        );
                    }
                    (None | Some(Progress::Failed), None, Some(playlist)) => {
                        downloads.download_playlist_by_id(playlist, cx);
                    }
                    (None | Some(Progress::Failed), None, None) => {}
                    _ => downloads.remove_set(kind, &id, cx),
                })
            }),
        )
    }

    /// The recommendation rails under the table, on album pages only: related releases,
    /// then similar artists, each shown while its list holds something. While nothing of
    /// either is up yet, a pending releases rail stands in for both.
    fn recommended(&self, window: &Window, cx: &mut App) -> Vec<AnyElement> {
        let inset = cx.theme().metrics.inset;
        let width = Span::of(window, cx, |pane| {
            Page::table_width_in(pane, cx) - inset * 2.
        });
        let detail = self.detail.read(cx);
        let Some(album) = detail.album() else {
            return Vec::new();
        };
        let title = match detail.more_by() && !album.artists.is_empty() {
            true => t!("album-more-by", artist = album.artists.clone()),
            false => t!("album-also-like"),
        };
        let filling = detail.is_filling();
        let albums = detail.also_like().len();
        let artists = detail.similar().len();
        if albums == 0 && artists == 0 {
            return match filling {
                true => vec![CardRail::new("detail-also-like", 0, title, width).into_any_element()],
                false => Vec::new(),
            };
        }

        let subject = &album.id;
        let mut rails = Vec::new();
        if albums > 0 {
            let opened = self.me.clone();
            rails.push(
                CardRail::new("detail-also-like", 0, title, width)
                    .subject(subject)
                    .cards(albums, move |position, _, cx| {
                        let view = opened.upgrade()?;
                        let held = view.read(cx);
                        let album = held.detail.read(cx).also_like().get(position)?;
                        let id = SharedString::from(format!("detail-also-like-{}", album.id));
                        Some(cards::album_card(id, album, &held.playback, cx))
                    })
                    .into_any_element(),
            );
        }
        if artists > 0 {
            let opened = self.me.clone();
            rails.push(
                CardRail::new("detail-similar", 1, t!("album-similar-artists"), width)
                    .subject(subject)
                    .cards(artists, move |position, _, cx| {
                        let view = opened.upgrade()?;
                        let held = view.read(cx);
                        let artist = held.detail.read(cx).similar().get(position)?;
                        let id = SharedString::from(format!("detail-similar-{}", artist.id));
                        Some(cards::artist_card(id, artist, &held.playback, cx))
                    })
                    .into_any_element(),
            );
        }
        rails
    }

    /// The quiet lines under the table: an album's copyright and label, and on a playlist of
    /// the connected YouTube account how many of its rows are not listed because nothing public
    /// plays them, and whether the read could not finish it. The number is all the app knows of
    /// those rows, and it is known only once the whole playlist is read. Nothing on any other
    /// playlist and on an album whose provider names neither.
    fn notices(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let detail = self.detail.read(cx);
        let notices = match (detail.album(), detail.playlist()) {
            (Some(album), _) => copyright_notices(album),
            (_, Some(playlist)) => playlist_notices(playlist.incomplete, playlist.left_out),
            _ => Vec::new(),
        };
        if notices.is_empty() {
            return None;
        }
        Some(
            div()
                .px(theme.metrics.pad * 2.)
                .pt_2()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .text_size(theme.text(Text::Tiny))
                .text_color(theme.muted_foreground)
                .children(
                    notices
                        .into_iter()
                        .enumerate()
                        .map(|(index, notice)| Label::new(notice).spoken(("detail-notice", index))),
                )
                .into_any_element(),
        )
    }

    fn menu(&self, cx: &App) -> Option<Menu> {
        let detail = self.detail.read(cx);
        let id = detail.id()?.to_owned();
        let header = detail.header()?;

        let item = match header.kind {
            Collection::Album => Item::Album(detail.album()?.clone()),
            Collection::Playlist => {
                let saved = Musicat::global(cx).library.read(cx).playlist(&id).cloned();
                let shown = detail.playlist().cloned();
                Item::Playlist(match (shown, saved) {
                    (Some(shown), Some(saved)) => Playlist {
                        cover: shown.cover.or(saved.cover),
                        public: saved.public,
                        ..shown
                    },
                    (Some(shown), None) => shown,
                    (None, Some(saved)) => saved,
                    (None, None) => return None,
                })
            }
        };
        let menus = self.table.read(cx).delegate().source().menu();
        Some(item.menu(menus, self.playback.clone(), false, cx))
    }
}

impl Render for DetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.download = self.download_shown(cx);
        let detail = self.detail.read(cx);
        let owner = detail.id().map(Shelved::item);
        let cover = detail.header().and_then(|header| header.cover.clone());
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.close_if_stale(owner.as_ref(), cover.as_deref(), window, cx)
        });
        if let Some(failure) = self.failure(cx) {
            CoverViewer::unseen(&self.cover_viewer, cx);
            return div()
                .id("detail-failure")
                .role(Role::Alert)
                .relative()
                .size_full()
                .child(failure)
                .into_any_element();
        }

        let inset = cx.theme().metrics.inset;
        self.width = Page::table_width(window, cx);

        let context_menu = self.context_menu.and_then(|position| {
            let menu = self.menu(cx)?;
            Some(
                Popup::new(position, menu).on_close(cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                })),
            )
        });

        let rails = self.recommended(window, cx);
        let stage = self.stage(cx);
        let release_at = self
            .detail
            .read(cx)
            .header()
            .and_then(|header| header.release_at);
        let countdown = countdown::left(release_at, &mut self.countdown_tick, cx);
        if release_at.is_some() && countdown.is_none() {
            let detail = self.detail.clone();
            cx.defer(move |cx| detail.update(cx, |detail, cx| detail.reload_released_album(cx)));
        }
        let countdown = countdown.map(|left| countdown::pill("album-release-countdown", left, cx));
        // The table is named after the playlist or album it lists, "Songs" until that loads.
        let listed = self
            .detail
            .read(cx)
            .header()
            .map(|header| SharedString::from(header.title.clone()))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| t!("table-songs"));
        let review = self
            .review_playlist(cx)
            .filter(|id| PlaylistReview::shown(id, cx));
        let page = Page::new("detail-page", &self.scrollbar)
            .hold()
            .pt(inset)
            .pb(inset)
            .sticky_header(stage, self.header(window, cx), window, cx)
            // The countdown keeps its place while it is away, so the table stays the page's
            // third child and its rows are measured from the same child each frame.
            .child(div().when_some(countdown, |this, pill| {
                this.flex().px(inset).pb_6().child(pill)
            }))
            .table(&self.table, listed);
        // the section follows the table
        let review_place = page.next_place();
        if let Some(id) = &review {
            self.reveal(id, review_place, window, cx);
        }
        let held = review.is_some() && self.review_focus.contains_focused(window, cx);
        let list = self.table.read(cx).focus_handle(cx);
        // measured against the page as last drawn, where the review still stands
        let kept = self.review_focus.contains_focused(window, cx);
        match LeftReview::of(
            self.review_held,
            review.is_some(),
            list.is_focused(window),
            kept,
        ) {
            Some(LeftReview::Focus) => {
                // the list takes the focus in this frame, since nothing holds it until it does
                window.focus(&list, cx);
                let table = self.table.clone();
                window.on_next_frame(move |window, cx| {
                    table.update(cx, |table, cx| table.show_caret(window, cx))
                });
            }
            Some(LeftReview::Show) => {
                let table = self.table.clone();
                window.on_next_frame(move |window, cx| {
                    table.update(cx, |table, cx| table.show_caret(window, cx))
                });
            }
            None => {}
        }
        self.review_held = held;
        // the section emptied, so the preview it started ends
        if self.review_open && review.is_none() {
            cx.defer(PlaylistReview::release);
        }
        self.review_open = review.is_some();
        let exit = list.clone();
        let bar = self.scrollbar.clone();
        let (held_bar, review_top) = (self.scrollbar.clone(), self.review_top.clone());
        let review_focus = self.review_focus.clone();
        if review.is_none() {
            self.review_top.set(None);
        }

        div()
            .relative()
            .size_full()
            // the song list, then the review under it, are one stretch of the page's Tab order,
            // walked as they are drawn and left at either end for the stops around them
            .when(review.is_some(), |this| {
                this.key_context(input::REVIEW_PAGE_CONTEXT)
            })
            .child(
                page
                    // the section keeps its place when it is away, so the children after the
                    // table stay where they are
                    .child(div().when_some(review, |this, id| {
                        this.key_context(input::REVIEW_CONTEXT)
                            .track_focus(&self.review_focus)
                            .on_children_prepainted(move |bounds, window, cx| {
                                let Some(section) = bounds.first() else {
                                    return;
                                };
                                hold_place(
                                    &held_bar,
                                    &review_top,
                                    &review_focus,
                                    section.top(),
                                    window,
                                    cx,
                                );
                            })
                            .px(inset)
                            .pt_10()
                            .child(
                                PlaylistReview::new("import-review", id)
                                    .exit(exit)
                                    .on_reveal(move |area, window, cx| {
                                        // the area is laid out at the scroll of this frame, and
                                        // the page moves on the next
                                        let seen = -bar.read(cx).scroll().offset().y;
                                        let bar = bar.clone();
                                        window.on_next_frame(move |window, cx| {
                                            let scrolled = -bar.read(cx).scroll().offset().y;
                                            keep_in_view(
                                                &bar,
                                                since(area, seen, scrolled),
                                                cx.theme().metrics.header,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                    }))
                    .children(self.notices(cx))
                    .child(
                        div()
                            .px(inset)
                            .pt_10()
                            .flex()
                            .flex_col()
                            .gap_10()
                            .children(rails.into_iter().map(|rail| div().mx(-inset).child(rail))),
                    ),
            )
            .when_some(context_menu, |this, menu| this.child(menu))
            .child(self.cover_viewer.clone())
            .into_any_element()
    }
}

impl DetailView {
    /// Ends the preview the import review started, once the review the page drew goes away.
    fn close_review(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.review_open) {
            PlaylistReview::release(cx);
        }
    }

    /// The playlist whose import review the page shows, when it shows a playlist.
    fn review_playlist(&self, cx: &App) -> Option<ItemId> {
        let detail = self.detail.read(cx);
        detail.playlist()?;
        detail.id().cloned()
    }

    /// Brings the Not added yet section, the page's child at `place`, into view once it is laid
    /// out, when Review on an import's toast asked for it.
    fn reveal(&self, playlist: &ItemId, place: usize, window: &mut Window, cx: &App) {
        let imports = Musicat::global(cx).imports.clone();
        if !imports.read(cx).revealing(playlist) {
            return;
        }
        let bar = self.scrollbar.clone();
        window.on_next_frame(move |window, cx| {
            imports.update(cx, |imports, _| imports.revealed());
            bar.update(cx, |bar, _| {
                let scroll = bar.scroll().clone();
                let (Some(first), Some(section)) =
                    (scroll.bounds_for_item(0), scroll.bounds_for_item(place))
                else {
                    return;
                };
                let reach = scroll.max_offset().y;
                // the section stands below what a pinned page hero covers of the top
                let goal = (section.origin.y - first.origin.y - bar.covered_top())
                    .min(reach)
                    .max(Pixels::ZERO);
                bar.aim(-goal, window);
            });
        });
    }

    /// The hero with its cover washed down to its colours behind it. The banner's room is kept
    /// while the header loads, so the skeleton stands where the hero will, and a header with no
    /// cover goes without.
    fn stage(&self, cx: &Context<Self>) -> Stage {
        let header = self.detail.read(cx).header();
        let cover = header.map(|header| header.cover.clone());
        let preview = header.and_then(|header| header.cover_preview.clone());
        Stage::backdrop(&self.scrollbar).map(|stage| match cover {
            Some(None) => stage,
            cover => stage.cover(cover.flatten(), preview),
        })
    }

    /// The page an album or a playlist shows instead of its header and its table when it cannot
    /// be read: the No connection state as soon as the network is gone, whatever rows this page
    /// happens to hold, and the failure of its own load otherwise. A downloaded album or
    /// playlist opens from its kept copy instead, network or not, and so does a playlist shown
    /// from the copy kept when it was last opened.
    /// What a playlist of the connected YouTube account shows in place of its songs once that
    /// account has to sign in again: why, and the button that opens the account page of
    /// Settings and starts the sign-in there. Settings alone draws what a sign-in asks for, as
    /// the choice of a channel, so the sign-in never runs behind this page. The page reads the
    /// playlist again by itself once the account is connected.
    fn reconnect(&self) -> Vacancy {
        Vacancy::new(t!("detail-linked-signed-out"))
            .spoken("detail-linked-signed-out")
            .icon(crate::shared::blend::LINKED_MARK)
            .action(
                Button::new("detail-linked-reconnect")
                    .reachable()
                    .label(t!("detail-linked-reconnect"))
                    .primary()
                    .on_click(|_, _, cx| {
                        let linked = Musicat::global(cx).linked.clone();
                        linked.update(cx, |linked, cx| linked.ask_to_sign_in(cx));
                        navigate(Destination::Settings(SettingsPage::Account), cx);
                    }),
            )
    }

    fn failure(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.read(cx);
        let id = detail.id()?.to_owned();
        // A playlist of the connected YouTube account with nothing kept of it: the sign-in is
        // gone, so the page offers a new one rather than another try that would fail the same.
        if detail.unlinked() && detail.error().is_some() {
            return Some(self.reconnect().size_full().into_any_element());
        }
        let kept = detail.kind().is_some_and(|kind| {
            Musicat::global(cx)
                .downloads
                .read(cx)
                .set(kind, &id)
                .is_some()
        });
        if (kept || detail.is_stale()) && detail.error().is_none() {
            return None;
        }
        let reason = match trouble::unreachable(Shelf::of(&id), cx) {
            true => None,
            false => Some(self.detail.read(cx).error()?.to_owned()),
        };
        let detail = self.detail.clone();

        Some(
            trouble::lost(
                "detail-lost",
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| {
                    detail.update(cx, |detail, cx| detail.reload(cx));
                },
                cx,
            )
            .size_full()
            .into_any_element(),
        )
    }
}

impl Searchable for DetailView {
    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().set_query(query, cx);
            table.refresh(cx);
        });
        cx.notify();
    }

    fn hint() -> SharedString {
        "filter-album".into()
    }
}

impl DetailView {
    fn sorts(&self, cx: &App) -> Vec<SortAxis> {
        self.table.sortables(cx)
    }

    fn set_sort(&mut self, key: &'static str, cx: &mut Context<Self>) {
        self.table.clone().cycle_sort(key, cx);
        cx.notify();
    }
}

impl Tooled for DetailView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, cx: &App) -> Vec<Tool> {
        let sifted = self.me.clone();
        let sorted = self.me.clone();

        vec![
            tools::filters(
                &self.popovers,
                &self.sliders,
                self.table.filters(cx),
                move |change, cx| {
                    sifted.update(cx, |view, cx| view.sift(change, cx)).ok();
                },
                cx,
            ),
            tools::sorts(
                &self.popovers,
                self.sorts(cx),
                move |key, cx| {
                    sorted.update(cx, |view, cx| view.set_sort(key, cx)).ok();
                },
                cx,
            ),
        ]
    }
}

/// Leaves the page of playlist `id` once it is gone, back where the listener came from or to
/// the playlists of the library.
fn leave_playlist(id: &ItemId, cx: &mut App) {
    let trail = router::trail(cx);
    if trail.read(cx).current() != router::Destination::Playlist(id.text().into()) {
        return;
    }
    match trail.read(cx).can_go_back() {
        true => router::back(cx),
        false => router::navigate(
            router::Destination::Library(router::LibraryTab::Playlists),
            cx,
        ),
    }
}

/// The skeleton rows the song list draws while the page is `loading` and holds no rows yet:
/// as many as the header's `count`, or a screenful when it reports none. A page fetched again
/// after it showed its rows (`reloading`) draws none, an empty playlist included, since a
/// screenful standing in for a moment as its first song is added would push everything below
/// the list down the page and back.
fn skeletons(loading: bool, reloading: bool, count: u32) -> Option<Pending> {
    if !loading || reloading {
        return None;
    }
    Some(match count {
        0 => Pending::Screen,
        count => Pending::Rows(count as usize),
    })
}

/// Shows the focused part of the import review again, whose top is `top` in window
/// coordinates this frame, when what stands above it changed height while the focus is in it.
/// Accepting a song adds it to the list above after the next row's control took the focus, and
/// could push that control down under the player bar. The part is shown as any reveal shows it,
/// from where it is laid out next: not at all while it is still in view, and by the least
/// scroll that brings it back otherwise. The page never follows the review's move by itself, so
/// a list that grows for a moment as it reloads cannot carry the page away. The review's place
/// is measured apart from the scroll, so the reader's own scrolling never counts as a move.
fn hold_place(
    bar: &Entity<Scrollbar>,
    last: &Rc<Cell<Option<Pixels>>>,
    review: &FocusHandle,
    top: Pixels,
    window: &mut Window,
    cx: &App,
) {
    let held = review.contains_focused(window, cx);
    let scroll = bar.read(cx).scroll().clone();
    // how far down the page's content the review starts, whatever the page is scrolled to
    let at = top - scroll.bounds().top() - scroll.offset().y;
    if pushed(last.replace(Some(at)), at, held).is_none() {
        return;
    }
    window.on_next_frame(|window, cx| {
        import::reveal_again(cx);
        window.refresh();
    });
}

/// How far the review was pushed down the page since it stood `was` from the top of the page's
/// content, now that it stands `at`, when the focus is in it (`held`) and it moved at all.
fn pushed(was: Option<Pixels>, at: Pixels, held: bool) -> Option<Pixels> {
    was.map(|was| at - was)
        .filter(|shift| held && *shift != Pixels::ZERO)
}

/// Where `area`, laid out while the page stood scrolled `seen` down, stands in the window now
/// that the page stands scrolled `scrolled` down: a glide's step or the review's follow may have
/// moved the page between the frame that measured the area and the one that acts on it.
fn since(area: Bounds<Pixels>, seen: Pixels, scrolled: Pixels) -> Bounds<Pixels> {
    Bounds {
        origin: point(area.origin.x, area.origin.y - (scrolled - seen)),
        size: area.size,
    }
}

/// What a connected playlist says under its rows: that it could not be read in full, when
/// that is so, and how many of its rows are not listed, when any are. Those rows never become
/// tracks, so there is no more to say of them. Nothing when every row is listed.
fn playlist_notices(incomplete: bool, left_out: u32) -> Vec<SharedString> {
    let unfinished = incomplete.then(|| t!("detail-linked-incomplete"));
    let unlisted = (left_out > 0).then(|| t!("detail-linked-left-out", count = left_out));
    unfinished.into_iter().chain(unlisted).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, point, px, size};
    use ui::into_view;

    #[test]
    fn a_playlist_says_how_many_rows_it_leaves_out_only_when_it_leaves_some() {
        assert!(playlist_notices(false, 0).is_empty());
        assert_eq!(playlist_notices(false, 1).len(), 1);
        assert_eq!(playlist_notices(false, 3).len(), 1);
        // one that could not be read in full says so first, whatever it counted
        assert_eq!(playlist_notices(true, 0).len(), 1);
        assert_eq!(playlist_notices(true, 3).len(), 2);
    }

    #[test]
    fn a_song_added_above_the_focused_review_moves_the_page_by_its_height() {
        // the review stood 900 down the page, and a row of 40 came in above it
        assert_eq!(pushed(Some(px(900.)), px(940.), true), Some(px(40.)));
        // without the focus in it, or unmoved, or measured for the first time, it is left be
        assert_eq!(pushed(Some(px(900.)), px(940.), false), None);
        assert_eq!(pushed(Some(px(900.)), px(900.), true), None);
        assert_eq!(pushed(None, px(940.), true), None);
    }

    #[test]
    fn a_song_added_above_the_review_asks_for_one_reveal() {
        // the review measured frame after frame: the song lands, then nothing moves again
        let mut last = None;
        let shifts: Vec<_> = [900., 940., 940., 940.]
            .into_iter()
            .map(|at| pushed(last.replace(px(at)), px(at), true))
            .collect();
        assert_eq!(shifts, [None, Some(px(40.)), None, None]);
    }

    #[test]
    fn a_control_in_view_on_a_page_at_its_top_scrolls_nothing() {
        // the page at its top, the review pushed down 325 by a list that grew as it reloaded:
        // Find a match stands at 451 to 477 in a room from 133 to 680, so showing it again
        // leaves the page where it is rather than following the review
        let find = Bounds::new(point(px(0.), px(451.)), size(px(120.), px(26.)));
        assert_eq!(
            into_view(since(find, Pixels::ZERO, Pixels::ZERO), px(133.), px(680.)),
            Pixels::ZERO
        );
        // only a control pushed under the player bar scrolls, and by no more than clears it
        let pushed_down = Bounds::new(point(px(0.), px(670.)), size(px(120.), px(26.)));
        assert_eq!(
            into_view(
                since(pushed_down, Pixels::ZERO, Pixels::ZERO),
                px(133.),
                px(680.)
            ),
            px(16.)
        );
    }

    #[test]
    fn an_empty_playlist_fetched_again_draws_no_skeletons() {
        // the first song added sets the playlist loading again with no rows yet, and the list
        // stays as it was rather than growing by a screenful until the load lands
        assert_eq!(skeletons(true, true, 0), None);
        assert_eq!(skeletons(true, true, 12), None);
        // a page opening for the first time still stands its rows in
        assert_eq!(skeletons(true, false, 0), Some(Pending::Screen));
        assert_eq!(skeletons(true, false, 12), Some(Pending::Rows(12)));
        assert_eq!(skeletons(false, false, 0), None);
    }

    #[test]
    fn the_first_song_added_to_an_empty_playlist_leaves_the_review_control_in_place() {
        // the page at its top, Find a match at 577 to 603 in a room from 133 to 680
        let room = (px(133.), px(680.));
        let before = Bounds::new(point(px(0.), px(577.)), size(px(120.), px(26.)));
        assert_eq!(into_view(before, room.0, room.1), Pixels::ZERO);
        // the table takes its first row of 67, and the control, carried down as far, still
        // stands in the room, so showing it again scrolls nothing
        let one_row = Bounds::new(point(px(0.), px(644.)), size(px(120.), px(26.)));
        assert_eq!(
            into_view(since(one_row, Pixels::ZERO, Pixels::ZERO), room.0, room.1),
            Pixels::ZERO
        );
        // a screenful of skeletons standing in as the playlist loaded again carried it 400
        // down, and showing it there scrolled the page 323 just before they went
        let skeletons = Bounds::new(point(px(0.), px(977.)), size(px(120.), px(26.)));
        assert_eq!(into_view(skeletons, room.0, room.1), px(323.));
    }

    #[test]
    fn a_control_already_in_view_scrolls_nothing() {
        // Skip seen at 550 to 576 in a room from 100 to 700
        let skip = Bounds::new(point(px(0.), px(550.)), size(px(80.), px(26.)));
        assert_eq!(
            into_view(since(skip, px(300.), px(300.)), px(100.), px(700.)),
            Pixels::ZERO
        );
        // nor after the page followed a song added above, by the 40 it moved, which carried
        // the control as far
        assert_eq!(
            into_view(since(skip, px(300.), px(340.)), px(100.), px(700.)),
            Pixels::ZERO
        );
    }

    #[test]
    fn a_control_measured_before_the_page_moved_is_placed_where_it_stands_now() {
        // laid out at 650 to 676 with the page 300 down, then a glide carried the page 100
        // further, so the control stands at 550 and needs no scroll rather than 76
        let control = Bounds::new(point(px(0.), px(650.)), size(px(80.), px(26.)));
        let now = since(control, px(300.), px(400.));
        assert_eq!(now.top(), px(550.));
        assert_eq!(into_view(now, px(100.), px(700.)), Pixels::ZERO);
        assert_eq!(into_view(control, px(100.), px(600.)), px(76.));
    }

    #[test]
    fn a_control_under_the_player_bar_scrolls_up_to_clear_it() {
        // the control seen at 614 to 640, the room ending where the bar and its margin begin
        let control = Bounds::new(point(px(0.), px(614.)), size(px(80.), px(26.)));
        assert_eq!(into_view(control, px(100.), px(596.)), px(44.));
        // one already in the room needs no scroll
        let shown = Bounds::new(point(px(0.), px(300.)), size(px(80.), px(26.)));
        assert_eq!(into_view(shown, px(100.), px(596.)), Pixels::ZERO);
        // a part taller than the room shows its top first
        let tall = Bounds::new(point(px(0.), px(500.)), size(px(80.), px(900.)));
        assert_eq!(into_view(tall, px(100.), px(596.)), px(400.));
    }

    #[test]
    fn a_review_emptied_under_the_focus_hands_it_to_the_song_list() {
        // the last song left with no note behind it, so the review is no longer drawn
        assert_eq!(
            LeftReview::of(true, false, false, true),
            Some(LeftReview::Focus)
        );
        // also when the section already handed the list the focus as it emptied
        assert_eq!(
            LeftReview::of(true, false, true, false),
            Some(LeftReview::Focus)
        );
    }

    #[test]
    fn a_review_gone_after_a_dialog_took_the_focus_leaves_it_with_the_dialog() {
        // the dialog's field holds the focus, so the list claims none in the frame it opens
        assert_eq!(LeftReview::of(true, false, false, false), None);
    }

    #[test]
    fn tab_from_the_review_to_the_list_brings_the_list_into_view() {
        assert_eq!(
            LeftReview::of(true, true, true, false),
            Some(LeftReview::Show)
        );
    }

    #[test]
    fn the_list_is_left_alone_while_the_review_did_not_hold_the_focus() {
        assert_eq!(LeftReview::of(false, false, true, false), None);
        assert_eq!(LeftReview::of(false, true, true, false), None);
        assert_eq!(LeftReview::of(true, true, false, true), None);
    }
}
