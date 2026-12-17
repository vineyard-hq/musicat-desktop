use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AbsoluteLength, Anchor, AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, DefiniteLength,
    Div, ElementId, Entity, EntityId, FocusHandle, Focusable as _, Global, HoverListenerMode,
    Interactivity, KeyDownEvent, Length, MouseButton, MouseClickEvent, MouseDownEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, SharedString, Size, Stateful, StyleRefinement,
    WeakEntity, WeakFocusHandle, Window, actions, anchored, deferred, div, phi, point, px, svg,
};

use crate::Artwork;
use crate::InSet as _;
use crate::form::{NextField, PreviousField, Submit};
use crate::glass::{Glass as _, blurring, popover_fill};
use crate::input::{Dismiss, FocusAfterFrame as _, FocusFallback, Input, SelectLeft, SelectRight};
use crate::label::Tails as _;
use crate::linger::Linger;
use crate::metrics::snapped;
use crate::motion::{Glow, PRESS_SCALE, Pressing as _, Rising as _, glow_fill};
use crate::scrollbar::Scrollbar;
use crate::scroller::MiddleScrolling as _;
use crate::separator::Separator;
use crate::shield::Shield;
use crate::table::{SelectFirst, SelectLast, SelectNext, SelectPrevious};
use crate::theme::ActiveTheme as _;
use crate::tooltip::{ClippedText, Perch, Tipped as _};

// `ShowContextMenu` opens the context menu of whatever holds the focus, as the Menu key and
// Shift-F10 do. Whatever has a context menu answers it by opening that menu beside itself.
// `CloseSubmenu` is what Left at the start of a submenu's search asks, since the field keeps
// Left and `SelectLeft` for its caret: it closes the submenu and goes back to its row.
actions!(menu, [ShowContextMenu, CloseSubmenu]);

pub const MENU_CONTEXT: &str = "Menu";
/// The context of the row of buttons above a menu's items, where Left and Right walk the buttons
/// and Down goes back down to the items.
pub const MENU_HEADER_CONTEXT: &str = "MenuHeader";

pub(crate) const ESCAPE_KEY: &str = "escape";

const SUBMENU_CLOSE_DELAY: Duration = Duration::from_millis(160);
const SUBMENU_FALLBACK_WIDTH: Pixels = px(236.);
const SUBMENU_TOP: Pixels = px(-14.);
const WINDOW_MARGIN: Pixels = px(8.);
pub(crate) const TRIGGER_GAP: Pixels = px(4.);
const PANEL_SLACK: Pixels = px(6.);
/// How far the pointer has to travel from where the button went down before letting go of it over
/// an item picks that item. A plain click never moves this far, so it only opens the menu.
pub(crate) const HOLD_REACH: f64 = 8.;
const SAFE_X: Pixels = px(6.);
const SAFE_Y: Pixels = px(12.);
const NEAR: usize = Near::InnerBar as usize + 1;
/// The most buttons a menu's header walks through on its way round to the last one.
const HEADER_REACH: usize = 16;
/// Paints a menu over a `Dropdown` panel, so a context menu opened from a field or from a row in
/// the panel is never drawn under it.
const PRIORITY: usize = 2;

type Close = Rc<dyn Fn(&(), &mut Window, &mut App) + 'static>;
type Armed = Rc<RefCell<Option<(Close, WeakEntity<Drawn>)>>>;
type Action = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type StillHeld = Rc<dyn Fn(&App) -> bool>;
type Header = Box<dyn FnOnce(Option<MenuPress>) -> AnyElement + 'static>;
/// Gives the keyboard back to what held it before the menu took it.
type Back = Rc<dyn Fn(&mut Window, &mut App) + 'static>;
/// What Enter does on a row: its own press, then the menu's action.
type Pick = (Action, Option<Action>);

/// The close of the shielded menu drawn last, which the next Escape runs. A menu that goes away
/// without Escape, through a pick or a press outside, stops being drawn and drops the `Drawn`
/// its close hangs on, so neither that Escape nor a dialog's sees a menu that is no longer there.
#[derive(Default)]
struct Escape(Armed);

/// Lives in a shielded menu's element state for as long as the menu is drawn.
struct Drawn;

impl Global for Escape {}

#[derive(Clone, Default)]
pub(crate) struct Trigger(Rc<Cell<Option<Bounds<Pixels>>>>);

impl Trigger {
    pub(crate) fn observe(&self, bounds: Vec<Bounds<Pixels>>) {
        self.0
            .set(bounds.into_iter().reduce(|one, other| one.union(&other)));
    }

    fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.0.get()
    }

    fn contains(&self, position: Point<Pixels>, slack: Pixels) -> bool {
        self.0
            .get()
            .is_some_and(|bounds| grown(bounds, slack, slack).contains(&position))
    }
}

/// Where the pointer can be that keeps a submenu open. The `Inner` places are the gap, panel
/// and scrollbar of a submenu opened from inside this one.
#[derive(Clone, Copy)]
enum Near {
    Item,
    Gap,
    Panel,
    Bar,
    InnerGap,
    InnerPanel,
    InnerBar,
}

impl Near {
    /// The place this one counts as for the submenus enclosing it.
    fn inward(self) -> Self {
        match self {
            Self::Gap => Self::InnerGap,
            Self::Panel => Self::InnerPanel,
            Self::Bar => Self::InnerBar,
            inner => inner,
        }
    }
}

#[derive(Clone, Default)]
pub struct SubmenuState {
    open: Rc<Cell<bool>>,
    generation: Rc<Cell<u64>>,
    near: Rc<Cell<[bool; NEAR]>>,
    flip: Rc<Cell<Option<bool>>>,
    menu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    panel_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Keeps the submenu open after the pointer leaves, set while its search holds a query so
    /// the list does not vanish mid-typing.
    held: Rc<Cell<bool>>,
    /// Closes the submenu as soon as the pointer is off both its item and its panel, rather than
    /// after `SUBMENU_CLOSE_DELAY`.
    instant: bool,
    /// Set by a key that opens the submenu to move into it, so its next draw takes the keyboard
    /// and lights its first row.
    enter: Rc<Cell<bool>>,
    /// The focus the submenu holds while drawn, so the menu around it can tell whether the
    /// keyboard is inside it when it closes.
    focus: Rc<RefCell<Option<FocusHandle>>>,
}

impl SubmenuState {
    /// A submenu that closes the moment the pointer leaves it, for a menu of sibling submenus
    /// where the delay would show the last one over the next. The pointer cannot cut across
    /// other items on its way to the panel.
    pub fn instant() -> Self {
        Self {
            instant: true,
            ..Self::default()
        }
    }

    fn is_open(&self) -> bool {
        self.open.get()
    }

    /// Opens or closes the submenu at a screen reader's expand or collapse. Those bring no
    /// pointer that would hold it open, so it stays as they leave it until the pointer comes
    /// near it or the menu closes.
    fn set_open(&self, open: bool, cx: &mut App) {
        if self.settle_open(open) {
            cx.refresh_windows();
        }
    }

    /// Leaves the submenu open or closed as `open` says and answers whether that changed it. Any
    /// close the pointer leaving set off before is called off, so it cannot undo this.
    fn settle_open(&self, open: bool) -> bool {
        self.generation.set(self.generation.get().wrapping_add(1));
        if self.open.replace(open) == open {
            return false;
        }
        if !open {
            self.flip.set(None);
        }
        true
    }

    fn touched(&self) -> bool {
        self.near.get().iter().any(|there| *there)
    }

    fn near(&self, place: Near, hovered: bool, window: AnyWindowHandle, cx: &mut App) {
        let mut near = self.near.get();
        if near[place as usize] == hovered {
            return;
        }
        near[place as usize] = hovered;
        self.near.set(near);

        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);

        if self.touched() {
            if !self.open.replace(true) {
                cx.refresh_windows();
            }
            return;
        }

        let state = self.clone();
        let delay = match self.instant {
            true => Duration::ZERO,
            false => SUBMENU_CLOSE_DELAY,
        };
        cx.spawn(async move |cx| {
            // even with no delay this waits a turn, so a pointer moving from the item onto the
            // gap or the panel is seen there before the submenu closes
            cx.background_executor().timer(delay).await;
            let inside = cx.update(|cx| {
                cx.update_window(window, |_, window, _| state.covers(window.mouse_position()))
                    .unwrap_or(false)
            });
            cx.update(|cx| {
                if state.generation.get() == generation
                    && !state.touched()
                    && !state.held.get()
                    && !inside
                    && state.open.replace(false)
                {
                    state.flip.set(None);
                    cx.refresh_windows();
                }
            });
        })
        .detach();
    }

    /// Records the pointer at `place` of this submenu, and at the matching inner place of each
    /// submenu in `outer` that it opened from, so those stay open while the pointer is here.
    fn reach(
        &self,
        outer: &[SubmenuState],
        place: Near,
        hovered: bool,
        window: AnyWindowHandle,
        cx: &mut App,
    ) {
        self.near(place, hovered, window, cx);
        for state in outer {
            state.near(place.inward(), hovered, window, cx);
        }
    }

    fn measure_panel(&self, bounds: Bounds<Pixels>) {
        self.panel_bounds.set(Some(grown(bounds, SAFE_X, SAFE_Y)));
    }

    fn measure_menu(&self, bounds: Bounds<Pixels>) {
        self.menu_bounds.set(Some(bounds));
    }

    /// Whether the submenu opens to the left of its menu. Decided once from the panel width
    /// measured last time it was open, or a guess before that; `measure_reach` corrects it.
    fn flipped(&self, viewport_width: Pixels) -> bool {
        if let Some(flip) = self.flip.get() {
            return flip;
        }
        let Some(menu) = self.menu_bounds.get() else {
            return false;
        };
        let width = self
            .panel_bounds
            .get()
            .map(|bounds| bounds.size.width)
            .unwrap_or(SUBMENU_FALLBACK_WIDTH);
        let flip = flips(menu, width, viewport_width);
        self.flip.set(Some(flip));
        flip
    }

    /// Re-decides the side once the submenu's real width is known, so a wrong guess flips it
    /// and a submenu too wide for either side lands on the roomier one.
    fn measure_reach(&self, bounds: Bounds<Pixels>, window: &Window, cx: &mut App) {
        let Some(menu) = self.menu_bounds.get() else {
            return;
        };
        let flip = flips(menu, bounds.size.width, window.viewport_size().width);
        if self.flip.replace(Some(flip)) == Some(flip) {
            return;
        }
        cx.refresh_windows();
    }

    fn covers(&self, position: Point<Pixels>) -> bool {
        self.panel_bounds
            .get()
            .is_some_and(|bounds| bounds.contains(&position))
    }

    fn contains(&self, position: Point<Pixels>) -> bool {
        self.is_open() && self.covers(position)
    }

    pub fn reset(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.open.set(false);
        self.enter.set(false);
        self.near.set([false; NEAR]);
        self.flip.set(None);
        self.held.set(false);
        self.menu_bounds.set(None);
        self.panel_bounds.set(None);
    }
}

/// A search field drawn above a menu's items, with the row the arrow keys have reached. The
/// menu focuses the field while it is drawn and hands focus back when it closes, so the owner
/// only filters its items by `query`.
#[derive(Clone)]
pub struct MenuSearch {
    input: Entity<Input>,
    /// The Fluent key of the field's hint, which also names the search around it.
    hint: &'static str,
    cursor: Rc<Cell<Option<usize>>>,
    asked: Rc<RefCell<String>>,
    restore: Rc<RefCell<Option<Option<FocusHandle>>>>,
}

impl MenuSearch {
    pub fn new(hint: &'static str, cx: &mut App) -> Self {
        Self {
            input: cx.new(|cx| {
                Input::new(hint, cx)
                    .compact()
                    .tucked()
                    .left_at_start(CloseSubmenu)
            }),
            hint,
            cursor: Rc::default(),
            asked: Rc::default(),
            restore: Rc::default(),
        }
    }

    /// The field's text, trimmed and lowercased for matching.
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().trim().to_lowercase()
    }

    /// Takes focus for the field once, remembering where it was so `release` can give it back.
    /// A query left over from a menu that went away without closing is emptied here.
    fn hold(&self, window: &mut Window, cx: &mut App) {
        if self.restore.borrow().is_some() {
            return;
        }
        if !self.input.read(cx).text().is_empty() {
            self.input.update(cx, |input, cx| input.set_text("", cx));
        }
        let own = self.input.read(cx).focus_handle(cx);
        let before = window.focused(cx).filter(|focus| *focus != own);
        *self.restore.borrow_mut() = Some(before);
        // This runs while the frame draws, so focusing now would report two focused nodes to the
        // accessibility tree. Focus after the frame instead, unless the menu has closed by then.
        let restore = self.restore.clone();
        window.defer(cx, move |window, cx| {
            if restore.borrow().is_some() {
                window.focus(&own, cx);
            }
        });
    }

    /// Empties the field and returns focus to where it was before `hold`. Without that, focus
    /// stays on a field that is no longer drawn and later actions reach no handler. Focus the
    /// user already moved elsewhere stays where it is. With `later` the focus moves once the frame
    /// has drawn, for a release that runs while one draws.
    fn release(&self, later: bool, window: &mut Window, cx: &mut App) {
        let Some(restore) = self.restore.borrow_mut().take() else {
            return;
        };
        self.cursor.set(None);
        self.input.update(cx, |input, cx| input.set_text("", cx));
        if !self.input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        match (restore, later) {
            (Some(focus), false) => window.focus(&focus, cx),
            (Some(focus), true) => focus.focus_after_frame(window, cx),
            (None, false) => FocusFallback::release(window, cx),
            (None, true) => window.defer(cx, FocusFallback::release),
        }
    }

    /// Forgets the focus to hand back, for an owner about to open the menu afresh after it may
    /// have gone away without closing. The next open takes focus and empties the field.
    pub fn reset(&self) {
        self.restore.borrow_mut().take();
        self.cursor.set(None);
    }

    /// Takes in the field's current query, and says whether it changed since the last draw. A
    /// changed query drops the row the arrow keys had picked.
    fn renewed(&self, cx: &App) -> bool {
        let query = self.query(cx);
        if *self.asked.borrow() == query {
            return false;
        }
        self.cursor.set(None);
        *self.asked.borrow_mut() = query;
        true
    }

    /// The place among the `count` pickable rows the cursor is on. It points at the first
    /// match until the arrow keys move it, and nowhere while the field is empty.
    fn place(&self, count: usize) -> Option<usize> {
        let place = self
            .cursor
            .get()
            .or_else(|| (!self.asked.borrow().is_empty()).then_some(0))?;
        (count > 0).then(|| place.min(count - 1))
    }

    /// Whether the arrow keys put the cursor where it is, rather than typing lighting the first
    /// match. Typing drops it again.
    fn arrowed(&self) -> bool {
        self.cursor.get().is_some()
    }

    fn walk(&self, count: usize, step: isize) {
        if count == 0 {
            return;
        }
        let place = match self.place(count) {
            Some(place) => (place as isize + step).rem_euclid(count as isize) as usize,
            None if step > 0 => 0,
            None => count - 1,
        };
        self.cursor.set(Some(place));
    }
}

/// The keyboard side of one drawn menu or submenu: the focus it holds, the row the keys or the
/// pointer reached and, for a menu at the top, what held the keyboard before it took it. It
/// lives as long as the menu is drawn, so each opening starts afresh.
struct Steering {
    focus: FocusHandle,
    /// The focus of the row of buttons above the items, which holds them while one is focused.
    header: FocusHandle,
    /// The item the highlight is on, by its index among the menu's items.
    lit: Option<usize>,
    /// What held the keyboard before the menu took it, `None` for nothing.
    restore: Option<WeakFocusHandle>,
    /// Whether the menu has taken the keyboard yet.
    taken: bool,
    /// Whether a key opened the menu, so no button is down whose release would pick a row.
    by_keys: bool,
}

impl Steering {
    fn keyed(base: &mut Stateful<Div>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        let key = ElementId::NamedChild(
            Arc::new(
                base.interactivity()
                    .element_id
                    .clone()
                    .unwrap_or_else(|| ElementId::Name("menu".into())),
            ),
            "steering".into(),
        );
        window.use_keyed_state(key, cx, |_, cx| {
            // A menu that went away hands nothing back once the frame it left in is over.
            let id = cx.entity_id();
            cx.on_release(move |_, cx| {
                cx.defer(move |cx| {
                    if cx.try_global::<Handed>().is_some_and(|handed| {
                        handed.0.as_ref().is_some_and(|(menu, _)| *menu == id)
                    }) {
                        cx.set_global(Handed(None));
                    }
                })
            })
            .detach();
            Self {
                focus: cx.focus_handle(),
                header: cx.focus_handle(),
                lit: None,
                restore: None,
                taken: false,
                by_keys: false,
            }
        })
    }

    /// Whether the keyboard is in the menu: on its items, in its header or in a submenu.
    fn holds(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx) || self.header.contains_focused(window, cx)
    }

    /// Forgets the open menu, so the next one drawn under the same id opens afresh.
    fn closed(&mut self) {
        self.lit = None;
        self.restore = None;
        self.taken = false;
        self.by_keys = false;
    }
}

/// The top menu whose closing should hand the keyboard back, and where to. A menu that goes away
/// without closing through itself, as when its owner stops drawing it, loses the focus with it,
/// and `Menu::recover_focus` gives it back from here.
#[derive(Default)]
struct Handed(Option<(EntityId, Option<WeakFocusHandle>)>);

impl Global for Handed {}

/// What a submenu needs of the row that opened it to give the keyboard back to it.
#[derive(Clone)]
struct Parent {
    steering: WeakEntity<Steering>,
    row: usize,
    state: SubmenuState,
}

impl Parent {
    /// Closes the submenu and puts the keyboard back on the row that opened it.
    fn back(&self, window: &mut Window, cx: &mut App) {
        if self.state.settle_open(false) {
            cx.refresh_windows();
        }
        let Some(steering) = self.steering.upgrade() else {
            return;
        };
        let row = self.row;
        let focus = steering.update(cx, |steering, cx| {
            steering.lit = Some(row);
            cx.notify();
            steering.focus.clone()
        });
        window.focus(&focus, cx);
    }
}

/// Where a key moves the highlight.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Next,
    Previous,
    First,
    Last,
}

/// What a searchable menu's panel needs to answer the arrow keys and Enter. `rows` holds the
/// item index of every row that can be picked, in order.
struct Keys {
    search: MenuSearch,
    rows: Rc<[usize]>,
    picked: Option<Action>,
    /// Whether the picked row keeps the menu open, so Enter neither closes it nor hands focus back.
    stays: bool,
    action: Option<Action>,
    searches: Rc<[MenuSearch]>,
    back: Option<Back>,
    scrollbar: Option<Entity<Scrollbar>>,
}

impl Keys {
    fn bind(self, panel: Stateful<Div>) -> Stateful<Div> {
        let Self {
            search,
            rows,
            picked,
            stays,
            action,
            searches,
            back: hand,
            scrollbar,
        } = self;
        let back = (search.clone(), rows.clone(), scrollbar.clone());

        panel
            .on_action(move |_: &SelectNext, _, cx| step(&search, &rows, 1, &scrollbar, cx))
            .on_action(move |_: &SelectPrevious, _, cx| {
                let (search, rows, scrollbar) = &back;
                step(search, rows, -1, scrollbar, cx)
            })
            .on_action(move |_: &Submit, window, cx| {
                let Some(press) = picked.as_ref() else {
                    return;
                };
                let click = ClickEvent::default();
                if !stays {
                    release(&searches, window, cx);
                    if let Some(hand) = hand.as_ref() {
                        hand(window, cx);
                    }
                }
                press(&click, window, cx);
                if let Some(action) = action.as_ref() {
                    action(&click, window, cx);
                }
            })
    }
}

/// What a menu's panel needs to answer the keys that walk and pick its rows, open and leave its
/// submenus and close it. A menu with a search leaves the arrows and Enter to its `Keys`.
struct Steer {
    steering: Entity<Steering>,
    /// Which rows the highlight may land on.
    open: Rc<[bool]>,
    /// The lowercased first letter of each row the highlight may land on.
    initials: Rc<[Option<char>]>,
    /// What Enter does on each row: its press and the menu's action after it.
    picks: Rc<[Option<Pick>]>,
    submenus: Rc<[Option<SubmenuState>]>,
    parent: Option<Parent>,
    /// Closes a menu at the top, handing the keyboard back. A submenu has none.
    dismiss: Option<Close>,
    /// Whether the menu walks its own rows, having no search to leave them to.
    keyed: bool,
    /// Whether a row of buttons stands above the items.
    header: bool,
    scrollbar: Option<Entity<Scrollbar>>,
}

impl Steer {
    fn bind(self, panel: Stateful<Div>) -> Stateful<Div> {
        let steer = Rc::new(self);
        let keyed = steer.keyed;
        let next = steer.clone();
        let previous = steer.clone();
        let first = steer.clone();
        let last = steer.clone();
        let submit = steer.clone();
        let right = steer.clone();
        let left = steer.clone();
        let up = steer.clone();
        let escape = steer.clone();
        let tab = steer.clone();
        let back_tab = steer.clone();
        let letter = steer;

        panel
            .when(keyed, |panel| {
                panel
                    .on_action(move |_: &SelectNext, window, cx| next.down(window, cx))
                    .on_action(move |_: &SelectPrevious, window, cx| previous.up(window, cx))
                    .on_action(move |_: &SelectFirst, window, cx| {
                        first.walk(Step::First, window, cx)
                    })
                    .on_action(move |_: &SelectLast, window, cx| last.walk(Step::Last, window, cx))
                    .on_action(move |_: &Submit, window, cx| submit.pick(window, cx))
                    .on_key_down(move |event, window, cx| letter.typed(event, window, cx))
            })
            .on_action(move |_: &SelectRight, window, cx| right.right(window, cx))
            .on_action(move |_: &SelectLeft, window, cx| left.left(window, cx))
            .on_action(move |_: &CloseSubmenu, window, cx| {
                if let Some(parent) = up.parent.as_ref() {
                    parent.back(window, cx);
                }
            })
            .on_action(move |_: &Dismiss, window, cx| escape.close_level(window, cx))
            .on_action(move |_: &NextField, window, cx| tab.close_all(window, cx))
            .on_action(move |_: &PreviousField, window, cx| back_tab.close_all(window, cx))
    }

    /// Whether the keyboard is on the header's buttons. A search's header is its field, which
    /// the arrows leave to the field and its `Keys`.
    fn holds_header(&self, window: &Window, cx: &App) -> bool {
        self.keyed && self.steering.read(cx).header.contains_focused(window, cx)
    }

    /// Closes every open submenu but the one of `keep`, so a key that moves the highlight off a
    /// row, or into another row's submenu, leaves only one branch open.
    fn close_others(&self, keep: Option<usize>, cx: &mut App) {
        let mut closed = false;
        for (row, state) in self.submenus.iter().enumerate() {
            let Some(state) = state.as_ref().filter(|_| Some(row) != keep) else {
                continue;
            };
            if state.is_open() {
                closed |= state.settle_open(false);
            }
        }
        if closed {
            cx.refresh_windows();
        }
    }

    /// Lights `row`, scrolls it into view and keeps the keyboard on the menu's rows. A submenu
    /// open from another row closes.
    fn light(&self, row: Option<usize>, window: &mut Window, cx: &mut App) {
        self.close_others(row, cx);
        let focus = self.steering.update(cx, |steering, cx| {
            steering.lit = row;
            cx.notify();
            steering.focus.clone()
        });
        if let (Some(row), Some(scrollbar)) = (row, self.scrollbar.as_ref()) {
            scrollbar.read(cx).scroll().scroll_to_item(row);
        }
        if !focus.is_focused(window) {
            window.focus(&focus, cx);
        }
    }

    fn walk(&self, step: Step, window: &mut Window, cx: &mut App) {
        let lit = self.steering.read(cx).lit;
        self.light(stepped(&self.open, lit, step), window, cx);
    }

    /// Whether any row can take the highlight. A menu without one, such as one drawn all in
    /// its header, is walked through the header's buttons instead.
    fn has_rows(&self) -> bool {
        self.open.iter().any(|open| *open)
    }

    /// Down: from the header back down to the first row, else to the next row. A menu without
    /// rows walks its header's buttons.
    fn down(&self, window: &mut Window, cx: &mut App) {
        match (self.holds_header(window, cx), self.has_rows()) {
            (true, true) => self.walk(Step::First, window, cx),
            (true, false) => self.walk_header(true, window, cx),
            (false, true) => {
                if !self.enter_open_submenu(cx) {
                    self.walk(Step::Next, window, cx);
                }
            }
            (false, false) => {
                self.enter_header(window, cx);
            }
        }
    }

    /// Up: from the first row up into the header when there is one, else to the row above,
    /// wrapping round. Up in the header stays there, unless there are no rows to come back to,
    /// when it walks the header's buttons backwards.
    fn up(&self, window: &mut Window, cx: &mut App) {
        if self.holds_header(window, cx) {
            if !self.has_rows() {
                self.walk_header(false, window, cx);
            }
            return;
        }
        if !self.has_rows() {
            self.enter_header(window, cx);
            return;
        }
        if self.enter_open_submenu(cx) {
            return;
        }
        let lit = self.steering.read(cx).lit;
        let first = stepped(&self.open, None, Step::First);
        if self.header && lit.is_some() && lit == first && self.enter_header(window, cx) {
            return;
        }
        self.walk(Step::Previous, window, cx);
    }

    /// Moves the keyboard into the submenu the pointer opened from the lit row, answering whether
    /// there was one. The pointer resting on that row means the arrows go on into it rather
    /// than closing it under the pointer.
    fn enter_open_submenu(&self, cx: &mut App) -> bool {
        let Some(row) = self.steering.read(cx).lit else {
            return false;
        };
        let open = self
            .submenus
            .get(row)
            .and_then(Option::as_ref)
            .is_some_and(SubmenuState::is_open);
        open && self.enter_submenu(row, cx)
    }

    /// Moves the keyboard onto the first button of the header, answering whether there was one.
    fn enter_header(&self, window: &mut Window, cx: &mut App) -> bool {
        if !self.header {
            return false;
        }
        let (focus, header) = {
            let steering = self.steering.read(cx);
            (steering.focus.clone(), steering.header.clone())
        };
        if !into_header(&header, &focus, window, cx) {
            return false;
        }
        self.close_others(None, cx);
        self.steering.update(cx, |steering, cx| {
            steering.lit = None;
            cx.notify();
        });
        true
    }

    /// Moves among the header's buttons, wrapping round at either end.
    fn walk_header(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let header = self.steering.read(cx).header.clone();
        let inside = |window: &Window, cx: &App| {
            header.contains_focused(window, cx) && !header.is_focused(window)
        };
        match forward {
            true => window.focus_next(cx),
            false => window.focus_prev(cx),
        }
        if inside(window, cx) {
            return;
        }
        // past either end: round to the first button, or on through to the last
        window.focus(&header, cx);
        window.focus_next(cx);
        if forward {
            return;
        }
        let mut last = window.focused(cx);
        for _ in 0..HEADER_REACH {
            window.focus_next(cx);
            if !inside(window, cx) || window.focused(cx) == last {
                break;
            }
            last = window.focused(cx);
        }
        if let Some(last) = last {
            window.focus(&last, cx);
        }
    }

    /// Enter and Space: open the lit row's submenu and move into it, or pick the row.
    fn pick(&self, window: &mut Window, cx: &mut App) {
        let Some(row) = self.steering.read(cx).lit else {
            return;
        };
        if self.enter_submenu(row, cx) {
            return;
        }
        let Some((press, action)) = self.picks.get(row).cloned().flatten() else {
            return;
        };
        let click = ClickEvent::default();
        press(&click, window, cx);
        if let Some(action) = action.as_ref() {
            action(&click, window, cx);
        }
    }

    /// Opens the submenu of `row` with the keyboard in it, answering whether the row has one.
    fn enter_submenu(&self, row: usize, cx: &mut App) -> bool {
        let Some(state) = self.submenus.get(row).cloned().flatten() else {
            return false;
        };
        self.close_others(Some(row), cx);
        state.enter.set(true);
        state.settle_open(true);
        cx.refresh_windows();
        true
    }

    fn right(&self, window: &mut Window, cx: &mut App) {
        if self.holds_header(window, cx) {
            self.walk_header(true, window, cx);
            return;
        }
        if let Some(row) = self.steering.read(cx).lit {
            self.enter_submenu(row, cx);
        }
    }

    fn left(&self, window: &mut Window, cx: &mut App) {
        if self.holds_header(window, cx) {
            self.walk_header(false, window, cx);
            return;
        }
        if let Some(parent) = self.parent.as_ref() {
            parent.back(window, cx);
        }
    }

    /// Escape: a submenu closes alone and gives the keyboard back to its row, a menu at the top
    /// closes. Either way the Escape no longer reaches the menu's own Escape watch.
    fn close_level(&self, window: &mut Window, cx: &mut App) {
        if let Some(parent) = self.parent.as_ref() {
            escaped(window, cx);
            parent.back(window, cx);
            return;
        }
        let Some(dismiss) = self.dismiss.as_ref() else {
            cx.propagate();
            return;
        };
        escaped(window, cx);
        dismiss(&(), window, cx);
    }

    /// Tab and Shift-Tab close the whole menu, handing the keyboard back, rather than walking the
    /// page under it. A submenu leaves them to the menu at the top.
    fn close_all(&self, window: &mut Window, cx: &mut App) {
        if self.parent.is_some() {
            cx.propagate();
            return;
        }
        if let Some(dismiss) = self.dismiss.as_ref() {
            dismiss(&(), window, cx);
        }
    }

    /// A letter moves the highlight to the next row starting with it.
    fn typed(&self, event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        if !self.steering.read(cx).focus.is_focused(window) {
            return;
        }
        let Some(letter) = event.keystroke.key_char.as_deref().and_then(single_letter) else {
            return;
        };
        let lit = self.steering.read(cx).lit;
        if let Some(row) = typed_to(&self.initials, lit, letter) {
            self.light(Some(row), window, cx);
            cx.stop_propagation();
        }
    }
}

/// Set by a menu that took an Escape itself, so the Escape watch does not close the menu too.
#[derive(Default)]
struct Escaped(bool);

impl Global for Escaped {}

struct Submenu {
    menu: Box<Menu>,
    state: SubmenuState,
}

pub struct MenuItem {
    id: ElementId,
    label: SharedString,
    detail: Option<AnyElement>,
    selected: bool,
    /// Whether a keyboard cursor the owner tracks rests on the row. It paints the row like a
    /// selected one but leaves out the check.
    highlighted: bool,
    checked: bool,
    disabled: bool,
    separator: bool,
    content: Option<AnyElement>,
    face: Option<SharedString>,
    icon: Option<&'static str>,
    leading: Option<AnyElement>,
    trailing: Option<AnyElement>,
    artwork: Option<Option<SharedString>>,
    /// What screen readers hear after the label, such as the format a quality streams as.
    description: Option<SharedString>,
    tooltip: Option<SharedString>,
    press: Option<Action>,
    submenu: Option<Submenu>,
    /// Whether picking the item leaves the menu open, for a row that toggles something in place.
    stays: bool,
}

impl FluentBuilder for MenuItem {}

impl MenuItem {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            detail: None,
            selected: false,
            highlighted: false,
            checked: false,
            face: None,
            disabled: false,
            separator: false,
            content: None,
            icon: None,
            leading: None,
            trailing: None,
            artwork: None,
            description: None,
            tooltip: None,
            press: None,
            submenu: None,
            stays: false,
        }
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Marks the row the owner's own keyboard cursor is on, for a searchable list that keeps
    /// its cursor outside the menu. Unlike `selected`, it draws no check.
    pub fn highlighted(mut self, highlighted: bool) -> Self {
        self.highlighted = highlighted;
        self
    }

    pub fn separator(id: impl Into<ElementId>) -> Self {
        Self {
            disabled: true,
            separator: true,
            ..Self::new(id, "")
        }
    }

    pub fn detail(mut self, detail: impl IntoElement) -> Self {
        self.detail = Some(detail.into_any_element());
        self
    }

    pub fn content(mut self, content: impl IntoElement) -> Self {
        self.content = Some(content.into_any_element());
        self.disabled = true;
        self
    }

    pub fn face(mut self, family: impl Into<SharedString>) -> Self {
        self.face = Some(family.into());
        self
    }

    pub fn disabled(mut self) -> Self {
        self.disabled = true;
        self
    }

    /// Tells screen readers more about the item after its label, for a `detail` they cannot
    /// read. A `tooltip` takes its place, since it says why the item is as it is.
    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Shows the Fluent message `key` beside the pointer while the item is hovered.
    pub fn tooltip(mut self, key: impl Into<SharedString>) -> Self {
        self.tooltip = Some(key.into());
        self
    }

    pub fn icon(mut self, path: &'static str) -> Self {
        self.icon = Some(path);
        self
    }

    /// Draws `leading` before the label, such as a small picture of what the item chooses.
    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    /// Draws `trailing` at the end of the row after the label, such as badges or a small button.
    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn artwork(mut self, url: Option<impl Into<SharedString>>) -> Self {
        self.artwork = Some(url.map(Into::into));
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.press = Some(Rc::new(handler));
        self
    }

    /// Keeps the menu open after the item is picked, for a checked row that toggles in place.
    /// The caller rebuilds the menu on its next render, so the check follows the new state.
    pub fn stays_open(mut self) -> Self {
        self.stays = true;
        self
    }

    pub fn submenu(mut self, menu: Menu, state: SubmenuState) -> Self {
        let mut menu = menu;
        menu.hover_guard = Some(state.clone());
        self.submenu = Some(Submenu {
            menu: Box::new(menu),
            state,
        });
        self
    }
}

/// The press that opened a menu, which picks the row it is released over. A header drawn with
/// `Menu::header_with_press` gets it too, so its own buttons can be picked the same way.
#[derive(Clone)]
pub struct MenuPress {
    button: MouseButton,
    at: Point<Pixels>,
    /// Whether the press still counts, for a menu whose last frame can outlive the press.
    still_held: Option<StillHeld>,
}

impl MenuPress {
    /// The button whose release picks what it lands on.
    pub fn button(&self) -> MouseButton {
        self.button
    }

    /// The click that letting go at `event` makes, or `None` when the pointer stayed within
    /// `HOLD_REACH` of where the button went down or the press has already ended.
    pub fn release(&self, event: &MouseUpEvent, cx: &App) -> Option<ClickEvent> {
        if (event.position - self.at).magnitude() <= HOLD_REACH
            || self.still_held.as_ref().is_some_and(|held| !held(cx))
        {
            return None;
        }
        Some(ClickEvent::Mouse(MouseClickEvent {
            down: MouseDownEvent {
                button: self.button,
                position: self.at,
                modifiers: event.modifiers,
                click_count: 1,
                first_mouse: false,
            },
            up: event.clone(),
        }))
    }
}

#[derive(IntoElement)]
pub struct Menu {
    base: Stateful<Div>,
    items: Vec<MenuItem>,
    /// What a screen reader calls the menu, read as focus enters it.
    name: Option<SharedString>,
    dismiss: Option<Close>,
    action: Option<Action>,
    priority: usize,
    deferred: bool,
    scrollbar: Option<Entity<Scrollbar>>,
    header: Option<Header>,
    search: Option<MenuSearch>,
    hover_guard: Option<SubmenuState>,
    /// The states of the submenus this submenu sits inside, outermost first.
    outer: Vec<SubmenuState>,
    trigger: Option<Trigger>,
    pressed: Option<MenuPress>,
    above: bool,
    /// How far from its trigger the panel opens when it stands beside it rather than under it.
    beside: Option<Pixels>,
    /// Gives the keyboard back to what held it before the top menu took it. A submenu gets its
    /// menu's, so a pick anywhere hands it back before it acts.
    back: Option<Back>,
    /// The row a submenu opened from, `None` for a menu at the top.
    parent: Option<Parent>,
}

impl Menu {
    /// Whether a menu, a submenu or a popover is open over the window, so a key that would move
    /// the focus on the page under it leaves the page alone.
    pub fn any_open(cx: &App) -> bool {
        menu_open(cx)
    }

    #[track_caller]
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            base: div().id(id),
            items: Vec::new(),
            name: None,
            dismiss: None,
            action: None,
            priority: PRIORITY,
            deferred: true,
            scrollbar: None,
            header: None,
            search: None,
            hover_guard: None,
            outer: Vec::new(),
            trigger: None,
            pressed: None,
            above: false,
            beside: None,
            back: None,
            parent: None,
        }
    }

    /// Hands the keyboard back after a menu went away while it held it, without closing through
    /// itself, as when its owner stopped drawing it. The keyboard goes to what held it before the
    /// menu opened or, when that went away too, to the nearest thing around it that can hold it.
    /// Answers whether it moved the focus. The window's focus-lost listener asks this first.
    pub fn recover_focus(window: &mut Window, cx: &mut App) -> bool {
        let Some((_, restore)) = cx
            .try_global::<Handed>()
            .and_then(|handed| handed.0.clone())
        else {
            return false;
        };
        cx.set_global(Handed(None));
        let target = restore
            .and_then(|restore| restore.upgrade())
            .filter(|target| target.is_rendered(window))
            .or_else(|| window.focus_lost_restore_target(cx));
        let Some(target) = target else {
            return false;
        };
        window.focus(&target, cx);
        true
    }

    pub fn item(mut self, item: MenuItem) -> Self {
        self.items.push(item);
        self
    }

    pub fn items(mut self, items: impl IntoIterator<Item = MenuItem>) -> Self {
        self.items.extend(items);
        self
    }

    /// Puts `items` before the ones already added, with a separator after them when the menu
    /// held anything.
    pub fn lead(mut self, items: impl IntoIterator<Item = MenuItem>) -> Self {
        let mut led: Vec<MenuItem> = items.into_iter().collect();
        if !led.is_empty() && !self.items.is_empty() {
            led.push(MenuItem::separator("lead-separator"));
        }
        self.items.splice(0..0, led);
        self
    }

    /// Names the menu for screen readers, usually after the button or setting that opens it.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub(crate) fn trigger(mut self, trigger: Trigger) -> Self {
        self.trigger = Some(trigger);
        self
    }

    /// Where the right button that opened a context menu went down. Letting go of it over an
    /// item picks that item, as long as the pointer moved `HOLD_REACH` away first.
    pub(crate) fn pressed_at(mut self, at: Point<Pixels>) -> Self {
        self.pressed = Some(MenuPress {
            button: MouseButton::Right,
            at,
            still_held: None,
        });
        self
    }

    /// Where the left button held on the trigger went down, picking an item on release like
    /// `pressed_at`. A release is ignored once `still_held` says the press has ended.
    pub(crate) fn held_at(
        mut self,
        at: Point<Pixels>,
        still_held: impl Fn(&App) -> bool + 'static,
    ) -> Self {
        self.pressed = Some(MenuPress {
            button: MouseButton::Left,
            at,
            still_held: Some(Rc::new(still_held)),
        });
        self
    }

    /// Grows the panel upward from where the menu is placed instead of downward, for one opened
    /// at a point along the bottom of the window. Only a menu with no trigger takes it, since a
    /// trigger already says which side to open on.
    pub(crate) fn above(mut self) -> Self {
        self.above = true;
        self
    }

    /// Opens the panel to the right of its trigger, `gap` clear of it and level with its top,
    /// rather than under it. The window's edges push it back in where it would not fit. A menu
    /// with no trigger ignores it.
    pub fn beside(mut self, gap: Pixels) -> Self {
        self.beside = Some(gap);
        self
    }

    pub fn on_dismiss(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.dismiss = Some(Rc::new(handler));
        self
    }

    pub(crate) fn on_action(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.action = Some(Rc::new(handler));
        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }

    pub fn scrollbar(mut self, scrollbar: Entity<Scrollbar>) -> Self {
        self.scrollbar = Some(scrollbar);
        self
    }

    pub fn header(mut self, header: impl IntoElement) -> Self {
        let header = header.into_any_element();
        self.header = Some(Box::new(move |_| header));
        self
    }

    /// Draws the header `build` makes from the press that opened the menu, so a button in it
    /// can be picked by letting go of that press over it, the way a row can.
    pub fn header_with_press<E: IntoElement>(
        mut self,
        build: impl FnOnce(Option<MenuPress>) -> E + 'static,
    ) -> Self {
        self.header = Some(Box::new(move |press| build(press).into_any_element()));
        self
    }

    /// Draws `search` as the header. The arrow keys and Enter then walk and pick the rows
    /// that can be clicked, and the field keeps focus for as long as the menu is drawn.
    pub fn search(mut self, search: MenuSearch) -> Self {
        let input = search.input.clone();
        self.header = Some(Box::new(move |_| input.into_any_element()));
        self.search = Some(search);
        self
    }

    /// The searches in this menu and its submenus, for a caller that closes the menu some way
    /// the menu does not see and has to hand their focus back itself.
    pub(crate) fn searches(&self) -> Rc<[MenuSearch]> {
        self.search
            .iter()
            .chain(
                self.items
                    .iter()
                    .filter_map(|item| item.submenu.as_ref()?.menu.search.as_ref()),
            )
            .cloned()
            .collect()
    }

    fn inline(mut self) -> Self {
        self.deferred = false;
        self
    }
}

impl Styled for Menu {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for Menu {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl StatefulInteractiveElement for Menu {}

impl RenderOnce for Menu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut base,
            items,
            name,
            dismiss,
            action,
            priority,
            deferred: should_defer,
            scrollbar,
            header,
            search,
            hover_guard,
            outer,
            trigger,
            pressed,
            above,
            beside,
            back,
            parent,
        } = self;
        let searched = search.as_ref().map(|search| search.hint);
        let nested = hover_guard.is_some();
        let keyed = search.is_none();

        // The menu takes the keyboard as it opens, and a submenu as a key moves into it. A menu
        // with a search hands it to the field instead.
        let steering = Steering::keyed(&mut base, window, cx);
        let (focus, header_focus) = {
            let steering = steering.read(cx);
            (steering.focus.clone(), steering.header.clone())
        };
        let open_rows: Rc<[bool]> = items
            .iter()
            .map(|item| !item.disabled && !item.separator && item.content.is_none())
            .collect();
        let initials: Rc<[Option<char>]> = items
            .iter()
            .zip(open_rows.iter())
            .map(|(item, open)| match open {
                true => item
                    .label
                    .chars()
                    .next()
                    .and_then(|first| first.to_lowercase().next()),
                false => None,
            })
            .collect();
        if let Some(state) = hover_guard.as_ref() {
            *state.focus.borrow_mut() = Some(focus.clone());
        }
        let entering = hover_guard
            .as_ref()
            .is_some_and(|state| state.enter.replace(false));
        let opening = !nested && !steering.read(cx).taken;
        if opening || entering {
            let first = stepped(&open_rows, None, Step::First);
            // a menu the keyboard opened lights its first row, one the pointer opened none
            let by_keys = entering || window.last_input_was_keyboard();
            let before = window
                .focused(cx)
                .filter(|focused| *focused != focus)
                .map(|focused| focused.downgrade());
            steering.update(cx, |steering, _| {
                steering.taken = true;
                if opening {
                    steering.restore = before.clone();
                    steering.by_keys = window.last_input_was_keyboard();
                }
                if by_keys && keyed {
                    steering.lit = first;
                }
            });
            if opening {
                cx.set_global(Handed(Some((steering.entity_id(), before))));
            }
            // A menu with nothing but its header, opened by a key, starts on the header's first
            // button, once the frame that draws the buttons is over.
            let to_header = by_keys && keyed && first.is_none() && header.is_some();
            match (keyed, to_header) {
                (false, _) => {}
                (true, false) => focus.focus_after_frame(window, cx),
                (true, true) => {
                    let (focus, header) = (focus.clone(), header_focus.clone());
                    window.defer(cx, move |window, cx| {
                        if !into_header(&header, &focus, window, cx) {
                            window.focus(&focus, cx);
                        }
                    });
                }
            }
        }
        // A menu a key opened, as the Menu key does with a press made up at the item, has no
        // button down, so a later right click inside it does not pick on release.
        let pressed = pressed.filter(|_| !steering.read(cx).by_keys);
        let header = header.map(|header| header(pressed.clone()));
        let back: Option<Back> = match nested {
            true => back,
            false => {
                let steering = steering.downgrade();
                Some(Rc::new(move |window: &mut Window, cx: &mut App| {
                    hand_back(&steering, window, cx)
                }))
            }
        };

        if let Some(search) = search.as_ref() {
            search.hold(window, cx);
        }
        let mut searches: Vec<MenuSearch> = search.iter().cloned().collect();
        for (place, submenu) in items
            .iter()
            .enumerate()
            .filter_map(|(place, item)| Some((place, item.submenu.as_ref()?)))
        {
            // A submenu that closed with the keyboard inside it, as when the pointer wandered
            // off it, gives the keyboard back to its row.
            let inside = submenu
                .state
                .focus
                .borrow()
                .as_ref()
                .is_some_and(|inner| inner.contains_focused(window, cx));
            if !submenu.state.is_open() && inside {
                submenu.state.focus.borrow_mut().take();
                steering.update(cx, |steering, _| steering.lit = Some(place));
                focus.focus_after_frame(window, cx);
            }
            let Some(inner) = submenu.menu.search.as_ref() else {
                continue;
            };
            match submenu.state.is_open() {
                true => submenu.state.held.set(!inner.query(cx).is_empty()),
                false => inner.release(true, window, cx),
            }
            searches.push(inner.clone());
        }
        let searches: Rc<[MenuSearch]> = searches.into();
        let dismiss = dismiss.map(|dismiss| -> Close {
            let searches = searches.clone();
            let back = back.clone();
            let steering = steering.downgrade();
            Rc::new(move |_, window, cx| {
                release(&searches, window, cx);
                if let Some(back) = back.as_ref() {
                    back(window, cx);
                }
                // An owner that opens a menu of the same id in the same event, as a right click
                // on another row does, draws a new menu, which takes the keyboard as it opens.
                if let Some(steering) = steering.upgrade() {
                    steering.update(cx, |steering, _| steering.closed());
                }
                dismiss(&(), window, cx);
            })
        });
        let lit = steering.read(cx).lit;
        let steered = focus.is_focused(window);
        // What Enter does on each row: its press, handing the keyboard back first unless the row
        // keeps the menu open, and the menu's own action after it.
        let picks: Vec<Option<Pick>> = items
            .iter()
            .map(|item| {
                let press = item.press.clone().filter(|_| !item.disabled)?;
                Some(match item.stays {
                    true => (press, None),
                    false => (releasing(press, &searches, back.clone()), action.clone()),
                })
            })
            .collect();
        let submenus: Rc<[Option<SubmenuState>]> = items
            .iter()
            .map(|item| {
                item.submenu
                    .as_ref()
                    .filter(|_| !item.disabled)
                    .map(|submenu| submenu.state.clone())
            })
            .collect();
        let pickable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.disabled && item.press.is_some())
            .map(|(place, _)| place)
            .collect();
        let renewed = search.as_ref().is_some_and(|search| search.renewed(cx));
        if let Some(scrollbar) = scrollbar.as_ref().filter(|_| renewed) {
            scrollbar.read(cx).scroll().scroll_to_item(0);
        }
        let cursor = search
            .as_ref()
            .and_then(|search| search.place(pickable.len()))
            .map(|place| pickable[place]);
        let picked = cursor.and_then(|place| items[place].press.clone());
        // The field keeps the keyboard while the arrows light a row, and names that row to a
        // screen reader as the one it has reached. Only the arrows do: a screen reader then
        // treats the row as focused, which on Linux silences the field's caret, so the first
        // match typing lights is left unnamed and typing stays audible.
        let field = search
            .as_ref()
            .filter(|search| search.arrowed())
            .map(|search| search.input.read(cx).focus_handle(cx));
        let picked_stays = cursor.is_some_and(|place| items[place].stays);

        if let (Some(scrollbar), Some(guard)) = (scrollbar.as_ref(), hover_guard.clone()) {
            let outer = outer.clone();
            scrollbar.update(cx, |scrollbar, _| {
                scrollbar.set_hover_guard(move |hovered, window, cx| {
                    guard.reach(&outer, Near::Bar, hovered, window, cx)
                });
            });
        }

        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let panel = Trigger::default();
        let inner_outer: Vec<SubmenuState> =
            outer.iter().cloned().chain(hover_guard.clone()).collect();
        let dismiss_guards = submenu_states(&items);
        let bounds_guards: Vec<_> = items
            .iter()
            .filter_map(|item| item.submenu.as_ref().map(|submenu| submenu.state.clone()))
            .collect();
        let viewport_width = window.viewport_size().width;
        let tucked = crate::metrics::tucked(theme.radius, window);

        let keys = search.map(|search| Keys {
            search,
            rows: pickable.into(),
            picked,
            stays: picked_stays,
            action: action.clone().filter(|_| !picked_stays),
            searches: searches.clone(),
            back: back.clone(),
            scrollbar: scrollbar.clone(),
        });
        let steer = Steer {
            steering: steering.clone(),
            open: open_rows,
            initials,
            picks: picks.iter().cloned().collect(),
            submenus,
            parent: parent.clone(),
            dismiss: dismiss.clone().filter(|_| !nested),
            keyed,
            header: header.is_some() && keyed,
            scrollbar: scrollbar.clone(),
        };
        let row_searches = searches.clone();
        // Separators and custom content are not choices, so a screen reader counts only the
        // items around them when it says how far down the menu it is.
        let mut choices = 0;
        let positions: Vec<Option<usize>> = items
            .iter()
            .map(|item| match item.separator || item.content.is_some() {
                true => None,
                false => {
                    choices += 1;
                    Some(choices)
                }
            })
            .collect();
        let (row_window, row_cx) = (&mut *window, &mut *cx);
        let row_press = pressed.clone();
        let row_parent = parent;
        let rows_steering = steering.clone();
        let rows = items.into_iter().enumerate().map(move |(place, item)| {
            let row_steering = rows_steering.clone();
            let hover_steering = rows_steering.clone();
            let hover_parent = row_parent.clone();
            let MenuItem {
                id,
                label,
                detail,
                selected,
                highlighted,
                checked,
                disabled,
                separator,
                content,
                face,
                icon,
                leading,
                trailing,
                artwork,
                description,
                tooltip,
                press,
                submenu,
                stays,
            } = item;

            if let Some(content) = content {
                return div()
                    .id(id)
                    .flex()
                    .w_full()
                    .min_w_0()
                    .flex_col()
                    .px_3()
                    .py_1()
                    .child(content)
                    .into_any_element();
            }

            if separator {
                return Separator::horizontal().mx_2().my_1().into_any_element();
            }
            let action = action.clone();
            let press_action = action.clone().filter(|_| !stays);
            let press = press.map(|press| match stays {
                true => press,
                false => releasing(press, &row_searches, back.clone()),
            });
            // A disabled row keeps its "›" and reads as collapsed, but nothing opens its submenu:
            // not the pointer, not a screen reader, and a panel left open is not drawn.
            let shows_submenu = submenu.is_some();
            let submenu = submenu.filter(|_| !disabled);
            let submenu_state = submenu.as_ref().map(|submenu| submenu.state.clone());
            let spoken_submenu = submenu_state.clone();
            let expanded = match shows_submenu {
                true => Some(
                    submenu
                        .as_ref()
                        .is_some_and(|submenu| submenu.state.is_open()),
                ),
                false => None,
            };
            let has_artwork = artwork.is_some();
            let leading = leading.filter(|_| !has_artwork && icon.is_none());
            let detailed = detail.is_some();
            let pressable = press.is_some() && !disabled;
            let pressed = row_press.clone().filter(|_| !disabled);
            let row_id = id.clone();
            // The row keeps its hover fill for a short fade after the pointer leaves. It feeds the
            // glow itself, since a row with a submenu already listens for hover.
            let glow = Glow::keyed(&row_id, row_window, row_cx);
            let marked = selected || highlighted || cursor == Some(place);
            // The keys and the pointer share one highlight, drawn the way the pointer lights a
            // row, so a row the keys reach looks like one the pointer rests on.
            let lit_here = lit == Some(place);
            let named_by = field.clone().filter(|_| cursor == Some(place));
            let fill = match disabled {
                true => None,
                false => {
                    let level = glow.update(row_cx, |glow, cx| {
                        glow.hover(lit_here);
                        glow.level(false, row_window, cx)
                    });
                    let rest = marked.then_some(theme.secondary_active);
                    glow_fill(rest, theme.secondary_hover, level)
                }
            };

            let row = div()
                .id(id)
                .relative()
                .flex()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                // The gap is part of the row's own width, so a menu widens rather than letting
                // a trailing mark crowd the label.
                .gap_3()
                .px_3()
                .when_else(detailed, |this| this.py_2(), |this| this.py_1())
                .rounded(tucked)
                .role(gpui::accesskit::Role::MenuItem)
                .aria_label(label.clone())
                .aria_disabled(disabled)
                .when_some(positions[place], |this, position| {
                    this.set_index(position - 1)
                })
                .when(selected, |this| this.aria_selected(true))
                .when(checked, |this| {
                    this.aria_toggled(gpui::accesskit::Toggled::True)
                })
                .when_some(expanded, |this, open| this.aria_expanded(open))
                // the row the keys reached is the one a screen reader reports focused
                .when(lit_here && steered, |this| this.aria_active_descendant())
                .when_some(named_by, |this, field| {
                    this.aria_active_descendant_of(&field)
                })
                // UI Automation offers an item with a submenu only its expand and collapse. Both
                // leave the keyboard on the row, so a collapse never drops it to the window.
                .when_some(spoken_submenu, |this, state| {
                    let (action, open) = match state.is_open() {
                        true => (gpui::accesskit::Action::Collapse, false),
                        false => (gpui::accesskit::Action::Expand, true),
                    };
                    let spoken = row_steering.clone();
                    this.on_a11y_action(action, move |_, window, cx| {
                        state.set_open(open, cx);
                        let focus = spoken.update(cx, |steering, cx| {
                            steering.lit = Some(place);
                            cx.notify();
                            steering.focus.clone()
                        });
                        if !open {
                            window.focus(&focus, cx);
                        }
                    })
                })
                .when_else(
                    disabled,
                    |this| this.text_color(theme.muted_foreground).cursor_default(),
                    |this| this.cursor_pointer(),
                )
                .when(marked, |this| this.bg(theme.secondary_active))
                .when_some(fill, |this, fill| this.bg(fill))
                // the label column fills the row, so a detail wraps at the menu's width rather
                // than at the label's
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .when_some(artwork, |this, artwork| {
                            this.child(Artwork::new(artwork).size(px(20.)).flex_none())
                        })
                        .when_some(leading, |this, leading| {
                            this.child(div().flex_none().child(leading))
                        })
                        .when_some(icon.filter(|_| !has_artwork), |this, icon| {
                            this.child(
                                svg()
                                    .path(icons::path(icon))
                                    .size(px(14.))
                                    .flex_none()
                                    .text_color(if disabled {
                                        theme.muted_foreground
                                    } else {
                                        theme.popover_foreground
                                    }),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    div()
                                        .truncate()
                                        .tails()
                                        .when_some(face, |this, family| {
                                            this.font(gpui::font(family))
                                        })
                                        .child(
                                            ClippedText::new("label", label)
                                                .quiet(tooltip.is_some()),
                                        ),
                                )
                                .when_some(detail, |this, detail| this.child(detail)),
                        ),
                )
                .when_some(trailing, |this, trailing| {
                    this.child(div().flex_none().child(trailing))
                })
                .when(selected || checked, |this| {
                    this.child(div().flex_none().child("✓"))
                })
                .when(shows_submenu, |this| {
                    this.child(div().flex_none().child("›"))
                })
                // A key press under a resting pointer does not count as the pointer leaving, so a
                // submenu the pointer opened stays open while the arrows move.
                .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
                .on_hover(move |hovered, window, cx| {
                    if let Some(state) = submenu_state.as_ref() {
                        state.near(Near::Item, *hovered, window.window_handle(), cx);
                    }
                    if disabled || (*hovered && window.last_input_was_keyboard()) {
                        return;
                    }
                    let open = submenu_state.as_ref().is_some_and(SubmenuState::is_open);
                    hover_steering.update(cx, |steering, cx| {
                        let lit = match *hovered {
                            true => Some(place),
                            false if steering.lit == Some(place) && !open => None,
                            false => steering.lit,
                        };
                        if steering.lit != lit {
                            steering.lit = lit;
                            cx.notify();
                        }
                    });
                    // The pointer moving onto a submenu's rows takes the keyboard there from the
                    // menu it opened from, so the arrows then walk the rows under the pointer.
                    let Some(parent) = hover_parent.as_ref().filter(|_| *hovered && keyed) else {
                        return;
                    };
                    let from_parent = parent
                        .steering
                        .upgrade()
                        .is_some_and(|parent| parent.read(cx).focus.is_focused(window));
                    if from_parent {
                        let own = hover_steering.read(cx).focus.clone();
                        window.focus(&own, cx);
                    }
                })
                .when_some(
                    tooltip
                        .as_ref()
                        .map(|key| i18n::lookup(key, None))
                        .or(description),
                    |this, description| this.aria_description(description),
                )
                .when_some(tooltip, |this, key| this.tip(key, Perch::Follow))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .when_some(press, |this, press| {
                    let released = press.clone();
                    let release_action = press_action.clone();
                    this.on_click(move |event, window, cx| {
                        press(event, window, cx);
                        if let Some(action) = press_action.as_ref() {
                            action(event, window, cx);
                        }
                    })
                    .when_some(pressed.clone(), |this, press| {
                        this.on_mouse_up(press.button(), move |event, window, cx| {
                            let Some(click) = press.release(event, cx) else {
                                return;
                            };
                            released(&click, window, cx);
                            if let Some(action) = release_action.as_ref() {
                                action(&click, window, cx);
                            }
                        })
                    })
                })
                .when_some(submenu, |this, mut submenu| {
                    if submenu.menu.action.is_none() {
                        submenu.menu.action = action.clone();
                    }
                    if submenu.menu.back.is_none() {
                        submenu.menu.back = back.clone();
                    }
                    submenu.menu.parent = Some(Parent {
                        steering: row_steering.downgrade(),
                        row: place,
                        state: submenu.state.clone(),
                    });
                    if submenu.menu.pressed.is_none() {
                        submenu.menu.pressed = pressed;
                    }
                    submenu.menu.priority = submenu.menu.priority.max(priority + 1);
                    submenu.menu.outer = inner_outer.clone();
                    let gap_outer = inner_outer.clone();
                    let gap_state = submenu.state.clone();
                    let reach_state = submenu.state.clone();
                    match submenu.state.is_open() {
                        false => this,
                        true => this.child({
                            let flip_left = submenu.state.flipped(viewport_width);
                            let panel = div()
                                .absolute()
                                .top(SUBMENU_TOP)
                                .w(px(0.))
                                .when(flip_left, |this| this.right_full())
                                .when(!flip_left, |this| this.left_full())
                                .on_children_prepainted(move |bounds, window, cx| {
                                    if let Some(bounds) =
                                        bounds.into_iter().reduce(|one, other| one.union(&other))
                                    {
                                        reach_state.measure_reach(bounds, window, cx);
                                    }
                                })
                                .child(
                                    anchored()
                                        .anchor(match flip_left {
                                            true => Anchor::TopRight,
                                            false => Anchor::TopLeft,
                                        })
                                        .snap_to_window_with_margin(WINDOW_MARGIN)
                                        .child(
                                            div()
                                                .id("submenu-safe-area")
                                                .occlude()
                                                .hover_listener_mode(
                                                    HoverListenerMode::InputModalityIndependent,
                                                )
                                                .pt_3()
                                                .pb_3()
                                                .when(flip_left, |this| this.pl_3().pr_1())
                                                .when(!flip_left, |this| this.pl_1().pr_3())
                                                .on_hover(move |hovered, window, cx| {
                                                    gap_state.reach(
                                                        &gap_outer,
                                                        Near::Gap,
                                                        *hovered,
                                                        window.window_handle(),
                                                        cx,
                                                    )
                                                })
                                                .child(submenu.menu.inline().relative()),
                                        ),
                                );
                            deferred(panel).with_priority(priority + 1)
                        }),
                    }
                });
            // A row that can be picked shrinks under the pointer the way a button does.
            match pressable {
                true => row
                    .pressing(&row_id, PRESS_SCALE, row_window, row_cx)
                    .into_any_element(),
                false => row.into_any_element(),
            }
        });
        let rows: Vec<AnyElement> = rows.collect();

        let content = match scrollbar.as_ref() {
            Some(scrollbar) => {
                scrollbar.read(cx).sync();
                let gliding = scrollbar.clone();

                div()
                    .middle_scroll(scrollbar)
                    .id("menu-scroll-content")
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(scrollbar.read(cx).scroll())
                    .on_scroll(move |event: &ScrollEvent, window, cx| {
                        if event.delta.precise() {
                            return;
                        }
                        gliding.update(cx, |bar, _| bar.nudge(window));
                    })
                    .children(rows)
                    .into_any_element()
            }
            None => div()
                .flex()
                .flex_col()
                .on_children_prepainted({
                    let panel = panel.clone();
                    move |bounds, _, _| panel.observe(bounds)
                })
                .gap(px(2.))
                .children(rows)
                .into_any_element(),
        };
        let scrolls = scrollbar.is_some();
        let body = match scrollbar {
            Some(scrollbar) => div()
                .relative()
                .flex()
                .flex_1()
                .w_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .on_children_prepainted({
                    let panel = panel.clone();
                    move |bounds, _, _| panel.observe(bounds)
                })
                .child(content)
                .child(scrollbar)
                .into_any_element(),
            None => content,
        };
        // The items alone are the menu a screen reader counts. A header above them, such as a
        // search field or a row of buttons, stands beside this node rather than inside it, so
        // it reads none of the menu's count.
        let body = div()
            .id("menu-items")
            .role(gpui::accesskit::Role::Menu)
            // the menu holds the keyboard here, and the row the keys reached claims it for a
            // screen reader
            .track_focus(&focus)
            // a menu of custom content alone has no items to count, and a size of 0 would
            // reach whatever that content holds
            .when(choices > 0, |this| this.set_size(choices))
            .when_some(name, |this, name| this.aria_label(name))
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .when(scrolls, |this| this.flex_1().min_h_0())
            .child(body);
        let body = match header {
            Some(header) => div()
                .flex()
                .flex_col()
                .flex_1()
                .w_full()
                .min_w_0()
                .min_h_0()
                .gap_1()
                .on_children_prepainted({
                    let panel = panel.clone();
                    move |bounds, _, _| panel.observe(bounds)
                })
                .child(
                    div()
                        .id("menu-header")
                        .w_full()
                        .track_focus(&header_focus)
                        .when(keyed, |this| this.key_context(MENU_HEADER_CONTEXT))
                        // A search field above the items stands in a search of its own, beside
                        // the menu rather than in it.
                        .when_some(searched, |this, hint| {
                            this.role(gpui::accesskit::Role::Search)
                                .aria_label(i18n::lookup(hint, None))
                        })
                        .child(header),
                )
                .child(body)
                .into_any_element(),
            None => body.into_any_element(),
        };
        let shielded = should_defer && !nested;
        let chrome = snapped(theme.metrics.title_bar, window);
        let mut overrides = overrides;
        let width = overrides.size.width.take();
        let floor = overrides.min_size.width.take();
        let ceiling = overrides.max_size.height.take();
        // A panel that scrolls never runs past the window. Under a trigger it may grow as far
        // as the roomier side allows, since the anchor moves it above when it fits there better.
        let room = trigger
            .as_ref()
            .and_then(Trigger::bounds)
            .filter(|_| scrolls && beside.is_none())
            .map(|bounds| {
                let below = window.viewport_size().height - bounds.bottom() - WINDOW_MARGIN;
                let above = bounds.top() - WINDOW_MARGIN;
                below.max(above) - TRIGGER_GAP
            });
        let ceiling = match (ceiling, room) {
            (
                Some(Length::Definite(DefiniteLength::Absolute(AbsoluteLength::Pixels(fixed)))),
                Some(room),
            ) => Some(fixed.min(room).into()),
            (None, Some(room)) => Some(room.into()),
            (ceiling, _) => ceiling,
        };
        let right = overrides.inset.left.is_none() && overrides.inset.right.is_some();
        let corner = match (right, above && trigger.is_none()) {
            (true, false) => Anchor::TopRight,
            (false, false) => Anchor::TopLeft,
            (true, true) => Anchor::BottomRight,
            (false, true) => Anchor::BottomLeft,
        };
        let perch =
            trigger
                .as_ref()
                .and_then(|trigger| trigger.bounds())
                .map(|bounds| match beside {
                    Some(gap) => (point(bounds.right() + gap, bounds.top()), None),
                    None => {
                        let x = match right {
                            true => bounds.right(),
                            false => bounds.left(),
                        };
                        let position = point(x, bounds.top() - TRIGGER_GAP);
                        let offset =
                            point(Pixels::ZERO, bounds.size.height + TRIGGER_GAP + TRIGGER_GAP);
                        (position, Some(offset))
                    }
                });
        let frosting = blurring(cx);
        let fill = popover_fill(cx);
        let panel_looks = div()
            .on_children_prepainted({
                let guard = hover_guard.clone();
                move |bounds, _, _| {
                    let Some(bounds) = bounds.into_iter().reduce(|one, other| one.union(&other))
                    else {
                        return;
                    };
                    if let Some(guard) = guard.as_ref() {
                        guard.measure_panel(bounds);
                    }
                    for guard in &bounds_guards {
                        guard.measure_menu(bounds);
                    }
                }
            })
            .id("menu-panel")
            .flex()
            .flex_col()
            // the menu sets its own type size and leading, since one opened from a large search
            // field or a page header would otherwise take that text and draw bigger or shorter
            // rows than everywhere else
            .text_size(theme.text(crate::Text::Body))
            .line_height(phi())
            .p_1()
            .rounded(theme.radius)
            .border_1()
            .gap_1()
            .border_color(theme.border)
            .bg(fill)
            .shadow_md()
            .text_color(theme.popover_foreground)
            .key_context(MENU_CONTEXT)
            .when_some(keys, |this, keys| keys.bind(this))
            .map(|this| steer.bind(this))
            .when_some(width, |this, width| this.w(width))
            .when_some(floor, |this, floor| this.min_w(floor))
            .when_some(ceiling, |this, ceiling| this.max_h(ceiling))
            .when_some(hover_guard, |this, guard| {
                this.hover_listener_mode(HoverListenerMode::InputModalityIndependent)
                    .on_hover(move |hovered, window, cx| {
                        guard.reach(&outer, Near::Panel, *hovered, window.window_handle(), cx)
                    })
            })
            .occlude()
            // A press on the panel leaves the keyboard in the field it was in, so a context menu
            // opened from a row in a field's dropdown does not put the dropdown away.
            .capture_any_mouse_down(|_, window, cx| crate::input::keep_focus(window, cx))
            .child(body);
        if let Some(dismiss) = dismiss.clone().filter(|_| shielded) {
            let key = ElementId::NamedChild(
                Arc::new(
                    base.interactivity()
                        .element_id
                        .clone()
                        .unwrap_or_else(|| ElementId::Name("menu".into())),
                ),
                "escape".into(),
            );
            let drawn = window.use_keyed_state(key, cx, |_, _| Drawn);
            arm(dismiss, drawn.downgrade(), cx);
        }

        let rising = panel_looks.rising("menu-rise");
        // The renderer drops a backdrop while a paint filter is open and the entrance is one,
        // so the panel cannot carry its own frost on the way in: it would arrive only once the
        // rise was over, which reads as a blink. The frost is a sibling underneath instead,
        // sized to the panel and fading in on the same curve.
        // A context menu opened somewhere else is another showing of the same element, so the
        // one before it still fades out where it stood. A menu held open from its trigger stays
        // the same showing once the button comes up, so it does not rise a second time.
        let turn = pressed
            .filter(|press| press.button == MouseButton::Right)
            .map_or(0, |MenuPress { at, .. }| {
                u64::from(f32::from(at.x).to_bits()) << 32 | u64::from(f32::from(at.y).to_bits())
            });
        let frosted = Linger::new(
            "menu-linger",
            div()
                .relative()
                .when(frosting, |this| {
                    this.frost_under(theme.radius, "menu-frost")
                })
                .child(rising),
        )
        .turn(turn);
        let surface = match should_defer {
            true => {
                let anchored = anchored().anchor(corner);
                match perch {
                    Some((position, Some(offset))) => anchored.position(position).offset(offset),
                    // A panel beside its trigger has no other side to switch to, so the window
                    // pushes it back in instead.
                    Some((position, None)) => anchored
                        .position(position)
                        .snap_to_window_with_margin(WINDOW_MARGIN),
                    None => anchored.snap_to_window_with_margin(WINDOW_MARGIN),
                }
                .child(frosted)
                .into_any_element()
            }
            false => frosted.into_any_element(),
        };

        // Where a press leaves the menu open: on the panel or just around it, on an open
        // submenu, or on the trigger above the shield. A right press there is not sent on to the
        // page either, so it never opens another menu while this one stays.
        let blocked: Rc<dyn Fn(Point<Pixels>) -> bool> = Rc::new(move |position| {
            let reachable = !shielded || position.y < chrome;
            panel.contains(position, PANEL_SLACK)
                || dismiss_guards.iter().any(|guard| guard.contains(position))
                || reachable
                    && trigger
                        .as_ref()
                        .is_some_and(|trigger| trigger.contains(position, Pixels::ZERO))
        });
        let dismissable = dismiss.is_some();
        let kept = blocked.clone();
        let mut menu = base
            .absolute()
            .flex()
            .flex_col()
            .when_some(dismiss, |this, dismiss| {
                this.on_mouse_down_out(move |event, window, cx| {
                    if blocked(event.position) {
                        return;
                    }
                    dismiss(&(), window, cx);
                })
            })
            .when(shielded, |this| {
                let viewport = window.viewport_size();
                this.child(
                    anchored().position(point(Pixels::ZERO, chrome)).child(
                        // A right click on the page closes the menu and opens the one under it.
                        // One that leaves the menu open goes no further.
                        Shield::new("menu-shield")
                            .right_press_through()
                            .on_mouse_down(MouseButton::Right, move |event, _, cx| {
                                if !dismissable || kept(event.position) {
                                    cx.stop_propagation();
                                }
                            })
                            .w(viewport.width)
                            .h(viewport.height - chrome),
                    ),
                )
            })
            .child(surface);

        menu.style().refine(&overrides);

        if should_defer {
            deferred(menu).with_priority(priority).into_any_element()
        } else {
            menu.into_any_element()
        }
    }
}

fn arm(close: Close, drawn: WeakEntity<Drawn>, cx: &mut App) {
    if cx.try_global::<Escape>().is_none() {
        let armed: Armed = Rc::default();
        let watched = armed.clone();
        cx.observe_keystrokes(move |event, window, cx| {
            if event.keystroke.key != ESCAPE_KEY {
                return;
            }
            // a menu that answered the Escape itself already closed what it should
            if cx.try_global::<Escaped>().is_some_and(|escaped| escaped.0) {
                cx.set_global(Escaped(false));
                return;
            }
            let Some((close, drawn)) = watched.borrow_mut().take() else {
                return;
            };
            if drawn.upgrade().is_some() {
                close(&(), window, cx);
            }
        })
        .detach();

        cx.set_global(Escape(armed));
    }

    let armed = cx.global::<Escape>().0.clone();
    *armed.borrow_mut() = Some((close, drawn));
}

/// Tells the Escape watch that a menu took this Escape. The mark lasts only while the key is
/// dispatched, so an Escape that came some other way never leaves it standing.
fn escaped(window: &mut Window, cx: &mut App) {
    cx.set_global(Escaped(true));
    window.defer(cx, |_, cx| cx.set_global(Escaped(false)));
}

/// The one letter or digit `typed` holds, for a menu's type-ahead.
fn single_letter(typed: &str) -> Option<char> {
    let mut chars = typed.chars();
    let letter = chars.next().filter(|letter| letter.is_alphanumeric())?;
    chars.next().is_none().then_some(letter)
}

/// Picks the side a submenu of `width` opens on: the right when it fits, else the left when
/// that fits, else whichever side has more room and lets it overlap the menu.
fn flips(menu: Bounds<Pixels>, width: Pixels, viewport_width: Pixels) -> bool {
    let right = viewport_width - menu.right() - WINDOW_MARGIN;
    let left = menu.left() - WINDOW_MARGIN;
    match (right >= width, left >= width) {
        (true, _) => false,
        (false, true) => true,
        (false, false) => left > right,
    }
}

/// The states of every submenu reachable from `items`, nested ones included, so a click in any
/// of their panels does not count as a click outside the menu.
fn submenu_states(items: &[MenuItem]) -> Vec<SubmenuState> {
    items
        .iter()
        .filter_map(|item| item.submenu.as_ref())
        .flat_map(|submenu| {
            std::iter::once(submenu.state.clone()).chain(submenu_states(&submenu.menu.items))
        })
        .collect()
}

fn grown(bounds: Bounds<Pixels>, x: Pixels, y: Pixels) -> Bounds<Pixels> {
    Bounds {
        origin: Point {
            x: bounds.origin.x - x,
            y: bounds.origin.y - y,
        },
        size: Size {
            width: bounds.size.width + x * 2.,
            height: bounds.size.height + y * 2.,
        },
    }
}

/// Moves the keyboard onto the first button inside `header`, answering whether there was one.
/// Without one it leaves the keyboard on `items`.
fn into_header(
    header: &FocusHandle,
    items: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    window.focus(header, cx);
    window.focus_next(cx);
    if header.contains_focused(window, cx) && !header.is_focused(window) {
        return true;
    }
    window.focus(items, cx);
    false
}

/// Hands focus back from every search in `searches`, before the menu holding them goes away.
pub(crate) fn release(searches: &[MenuSearch], window: &mut Window, cx: &mut App) {
    for search in searches {
        search.release(false, window, cx);
    }
}

/// Wraps an item's press so the menu's searches give focus back first. A press that opens a
/// dialog then keeps the focus the dialog takes.
fn releasing(press: Action, searches: &Rc<[MenuSearch]>, back: Option<Back>) -> Action {
    let searches = searches.clone();
    Rc::new(move |event, window, cx| {
        release(&searches, window, cx);
        if let Some(back) = back.as_ref() {
            back(window, cx);
        }
        press(event, window, cx);
    })
}

/// Gives the keyboard back to what held it before the menu `steering` steers took it, when the
/// keyboard is still in the menu. Focus the user already moved elsewhere stays there.
fn hand_back(steering: &WeakEntity<Steering>, window: &mut Window, cx: &mut App) {
    let Some(steering) = steering.upgrade() else {
        return;
    };
    let (holds, restore) = {
        let steering = steering.read(cx);
        (steering.holds(window, cx), steering.restore.clone())
    };
    if !holds {
        return;
    }
    match restore.and_then(|restore| restore.upgrade()) {
        Some(target) => window.focus(&target, cx),
        None => FocusFallback::release(window, cx),
    }
}

/// Moves a search's cursor `by` rows through `rows` and scrolls the row it lands on into view.
/// The field is notified rather than the window refreshed, so a cached view holding the menu
/// draws again too.
fn step(
    search: &MenuSearch,
    rows: &[usize],
    by: isize,
    scrollbar: &Option<Entity<Scrollbar>>,
    cx: &mut App,
) {
    search.walk(rows.len(), by);
    let Some(place) = search.cursor.get() else {
        return;
    };
    if let Some(scrollbar) = scrollbar {
        scrollbar.read(cx).scroll().scroll_to_item(rows[place]);
    }
    search.input.update(cx, |_, cx| cx.notify());
}

/// The row a key moves the highlight to among `open`, where `true` marks a row the highlight
/// may land on. The arrows wrap round at either end and start from either end while nothing is
/// lit, and a menu with no such row has nowhere to go.
fn stepped(open: &[bool], from: Option<usize>, step: Step) -> Option<usize> {
    let count = open.len();
    let first = open.iter().position(|open| *open)?;
    let last = open.iter().rposition(|open| *open)?;
    let from = from.filter(|from| *from < count);
    match (step, from) {
        (Step::First, _) | (Step::Next, None) => Some(first),
        (Step::Last, _) | (Step::Previous, None) => Some(last),
        (Step::Next, Some(at)) => (1..=count)
            .map(|by| (at + by) % count)
            .find(|row| open[*row]),
        (Step::Previous, Some(at)) => (1..=count)
            .map(|by| (at + count - by) % count)
            .find(|row| open[*row]),
    }
}

/// The next row after `from` whose label starts with `typed`, wrapping round, for a letter typed
/// in a menu. `initials` holds the lowercased first letter of each row the highlight may land
/// on, `None` for every other row.
fn typed_to(initials: &[Option<char>], from: Option<usize>, typed: char) -> Option<usize> {
    let count = initials.len();
    let typed = typed.to_lowercase().next()?;
    let start = from.filter(|from| *from < count).map_or(0, |from| from + 1);
    (0..count)
        .map(|by| (start + by) % count)
        .find(|row| initials[*row] == Some(typed))
}

/// Whether a menu is open and waiting for escape to close it, so a dialog under it leaves that
/// escape to the menu.
pub(crate) fn menu_open(cx: &App) -> bool {
    cx.try_global::<Escape>().is_some_and(|escape| {
        escape
            .0
            .borrow()
            .as_ref()
            .is_some_and(|(_, drawn)| drawn.upgrade().is_some())
    })
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBinding, TestAppContext, VisualTestContext};

    use super::*;
    use crate::Theme;

    #[test]
    fn the_arrows_skip_rows_they_cannot_land_on_and_wrap() {
        // a separator and a disabled row sit between the two rows the keys can reach
        let open = [true, false, false, true];
        assert_eq!(stepped(&open, None, Step::Next), Some(0));
        assert_eq!(stepped(&open, None, Step::Previous), Some(3));
        assert_eq!(stepped(&open, Some(0), Step::Next), Some(3));
        assert_eq!(stepped(&open, Some(3), Step::Next), Some(0));
        assert_eq!(stepped(&open, Some(0), Step::Previous), Some(3));
        assert_eq!(stepped(&open, Some(3), Step::First), Some(0));
        assert_eq!(stepped(&open, Some(0), Step::Last), Some(3));
        // a highlight left past the end by a shorter menu starts over
        assert_eq!(stepped(&open, Some(9), Step::Next), Some(0));
        // a menu of nothing the keys can reach has nowhere to go
        assert_eq!(stepped(&[false, false], None, Step::Next), None);
        assert_eq!(stepped(&[], None, Step::Last), None);
    }

    #[test]
    fn a_letter_moves_to_the_next_row_it_starts() {
        let initials = [Some('p'), None, Some('a'), Some('p'), Some('q')];
        assert_eq!(typed_to(&initials, None, 'p'), Some(0));
        assert_eq!(typed_to(&initials, Some(0), 'p'), Some(3));
        // it wraps round to the first again
        assert_eq!(typed_to(&initials, Some(3), 'P'), Some(0));
        assert_eq!(typed_to(&initials, Some(0), 'a'), Some(2));
        assert_eq!(typed_to(&initials, Some(0), 'z'), None);
        assert_eq!(single_letter("a"), Some('a'));
        assert_eq!(single_letter("ab"), None);
        assert_eq!(single_letter(" "), None);
    }

    /// Binds the keys an open menu answers, and the page's own Down, as the app does.
    fn bind_menu_keys(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            cx.bind_keys([
                KeyBinding::new("down", SelectNext, Some("Page")),
                KeyBinding::new("menu", ShowContextMenu, None),
                KeyBinding::new("shift-f10", ShowContextMenu, None),
                KeyBinding::new("down", SelectNext, Some(MENU_CONTEXT)),
                KeyBinding::new("up", SelectPrevious, Some(MENU_CONTEXT)),
                KeyBinding::new("home", SelectFirst, Some(MENU_CONTEXT)),
                KeyBinding::new("end", SelectLast, Some(MENU_CONTEXT)),
                KeyBinding::new("right", SelectRight, Some(MENU_CONTEXT)),
                KeyBinding::new("left", SelectLeft, Some(MENU_CONTEXT)),
                KeyBinding::new("enter", Submit, Some(MENU_CONTEXT)),
                KeyBinding::new("escape", Dismiss, Some(MENU_CONTEXT)),
                KeyBinding::new("tab", NextField, Some(MENU_CONTEXT)),
                KeyBinding::new("down", SelectNext, Some(MENU_HEADER_CONTEXT)),
                KeyBinding::new("up", SelectPrevious, Some(MENU_HEADER_CONTEXT)),
                KeyBinding::new(
                    "left",
                    crate::input::Left,
                    Some(crate::input::INPUT_CONTEXT),
                ),
                KeyBinding::new("right", SelectRight, Some(MENU_HEADER_CONTEXT)),
                KeyBinding::new("left", SelectLeft, Some(MENU_HEADER_CONTEXT)),
                // a focused button takes Enter for itself, as in the app
                KeyBinding::new(
                    "enter",
                    gpui::NoAction,
                    Some(crate::button::PRESSABLE_CONTEXT),
                ),
            ])
        });
    }

    /// A page with a focusable row that opens a menu of "Play", a disabled "Gone" and "More",
    /// whose submenu holds "Inner". It counts the Downs that reach the page and the rows picked.
    struct Keyed {
        row: FocusHandle,
        open: bool,
        by_keys: bool,
        downs: usize,
        picked: Vec<&'static str>,
        dismissed: usize,
        state: SubmenuState,
        header: bool,
        one: FocusHandle,
        two: FocusHandle,
        opened: usize,
        /// Whether the menu has rows under its header, or is drawn all in its header.
        rows: bool,
        /// Whether a second submenu row, "Also", follows "More".
        siblings: bool,
        also: SubmenuState,
        /// Whether the page opens its menu as for a pointer even when a key asked, as an owner
        /// that hands the menu a made-up press does.
        as_pointer: bool,
        /// The search the submenu under "More" starts with, if it has one.
        search: Option<MenuSearch>,
    }

    impl Keyed {
        fn new(cx: &mut Context<Self>) -> Self {
            Self {
                one: cx.focus_handle().tab_stop(true),
                two: cx.focus_handle().tab_stop(true),
                row: cx.focus_handle(),
                opened: 0,
                rows: true,
                siblings: false,
                also: SubmenuState::default(),
                as_pointer: false,
                search: None,
                open: false,
                by_keys: false,
                downs: 0,
                picked: Vec::new(),
                dismissed: 0,
                state: SubmenuState::default(),
                header: false,
            }
        }
    }

    impl Render for Keyed {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let menu = Menu::new("keyed-menu")
                .when(self.header, |menu| {
                    menu.header(
                        div()
                            .flex()
                            .child(
                                crate::Button::new("head-one")
                                    .label("One")
                                    .reachable()
                                    .focus(&self.one)
                                    .on_click(pick("one", cx)),
                            )
                            .child(
                                crate::Button::new("head-two")
                                    .label("Two")
                                    .reachable()
                                    .focus(&self.two)
                                    .on_click(pick("two", cx)),
                            ),
                    )
                })
                .when(self.rows, |menu| {
                    menu.item(MenuItem::new("play", "Play").on_click(pick("play", cx)))
                        .item(
                            MenuItem::new("gone", "Gone")
                                .disabled()
                                .on_click(pick("gone", cx)),
                        )
                        .item(
                            MenuItem::new("more", "More").submenu(
                                Menu::new("inner")
                                    .when_some(self.search.clone(), Menu::search)
                                    .item(
                                        MenuItem::new("inner-item", "Inner")
                                            .on_click(pick("inner", cx)),
                                    ),
                                self.state.clone(),
                            ),
                        )
                })
                .when(self.siblings, |menu| {
                    menu.item(MenuItem::new("also", "Also").submenu(
                        Menu::new("also-inner").item(
                            MenuItem::new("also-item", "Also inner").on_click(pick("also", cx)),
                        ),
                        self.also.clone(),
                    ))
                });
            let at = point(px(40.), px(40.));
            div()
                .size_full()
                .key_context("Page")
                .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                    this.downs += 1;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("keyed-row")
                        .track_focus(&self.row)
                        .mt(px(200.))
                        .size_10()
                        .on_action(cx.listener(|this, _: &ShowContextMenu, _, cx| {
                            this.open = true;
                            this.by_keys = true;
                            cx.notify();
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                                this.open = true;
                                this.by_keys = false;
                                this.opened += 1;
                                cx.notify();
                            }),
                        ),
                )
                .when(self.open, |this| {
                    let popup = crate::Popup::new(at, menu);
                    this.child(
                        match self.by_keys && !self.as_pointer {
                            true => popup.by_keys(),
                            false => popup,
                        }
                        .on_close(cx.listener(|this, _, _, cx| {
                            this.open = false;
                            this.dismissed += 1;
                            this.state.reset();
                            cx.notify();
                        })),
                    )
                })
        }
    }

    /// Notes `name` as picked when its row or button is clicked.
    fn pick(
        name: &'static str,
        cx: &mut Context<Keyed>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this: &mut Keyed, _: &ClickEvent, _, cx| {
            this.picked.push(name);
            cx.notify();
        })
    }

    /// Opens a page whose row holds the keyboard, with the menu drawn as the pointer would open
    /// it when `open`.
    fn keyed(
        open: bool,
        header: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Keyed>, &mut VisualTestContext) {
        bind_menu_keys(cx);
        let (page, cx) = cx.add_window_view(|_, cx| Keyed::new(cx));
        let row = page.read_with(cx, |page, _| page.row.clone());
        cx.update(|window, cx| window.focus(&row, cx));
        cx.run_until_parked();
        page.update(cx, |page, cx| {
            page.open = open;
            page.header = header;
            cx.notify();
        });
        cx.run_until_parked();
        (page, cx)
    }

    fn row_focused(page: &Entity<Keyed>, cx: &mut VisualTestContext) -> bool {
        let row = page.read_with(cx, |page, _| page.row.clone());
        cx.update(|window, _| row.is_focused(window))
    }

    #[gpui::test]
    async fn a_menu_the_pointer_opened_takes_down_and_enter(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        // the menu took the keyboard from the row, with nothing lit yet
        assert!(!row_focused(&page, cx));
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(page.picked, ["play"]);
            // the page behind heard none of the arrows
            assert_eq!(page.downs, 0);
            assert!(!page.open);
        });
        // the pick handed the keyboard back to the row
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn the_arrows_skip_a_disabled_row_and_wrap(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        // Play, then More past the disabled Gone, then round to Play again
        cx.simulate_keystrokes("down down down enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.picked, ["play"]));
    }

    #[gpui::test]
    async fn right_opens_a_submenu_and_left_comes_back(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        let state = page.read_with(cx, |page, _| page.state.clone());
        cx.simulate_keystrokes("up right");
        cx.run_until_parked();
        assert!(state.is_open());
        // the submenu lit its first row, so Enter picks it
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        assert!(!state.is_open());
        page.read_with(cx, |page, _| assert!(page.open));
        // back on More, Right opens it again and Enter picks the inner row
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(page.picked, ["inner"]);
            assert_eq!(page.downs, 0);
        });
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn escape_closes_one_level_at_a_time(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        let state = page.read_with(cx, |page, _| page.state.clone());
        cx.simulate_keystrokes("up right");
        cx.run_until_parked();
        assert!(state.is_open());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!state.is_open());
        page.read_with(cx, |page, _| assert!(page.open));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert!(!page.open);
            assert_eq!(page.dismissed, 1);
        });
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn tab_closes_the_menu_and_hands_the_keyboard_back(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        cx.simulate_keystrokes("down tab");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert!(!page.open);
            assert!(page.picked.is_empty());
        });
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn the_menu_key_opens_the_focused_rows_menu_with_its_first_row_lit(
        cx: &mut TestAppContext,
    ) {
        let (page, cx) = keyed(false, false, cx);
        cx.simulate_keystrokes("menu");
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert!(page.open && page.by_keys));
        assert!(!row_focused(&page, cx));
        // opened by a key, the first row is already lit
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.picked, ["play"]));
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn a_menu_put_away_by_its_owner_gives_the_keyboard_back(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        assert!(!row_focused(&page, cx));
        page.update(cx, |page, cx| {
            page.open = false;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            // what the window's focus-lost listener does first
            assert!(Menu::recover_focus(window, cx));
        });
        cx.run_until_parked();
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn up_from_the_first_row_reaches_the_header_buttons(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, true, cx);
        let focused = |cx: &mut VisualTestContext, pick: fn(&Keyed) -> &FocusHandle| {
            let handle = page.read_with(cx, |page, _| pick(page).clone());
            cx.update(|window, _| handle.is_focused(window))
        };
        // Down lights Play, Up goes on into the header's first button
        cx.simulate_keystrokes("down up");
        assert!(focused(cx, |page| &page.one));
        // Right and Left walk the buttons, wrapping round at either end
        cx.simulate_keystrokes("right");
        assert!(focused(cx, |page| &page.two));
        cx.simulate_keystrokes("right");
        assert!(focused(cx, |page| &page.one));
        cx.simulate_keystrokes("left");
        assert!(focused(cx, |page| &page.two));
        cx.simulate_keystrokes("left");
        assert!(focused(cx, |page| &page.one));
        // Down returns to the rows with the first lit
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.picked, ["play"]));
    }

    #[gpui::test]
    async fn a_resting_pointer_does_not_close_its_submenu_on_a_key(cx: &mut TestAppContext) {
        let (page, cx) = keyed(true, false, cx);
        let state = page.read_with(cx, |page, _| page.state.clone());
        let tree = |cx: &mut VisualTestContext| -> serde_json::Value {
            cx.update(|window, cx| {
                window.set_a11y_active_for_test(true);
                window.refresh();
                window.draw(cx).clear(cx);
                serde_json::from_str(&window.debug_a11y_tree_json().expect("a tree")).expect("json")
            })
        };
        let tree = tree(cx);
        let more = tree["nodes"]
            .as_object()
            .and_then(|nodes| nodes.values().find(|node| node["aria"]["label"] == "More"))
            .cloned()
            .expect("the row is in the tree");
        let scale = cx.update(|window, _| window.scale_factor());
        let bounds = more["bounds"].as_array().expect("the row has bounds");
        let at = |ix: usize| bounds[ix].as_f64().expect("a number") as f32 / scale;
        cx.simulate_mouse_move(
            point(px((at(0) + at(2)) / 2.), px((at(1) + at(3)) / 2.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(state.is_open());
        cx.simulate_keystrokes("down");
        cx.executor().advance_clock(SUBMENU_CLOSE_DELAY * 2);
        cx.run_until_parked();
        assert!(state.is_open());
        page.read_with(cx, |page, _| assert!(page.open));
        // the arrow went on into the submenu, whose first row Enter picks
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.picked, ["inner"]));
    }

    #[test]
    fn a_screen_reader_expand_or_collapse_calls_off_a_pending_hover_close() {
        let state = SubmenuState::default();
        // a close the pointer leaving set off would check this generation once its delay ran
        let pending = state.generation.get();
        assert!(state.settle_open(true));
        assert!(state.is_open());
        assert_ne!(state.generation.get(), pending);
        // even a collapse and expand that leave it as it was call the close off again
        let pending = state.generation.get();
        assert!(!state.settle_open(true));
        assert_ne!(state.generation.get(), pending);
        assert!(state.settle_open(false));
        assert!(!state.is_open());
    }

    #[test]
    fn a_collapse_and_expand_inside_the_hover_delay_outlive_the_pointer_leaving() {
        let state = SubmenuState::default();
        assert!(state.settle_open(true));
        // the pointer left, setting off a close that will check this generation after the delay
        let leaving = state.generation.get();
        assert!(state.settle_open(false));
        assert!(state.settle_open(true));
        // the close finds the generation moved on and leaves the submenu open
        assert_ne!(state.generation.get(), leaving);
        assert!(state.is_open());
    }

    /// Draws a menu whose one row opens a submenu, disabled or not.
    struct SubmenuHost {
        disabled: bool,
        state: SubmenuState,
    }

    impl Render for SubmenuHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                Menu::new("submenu-host").item(
                    MenuItem::new("more", "More")
                        .when(self.disabled, MenuItem::disabled)
                        .submenu(
                            Menu::new("inner").item(MenuItem::new("inner-item", "Inner")),
                            self.state.clone(),
                        ),
                ),
            )
        }
    }

    /// Hovers the "More" row with a screen reader active and answers whether its submenu
    /// opened, whether the row reads as expanded, and whether the inner item was drawn.
    fn hover_more(disabled: bool, cx: &mut TestAppContext) -> (bool, bool, bool) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let state = SubmenuState::instant();
        let host_state = state.clone();
        let (_host, cx) = cx.add_window_view(move |_, _| SubmenuHost {
            disabled,
            state: host_state,
        });
        let cx: &mut VisualTestContext = cx;
        let tree = |cx: &mut VisualTestContext| -> serde_json::Value {
            cx.update(|window, cx| {
                window.set_a11y_active_for_test(true);
                window.refresh();
                window.draw(cx).clear(cx);
                serde_json::from_str(&window.debug_a11y_tree_json().expect("a tree")).expect("json")
            })
        };
        let nodes = |tree: &serde_json::Value| -> Vec<serde_json::Value> {
            tree["nodes"]
                .as_object()
                .map(|nodes| nodes.values().cloned().collect())
                .unwrap_or_default()
        };
        let labelled = |tree: &serde_json::Value, label: &str| {
            nodes(tree)
                .into_iter()
                .find(|node| node["aria"]["label"] == label)
        };
        let row = labelled(&tree(cx), "More").expect("the row is in the tree");
        let scale = cx.update(|window, _| window.scale_factor());
        let bounds = row["bounds"].as_array().expect("the row has bounds");
        let at = |ix: usize| bounds[ix].as_f64().expect("a number") as f32 / scale;
        cx.simulate_mouse_move(
            gpui::point(px((at(0) + at(2)) / 2.), px((at(1) + at(3)) / 2.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        let after = tree(cx);
        let expanded = labelled(&after, "More")
            .and_then(|row| row["aria"]["expanded"].as_bool())
            .unwrap_or(false);
        (
            state.is_open(),
            expanded,
            labelled(&after, "Inner").is_some(),
        )
    }

    #[gpui::test]
    async fn hovering_an_enabled_row_opens_its_submenu(cx: &mut TestAppContext) {
        assert_eq!(hover_more(false, cx), (true, true, true));
    }

    #[gpui::test]
    async fn a_disabled_row_never_opens_its_submenu(cx: &mut TestAppContext) {
        assert_eq!(hover_more(true, cx), (false, false, false));
    }

    /// Draws a shielded menu while `shown`, and nothing once it is not.
    struct Host {
        shown: bool,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().when(self.shown, |this| {
                this.child(
                    Menu::new("host-menu")
                        .on_dismiss(|_, _, _| {})
                        .item(MenuItem::new("host-item", "Item")),
                )
            })
        }
    }

    #[gpui::test]
    async fn a_menu_put_away_without_escape_leaves_escape_to_the_dialog(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let (host, cx) = cx.add_window_view(|_, _| Host { shown: true });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();
        assert!(cx.update(|_, cx| menu_open(cx)));

        // a pick or a press outside closes the menu without an Escape
        host.update(cx, |host, cx| {
            host.shown = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!cx.update(|_, cx| menu_open(cx)));
    }

    /// Two song rows with menus of their own: a narrow one at the left edge and a wide one
    /// beside it, under the menu the narrow one opens.
    struct Owners {
        /// Where each row's menu is open, the narrow row's first.
        open: [Option<Point<Pixels>>; 2],
        opened: [usize; 2],
    }

    impl Render for Owners {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let row = |at: usize, cx: &mut Context<Self>| {
                div()
                    .id(("owner-row", at))
                    .absolute()
                    .top(px(200.))
                    .h(px(500.))
                    .map(|this| match at {
                        0 => this.left_0().w(px(20.)),
                        _ => this.left(px(20.)).w(px(600.)),
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.open[at] = Some(event.position);
                            this.opened[at] += 1;
                            cx.notify();
                        }),
                    )
            };
            let popup = |at: usize, place: Point<Pixels>, cx: &mut Context<Self>| {
                let name = ["Narrow item", "Wide item"][at];
                crate::Popup::new(
                    place,
                    Menu::new(("owner-menu", at)).item(MenuItem::new(("owner-item", at), name)),
                )
                .on_close(cx.listener(move |this, _, _, cx| {
                    this.open[at] = None;
                    cx.notify();
                }))
            };
            let menus: Vec<_> = (0..2)
                .filter_map(|at| self.open[at].map(|place| popup(at, place, cx)))
                .collect();
            div()
                .size_full()
                .child(row(0, cx))
                .child(row(1, cx))
                .children(menus)
        }
    }

    /// The window bounds of the open menu's panel, from the accessibility tree.
    fn panel_bounds(cx: &mut VisualTestContext) -> Bounds<Pixels> {
        let tree: serde_json::Value = cx.update(|window, cx| {
            window.set_a11y_active_for_test(true);
            window.refresh();
            window.draw(cx).clear(cx);
            serde_json::from_str(&window.debug_a11y_tree_json().expect("a tree")).expect("json")
        });
        let node = tree["nodes"]
            .as_object()
            .and_then(|nodes| nodes.values().find(|node| node["aria"]["role"] == "Menu"))
            .cloned()
            .expect("a menu is open");
        let scale = cx.update(|window, _| window.scale_factor());
        let bounds = node["bounds"].as_array().expect("the menu has bounds");
        let at = |ix: usize| px(bounds[ix].as_f64().expect("a number") as f32 / scale);
        Bounds::from_corners(point(at(0), at(1)), point(at(2), at(3)))
    }

    /// A right press on the page while a menu is up goes through the shield once the menu has
    /// closed, so one press closes that menu and opens the one under the pointer. A right press
    /// just outside the panel, where the menu stays open, goes nowhere, and a left press on the
    /// page only closes the menu.
    #[gpui::test]
    async fn a_right_press_on_another_row_switches_to_its_menu(cx: &mut TestAppContext) {
        bind_menu_keys(cx);
        let (page, cx) = cx.add_window_view(|_, _| Owners {
            open: [None, None],
            opened: [0, 0],
        });
        cx.run_until_parked();
        let right = |at: Point<Pixels>, cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let seen = |cx: &mut VisualTestContext| {
            page.read_with(cx, |page, _| {
                (page.open.map(|open| open.is_some()), page.opened)
            })
        };

        right(point(px(10.), px(220.)), cx);
        assert_eq!(seen(cx), ([true, false], [1, 0]));
        let panel = panel_bounds(cx);

        // just outside the panel, over the wide row: the menu stays and the wide row hears nothing
        let slack = point(panel.right() + PANEL_SLACK / 2., panel.center().y);
        right(slack, cx);
        assert_eq!(
            seen(cx),
            ([true, false], [1, 0]),
            "the slack around the panel"
        );

        // well away from it, on the wide row: its menu replaces the narrow row's
        let away = point(px(500.), panel.bottom() + px(100.));
        right(away, cx);
        assert_eq!(
            seen(cx),
            ([false, true], [1, 1]),
            "one right click switches menus"
        );
        panel_bounds(cx);
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("a tree"));
        assert!(
            tree.contains("Wide item"),
            "the wide row's menu shows: {tree}"
        );
        assert!(
            !tree.contains("Narrow item"),
            "the narrow row's menu is gone: {tree}"
        );

        // a left press on the page only closes it
        cx.simulate_mouse_down(away, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(away, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            seen(cx),
            ([false, false], [1, 1]),
            "a left click outside only closes"
        );
    }

    /// The two rows of `Owners` as one table draws them: a right press focuses the table, then
    /// opens the one menu the table owns, under the same id whichever row it is for.
    struct Shared {
        table: FocusHandle,
        /// Which row the menu is open for, and where.
        open: Option<(usize, Point<Pixels>)>,
        picked: Vec<&'static str>,
        /// The Downs that reached the table rather than the menu.
        downs: usize,
    }

    impl Render for Shared {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let row = |at: usize, cx: &mut Context<Self>| {
                div()
                    .id(("shared-row", at))
                    .absolute()
                    .top(px(200.))
                    .h(px(500.))
                    .map(|this| match at {
                        0 => this.left_0().w(px(20.)),
                        _ => this.left(px(20.)).w(px(600.)),
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            window.focus(&this.table.clone(), cx);
                            window.prevent_default();
                            cx.stop_propagation();
                            this.open = Some((at, event.position));
                            cx.notify();
                        }),
                    )
            };
            let menu = self.open.map(|(at, place)| {
                let name = ["Narrow item", "Wide item"][at];
                crate::Popup::new(
                    place,
                    Menu::new("shared-menu").item(MenuItem::new("shared-item", name).on_click(
                        cx.listener(move |this: &mut Shared, _: &ClickEvent, _, cx| {
                            this.picked.push(name);
                            cx.notify();
                        }),
                    )),
                )
                .on_close(cx.listener(|this, _, _, cx| {
                    this.open = None;
                    cx.notify();
                }))
            });
            div()
                .size_full()
                .key_context("Page")
                .track_focus(&self.table)
                .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                    this.downs += 1;
                    cx.notify();
                }))
                .child(row(0, cx))
                .child(row(1, cx))
                .children(menu)
        }
    }

    /// A right press on another row of a table, whose rows share one menu, closes the menu and
    /// opens it again for that row, and the menu it opens holds the keyboard as the first did.
    #[gpui::test]
    async fn a_menu_a_right_press_switches_to_holds_the_keyboard(cx: &mut TestAppContext) {
        bind_menu_keys(cx);
        let (page, cx) = cx.add_window_view(|_, cx| Shared {
            table: cx.focus_handle(),
            open: None,
            picked: Vec::new(),
            downs: 0,
        });
        cx.run_until_parked();
        let right = |at: Point<Pixels>, cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let table_focused = |cx: &mut VisualTestContext| {
            let table = page.read_with(cx, |page, _| page.table.clone());
            cx.update(|window, cx| (table.is_focused(window), window.focused(cx).is_some()))
        };

        right(point(px(10.), px(220.)), cx);
        assert_eq!(
            table_focused(cx),
            (false, true),
            "the first menu takes the keyboard"
        );
        let panel = panel_bounds(cx);

        let away = point(px(500.), panel.bottom() + px(100.));
        right(away, cx);
        assert_eq!(
            page.read_with(cx, |page, _| page.open.map(|(at, _)| at)),
            Some(1),
            "one right click switches menus"
        );
        assert_eq!(
            table_focused(cx),
            (false, true),
            "the menu the right click switched to takes the keyboard"
        );

        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.picked,
                ["Wide item"],
                "Down lit the new menu's first row"
            );
            assert_eq!(page.downs, 0, "the table heard none of the arrows");
            assert!(page.open.is_none());
        });
        assert_eq!(
            table_focused(cx),
            (true, true),
            "the pick hands the keyboard back"
        );
    }

    /// Which header button holds the keyboard: 1, 2 or 0 for neither.
    fn on_button(page: &Entity<Keyed>, cx: &mut VisualTestContext) -> usize {
        let (one, two) = page.read_with(cx, |page, _| (page.one.clone(), page.two.clone()));
        cx.update(
            |window, _| match (one.is_focused(window), two.is_focused(window)) {
                (true, _) => 1,
                (_, true) => 2,
                _ => 0,
            },
        )
    }

    /// Opens a menu drawn all in its header, by a key or by the pointer.
    fn header_only(
        by_keys: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Keyed>, &mut VisualTestContext) {
        let (page, cx) = keyed(false, true, cx);
        page.update(cx, |page, cx| {
            page.rows = false;
            cx.notify();
        });
        cx.run_until_parked();
        match by_keys {
            true => cx.simulate_keystrokes("shift-f10"),
            false => page.update(cx, |page, cx| {
                page.open = true;
                cx.notify();
            }),
        }
        cx.run_until_parked();
        (page, cx)
    }

    #[gpui::test]
    async fn a_menu_all_header_opened_by_a_key_starts_on_its_first_button(cx: &mut TestAppContext) {
        let (page, cx) = header_only(true, cx);
        assert!(page.read_with(cx, |page, _| page.open));
        assert_eq!(on_button(&page, cx), 1);
        // the arrows walk the buttons and wrap
        cx.simulate_keystrokes("down");
        assert_eq!(on_button(&page, cx), 2);
        cx.simulate_keystrokes("down");
        assert_eq!(on_button(&page, cx), 1);
        cx.simulate_keystrokes("up");
        assert_eq!(on_button(&page, cx), 2);
        cx.simulate_keystrokes("left");
        assert_eq!(on_button(&page, cx), 1);
        // Escape closes it and gives the keyboard back
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!page.read_with(cx, |page, _| page.open));
        assert!(row_focused(&page, cx));
        assert_eq!(page.read_with(cx, |page, _| page.downs), 0);
    }

    #[gpui::test]
    async fn a_menu_all_header_opened_by_the_pointer_reaches_its_buttons_on_an_arrow(
        cx: &mut TestAppContext,
    ) {
        let (page, cx) = header_only(false, cx);
        assert_eq!(on_button(&page, cx), 0);
        assert!(!row_focused(&page, cx));
        cx.simulate_keystrokes("down");
        assert_eq!(on_button(&page, cx), 1);
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert!(!page.read_with(cx, |page, _| page.open));
        assert!(row_focused(&page, cx));
    }

    #[gpui::test]
    async fn a_key_leaves_only_one_submenu_open(cx: &mut TestAppContext) {
        let (page, cx) = keyed(false, false, cx);
        page.update(cx, |page, cx| {
            page.siblings = true;
            page.open = true;
            cx.notify();
        });
        cx.run_until_parked();
        let (more, also) = page.read_with(cx, |page, _| (page.state.clone(), page.also.clone()));
        let hover_open = |state: &SubmenuState, cx: &mut VisualTestContext| {
            state.settle_open(true);
            cx.update(|_, cx| cx.refresh_windows());
            cx.run_until_parked();
        };
        // the pointer opened More, then a key moves the highlight off it
        hover_open(&more, cx);
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert!(!more.is_open());
        // with Also lit, More opened by the pointer closes as Right moves into Also
        cx.simulate_keystrokes("end");
        cx.run_until_parked();
        hover_open(&more, cx);
        assert!(more.is_open());
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        assert!(also.is_open());
        assert!(!more.is_open());
    }

    /// The middle of the row the tree names `label`, in window pixels.
    fn row_middle(label: &str, cx: &mut VisualTestContext) -> Point<Pixels> {
        let tree: serde_json::Value = cx.update(|window, cx| {
            window.set_a11y_active_for_test(true);
            window.refresh();
            window.draw(cx).clear(cx);
            serde_json::from_str(&window.debug_a11y_tree_json().expect("a tree")).expect("json")
        });
        let node = tree["nodes"]
            .as_object()
            .and_then(|nodes| nodes.values().find(|node| node["aria"]["label"] == label))
            .cloned()
            .expect("the row is in the tree");
        let scale = cx.update(|window, _| window.scale_factor());
        let bounds = node["bounds"].as_array().expect("the row has bounds");
        let at = |ix: usize| bounds[ix].as_f64().expect("a number") as f32 / scale;
        point(px((at(0) + at(2)) / 2.), px((at(1) + at(3)) / 2.))
    }

    #[gpui::test]
    async fn a_menu_a_key_opened_picks_nothing_on_a_right_release(cx: &mut TestAppContext) {
        let (page, cx) = keyed(false, false, cx);
        page.update(cx, |page, cx| {
            page.as_pointer = true;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("shift-f10");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.open));
        let play = row_middle("Play", cx);
        cx.simulate_mouse_down(play, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(play, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert!(page.picked.is_empty()));
    }

    #[gpui::test]
    async fn left_at_the_start_of_a_submenus_search_comes_back_to_its_row(cx: &mut TestAppContext) {
        let (page, cx) = keyed(false, false, cx);
        page.update(cx, |page, cx| {
            page.search = Some(MenuSearch::new("menu-search", cx));
            page.open = true;
            cx.notify();
        });
        cx.run_until_parked();
        let (state, search) = page.read_with(cx, |page, _| {
            (page.state.clone(), page.search.clone().expect("a search"))
        });
        let field = cx.update(|_, cx| search.input.read(cx).focus_handle(cx));
        let in_field = |cx: &mut VisualTestContext| cx.update(|window, _| field.is_focused(window));
        cx.simulate_keystrokes("end right");
        cx.run_until_parked();
        assert!(state.is_open());
        assert!(in_field(cx));
        // with text, Left belongs to the caret until it reaches the start
        cx.simulate_input("a");
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        assert!(state.is_open());
        assert!(in_field(cx));
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        assert!(!state.is_open());
        assert!(!in_field(cx));
        // back on the row it opened from, which Right opens again with the field emptied
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        assert!(state.is_open());
        assert!(in_field(cx));
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        assert!(!state.is_open());
        page.read_with(cx, |page, _| assert!(page.open));
    }
}
