use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use ui::InSet as _;
use ui::{
    ActiveTheme as _, Card, Deck, DraggedPin, Edge, Expands as _, KeyboardStop as _, Label,
    Landmark as _, MenuItem, Panel, Picker, Pin, PinKind, Pinnable as _, Popup, Region,
    Regioned as _, Roving, SNUG, Scroller, SelectFirst, SelectLast, SelectNext, SelectPrevious,
    Shield, Side, Spot, Step, Stop, Text, Vacancy, drop_gap, drop_into, drop_marker,
};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, DragMoveEvent, Entity, FocusHandle, FontWeight, MouseButton,
    MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, svg,
};
use gpui::{Window, canvas, div, px};
use input::NAV_LIST_CONTEXT;
use music::features::OutsideInPlaylists;
use music::{ItemId, Shape, Track, TrackId};
use router::{Destination, Navigation, NavigationEvent, navigate};
use state::{
    Addition, AppSettings, Item, Leaving, Library, Musicat, Origin, Outcome, PinSort, Pins,
    Playback, Shelf, Slot, Toast, Toasts, Variant,
};

use crate::chrome::{KeepsListKeys as _, panels};
use crate::shared::card_walk::{CardWalk, Lay};
use crate::shared::grid_walk::DeckRow;
use crate::shared::menus::{ItemMenu, item_menu};
use crate::shared::nav::nav_icon;
use crate::shared::pins::{carried_track, leaving};
use crate::shared::playlist_editor::{Edit, PlaylistEditor};

/// The one drag list the pinned section keeps, so a pin dropped anywhere in it lands in order.
const PINS: &str = "sidebar-pins";

const MIN_WIDTH: Pixels = px(160.);
const MAX_WIDTH: Pixels = px(400.);
const HINT_HEIGHT: Pixels = px(42.);
const VACANCY_HEIGHT: Pixels = px(88.);
/// How far the pin mark on a library row falls back from the accent.
const PIN_MARK: f32 = 0.7;
/// The space between two pinned entries, the same as the `gap_1` between the rows above them.
const ROW_GAP: Pixels = px(4.);
/// The rail's side padding in rem.
const RAIL_INSET: f32 = 0.5;
const BORDER: Pixels = px(1.);
/// How far the scrollbar's thumb stands in from the sidebar's edge, which sets it about midway
/// between the rows and the sheet's edge.
const BAR_INSET: Pixels = px(2.);
/// The side padding of a navigation row, which the library heading lines up with. It matches
/// the regular `ui::Button`.
const ROW_INSET: Pixels = px(12.);

pub(crate) struct SidebarLeft {
    settings: Entity<AppSettings>,
    trail: Entity<Navigation>,
    width: Pixels,
    open: bool,
    /// Whether the listener folded the sidebar down to the rail.
    rail: bool,
    /// Whether the bars are being arranged, which opens the sidebar so items can go into it.
    arranging: bool,
    rail_width: Pixels,
    /// Whether the window leaves too little room for the full width, so only the rail fits.
    narrow: bool,
    cramped: bool,
    forced: Option<bool>,
    resize: super::SidebarResize,
    pinned_open: bool,
    dropping: bool,
    drop_gap: Option<usize>,
    /// The playlist a dragged song is held over, which takes the song instead of a new pin.
    drop_into: Option<Pin>,
    playback: Entity<Playback>,
    pins: Entity<Pins>,
    library: Entity<Library>,
    track_menu: ItemMenu,
    context_menu: Option<(Pin, Point<Pixels>)>,
    scrollbar: Entity<ui::Scrollbar>,
    popovers: ui::Popovers,
    /// The navigation rows, one stop for Tab that the arrow keys walk.
    rows: Roving<Row>,
    /// How many navigation rows the list holds, the count each of them announces.
    row_count: usize,
    /// The toggle that opens and closes the pinned section, a stop of its own after the rows.
    pins_toggle: FocusHandle,
    /// Where the pinned entries started, in window coordinates, when they were last drawn, so
    /// the keyboard knows which of them are in view.
    pins_top: Rc<Cell<Option<Pixels>>>,
    /// The walk of the pinned entries as last drawn, so a page opened from a pin leaves the
    /// keyboard on it as one opened from a row does.
    pins_walk: Option<CardWalk<PinMark>>,
}

/// One row of the sidebar's list of pages for the keyboard: the button of an item in one of
/// the sidebar's slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Row {
    Item(Item),
}

/// The pinned entry the keyboard marked, by the pin's kind and id, which name it however the
/// list moves.
#[derive(Clone, Debug, PartialEq)]
struct PinMark {
    kind: PinKind,
    id: String,
}

impl PinMark {
    fn of(pin: &Pin) -> Self {
        Self {
            kind: pin.kind,
            id: pin.id.clone(),
        }
    }
}

impl SidebarLeft {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = Musicat::global(cx).settings.clone();
        let playback = Musicat::global(cx).playback.clone();
        let pins = Musicat::global(cx).pins.clone();
        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        cx.observe(&pins, |_, _, cx| cx.notify()).detach();
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        let session = Musicat::global(cx).session.clone();
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        // a Comments item placed here shows while a song can carry them
        let comments = Musicat::global(cx).comments.clone();
        cx.observe(&comments, |_, _, cx| cx.notify()).detach();
        let chrome = super::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let me = cx.entity_id();
        let playlist_scrollbar = cx.new(|_| ui::Scrollbar::inset().watching(me));
        let scrollbar = cx.new(|_| {
            ui::Scrollbar::new(ScrollHandle::new())
                .passive()
                .edge_inset(BAR_INSET)
                .watching(me)
        });
        let width = sidebar_width(settings.read(cx));
        let open = settings.read(cx).sidebar_open();
        let rail = settings.read(cx).sidebar_rail();
        let pinned_open = settings.read(cx).sidebar_pinned_open();
        let trail = router::trail(cx);

        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        cx.observe(&trail, |this, _, cx| {
            this.arranging = panels::arranging(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&trail, |this, _, _: &NavigationEvent, cx| {
            this.dismiss(cx);
            cx.notify();
        })
        .detach();

        Self {
            settings,
            trail,
            width,
            open,
            rail,
            arranging: panels::arranging(cx),
            rail_width: Pixels::ZERO,
            narrow: false,
            forced: None,
            cramped: false,
            resize: Default::default(),
            pinned_open,
            dropping: false,
            drop_gap: None,
            drop_into: None,
            playback,
            pins,
            library,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            context_menu: None,
            scrollbar,
            popovers: ui::Popovers::default(),
            rows: Roving::default(),
            row_count: 0,
            pins_toggle: cx.focus_handle().tab_stop(true),
            pins_top: Rc::new(Cell::new(None)),
            pins_walk: None,
        }
    }

    /// Whether a row of the sidebar, the pinned section's toggle or its entries hold the focus,
    /// which a page opened from them leaves there.
    pub(crate) fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.rows.holds_any(window)
            || self.pins_toggle.is_focused(window)
            || self
                .pins_walk
                .as_ref()
                .is_some_and(|walk| walk.holds_focus(window, cx))
    }

    /// Moves the keyboard `step` along the sidebar's rows.
    fn step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rows.step(step, window, cx) {
            cx.propagate();
        }
    }

    fn dismiss_menu(&mut self, cx: &mut Context<Self>) {
        self.track_menu.reset(cx);
        self.context_menu = None;
        cx.notify();
    }

    fn menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (pin, position) = self.context_menu.clone()?;
        let menu = item_menu(&pin, &self.track_menu, self.playback.clone(), cx);

        Some(
            Popup::new(position, menu)
                .on_close(cx.listener(|this, _, _, cx| this.dismiss_menu(cx))),
        )
    }

    pub fn is_open(&self) -> bool {
        self.forced
            .unwrap_or((self.open || self.arranging) && !self.cramped)
    }

    pub fn overlays(&self) -> bool {
        self.cramped && (self.is_open() || self.resize.shown > Pixels::ZERO)
    }

    /// Whether the window has folded a full sidebar onto the rail by itself. An overlaid one
    /// floats over the content, so it keeps the listener's own width.
    fn squeezed(&self) -> bool {
        self.narrow && !self.cramped
    }

    /// Whether the sidebar is drawn as the rail, which it is whenever its current width is
    /// below halfway between the rail and the minimum, partway through a slide or drag too.
    fn folded(&self) -> bool {
        self.breadth() < (self.rail_width + MIN_WIDTH) / 2.
    }

    /// Takes the width the workspace shows this frame, so the sidebar keeps drawing until a
    /// slide or drag is over.
    pub(crate) fn present(&mut self, shown: Pixels, target: Pixels, cx: &mut Context<Self>) {
        if self.resize.present(shown, target, self.rail_width) {
            cx.notify();
        }
    }

    pub fn slides(&self) -> usize {
        self.resize.slides
    }

    /// How wide the sidebar is when it shows, whether or not it shows now.
    pub fn breadth(&self) -> Pixels {
        self.resize.panel.unwrap_or_else(|| self.rest_width())
    }

    /// The width the sidebar settles at once no drag or slide moves it.
    fn rest_width(&self) -> Pixels {
        match self.rail || self.squeezed() {
            true => self.rail_width,
            false => self.width,
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if !(self.cramped && self.is_open()) {
            return;
        }
        self.resize.slides += 1;
        self.forced = Some(false);
        cx.notify();
    }

    pub fn occupied_width(&self) -> Pixels {
        match self.is_open() {
            true => self.resize.drag.unwrap_or_else(|| self.rest_width()),
            false => Pixels::ZERO,
        }
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        // Arranging panels holds a full sidebar open, so a toggle there would only flip the saved
        // state and hide it once the user is done.
        if self.arranging && !self.cramped {
            return;
        }
        self.resize.slides += 1;
        match self.cramped {
            true => self.forced = Some(!self.is_open()),
            false => {
                self.open = !self.open;
                self.persist(cx);
            }
        }
        cx.notify();
    }

    fn ceiling(&self, window: &Window, cx: &Context<Self>) -> Pixels {
        let reserved = match self.overlays() {
            true => Pixels::ZERO,
            // Held to the room that keeps it unfolded, so a drag never widens it onto the rail.
            false => SNUG + super::Chrome::reserved_right(cx),
        };

        super::cap(MIN_WIDTH, MAX_WIDTH, reserved, window)
    }

    /// Steps the sidebar down as the window narrows, from the room left once `right` pixels
    /// are held back for the right sidebar: a full sidebar folds onto the rail once it would
    /// leave the content less than `SNUG`, and either one goes cramped when even the rail
    /// leaves less than that. This runs inside a render, where a notify schedules nothing,
    /// so a flip asks for a full window refresh too. That effect lands once the draw is over.
    pub fn adapt(&mut self, right: Pixels, window: &Window, cx: &mut Context<Self>) {
        self.width = ui::snapped(self.width, window);
        self.rail_width = rail_width(window, cx);

        let room = window.viewport_size().width - right;
        let narrow = room - self.width < SNUG;
        let cramped = room - self.rail_width < SNUG;
        if narrow == self.narrow && cramped == self.cramped {
            return;
        }
        if cramped != self.cramped {
            self.forced = None;
        }
        self.narrow = narrow;
        self.cramped = cramped;
        cx.notify();
        cx.refresh_windows();
    }

    /// Ends an edge drag. One let go of at zero closes the sidebar and keeps the saved width and
    /// fold, so the toggle reopens it as it was. Runs inside a render, so it asks for a window
    /// refresh for the title bar's toggle to follow.
    pub(crate) fn settle(&mut self, cx: &mut Context<Self>) {
        let Some(width) = self.resize.drag.take() else {
            return;
        };
        if width == Pixels::ZERO {
            match self.cramped {
                true => self.forced = Some(false),
                false => self.open = false,
            }
        } else if !self.squeezed() {
            self.rail = width == self.rail_width;
            if !self.rail {
                self.width = width;
            }
        }
        self.persist(cx);
        cx.notify();
        cx.refresh_windows();
    }

    /// The sidebar's two slots of navigation rows, on the rail and in the full sidebar alike: the
    /// rows on top, then the library's under a heading, or a rule on the rail. While the bars are
    /// arranged both slots show as tiles, empty or not.
    fn navigation(&mut self, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let folded = self.folded();
        let variant = match folded {
            true => Variant::Compact,
            false => Variant::Full,
        };
        let mut rows = Vec::new();
        if panels::tiled(cx) {
            for slot in [Slot::Sidebar, Slot::Library] {
                if slot == Slot::Library {
                    rows.push(match folded {
                        true => self.divider(cx),
                        false => self.section("sidebar-library", cx),
                    });
                }
                let tiles = panels::tiles(slot, variant, window, cx);
                let base = div().id(SharedString::from(format!("sidebar-{}", slot.id())));
                rows.push(
                    panels::frame(slot, base, window, cx)
                        .children(tiles)
                        .into_any_element(),
                );
            }
            rows.push(self.gap(cx));
            return rows;
        }
        // The rows are laid out first, so the one Tab stops on is known before any row takes
        // its focus handle.
        let built = |slot: Slot, cx: &App| -> Vec<(Item, Option<ui::Button>)> {
            panels::items(slot, cx)
                .into_iter()
                .map(|item| (item, panels::control(item, slot, variant, window, cx)))
                .collect()
        };
        let (top, library) = (built(Slot::Sidebar, cx), built(Slot::Library, cx));
        let shown = top.iter().chain(&library);
        let order: Vec<Row> = shown
            .clone()
            .filter(|(_, control)| control.is_some())
            .map(|(item, _)| Row::Item(*item))
            .collect();
        self.row_count = order.len();
        let home = shown
            .filter(|(_, control)| control.is_some())
            .find(|(item, _)| panels::is_on(*item, cx))
            .map(|(item, _)| Row::Item(*item));
        self.rows.arrange(order.clone(), home, window);
        let mut draw = |slot: Slot, built: Vec<(Item, Option<ui::Button>)>, cx: &mut App| {
            let drawn = built
                .into_iter()
                .map(|(item, control)| {
                    let place = order.iter().position(|row| *row == Row::Item(item));
                    let control = control.map(|button| {
                        button
                            .focus(&self.rows.focus(&Row::Item(item), cx))
                            .when_some(place, |button, place| button.set_index(place))
                            .into_any_element()
                    });
                    (item, control)
                })
                .collect();
            panels::lay_out(slot, drawn, cx)
        };
        let top = draw(Slot::Sidebar, top, cx);
        let library = draw(Slot::Library, library, cx);
        let (some_top, some_library) = (!top.is_empty(), !library.is_empty());
        rows.extend(top);
        match folded {
            true if some_top && some_library => rows.push(self.divider(cx)),
            true => {}
            false if some_library => rows.push(self.section("sidebar-library", cx)),
            false => {}
        }
        rows.extend(library);
        if some_library && !folded {
            rows.push(self.gap(cx));
        }
        rows
    }

    /// A heading over a group of entries, set like a settings group's heading. It starts where
    /// the glyphs of the rows below it start.
    fn section(&self, key: &'static str, cx: &App) -> AnyElement {
        let theme = cx.theme();

        div()
            .flex()
            .flex_none()
            .items_center()
            .h(theme.metrics.control_small)
            .pl(ROW_INSET)
            .mt(theme.metrics.pad)
            .child(
                Label::new(i18n::lookup(key, None))
                    .eyebrow()
                    .font_weight(FontWeight::MEDIUM),
            )
            .into_any_element()
    }

    /// The space between the library rows and the pinned section under them.
    fn gap(&self, cx: &App) -> AnyElement {
        div().h(cx.theme().metrics.pad).into_any_element()
    }

    /// A rule between two groups on the rail, where there is no room for a heading.
    fn divider(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();

        div()
            .h(BORDER)
            .mx_2()
            .my_1()
            .bg(theme.sidebar_border)
            .into_any_element()
    }

    /// The pinned section: its header, and its entries once it is expanded.
    fn pins(
        &self,
        focus: FocusHandle,
        walk: &CardWalk<PinMark>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let header = self.pins_header(focus, cx);
        if !self.pinned_open {
            return vec![header];
        }

        std::iter::once(header)
            .chain(self.pin_entries(walk, window, cx))
            .collect()
    }

    /// The pinned entries, as a `Deck` so only the ones on screen are ever built, or what stands
    /// in for them while there are none. They are one stop for Tab, after the sidebar's own rows,
    /// walked with the arrows; the one the keys reach scrolls into view and Enter opens it.
    fn pin_entries(
        &self,
        walk: &CardWalk<PinMark>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pins = self.pins.read(cx);
        let pinned = pins.entries(cx);
        let rest = match self.settings.read(cx).sidebar_full_library() {
            true => pins.library(cx),
            false => Rc::new(Vec::new()),
        };
        if pinned.is_empty() && rest.is_empty() {
            return (!self.folded()).then(|| match self.dropping {
                true => hint(cx),
                false => vacancy(),
            });
        }

        let held = pinned.len();
        let count = held + rest.len();
        let row = match self.folded() {
            true => ui::Card::glance_size(window, cx),
            false => ui::snapped(cx.theme().metrics.list_row, window),
        };
        // the mark holds on to the pin it reached as pins come, go or move
        let lay = self.pins_lay(count, row, window, cx).keyed({
            let (pinned, rest) = (pinned.clone(), rest.clone());
            move |place, _| {
                let pin = match place < held {
                    true => pinned.get(place),
                    false => rest.get(place - held),
                };
                pin.map(PinMark::of)
            }
        });
        let caret = walk.caret(&lay, window, cx);
        // the pins and the library under them are one list, each entry placed across both
        let deck = Deck::new("sidebar-pins-deck")
            .rows((0..count).map(|_| row))
            .gap(ROW_GAP)
            .draw(cx.processor(move |this, index: usize, _, cx| {
                let pin = match index < held {
                    true => pinned.get(index),
                    false => rest.get(index - held),
                };
                match pin {
                    Some(pin) => this.pin_row(index, pin.clone(), held, caret == Some(index), cx),
                    None => div().into_any_element(),
                }
            }));
        let top = self.pins_top.clone();
        Some(
            walk.walked(
                div()
                    .id("sidebar-pins-list")
                    .list(i18n::lookup("nav-pinned", None), Some(count)),
                lay,
                window,
                cx,
            )
            .w_full()
            .flex_none()
            .child(deck)
            .child(
                canvas(
                    move |bounds, _, _| top.set(Some(bounds.top())),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element(),
        )
    }

    /// The pinned entries as the keyboard walks them, `count` of them one `row` tall: an entry
    /// is in view while any of it shows between the sidebar's ends, and one the keys reach is
    /// scrolled clear of them.
    fn pins_lay(&self, count: usize, row: Pixels, window: &Window, cx: &App) -> Lay {
        let pitch = row + ui::snapped(ROW_GAP, window);
        let (top, scrollbar) = (self.pins_top.clone(), self.scrollbar.clone());
        let (seen, bar) = (top.clone(), scrollbar.clone());
        let (whole, room) = (top.clone(), scrollbar.clone());
        let foot = super::Chrome::bottom(cx);
        let inset = cx.theme().metrics.inset;
        // where the entry at `place` stands, in window coordinates, and the room the rows show in
        let place_of =
            move |place: usize, top: Pixels, scrollbar: &Entity<ui::Scrollbar>, cx: &App| {
                let view = scrollbar.read(cx).scroll().bounds();
                let start = top + pitch * place as f32;
                (start, view.top(), view.bottom() - foot)
            };
        Lay::new(
            (0..count)
                .map(|place| DeckRow::Cards(vec![(place, place)]))
                .collect(),
            move |place, _, cx| {
                let Some(top) = seen.get() else {
                    return false;
                };
                let (start, above, below) = place_of(place, top, &scrollbar, cx);
                start + row > above && start < below
            },
            move |place, window, cx| {
                let Some(top) = top.get() else {
                    return;
                };
                let (start, above, below) = place_of(place, top, &bar, cx);
                let shift = match (start < above + inset, start + row > below - inset) {
                    (true, _) => start - (above + inset),
                    (false, true) => start + row - (below - inset),
                    (false, false) => return,
                };
                bar.update(cx, |bar, _| {
                    let scroll = bar.scroll().clone();
                    let scrolled = -scroll.offset().y;
                    let goal = (scrolled + shift)
                        .min(scroll.max_offset().y)
                        .max(Pixels::ZERO);
                    bar.aim(-goal, window);
                });
            },
        )
        // the keyboard comes in on the first pin wholly between the sidebar's ends
        .whole(move |place, _, cx| {
            let Some(top) = whole.get() else {
                return false;
            };
            let (start, above, below) = place_of(place, top, &room, cx);
            start >= above && start + row <= below
        })
        .off_page()
    }

    fn flip_pins(&mut self, cx: &mut Context<Self>) {
        self.pinned_open = !self.pinned_open;
        let open = self.pinned_open;
        self.settings.update(cx, |settings, cx| {
            settings.set_sidebar_pinned_open(open, cx)
        });
        cx.notify();
    }

    /// The pinned section's header: its toggle, which holds `focus` as the last row of the
    /// sidebar's list, and the order it sorts by.
    fn pins_header(&self, focus: FocusHandle, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let open = self.pinned_open;
        let folded = self.folded();
        let toggle = match folded {
            true => nav_icon(
                "sidebar-pins-toggle",
                "nav-pinned",
                "icons/pin.svg",
                match open {
                    true => theme.foreground,
                    false => theme.muted_foreground,
                },
                theme.sidebar_accent,
            )
            .reveals(open)
            .reachable()
            .focus(&focus)
            .outside_set()
            .on_click(cx.listener(|this, _, _, cx| this.flip_pins(cx)))
            .into_any_element(),
            false => self.pins_toggle(focus, cx),
        };

        // a group of its own with no count, since a screen reader takes an item's count from
        // the nearest node above it, which would otherwise be the pages above
        div()
            .id("sidebar-pins-header")
            .role(Role::Group)
            .aria_label(i18n::lookup("nav-pinned", None))
            .outside_set()
            .flex()
            .flex_none()
            .items_center()
            // On the rail the toggle stands alone, centred like the icons above it.
            .map(|header| match folded {
                true => header.justify_center(),
                false => header.justify_between(),
            })
            .w_full()
            .min_w_0()
            .when(!folded, |header| {
                header
                    .h(theme.metrics.control_small)
                    .pl_2()
                    // Narrower on the right than on the left, so the sort glyph sits where a
                    // trailing glyph of the rows above would.
                    .pr_1()
            })
            .mt(theme.metrics.pad)
            .mb(px(2.))
            .child(toggle)
            .when(open && !folded, |header| header.child(self.sort_picker(cx)))
            // Dragging over the header aims at the top of the list, which is otherwise
            // out of reach above the first entry.
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        return;
                    }
                    // A selection only goes into playlists, so it never takes a place in the list.
                    let gap = (!event.drag(cx).is_group()).then_some(0);
                    if this.drop_gap != gap || this.drop_into.is_some() {
                        this.drop_gap = gap;
                        this.drop_into = None;
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(|this, dragged: &DraggedPin, window, cx| {
                let gap = (!dragged.is_group()).then_some(0);
                this.finish_drop(dragged, None, gap, window, cx);
            }))
            .into_any_element()
    }

    fn pins_toggle(&self, focus: FocusHandle, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let open = self.pinned_open;

        div()
            .id("sidebar-pins-toggle")
            .role(Role::Button)
            .aria_label(i18n::lookup("nav-pinned", None))
            .outside_set()
            .keyboard_stop(Stop::Press, &focus, cx)
            .expands(open, cx.listener(|this, _, _, cx| this.flip_pins(cx)))
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .child(
                svg()
                    .path(icons::path(chevron(open)))
                    .flex_none()
                    .size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground),
            )
            .child(
                Label::new(i18n::lookup("nav-pinned", None))
                    .eyebrow()
                    .min_w_0()
                    .truncate(),
            )
            .into_any_element()
    }

    fn sort_picker(&self, cx: &App) -> AnyElement {
        let chosen = self.pins.read(cx).sort(cx);
        let reversed = self.pins.read(cx).reversed(cx);
        let full = self.settings.read(cx).sidebar_full_library();
        let arrow = match reversed {
            true => "icons/chevron-down.svg",
            false => "icons/chevron-up.svg",
        };
        let pins = self.pins.clone();

        Picker::icon(
            "sidebar-pins-sort",
            &self.popovers,
            "icons/arrow-up-down.svg",
        )
        .tooltip("tool-sort")
        .sticky()
        .width(Picker::NARROW)
        .tint(match self.pins.read(cx).sorted(cx) {
            true => cx.theme().primary,
            false => cx.theme().muted_foreground,
        })
        .items(PinSort::ALL.into_iter().map(move |sort| {
            let pins = pins.clone();

            MenuItem::new(sort.id(), i18n::lookup(sort.key(), None))
                .selected(Some(sort) == chosen)
                .when(Some(sort) == chosen, |item| item.icon(arrow))
                .on_click(move |_, _, cx| {
                    pins.update(cx, |pins, cx| pins.choose(sort, cx));
                })
        }))
        .item(MenuItem::separator("sidebar-pins-scope"))
        .item(
            MenuItem::new(
                "sidebar-full-library",
                i18n::lookup("nav-show-full-library", None),
            )
            .checked(full)
            .on_click({
                let settings = self.settings.clone();
                move |_, _, cx| {
                    settings.update(cx, |settings, cx| {
                        settings.set_sidebar_full_library(!full, cx)
                    });
                }
            }),
        )
        .into_any_element()
    }

    /// One entry. The first `count` of them are the pins, which carry the drop slots. The rest
    /// is the library underneath, which can be dragged up into the pins but holds no slot.
    fn pin_row(
        &self,
        index: usize,
        pin: Pin,
        count: usize,
        caret: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let accent = theme.sidebar_accent;
        let legacy_station = pin.kind == PinKind::Station;
        let destination = (!legacy_station).then(|| Destination::from(&pin));
        let active = destination
            .as_ref()
            .is_some_and(|destination| *destination == self.trail.read(cx).current());
        let opened = pin.clone();
        let target = pin.clone();
        let drop_target = pin.clone();
        let row_bounds = Rc::new(Cell::new(Bounds::default()));
        let drop_bounds = row_bounds.clone();
        let aimed = self.drop_into.as_ref() == Some(&pin);
        let held = index < count;
        // Only worth marking when the library sits alongside, since otherwise every row is a pin.
        let marked = held && self.settings.read(cx).sidebar_full_library();
        let edge = match self.drop_gap {
            Some(gap) if held && gap == index => Some(Edge::Above),
            Some(gap) if gap == count && index + 1 == count => Some(Edge::Below),
            _ => None,
        };

        // a folder has no origin, so its row only opens
        let origin = (!legacy_station).then(|| Origin::of_pin(&pin)).flatten();
        let playing = origin
            .as_ref()
            .is_some_and(|origin| self.playback.read(cx).engaged(origin, cx));
        let warmed = origin.clone();

        let key = format!("{}-{}", pin.kind.key(), pin.id);
        let card = Card::new(SharedString::from(format!("pinned-{key}")), pin.label())
            .aria_description(i18n::lookup(pin.kind.key(), None))
            .cover(pin.cover.clone())
            .fallback(pin.kind.icon())
            .when(pin.kind.round(), Card::circle)
            .when(pin.kind == PinKind::Liked, Card::accent)
            .when(self.folded(), Card::glance)
            .when(pin.kind == PinKind::Folder && pin.cover.is_some(), |card| {
                card.glyph(pin.kind.icon())
            })
            .when_some(origin, |card, origin| {
                card.play(
                    playing,
                    cx.listener(move |this, _, _, cx| {
                        this.playback
                            .update(cx, |playback, cx| playback.toggle_origin(&origin, cx));
                    }),
                )
            })
            .when_some(warmed, |card, warmed| {
                let playback = self.playback.clone();
                card.warm(move |_, cx| {
                    playback.update(cx, |playback, cx| playback.warm_origin(&warmed, cx))
                })
            })
            .tint(match active {
                true => theme.foreground,
                false => theme.muted_foreground,
            })
            .meta(caption(pin.kind.key(), marked, cx))
            .lit(active && !aimed, accent)
            .chosen(aimed)
            .caret(caret)
            .when_some(destination, |card, destination| {
                card.press(move |_, _, cx| navigate(destination.clone(), cx))
            })
            .menu(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.track_menu.reset(cx);
                this.context_menu = Some((opened.clone(), event.position));
                cx.notify();
            }))
            .when_else(
                held,
                |card| card.pin_from(pin.clone(), Spot::new(PINS, index)),
                |card| card.pin(pin.clone()),
            )
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    if drop_gap(event.bounds, event.event.position, index).is_none() {
                        // A fast move can skip the edges, so the row lets go of its aim itself.
                        if this.drop_into.as_ref() == Some(&target) {
                            this.drop_into = None;
                            cx.notify();
                        }
                        return;
                    }
                    let dragged = event.drag(cx);
                    let slot = RowSlot {
                        bounds: event.bounds,
                        index,
                        held,
                        count,
                    };
                    let (into, gap) = row_drop_target(
                        slot,
                        event.event.position,
                        &target,
                        dragged.is_group(),
                        || this.accepts(dragged, &target, cx),
                    );
                    if this.drop_gap != gap || this.drop_into != into {
                        this.drop_gap = gap;
                        this.drop_into = into;
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(move |this, dragged: &DraggedPin, window, cx| {
                let slot = RowSlot {
                    bounds: drop_bounds.get(),
                    index,
                    held,
                    count,
                };
                let (into, gap) = row_drop_target(
                    slot,
                    window.mouse_position(),
                    &drop_target,
                    dragged.is_group(),
                    || this.accepts(dragged, &drop_target, cx),
                );
                this.finish_drop(dragged, into, gap, window, cx);
            }));

        div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(first) = bounds.first() {
                    row_bounds.set(*first);
                }
            })
            .id(SharedString::from(format!("pinned-slot-{key}")))
            .role(Role::ListItem)
            .set_index(index)
            .relative()
            .flex_none()
            .w_full()
            .min_w_0()
            .child(card)
            .when_some(edge, |this, edge| this.child(drop_marker(edge, cx)))
            .into_any_element()
    }

    /// Whether `target` takes at least one dragged song: a playlist the listener may edit, on the
    /// same shelf as the song (or a streaming playlist that keeps its outside service).
    fn accepts(&self, dragged: &DraggedPin, target: &Pin, cx: &App) -> bool {
        if target.kind != PinKind::Playlist {
            return false;
        }
        let playlist = state::pinned_item(target);
        if !self.library.read(cx).is_editable(&playlist) {
            return false;
        }
        let shelf = Shelf::of(&playlist);
        let outside = Musicat::global(cx)
            .session
            .read(cx)
            .features_of(shelf)
            .get::<dyn OutsideInPlaylists>();
        let pins = dragged.pins();
        pins.iter().all(|pin| pin.kind == PinKind::Song)
            && pins.iter().any(|song| {
                song_accepted(song, shelf, |service| {
                    outside.as_ref().is_some_and(|it| it.takes(service))
                })
            })
    }

    /// Adds a dropped selection of songs to a playlist in their order, preserving full track
    /// metadata, leaving out songs the playlist is known to hold and repeats within the selection,
    /// and explaining when part of the selection cannot go into this playlist.
    fn add_all_into(&self, target: &Pin, songs: &[Pin], cx: &mut Context<Self>) {
        let playlist = state::pinned_item(target);
        let shelf = Shelf::of(&playlist);
        let outside = Musicat::global(cx)
            .session
            .read(cx)
            .features_of(shelf)
            .get::<dyn OutsideInPlaylists>();
        let library = self.library.read(cx);
        let drop = prepare_playlist_drop(
            songs,
            shelf,
            |service| outside.as_ref().is_some_and(|it| it.takes(service)),
            |track| library.holds(&playlist, track) == Some(true),
        );
        if drop.rejected > 0 {
            Toasts::post(
                Toast::new(Outcome::Info, "toast-playlist-drop-partly").count(drop.rejected),
                cx,
            );
        }
        self.library.update(cx, |library, cx| {
            library.add_tracks_to_playlist(playlist, drop.addition, cx)
        });
    }

    /// Adds a dropped song to a playlist, and asks first when the playlist holds the song already.
    /// Shift held on the drop moves the song instead.
    fn add_into(&self, target: &Pin, song: &Pin, window: &mut Window, cx: &mut Context<Self>) {
        let library = self.library.read(cx);
        let Some(playlist) = library.playlist(&state::pinned_item(target)).cloned() else {
            return;
        };
        let track = state::pinned_track(song);
        let leaving = (!track.is_outside() && window.modifiers().shift)
            .then(|| self.leaves(song, &playlist.id, cx))
            .flatten();
        match library.holds(&playlist.id, &track) == Some(true) {
            true => PlaylistEditor::open(
                Edit::Again {
                    playlist,
                    track,
                    song: carried_track(song).cloned().map(Box::new),
                    leaving,
                },
                window,
                cx,
            ),
            false => {
                let full = carried_track(song).cloned();
                self.library.update(cx, |library, cx| match leaving {
                    Some(leaving) => library.move_to_playlist(playlist.id, track, leaving, cx),
                    None => match full {
                        Some(full) => library.add_tracks_to_playlist(
                            playlist.id,
                            Addition::Songs(vec![full]),
                            cx,
                        ),
                        None => library.add_to_playlist(playlist.id, track, cx),
                    },
                })
            }
        }
    }

    /// What a moved song leaves. The favorites count only on a `Shape::Saved` shelf, since a
    /// catalog page lists every song.
    fn leaves(&self, song: &Pin, target: &ItemId, cx: &App) -> Option<Leaving> {
        let library = self.library.read(cx);
        match leaving(song.origin.as_ref()?)? {
            Leaving::Liked => {
                (library.shape(Shelf::Streaming) == Shape::Saved).then_some(Leaving::Liked)
            }
            Leaving::Playlist(id) => {
                (id != *target && library.is_editable(&id)).then_some(Leaving::Playlist(id))
            }
        }
    }

    /// Completes a pin drop onto the sidebar: into `into` when the pointer landed in an editable
    /// playlist row's centre, else as a pin at `gap` (ignored for a song selection).
    fn finish_drop(
        &mut self,
        dragged: &DraggedPin,
        into: Option<Pin>,
        gap: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropping = false;
        self.drop_gap = None;
        self.drop_into = None;
        match (into, dragged.is_group()) {
            (Some(playlist), true) => self.add_all_into(&playlist, &dragged.pins(), cx),
            (Some(playlist), false) => self.add_into(&playlist, &dragged.pins()[0], window, cx),
            (None, true) => {}
            (None, false) => {
                let pin = dragged.pin.clone().origin(None).payload(None);
                self.pins.update(cx, |pins, cx| pins.place(pin, gap, cx));
            }
        }
        cx.notify();
    }

    fn persist(&self, cx: &mut Context<Self>) {
        let width = self.width / px(1.);
        let open = self.open;
        let rail = self.rail;
        self.settings.update(cx, |settings, cx| {
            settings.set_sidebar(width, open, rail, cx)
        });
    }
}

impl Render for SidebarLeft {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_border = theme.sidebar_border;
        let foot = super::foot_radius(window, cx);

        self.adapt(super::Chrome::reserved_right(cx), window, cx);

        if !cx.has_active_drag() {
            self.dropping = false;
            self.drop_gap = None;
            self.drop_into = None;
        }

        panels::animate(window, cx);
        let mut rows = self.navigation(window, cx);
        let pins = self.pins_toggle.clone();
        let walk = CardWalk::open("sidebar-pins-keys", window, cx);
        self.pins_walk = Some(walk.clone());
        rows.extend(self.pins(pins, &walk, window, cx));

        let overlaid = self.overlays();
        let rail = self.folded();
        let bottom = super::Chrome::bottom(cx);
        let perch = ui::return_top("sidebar-return-top", &self.scrollbar, cx);
        // Fade through the layout change using the spring's actual width, so reversing
        // the grip reverses the fade too.
        let fold = ((MIN_WIDTH - self.breadth()) / (MIN_WIDTH - self.rail_width)).clamp(0., 1.);
        let opacity = 0.25 + 0.75 * (1. - 2. * fold).abs();
        // The rail is too narrow to give the bar a strip of its own, so there it only marks
        // where the rows are while they scroll.
        self.scrollbar
            .update(cx, |scrollbar, cx| scrollbar.set_passive(rail, cx));
        // The edge drags past the rail to zero, so a drag can close the sidebar.
        let panel = Panel::new("sidebar-left", Side::Left, self.breadth())
            .limits(Pixels::ZERO, MAX_WIDTH)
            .reach(self.ceiling(window, cx))
            .grip_above(bottom)
            .clears_scrollbar(!rail)
            .on_resize(cx.listener(|this, width: &Pixels, _, cx| {
                let width = match this.squeezed() {
                    true => (*width).min(this.rail_width),
                    false => *width,
                };
                // Arranging the bars holds a full sidebar open, so a drag stops at the rail.
                let width = match this.arranging && !this.cramped {
                    true => width.max(this.rail_width),
                    false => width,
                };
                this.resize
                    .drag_to(width, this.rest_width(), this.rail_width, MIN_WIDTH);
                cx.notify();
            }))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    // The sidebar takes any pin, so a row dropped here stays where it came from.
                    event
                        .drag(cx)
                        .mark_taken(event.bounds.contains(&event.event.position));
                    if this.dropping {
                        return;
                    }
                    this.dropping = true;
                    // A drag has nowhere to land while the section is closed, so open it.
                    if !this.pinned_open {
                        this.pinned_open = true;
                        this.settings.update(cx, |settings, cx| {
                            settings.set_sidebar_pinned_open(true, cx)
                        });
                    }
                    cx.notify();
                }),
            )
            .on_drop(cx.listener(|this, dragged: &DraggedPin, window, cx| {
                let gap = this.drop_gap.take();
                this.finish_drop(dragged, None, gap, window, cx);
            }))
            .when(
                !self.is_open() && self.resize.shown == Pixels::ZERO,
                |this| this.hidden(),
            )
            .bg(sidebar_bg)
            .rounded_bl(foot)
            // Beside the page the sheet's own edge parts them. An overlaid sidebar floats over
            // the page and keeps its own.
            .border_color(match overlaid {
                true => sidebar_border,
                false => gpui::transparent_black(),
            })
            .when(overlaid, |this| {
                this.occlude()
                    .absolute()
                    .left(self.resize.shown - self.breadth())
                    .top_0()
                    .bottom_0()
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .region(Region::Sidebar)
                    .keeps_list_keys()
                    .child(
                        Scroller::new("sidebar-left-rows", &self.scrollbar)
                            .bottom_inset(bottom)
                            // The rows start right under the title bar, so they fade out there
                            // as they scroll away instead of being cut off at its edge.
                            .fade_scrolled(theme.metrics.inset)
                            // Above an opaque player bar they end at its edge, so they fade out
                            // there too. A translucent one lets them pass under it instead.
                            .fade_remaining(match bottom > Pixels::ZERO {
                                true => Pixels::ZERO,
                                false => theme.metrics.inset,
                            })
                            // Under a floating island the page fades out at its foot, and the
                            // rows beside it fade there the way they do at the top.
                            .when(super::PlayerBar::floating(window, cx), |this| {
                                this.fade_bottom(theme.metrics.inset)
                            })
                            .size_full()
                            .child(
                                div()
                                    .id("sidebar-navigation")
                                    .landmark(Region::Sidebar)
                                    // the rows announce their place among the pages
                                    .set_size(self.row_count)
                                    .key_context(NAV_LIST_CONTEXT)
                                    .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                                        this.step(Step::Next, window, cx)
                                    }))
                                    .on_action(cx.listener(
                                        |this, _: &SelectPrevious, window, cx| {
                                            this.step(Step::Previous, window, cx)
                                        },
                                    ))
                                    .on_action(cx.listener(|this, _: &SelectFirst, window, cx| {
                                        this.step(Step::First, window, cx)
                                    }))
                                    .on_action(cx.listener(|this, _: &SelectLast, window, cx| {
                                        this.step(Step::Last, window, cx)
                                    }))
                                    .flex()
                                    .flex_col()
                                    .gap(panels::spacing(window))
                                    .w_full()
                                    // The first row keeps a little clear of the title bar.
                                    .pt(theme.metrics.pad)
                                    .pb_3()
                                    .map(|column| match rail {
                                        true => column.px(window.rem_size() * RAIL_INSET
                                            + (self.breadth() - self.rail_width) / 2.),
                                        false => column.px_3(),
                                    })
                                    // Leave the last row somewhere to go, clear of the
                                    // button that floats over the bottom.
                                    .pb(ui::perch_room(cx))
                                    .when(opacity < 1., |column| column.opacity(opacity))
                                    .children(rows),
                            ),
                    )
                    .children(perch.map(|perch| super::Chrome::sidebar_perch(perch, cx))),
            )
            .children(self.menu(cx));

        match overlaid {
            false => panel.into_any_element(),
            true => div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .child(
                    Shield::new("sidebar-shield")
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| this.dismiss(cx)),
                        ),
                )
                .child(panel)
                .into_any_element(),
        }
    }
}

/// How wide the left sidebar stands from its saved width, which the settings rail matches.
pub(crate) fn sidebar_width(settings: &AppSettings) -> Pixels {
    px(settings.sidebar_width()).clamp(MIN_WIDTH, MAX_WIDTH)
}

/// One pinned cover's glance plus the rail's padding and border.
fn rail_width(window: &Window, cx: &App) -> Pixels {
    let glance = ui::Card::glance_size(window, cx);
    ui::snapped(
        glance + window.rem_size() * (RAIL_INSET * 2.) + BORDER,
        window,
    )
}

/// The kind of an entry, behind a dimmed pin when it is one of the pinned ones.
fn caption(kind: &'static str, marked: bool, cx: &App) -> impl IntoElement {
    let theme = *cx.theme();

    div()
        .flex()
        .items_center()
        .gap(theme.metrics.pad / 4.)
        .min_w_0()
        .when(marked, |row| {
            row.child(
                svg()
                    .path(icons::path("icons/pin.svg"))
                    .flex_none()
                    .size(theme.text(Text::Tiny))
                    .text_color(theme.primary.opacity(PIN_MARK)),
            )
        })
        .child(div().min_w_0().truncate().child(i18n::lookup(kind, None)))
}

fn hint(cx: &App) -> AnyElement {
    let theme = *cx.theme();

    div()
        .flex()
        .flex_none()
        .min_w_0()
        .items_center()
        .justify_center()
        // A narrow sidebar wraps the line, so the box grows rather than the text spilling out.
        .min_h(HINT_HEIGHT)
        .mx_2()
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .border_1()
        .border_dashed()
        .border_color(theme.sidebar_border)
        .text_size(theme.text(Text::Small))
        .text_color(theme.muted_foreground)
        .text_center()
        .child(
            Label::new(i18n::lookup("nav-pin-hint", None))
                .spoken("sidebar-pin-hint")
                .min_w_0(),
        )
        .into_any_element()
}

fn vacancy() -> AnyElement {
    Vacancy::new(i18n::lookup("nav-nothing-pinned", None))
        .spoken("sidebar-nothing-pinned")
        .icon("icons/pin.svg")
        .compact()
        .flex_none()
        .h(VACANCY_HEIGHT)
        .px_2()
        .into_any_element()
}

fn chevron(open: bool) -> &'static str {
    match open {
        true => "icons/chevron-down.svg",
        false => "icons/chevron-right.svg",
    }
}

/// A persisted pin loses its drag payload. Musicat can recover a SoundCloud
/// song's metadata from the guest catalogue when adding it by id.
fn song_accepted(song: &Pin, shelf: Shelf, takes_outside: impl Fn(&str) -> bool) -> bool {
    if song.kind != PinKind::Song {
        return false;
    }
    let id = state::pinned_track(song);
    if Shelf::of_track(&id) == Some(shelf) {
        return true;
    }
    let TrackId::Outside(outside) = id else {
        return false;
    };
    shelf == Shelf::Streaming
        && takes_outside(&outside.service)
        && (carried_track(song).is_some()
            || (outside.service == music::SOUNDCLOUD
                && music::soundcloud_track(&outside.id).is_some()))
}

/// Result of partitioning a dropped song selection for a target playlist: the [`Addition`] to
/// send (preserving complete track metadata and displayed order, leaving out known duplicates and
/// repeats) and how many songs the destination could not take.
struct PlaylistDrop {
    addition: Addition,
    rejected: usize,
}

/// Filters `songs` for an editable playlist on `shelf`, preserving displayed order and full track
/// metadata whenever every accepted song carried it.
fn prepare_playlist_drop(
    songs: &[Pin],
    shelf: Shelf,
    takes_outside: impl Fn(&str) -> bool,
    holds: impl Fn(&TrackId) -> bool,
) -> PlaylistDrop {
    let mut seen = HashSet::new();
    let mut accepted = Vec::new();
    let mut rejected = 0usize;
    for song in songs {
        if !song_accepted(song, shelf, &takes_outside) {
            rejected += 1;
            continue;
        }
        let id = state::pinned_track(song);
        if holds(&id) || !seen.insert(id.membership_key().into_owned()) {
            continue;
        }
        accepted.push((id, carried_track(song).cloned()));
    }
    let needs_songs = accepted.iter().all(|(_, track)| track.is_some())
        || accepted.iter().any(|(id, _)| id.is_outside());
    let addition = match needs_songs {
        true => Addition::Songs(
            accepted
                .into_iter()
                .map(|(id, track)| {
                    track.unwrap_or_else(|| Track {
                        id: Some(id),
                        ..Track::default()
                    })
                })
                .collect(),
        ),
        false => Addition::Tracks(accepted.into_iter().map(|(id, _)| id).collect()),
    };
    PlaylistDrop { addition, rejected }
}

/// The row-local geometry of a pinned or library entry during a drag.
#[derive(Clone, Copy)]
struct RowSlot {
    bounds: Bounds<Pixels>,
    index: usize,
    held: bool,
    count: usize,
}

/// Resolves whether a pointer at `position` over `slot` lands inside `target` (when `accepts`)
/// or at a pin-list gap (never for a song selection).
fn row_drop_target(
    slot: RowSlot,
    position: Point<Pixels>,
    target: &Pin,
    is_group: bool,
    accepts: impl FnOnce() -> bool,
) -> (Option<Pin>, Option<usize>) {
    let into = (drop_into(slot.bounds, position) && accepts()).then(|| target.clone());
    let gap = match (&into, is_group, slot.held) {
        (Some(_), _, _) | (None, true, _) => None,
        (None, false, true) => drop_gap(slot.bounds, position, slot.index),
        (None, false, false) => Some(slot.count),
    };
    (into, gap)
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, point, px, size};
    use music::{Track, TrackId};
    use state::{Addition, Shelf};
    use ui::{Pin, PinKind};

    use crate::shared::pins::Pinned as _;

    use super::{RowSlot, prepare_playlist_drop, row_drop_target, song_accepted};

    fn song(id: TrackId, name: &str) -> Pin {
        Track {
            id: Some(id),
            name: name.into(),
            album: format!("Album {name}").into(),
            playable: true,
            ..Track::default()
        }
        .pin()
        .expect("a song with an id produces a pin")
    }

    #[test]
    fn streaming_playlist_drop_keeps_outside_metadata_order_and_counts_rejections() {
        let native = song(TrackId::Provider("p-1".into()), "Native");
        let outside = song(TrackId::outside("youtube", "yt-1"), "Outside");
        let unsupported_outside = song(TrackId::outside("soundcloud", "sc-1"), "SoundCloud");
        let local = song(TrackId::Local("local-1".into()), "Local");
        let already_held = song(TrackId::Provider("held".into()), "Held");

        let drop = prepare_playlist_drop(
            &[
                outside.clone(),
                local,
                native,
                outside,
                unsupported_outside,
                already_held,
            ],
            Shelf::Streaming,
            |service| service == "youtube",
            |id| matches!(id, TrackId::Provider(text) if text == "held"),
        );

        assert_eq!(drop.rejected, 2);
        let Addition::Songs(tracks) = drop.addition else {
            panic!("expected full track metadata to be preserved in Addition::Songs");
        };
        let names: Vec<_> = tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Outside", "Native"]);
        assert_eq!(tracks[0].album.as_ref(), "Album Outside");
        assert_eq!(tracks[1].album.as_ref(), "Album Native");
    }

    #[test]
    fn a_saved_soundcloud_pin_and_its_search_result_add_one_recording() {
        let legacy = TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42");
        let saved = song(legacy.clone(), "Pinned").payload(None);
        let found = song(TrackId::outside(music::SOUNDCLOUD, "42"), "Search");
        assert!(!song_accepted(&saved, Shelf::Streaming, |_| false));
        let drop = prepare_playlist_drop(
            &[saved, found],
            Shelf::Streaming,
            |service| service == music::SOUNDCLOUD,
            |_| false,
        );
        assert_eq!(drop.rejected, 0);
        let Addition::Songs(rows) = drop.addition else {
            panic!("expected a guest song");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(legacy));
    }

    #[test]
    fn local_playlist_rejects_streaming_and_outside_songs() {
        let local = song(TrackId::Local("local-1".into()), "Local");
        let native = song(TrackId::Provider("p-1".into()), "Native");
        let outside = song(TrackId::outside("youtube", "yt-1"), "Outside");

        assert!(song_accepted(&local, Shelf::Local, |_| true));
        assert!(!song_accepted(&native, Shelf::Local, |_| true));
        assert!(!song_accepted(&outside, Shelf::Local, |_| true));

        let bare_outside = Pin::new(PinKind::Song, "outside:youtube:yt-1", "Bare");
        assert!(
            !song_accepted(&bare_outside, Shelf::Streaming, |s| s == "youtube"),
            "an outside song without full metadata cannot be added to a playlist"
        );
    }

    #[test]
    fn playlist_row_drop_validates_release_position() {
        let slot = RowSlot {
            bounds: Bounds::new(point(px(0.), px(100.)), size(px(200.), px(40.))),
            index: 2,
            held: true,
            count: 4,
        };
        let playlist = Pin::new(PinKind::Playlist, "pl-a", "Playlist A");
        let center = point(px(100.), px(120.));
        let top_edge = point(px(100.), px(105.));
        let bottom_edge = point(px(100.), px(135.));
        let header = point(px(100.), px(50.));

        assert_eq!(
            row_drop_target(slot, center, &playlist, true, || true),
            (Some(playlist.clone()), None)
        );
        assert_eq!(
            row_drop_target(slot, header, &playlist, true, || true),
            (None, None)
        );
        assert_eq!(
            row_drop_target(slot, top_edge, &playlist, true, || true),
            (None, None)
        );
        assert_eq!(
            row_drop_target(slot, center, &playlist, true, || false),
            (None, None)
        );

        assert_eq!(
            row_drop_target(slot, center, &playlist, false, || true),
            (Some(playlist.clone()), None)
        );
        assert_eq!(
            row_drop_target(slot, top_edge, &playlist, false, || true),
            (None, Some(2))
        );
        assert_eq!(
            row_drop_target(slot, bottom_edge, &playlist, false, || true),
            (None, Some(3))
        );
        let unheld = RowSlot {
            held: false,
            ..slot
        };
        assert_eq!(
            row_drop_target(unheld, top_edge, &playlist, false, || true),
            (None, Some(4))
        );
    }
}
