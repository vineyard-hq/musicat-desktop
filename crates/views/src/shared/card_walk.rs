//! A rail, a shelf or a deck of cards as one stop for Tab, walked with the arrow keys by the
//! rules of the library's grid, see `grid_walk::Keys`: the marked card wears the card ring on
//! its cover and is the active descendant a screen reader hears, only while it is in view, and
//! Enter or Space press it as a click does.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Div, ElementId, Entity, FocusHandle, Pixels, Stateful, Window, canvas,
    point, size,
};
use ui::ActiveTheme as _;
use ui::{
    Activate, PageDown, PageUp, Scrollbar, SelectFirst, SelectLast, SelectLeft, SelectNext,
    SelectPrevious, SelectRight, ShowContextMenu,
};

use crate::shared::grid_walk::{DeckRow, Keys, Press, Reach, Walk, tiles};
use crate::shared::page::{Page, keep_in_view, view_of};

/// Whether the card at a place stands in view.
type Shown = Box<dyn Fn(usize, &Window, &App) -> bool>;
/// Brings the card at a place into view.
type Reveal = Box<dyn Fn(usize, &mut Window, &mut App)>;
/// What the card at a place stands for, which finds it again once the set is laid out anew.
type Item<K> = Box<dyn Fn(usize, &App) -> Option<K>>;
/// How many rows of cards Page Down and Page Up walk.
type Paging = Box<dyn Fn(&Window, &App) -> usize>;

/// The focus and the keyboard's mark of one set of cards, kept between frames in keyed window
/// state, so a set drawn by an element without a view of its own still keeps them.
pub(crate) struct CardKeys<K> {
    focus: FocusHandle,
    keys: Keys<K>,
    /// Where the set stood when it was last drawn, in window coordinates.
    bounds: Option<Bounds<Pixels>>,
    /// How far the page was scrolled when the set was last drawn, so the set's place now is
    /// known after the wheel moved the page without drawing the set again.
    scrolled: Pixels,
    /// Whether the set held the focus when it was last drawn, to tell when the keyboard comes
    /// onto it.
    held: bool,
    /// Where a grid of the set measured its top when it was last drawn, kept between frames so
    /// the caret worked out before the next layout still knows which cards are in view.
    top: Top,
    /// Whether the marked card is being removed by the keyboard, so the mark goes on to the
    /// card that takes its place rather than waiting for a key.
    handing_on: bool,
}

/// How the cards of a set stand, asked as it is drawn and as the keys move: the rows they make,
/// which of them are in view, and how to bring one into view. `K` is what a card stands for, by
/// default its place, see [`Lay::keyed`].
pub(crate) struct Lay<K = usize> {
    rows: Vec<DeckRow>,
    shown: Shown,
    /// Whether the card at a place stands wholly in view, which the keyboard prefers to enter
    /// on, see [`Lay::whole`].
    whole: Option<Shown>,
    reveal: Reveal,
    /// How much above the set the page also brings into view with it, such as a rail's heading.
    lead: Pixels,
    /// Whether the set stands on the page, which scrolls it into view as the keyboard comes
    /// onto it, see [`Lay::off_page`].
    paged: bool,
    item: Item<K>,
    /// Whether the mark follows what its card stands for as the set changes, rather than
    /// staying at its place.
    follows: bool,
    /// How many rows the page keys walk, see [`Lay::paging`].
    paging: Option<Paging>,
}

impl Lay {
    /// The cards of `rows`, `shown` telling which are in view and `reveal` bringing one into
    /// view. A card the set brings into view is also scrolled into the page.
    pub(crate) fn new(
        rows: Vec<DeckRow>,
        shown: impl Fn(usize, &Window, &App) -> bool + 'static,
        reveal: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            rows,
            shown: Box::new(shown),
            whole: None,
            reveal: Box::new(reveal),
            paged: true,
            lead: Pixels::ZERO,
            item: Box::new(|place, _| Some(place)),
            follows: false,
            paging: None,
        }
    }

    /// Tells which cards stand wholly in view, so the keyboard comes into the set on the first of
    /// them and takes a card only partly in view only when none is whole, as the library's grid
    /// does. Without it the first card any of which shows is the one.
    pub(crate) fn whole(mut self, whole: impl Fn(usize, &Window, &App) -> bool + 'static) -> Self {
        self.whole = Some(Box::new(whole));
        self
    }

    /// Lets Page Down and Page Up walk the cards `rows` rows at a time, a screenful. Without it
    /// the set keeps the page keys to itself and does nothing with them, so they never walk a
    /// list of the page behind it.
    pub(crate) fn paging(mut self, rows: impl Fn(&Window, &App) -> usize + 'static) -> Self {
        self.paging = Some(Box::new(rows));
        self
    }

    /// Brings `lead` of what stands above the set into view with it whenever the page scrolls
    /// to it, such as the heading over a rail.
    pub(crate) fn leading(mut self, lead: Pixels) -> Self {
        self.lead = lead;
        self
    }

    /// A set whose cards stand for `item` at each place, such as an occurrence in the queue or
    /// a pin, so the keyboard's mark stays on what it reached as cards come, go or move, and is
    /// let go once that is gone. `item` answers `None` for a place without a card.
    pub(crate) fn keyed<K>(self, item: impl Fn(usize, &App) -> Option<K> + 'static) -> Lay<K> {
        Lay {
            rows: self.rows,
            shown: self.shown,
            whole: self.whole,
            reveal: self.reveal,
            paged: self.paged,
            lead: self.lead,
            item: Box::new(item),
            follows: true,
            paging: self.paging,
        }
    }

    /// A set whose cards are all in view, such as one page of a deck, that needs no scroll of
    /// its own. A card the rows no longer hold, as on another page, is out of view.
    pub(crate) fn still(rows: Vec<DeckRow>) -> Self {
        let held: Vec<usize> = tiles(&rows).collect();
        Self::new(rows, move |place, _, _| held.contains(&place), |_, _, _| {})
    }

    /// The `count` cards of a grid on the page, `columns` to a row of `tile` tall rows `gap`
    /// apart, whose top `top` measures as it is drawn. A card is in view while any of its row
    /// shows on the page above the player bar, and one the keys reach scrolls the page to it.
    pub(crate) fn grid(count: usize, columns: usize, tile: Pixels, gap: Pixels, top: &Top) -> Self {
        Self::grid_in(count, columns, tile, gap, top, None)
    }

    /// [`Lay::grid`] for a grid that scrolls in `bar` rather than with the page, or with the
    /// page when there is none.
    pub(crate) fn grid_in(
        count: usize,
        columns: usize,
        tile: Pixels,
        gap: Pixels,
        top: &Top,
        bar: Option<Entity<Scrollbar>>,
    ) -> Self {
        let columns = columns.max(1);
        let rows = (0..count.div_ceil(columns))
            .map(|row| {
                DeckRow::Cards(
                    (row * columns..((row + 1) * columns).min(count))
                        .map(|place| (place, place))
                        .collect(),
                )
            })
            .collect();
        let (seen, whole, aimed) = (top.clone(), top.clone(), top.clone());
        let area = move |place: usize, top: Bounds<Pixels>| {
            let start = top.top() + (tile + gap) * (place / columns) as f32;
            Bounds::new(point(top.left(), start), size(top.size.width, tile))
        };
        let (held, room, paged) = (bar.clone(), bar.clone(), bar.clone());
        let view = move |bar: &Option<Entity<Scrollbar>>, cx: &App| match bar {
            Some(bar) => Some(view_of(bar, cx)),
            None => Page::view(cx),
        };
        Self::new(
            rows,
            move |place, _, cx| {
                let (Some(top), Some(view)) = (seen.0.get(), view(&held, cx)) else {
                    return false;
                };
                let area = area(place, top);
                area.bottom() > view.top() && area.top() < view.bottom()
            },
            move |place, window, cx| {
                let Some(top) = aimed.0.get() else { return };
                match &bar {
                    Some(bar) => {
                        let inset = cx.theme().metrics.inset;
                        keep_in_view(bar, area(place, top), inset, window, cx);
                    }
                    None => Page::reveal(area(place, top), window, cx),
                }
            },
        )
        .whole(move |place, _, cx| {
            let (Some(top), Some(view)) = (whole.0.get(), view(&room, cx)) else {
                return false;
            };
            let area = area(place, top);
            area.top() >= view.top() && area.bottom() <= view.bottom()
        })
        .paging(move |_, cx| {
            let room = view(&paged, cx).map_or(Pixels::ZERO, |view| view.size.height);
            ((room + gap) / (tile + gap)).floor().max(1.) as usize
        })
        .off_page()
    }
}

impl<K: PartialEq> Lay<K> {
    /// A set that scrolls its cards into view through `reveal` alone, never by its own bounds:
    /// one outside the page, in the sidebar or the side panel, or a grid on the page taller than
    /// the room it shows in.
    pub(crate) fn off_page(mut self) -> Self {
        self.paged = false;
        self
    }

    /// The card the keyboard starts from as it comes into the set: the first wholly in view in
    /// reading order, else the first any of which shows, or else the first.
    fn entry(&self, window: &Window, cx: &App) -> Option<usize> {
        self.whole
            .as_ref()
            .and_then(|whole| tiles(&self.rows).find(|place| whole(*place, window, cx)))
            .or_else(|| tiles(&self.rows).find(|place| (self.shown)(*place, window, cx)))
            .or_else(|| tiles(&self.rows).next())
    }

    /// Where the card standing for `key` stands now, asking its old place `was` first, which it
    /// seldom leaves.
    /// The card that took the place `was` of one that went: the first card at that place or after
    /// it, or the last before it when none follows, with what it stands for.
    fn heir(&self, was: usize, cx: &App) -> Option<(K, usize)> {
        let found = |place: usize| (self.item)(place, cx).map(|item| (item, place));
        tiles(&self.rows)
            .filter(|place| *place >= was)
            .find_map(found)
            .or_else(|| {
                tiles(&self.rows)
                    .filter(|place| *place < was)
                    .filter_map(found)
                    .last()
            })
    }

    fn find(&self, key: &K, was: usize, cx: &App) -> Option<usize> {
        let holds = |place: usize| (self.item)(place, cx).as_ref() == Some(key);
        match holds(was) {
            true => Some(was),
            false => tiles(&self.rows).find(|place| holds(*place)),
        }
    }
}

/// Where a set of cards stood when it was last drawn, in window coordinates, for a [`Lay`] that
/// works out where each of its cards stands from there.
#[derive(Clone, Default)]
pub(crate) struct Top(Rc<Cell<Option<Bounds<Pixels>>>>);

impl Top {
    /// An element laid over the set that measures it as it is drawn.
    pub(crate) fn measure(&self) -> AnyElement {
        let top = self.0.clone();
        canvas(move |bounds, _, _| top.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .inset_0()
            .into_any_element()
    }
}

/// The keyboard's hold on one set of cards. Open it each frame the set is drawn, ask it which
/// card is marked before drawing the cards, and hand the set's element to [`CardWalk::walked`].
pub(crate) struct CardWalk<K: 'static = usize> {
    state: Entity<CardKeys<K>>,
}

impl<K> Clone for CardWalk<K> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<K: Clone + PartialEq + 'static> CardWalk<K> {
    /// The hold kept under `key`, which names the set and starts it over when it changes.
    pub(crate) fn open(key: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> Self {
        let state = window.use_keyed_state(key, cx, |_, cx| CardKeys {
            focus: cx.focus_handle().tab_stop(true),
            keys: Keys::default(),
            bounds: None,
            scrolled: Pixels::ZERO,
            held: false,
            top: Top::default(),
            handing_on: false,
        });
        Self { state }
    }

    /// Where a grid of the set measures its top, kept from frame to frame: hand it to
    /// [`Lay::grid`] and lay [`Top::measure`] over the grid.
    pub(crate) fn top(&self, cx: &App) -> Top {
        self.state.read(cx).top.clone()
    }

    /// Whether the set holds the focus, as one Tab stop for all its cards.
    pub(crate) fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.state.read(cx).focus.is_focused(window)
    }

    /// Notes that the marked card is about to go at the keyboard's word, as Delete removes it,
    /// so once it is gone the mark moves to the card that came to stand in its place, or to the
    /// one before it when it was the last, as a table's selection does after a removal.
    pub(crate) fn hand_on(&self, cx: &mut App) {
        self.state.update(cx, |state, _| state.handing_on = true);
    }

    /// The place of the card the keyboard marks this frame, which wears the ring through
    /// [`ui::Card::caret`]: none unless the set holds the focus and the card is in view.
    pub(crate) fn caret(&self, lay: &Lay<K>, window: &Window, cx: &mut App) -> Option<usize> {
        let focused = self.state.read(cx).focus.is_focused(window);
        // a set the page scrolled away shows none of its cards, whatever its own scroll says
        let on_page = !lay.paged || !off_page(&self.state, cx);
        let mut keys = self
            .state
            .update(cx, |state, _| std::mem::take(&mut state.keys));
        // the mark stays on what it reached, and is let go once that is gone, so Enter never
        // presses whatever came to stand in its place
        let was = keys.marked();
        let handing_on = self
            .state
            .update(cx, |state, _| std::mem::take(&mut state.handing_on));
        if lay.follows && keys.relocate(|key, was| Some((key.clone(), lay.find(key, was, cx)?))) {
            match was.filter(|_| handing_on).and_then(|was| lay.heir(was, cx)) {
                Some((item, place)) => keys.mark(item, place, 0),
                None => keys.park(focused),
            }
        } else if handing_on && keys.marked().is_some() {
            // the card is still there this frame, so the mark waits for it to go
            self.state.update(cx, |state, _| state.handing_on = true);
        }
        // the first card in view is looked for only when the keyboard comes in unmarked
        let caret = keys.draw(
            focused,
            0,
            || {
                let place = lay.entry(window, cx)?;
                Some(((lay.item)(place, cx)?, place))
            },
            |place| on_page && (lay.shown)(place, window, cx),
        );
        // a set that scrolls as it lays out brings the card in after this frame drew it out of
        // view, so the ring waits for the next
        if focused && keys.arriving() {
            window.request_animation_frame();
        }
        self.state.update(cx, |state, _| state.keys = keys);
        caret
    }

    /// Makes `set` the one stop for Tab its cards share, as a grid of cards does: the arrows,
    /// Home and End walk them, each bringing the card it reaches into view, and Enter and Space
    /// press the marked one. A press of the pointer never gives it the focus, and one on a set
    /// the keyboard holds leaves the arrows and Space to the window until another key.
    pub(crate) fn walked(
        &self,
        set: Stateful<Div>,
        lay: Lay<K>,
        window: &Window,
        cx: &App,
    ) -> Stateful<Div> {
        let lay = Rc::new(lay);
        let view = window.current_view();
        let focus = self.state.read(cx).focus.clone();
        let step = |walk: Walk| {
            let (state, lay) = (self.state.clone(), lay.clone());
            move |window: &mut Window, cx: &mut App| {
                if !step(&state, &lay, walk, window, cx) {
                    cx.propagate();
                }
                cx.notify(view);
            }
        };
        let (down, up, left, right, first, last) = (
            step(Walk::Down),
            step(Walk::Up),
            step(Walk::Left),
            step(Walk::Right),
            step(Walk::First),
            step(Walk::Last),
        );
        let (clicked, held) = (self.state.clone(), focus.clone());
        let paged = lay.paged;
        let pressed = |state: Entity<CardKeys<K>>| {
            move |window: &mut Window, cx: &mut App| {
                // a card the page scrolled away is neither pressed nor heard, and the next key
                // starts from the first card in view
                if paged
                    && off_page(&state, cx)
                    && matches!(state.read(cx).keys.press(), Press::Open(..))
                {
                    state.update(cx, |state, _| state.keys.let_go(true));
                    cx.notify(view);
                    return;
                }
                let open = match state.read(cx).keys.press() {
                    Press::Pass => false,
                    Press::Hold => true,
                    Press::Open(..) => {
                        ui::press_marked(window, cx);
                        true
                    }
                };
                if !open {
                    cx.propagate();
                }
            }
        };
        let (enter, space) = (pressed(self.state.clone()), pressed(self.state.clone()));
        // the page keys walk a screenful where the set knows one, and are kept from the page
        // behind it where it does not
        let page = |down: bool| {
            let (state, lay) = (self.state.clone(), lay.clone());
            move |window: &mut Window, cx: &mut App| {
                let Some(rows) = lay.paging.as_ref().map(|rows| rows(window, cx)) else {
                    return;
                };
                let walk = match down {
                    true => Walk::PageDown(rows),
                    false => Walk::PageUp(rows),
                };
                self::step(&state, &lay, walk, window, cx);
                cx.notify(view);
            }
        };
        let (page_down, page_up) = (page(true), page(false));
        let measured = self.state.clone();
        let lead = lay.lead;
        let entered = lay.clone();

        set.key_context(input::GRID_CONTEXT)
            .track_focus(&focus)
            .on_any_mouse_down(move |_, window, cx| {
                window.prevent_default();
                if held.is_focused(window) {
                    clicked.update(cx, |state, _| state.keys.click());
                    cx.notify(view);
                }
            })
            .on_action(move |_: &SelectNext, window, cx| down(window, cx))
            .on_action(move |_: &SelectPrevious, window, cx| up(window, cx))
            .on_action(move |_: &SelectLeft, window, cx| left(window, cx))
            .on_action(move |_: &SelectRight, window, cx| right(window, cx))
            .on_action(move |_: &SelectFirst, window, cx| first(window, cx))
            .on_action(move |_: &SelectLast, window, cx| last(window, cx))
            .on_action(move |_: &PageDown, window, cx| page_down(window, cx))
            .on_action(move |_: &PageUp, window, cx| page_up(window, cx))
            // the Menu key and Shift-F10 open the menu of the card the keys marked, beside it
            .on_action(|_: &ShowContextMenu, window, cx| {
                if !ui::Card::show_caret_menu(window, cx) {
                    cx.propagate();
                }
            })
            .on_action(move |_: &Activate, window, cx| enter(window, cx))
            .on_action(move |_: &ui::Space, window, cx| space(window, cx))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let focused = focus.is_focused(window);
                        let scrolled = Page::scrolled(cx).unwrap_or_default();
                        let came = measured.update(cx, |state, _| {
                            let came = focused && !state.held;
                            state.held = focused;
                            state.bounds = Some(bounds);
                            state.scrolled = scrolled;
                            came
                        });
                        if !came || !window.last_input_was_keyboard() {
                            return;
                        }
                        // the keyboard came onto the set, whichever way Tab came, so the card it
                        // marks is brought wholly into view, clear of the edges, and a set on the
                        // page scrolls into it with whatever leads it
                        if let Some(place) = measured.read(cx).keys.marked() {
                            (entered.reveal)(place, window, cx);
                        }
                        if paged {
                            let area = led(bounds, lead);
                            window.on_next_frame(move |window, cx| Page::reveal(area, window, cx));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }
}

/// Takes the keyboard one `walk` through the set and brings the card it reaches into view,
/// answering false when the key is not the set's, in a set the pointer pressed.
fn step<K: Clone + PartialEq + 'static>(
    state: &Entity<CardKeys<K>>,
    lay: &Lay<K>,
    walk: Walk,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    // a set the page scrolled wholly away lets its mark go, and a key that would mark one of its
    // cards does nothing, so an arrow never pulls the page back to a set the reader scrolled past
    let away = lay.paged && off_page(state, cx);
    if away {
        state.update(cx, |state, _| state.keys.let_go(true));
    }
    let entry = lay.entry(window, cx);
    let reach = state.update(cx, |state, _| state.keys.reach(&lay.rows, walk, entry));
    let place = match reach {
        Reach::Pass => return false,
        Reach::Nowhere => return true,
        Reach::To(_) if away => {
            state.update(cx, |state, _| state.keys.let_go(true));
            return true;
        }
        Reach::To(place) => place,
    };
    let Some(item) = (lay.item)(place, cx) else {
        return true;
    };
    state.update(cx, |state, _| state.keys.mark(item, place, 0));
    (lay.reveal)(place, window, cx);
    if lay.paged
        && let Some(bounds) = now(state, cx)
    {
        Page::reveal(led(bounds, lay.lead), window, cx);
    }
    true
}

/// Where the set stands now, in window coordinates: where it was drawn, moved by as far as the
/// page scrolled since.
fn now<K: 'static>(state: &Entity<CardKeys<K>>, cx: &App) -> Option<Bounds<Pixels>> {
    let held = state.read(cx);
    let mut bounds = held.bounds?;
    if let Some(scrolled) = Page::scrolled(cx) {
        bounds.origin.y -= scrolled - held.scrolled;
    }
    Some(bounds)
}

/// Whether the page has scrolled the whole set out of view.
fn off_page<K: 'static>(state: &Entity<CardKeys<K>>, cx: &App) -> bool {
    let (Some(bounds), Some(view)) = (now(state, cx), Page::view(cx)) else {
        return false;
    };
    bounds.bottom() <= view.top() || bounds.top() >= view.bottom()
}

/// `bounds` grown upward by `lead`, to take in what stands above it.
fn led(mut bounds: Bounds<Pixels>, lead: Pixels) -> Bounds<Pixels> {
    bounds.origin.y -= lead;
    bounds.size.height += lead;
    bounds
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{KeyBinding, TestAppContext, div};
    use ui::Card;

    use super::*;

    /// A rail of three cards that records which of them a press reached.
    struct Shelf {
        pressed: Rc<RefCell<Vec<usize>>>,
    }

    impl Render for Shelf {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let walk = CardWalk::open("shelf-keys", window, cx);
            let lay = Lay::still(DeckRow::rail(3));
            let caret = walk.caret(&lay, window, cx);
            let cards = (0..3).map(|place| {
                let pressed = self.pressed.clone();
                Card::new(("card", place), format!("Card {place}"))
                    .press(move |_, _, _| pressed.borrow_mut().push(place))
                    .caret(caret == Some(place))
            });
            let set = div().id("shelf").children(cards);
            div().child(walk.walked(set, lay, window, cx))
        }
    }

    #[gpui::test]
    fn the_keys_walk_a_rail_and_press_the_card_they_marked(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            let grid = Some(input::GRID_CONTEXT);
            cx.bind_keys([
                KeyBinding::new("right", SelectRight, grid),
                KeyBinding::new("left", SelectLeft, grid),
                KeyBinding::new("end", SelectLast, grid),
                KeyBinding::new("home", SelectFirst, grid),
                KeyBinding::new("enter", Activate, grid),
            ]);
        });
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let shown = pressed.clone();
        let (_, cx) = cx.add_window_view(|_, _| Shelf { pressed: shown });
        // the rail is the window's one stop
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        // coming in marks the first card, and Enter presses it as a click would
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), [0]);
        cx.simulate_keystrokes("right enter");
        assert_eq!(*pressed.borrow(), [0, 1]);
        cx.simulate_keystrokes("end enter right enter");
        assert_eq!(*pressed.borrow(), [0, 1, 2, 2]);
        cx.simulate_keystrokes("home left enter");
        assert_eq!(*pressed.borrow(), [0, 1, 2, 2, 0]);
    }
    /// Binds the grid's keys as the app does.
    fn bind(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            let grid = Some(input::GRID_CONTEXT);
            cx.bind_keys([
                KeyBinding::new("right", SelectRight, grid),
                KeyBinding::new("left", SelectLeft, grid),
                KeyBinding::new("down", SelectNext, grid),
                KeyBinding::new("end", SelectLast, grid),
                KeyBinding::new("home", SelectFirst, grid),
                KeyBinding::new("enter", Activate, grid),
            ]);
        });
    }

    /// A grid of four cards two to a row in a scrolling box, whose top it measures as it is
    /// drawn, recording which card a press reached.
    struct Grid {
        pressed: Rc<RefCell<Vec<usize>>>,
        scroll: gpui::ScrollHandle,
        bar: Entity<Scrollbar>,
    }

    impl Render for Grid {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let walk = CardWalk::open("grid-keys", window, cx);
            let top = walk.top(cx);
            let lay = Lay::grid_in(
                4,
                2,
                gpui::px(20.),
                gpui::px(0.),
                &top,
                Some(self.bar.clone()),
            );
            let caret = walk.caret(&lay, window, cx);
            let cards = (0..4).map(|place| {
                let pressed = self.pressed.clone();
                Card::new(("tile", place), format!("Tile {place}"))
                    .press(move |_, _, _| pressed.borrow_mut().push(place))
                    .caret(caret == Some(place))
            });
            let set = div()
                .id("grid")
                .relative()
                .children(cards)
                .child(top.measure());
            div()
                .id("scroller")
                .h(gpui::px(200.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(walk.walked(set, lay, window, cx))
        }
    }

    #[gpui::test]
    fn the_keys_press_the_card_they_marked_in_a_grid_measured_as_it_is_drawn(
        cx: &mut TestAppContext,
    ) {
        bind(cx);
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let shown = pressed.clone();
        let (_, cx) = cx.add_window_view(|_, cx| {
            let scroll = gpui::ScrollHandle::new();
            Grid {
                pressed: shown,
                bar: cx.new(|_| Scrollbar::new(scroll.clone())),
                scroll,
            }
        });
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        // the grid's top was measured in the frame before, so its first card is in view
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), [0]);
        cx.simulate_keystrokes("right enter down enter");
        assert_eq!(*pressed.borrow(), [0, 1, 3]);
        cx.simulate_keystrokes("home enter");
        assert_eq!(*pressed.borrow(), [0, 1, 3, 0]);
    }

    /// A grid of six cards two to a row, `tile` tall, in a box `room` tall the test scrolls.
    struct Tall {
        pressed: Rc<RefCell<Vec<usize>>>,
        scroll: gpui::ScrollHandle,
        bar: Entity<Scrollbar>,
        tile: Pixels,
        room: Pixels,
    }

    impl Render for Tall {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let walk = CardWalk::open("tall-keys", window, cx);
            let top = walk.top(cx);
            let lay = Lay::grid_in(6, 2, self.tile, gpui::px(0.), &top, Some(self.bar.clone()));
            let caret = walk.caret(&lay, window, cx);
            let tile = self.tile;
            let rows = (0..3).map(|row| {
                div().flex().h(tile).children((0..2).map(|column| {
                    let place = row * 2 + column;
                    let pressed = self.pressed.clone();
                    Card::new(("tall", place), format!("Tile {place}"))
                        .press(move |_, _, _| pressed.borrow_mut().push(place))
                        .caret(caret == Some(place))
                }))
            });
            let set = div()
                .id("tall")
                .relative()
                .children(rows)
                .child(top.measure());
            div()
                .id("tall-scroller")
                .h(self.room)
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(walk.walked(set, lay, window, cx))
        }
    }

    /// Opens the grid scrolled `scrolled` down, then lets the keyboard come onto it.
    fn tall(
        cx: &mut TestAppContext,
        tile: f32,
        room: f32,
        scrolled: f32,
    ) -> (
        Rc<RefCell<Vec<usize>>>,
        Entity<Scrollbar>,
        &mut gpui::VisualTestContext,
    ) {
        bind(cx);
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let shown = pressed.clone();
        let scroll = gpui::ScrollHandle::new();
        let (view, cx) = cx.add_window_view(|_, cx| Tall {
            pressed: shown,
            bar: cx.new(|_| Scrollbar::new(scroll.clone())),
            scroll: scroll.clone(),
            tile: gpui::px(tile),
            room: gpui::px(room),
        });
        cx.run_until_parked();
        scroll.set_offset(point(Pixels::ZERO, gpui::px(-scrolled)));
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        // a key pressed before, as Tab is, so the focus comes from the keyboard
        cx.simulate_keystrokes("x");
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        let bar = view.read_with(cx, |view, _| view.bar.clone());
        (pressed, bar, cx)
    }

    #[gpui::test]
    fn the_keyboard_comes_onto_a_grid_on_the_first_row_wholly_in_view(cx: &mut TestAppContext) {
        // the first row shows only its foot, the second all of itself
        let (pressed, _, cx) = tall(cx, 80., 200., 50.);
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), [2]);
    }

    #[gpui::test]
    fn the_keyboard_coming_onto_a_grid_brings_a_row_only_partly_shown_into_view(
        cx: &mut TestAppContext,
    ) {
        // no row shows whole, so the keyboard takes the first that shows and brings it in
        let (pressed, bar, cx) = tall(cx, 120., 150., 60.);
        assert_eq!(
            cx.update(|_, cx| bar.read(cx).goal()),
            Pixels::ZERO,
            "the first row was scrolled back into view"
        );
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), [0]);
    }

    /// A rail of three cards inside a page that counts the page keys reaching it.
    struct Leaky {
        reached: Rc<Cell<usize>>,
    }

    impl Render for Leaky {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let walk = CardWalk::open("leaky-keys", window, cx);
            let lay = Lay::still(DeckRow::rail(3));
            let caret = walk.caret(&lay, window, cx);
            let cards = (0..3).map(|place| {
                Card::new(("leaky", place), format!("Card {place}")).caret(caret == Some(place))
            });
            let (down, up) = (self.reached.clone(), self.reached.clone());
            div()
                .on_action(move |_: &PageDown, _, _| down.set(down.get() + 1))
                .on_action(move |_: &PageUp, _, _| up.set(up.get() + 1))
                .child(walk.walked(div().id("leaky").children(cards), lay, window, cx))
        }
    }

    #[gpui::test]
    fn the_page_keys_never_leave_a_set_of_cards(cx: &mut TestAppContext) {
        bind(cx);
        cx.update(|cx| {
            let grid = Some(input::GRID_CONTEXT);
            cx.bind_keys([
                KeyBinding::new("pagedown", PageDown, grid),
                KeyBinding::new("pageup", PageUp, grid),
            ]);
        });
        let reached = Rc::new(Cell::new(0));
        let counted = reached.clone();
        let (_, cx) = cx.add_window_view(|_, _| Leaky { reached: counted });
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("pagedown pageup");
        assert_eq!(reached.get(), 0, "a page key went on to the page");
    }

    #[gpui::test]
    fn page_down_walks_a_grid_a_screenful_at_a_time(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let grid = Some(input::GRID_CONTEXT);
            cx.bind_keys([KeyBinding::new("pagedown", PageDown, grid)]);
        });
        // rows 80 tall in a box 200 tall: two rows show whole, so Page Down goes two rows on
        let (pressed, _, cx) = tall(cx, 80., 200., 0.);
        cx.simulate_keystrokes("pagedown enter");
        assert_eq!(*pressed.borrow(), [4]);
    }

    /// A rail of named cards whose order can change under the keyboard's mark, as the queue's
    /// does while playback moves on.
    struct Named {
        names: Rc<RefCell<Vec<&'static str>>>,
        pressed: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Render for Named {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let names = self.names.borrow().clone();
            let walk = CardWalk::open("named-keys", window, cx);
            let held = names.clone();
            let lay = Lay::still(DeckRow::rail(names.len()))
                .keyed(move |place, _| held.get(place).copied());
            let caret = walk.caret(&lay, window, cx);
            let cards = names.into_iter().enumerate().map(|(place, name)| {
                let pressed = self.pressed.clone();
                Card::new(("named", place), name)
                    .press(move |_, _, _| pressed.borrow_mut().push(name))
                    .caret(caret == Some(place))
            });
            div().child(walk.walked(div().id("named").children(cards), lay, window, cx))
        }
    }

    #[gpui::test]
    fn the_mark_stays_on_what_it_reached_as_the_rail_changes_and_goes_with_it(
        cx: &mut TestAppContext,
    ) {
        bind(cx);
        let names = Rc::new(RefCell::new(vec!["a", "b", "c"]));
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| Named {
            names: names.clone(),
            pressed: pressed.clone(),
        });
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("right");
        // "b" moves to the end while marked, as an upcoming song does when the queue is reordered
        *names.borrow_mut() = vec!["a", "c", "b"];
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), ["b"]);
        // "b" leaves: nothing is marked and Enter presses nothing that came to stand in its place
        *names.borrow_mut() = vec!["a", "c"];
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        assert_eq!(*pressed.borrow(), ["b"]);
        // the next key marks the first card in view again
        cx.simulate_keystrokes("left enter");
        assert_eq!(*pressed.borrow(), ["b", "a"]);
    }

    #[gpui::test]
    fn a_removed_card_hands_the_mark_to_the_one_in_its_place(cx: &mut TestAppContext) {
        // the queue's songs, a heading between its sections: heading, two songs, heading, a song
        let rows = vec![
            DeckRow::Heading(1),
            DeckRow::Cards(vec![(1, 1)]),
            DeckRow::Cards(vec![(2, 2)]),
            DeckRow::Heading(4),
            DeckRow::Cards(vec![(4, 4)]),
        ];
        cx.update(|cx| {
            let lay = Lay::new(rows, |_, _, _| true, |_, _, _| {});
            // the song that followed the removed one now stands in its place
            assert_eq!(lay.heir(1, cx), Some((1, 1)));
            // a heading in its place is passed over for the song after it
            assert_eq!(lay.heir(3, cx), Some((4, 4)));
            // the last song went, so the one before it takes the mark
            assert_eq!(lay.heir(5, cx), Some((4, 4)));
        });
    }
}
