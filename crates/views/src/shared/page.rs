use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ElementId, Entity, FocusHandle, Global, Pixels, SharedString,
    StyleRefinement, WeakEntity, Window, canvas, div, px,
};

use ui::ActiveTheme as _;
use ui::{Listing, Scrollbar, Scroller, Table, TableSource, TableState, Viewport, scrolled};

use crate::chrome::{Chrome, Pane, SheetTint};

/// The width of the border around a framed table, which starts its rows this much lower than
/// the box the page measures the scroll from.
const TABLE_BORDER: Pixels = px(1.);

/// How wide a page's content stands this frame and once every sliding sidebar has landed. A
/// card grid packs its columns for the landing and stretches them across the width it has now,
/// so they change once as a slide starts. Both widths come from one reading of the pane, so the
/// landing keeps the insets and the floor the content has at rest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Span {
    now: Pixels,
    landing: Pixels,
}

/// Draws the page's table once the page knows whether it stands framed.
type DrawTable = Box<dyn FnOnce(bool, &App) -> AnyElement>;

/// A screen's scrolling page. It stands centred in the page margin with `side` padding inside
/// that, leaves room for the player bar under its last child and starts its scrollbar below the
/// sheet's rounded corner. The page sets its own side padding, so a caller styles only its top
/// and bottom.
///
/// A page given a `table` fills its width with that table and keeps it in step: it claims the
/// table as the listing on show, fits its columns to the page and tells it which rows the scroll
/// shows. Once the page stands centred the table stands framed, inset with rounded corners and a
/// border, and until then its head sticks to the top of the page, where the scrollbar starts
/// below it.
#[derive(IntoElement)]
pub(crate) struct Page {
    id: ElementId,
    scroller: Scroller,
    bar: Entity<Scrollbar>,
    side: Pixels,
    /// Whether the side padding sits on whole pixels.
    snapped: bool,
    parts: Vec<Part>,
    /// The table the page keeps in step, and its place among the page's children.
    table: Option<(usize, Box<dyn Listing>)>,
}

/// The scrollbar of the page drawn last, which a part of it the keyboard comes onto scrolls
/// into view, see [`Page::reveal`].
#[derive(Default)]
struct ShownPage(Option<WeakEntity<Scrollbar>>);

impl Global for ShownPage {}

/// One child of a page, in order.
enum Part {
    Element(AnyElement),
    Table(DrawTable),
}

/// Where a table sits in a page's scroll, which tells it which of its rows are on screen.
#[derive(Clone, Copy)]
pub(crate) struct Seat {
    /// The table's place among the scroller's direct children.
    pub place: usize,
    /// The padding above the scroller's first child.
    pub lead: Pixels,
    /// Whether the table stands framed, which starts its rows a border lower.
    pub framed: bool,
}

impl Page {
    /// Scrolls the page on show so `area`, in window coordinates, stands clear of the player
    /// bar and of the page's top by the page's inset, as a grid tile the keys reach does. For a
    /// part the keyboard came onto, which a mouse user never needs moved.
    pub(crate) fn reveal(area: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let Some(bar) = cx
            .try_global::<ShownPage>()
            .and_then(|page| page.0.as_ref()?.upgrade())
        else {
            return;
        };
        let inset = cx.theme().metrics.inset;
        keep_in_view(&bar, area, inset, window, cx);
    }

    /// How far the page on show is scrolled down, so a part measured on an earlier frame can
    /// tell where it stands now without being drawn again.
    pub(crate) fn scrolled(cx: &App) -> Option<Pixels> {
        let bar = cx
            .try_global::<ShownPage>()
            .and_then(|page| page.0.as_ref()?.upgrade())?;
        Some(-bar.read(cx).scroll().offset().y)
    }

    /// The room the page on show scrolls in, in window coordinates, up to the player bar, so a
    /// part on it can tell whether it is in view.
    pub(crate) fn view(cx: &App) -> Option<Bounds<Pixels>> {
        let bar = cx
            .try_global::<ShownPage>()
            .and_then(|page| page.0.as_ref()?.upgrade())?;
        Some(view_of(&bar, cx))
    }

    #[track_caller]
    pub(crate) fn new(id: impl Into<ElementId>, bar: &Entity<Scrollbar>) -> Self {
        let id = id.into();
        Self {
            id: id.clone(),
            scroller: Scroller::new(id, bar),
            bar: bar.clone(),
            side: Pixels::ZERO,
            snapped: false,
            parts: Vec::new(),
            table: None,
        }
    }

    /// Keeps what is at the top of the page in place when the page changes width. See
    /// `Scroller::hold`.
    pub(crate) fn hold(mut self) -> Self {
        self.scroller = self.scroller.hold();
        self
    }

    /// Pads the content this far in from either side of the centred page.
    pub(crate) fn side(mut self, pad: Pixels) -> Self {
        self.side = pad;
        self
    }

    /// Sets the side padding on whole pixels, so content laid out from one width ends on the
    /// same pixel at either side.
    pub(crate) fn snapped(mut self) -> Self {
        self.snapped = true;
        self
    }

    /// Places the table that fills the page here among its children and keeps it in step with
    /// the page, named `name` for screen readers. A page keeps one table, so a second call
    /// takes over from the first.
    pub(crate) fn table<S: TableSource>(
        mut self,
        state: &Entity<TableState<S>>,
        name: impl Into<SharedString>,
    ) -> Self {
        let table = ui::table(state).name(name);
        self.table = Some((self.parts.len(), state.boxed()));
        self.parts.push(Part::Table(Box::new(move |framed, cx| {
            bleed(table, framed, cx).into_any_element()
        })));
        self
    }

    /// The place among the page's children that the next child given to it takes, so a caller
    /// can find that child in the scroll once it is laid out.
    pub(crate) fn next_place(&self) -> usize {
        self.parts.len()
    }

    /// Whether a table that fills the page stands framed. It does once the content area
    /// outgrows `metrics.page` and the page stands centred.
    pub(crate) fn framed(window: &Window, cx: &App) -> bool {
        Chrome::margin(window, cx) > Pixels::ZERO
    }

    /// The width of a table that fills the page, framed or not.
    pub(crate) fn table_width(window: &Window, cx: &App) -> Pixels {
        Self::table_width_in(Chrome::pane(window, cx), cx)
    }

    /// The width of a table that fills the page of `pane`, framed or not.
    pub(crate) fn table_width_in(pane: Pane, cx: &App) -> Pixels {
        match pane.margin() > Pixels::ZERO {
            true => room(pane, framing(cx)),
            false => room(pane, Pixels::ZERO),
        }
    }

    /// The room a page leaves for its content once `inset` is taken off its width. On a wide
    /// window this is measured against the centred page, not the whole content area.
    pub(crate) fn content_width(window: &Window, inset: Pixels, cx: &App) -> Pixels {
        room(Chrome::pane(window, cx), inset)
    }

    /// [`content_width`](Self::content_width) now and once every sliding sidebar has landed.
    pub(crate) fn span(window: &Window, inset: Pixels, cx: &App) -> Span {
        Span::of(window, cx, |pane| room(pane, inset))
    }

    /// The width of a framed table, which leaves room for the frame's inset and border on
    /// either side, now and once every sliding sidebar has landed. Card grids that line up with
    /// a framed table take this width too.
    pub(crate) fn framed_span(window: &Window, cx: &App) -> Span {
        Self::span(window, framing(cx), cx)
    }

    /// The padding the caller gave the top of the page, which is where the first child starts.
    fn lead(&mut self, window: &Window) -> Pixels {
        self.scroller
            .style()
            .padding
            .top
            .unwrap_or_default()
            .to_pixels(Pixels::ZERO.into(), window.rem_size())
    }
}

impl Seat {
    /// Claims `table` as the listing on show and tells it which of its rows the scroll behind
    /// `bar` shows now, with the band the player bar covers marked. The scroller's children are
    /// measured as they were laid out last frame.
    pub(crate) fn follow(
        self,
        table: &dyn Listing,
        bar: &Entity<Scrollbar>,
        window: &Window,
        cx: &mut App,
    ) {
        table.claim(cx);
        let viewport = {
            let bar = bar.read(cx);
            bar.quantize(window);
            let scroll = bar.scroll();
            let top = |place: usize| scroll.bounds_for_item(place).map(|bounds| bounds.origin.y);
            let above = match (top(0), top(self.place)) {
                (Some(first), Some(table)) => table - first,
                _ => Pixels::ZERO,
            };
            let start = scrolled(scroll) - self.lead - above;
            Viewport::measured(start, scroll.bounds().size.height, window)
                .covered(Chrome::bottom(cx))
        };
        let viewport = match self.framed {
            true => Viewport {
                top: (viewport.top - TABLE_BORDER).max(Pixels::ZERO),
                ..viewport
            },
            false => viewport,
        };
        table.set_viewport(viewport, cx);
    }
}

impl Span {
    /// `width` of the pane this frame shows and of the pane a slide lands on, for content whose
    /// width follows from the pane.
    pub(crate) fn of(window: &Window, cx: &App, width: impl Fn(Pane) -> Pixels) -> Self {
        Self {
            now: width(Chrome::pane(window, cx)),
            landing: width(Chrome::landing(window, cx)),
        }
    }

    /// This span with `held` in place of both widths while nothing slides. `held` is the width
    /// a screen keeps steady against the window's float jitter, which has to have followed this
    /// span exactly through the slide (`ui::Steady::glide`) so the grid lands where it packed.
    pub(crate) fn held(self, held: Pixels) -> Self {
        match self.sliding() {
            true => self,
            false => Self {
                now: held,
                landing: held,
            },
        }
    }

    /// A span standing `now` wide on its way to `landing`.
    #[cfg(test)]
    pub(crate) fn between(now: Pixels, landing: Pixels) -> Self {
        Self { now, landing }
    }

    /// The width content lays out across this frame.
    pub(crate) fn now(self) -> Pixels {
        self.now
    }

    /// The width content lays out across once every sliding sidebar has landed.
    pub(crate) fn landing(self) -> Pixels {
        self.landing
    }

    /// Whether the content is on its way to another width.
    pub(crate) fn sliding(self) -> bool {
        self.now != self.landing
    }
}

impl Styled for Page {
    fn style(&mut self) -> &mut StyleRefinement {
        self.scroller.style()
    }
}

impl ParentElement for Page {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.parts.extend(elements.into_iter().map(Part::Element));
    }
}

impl RenderOnce for Page {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        cx.set_global(ShownPage(Some(self.bar.downgrade())));
        // a page drawing anew lays its tint again from its stage, if it still has one
        SheetTint::clear(cx);
        let framed = Self::framed(window, cx);
        let lead = self.lead(window);
        let top = match &self.table {
            Some((place, table)) => {
                table.set_width(Self::table_width(window, cx), cx);
                let seat = Seat {
                    place: *place,
                    lead,
                    framed,
                };
                seat.follow(table.as_ref(), &self.bar, window, cx);
                // The table is measured where last frame laid it out, so when a child that comes
                // or goes above it moves it to another place, the next frame measures it again.
                let laid = window.use_keyed_state((self.id.clone(), "table"), cx, |_, _| *place);
                if *laid.read(cx) != *place {
                    laid.update(cx, |laid, _| *laid = *place);
                    window.request_animation_frame();
                }
                below_head(window, cx)
            }
            None => Chrome::sheet_corners(cx).top_right,
        };
        let parts = self.parts.into_iter().map(|part| match part {
            Part::Element(element) => element,
            Part::Table(draw) => draw(framed, cx),
        });
        let scroller = self
            .scroller
            .bottom_inset(Chrome::track_bottom(cx))
            .top_inset(top)
            .children(parts);

        let sides = match self.snapped {
            true => Chrome::snapped_sides(self.side, window, cx),
            false => Chrome::sides(self.side, window, cx),
        };
        sides.pad(scroller)
    }
}

/// Wraps a table that fills the page, framed when `framed` is true.
fn bleed<S: TableSource>(table: Table<S>, framed: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .when(framed, |this| this.px(theme.metrics.inset))
        .child(match framed {
            true => table
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border),
            // Unframed, the head sticks to the top of the page, so it rounds with the page.
            false => table.stuck_corners(crate::chrome::inner_corners(cx)),
        })
}

/// The room the page of `pane` leaves for its content once `inset` is taken off its width.
fn room(pane: Pane, inset: Pixels) -> Pixels {
    (pane.page - inset).max(ui::MIN_CONTENT)
}

/// What a framed table takes off the page: the frame's inset and border on either side.
fn framing(cx: &App) -> Pixels {
    (cx.theme().metrics.inset + TABLE_BORDER) * 2.
}

/// An element laid over a stop holding `focus`, kept under `id`, that scrolls the page to the
/// stop when the keyboard brings the focus onto it, as Tab onto a shelf's title below the fold
/// does. A stop the pointer focused stays where it is.
pub(crate) fn reveal_on_arrival(
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let held = window.use_keyed_state(id, cx, |_, _| false);
    let focus = focus.clone();
    canvas(
        move |bounds, window, cx| {
            let now = focus.is_focused(window);
            let came = held.update(cx, |held, _| {
                let came = now && !*held;
                *held = now;
                came
            });
            if came && window.last_input_was_keyboard() {
                window.on_next_frame(move |window, cx| Page::reveal(bounds, window, cx));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// How far below the top of the page its scrollbar starts when a table fills it, which is under
/// the table's head that sticks to the top as the page scrolls.
fn below_head(window: &Window, cx: &App) -> Pixels {
    ui::snapped(cx.theme().metrics.header, window).max(Chrome::sheet_corners(cx).top_right)
}

/// The room `bar` scrolls in, in window coordinates, up to the player bar.
pub(crate) fn view_of(bar: &Entity<Scrollbar>, cx: &App) -> Bounds<Pixels> {
    let mut view = bar.read(cx).scroll().bounds();
    view.size.height = (view.size.height - Chrome::bottom(cx)).max(Pixels::ZERO);
    view
}

/// Scrolls the page `bar` scrolls so `area`, in window coordinates, stands `head` below the
/// page's top and clear of the player bar by the page's inset, its top first when it is taller
/// than the room. A page that got shorter is settled back within its reach. A glide an earlier
/// key set off stops when the part needs no scroll, so it cannot carry the part away.
pub(crate) fn keep_in_view(
    bar: &Entity<Scrollbar>,
    area: Bounds<Pixels>,
    head: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let metrics = cx.theme().metrics;
    let foot = Chrome::bottom(cx) + metrics.inset;
    bar.update(cx, |bar, _| {
        let scroll = bar.scroll().clone();
        let view = scroll.bounds();
        let shift = into_view(area, view.top() + head, view.bottom() - foot);
        let scrolled = -scroll.offset().y;
        let goal = (scrolled + shift)
            .min(scroll.max_offset().y)
            .max(Pixels::ZERO);
        match goal == scrolled {
            true if bar.gliding() => bar.place(-scrolled),
            true => {}
            false => bar.aim(-goal, window),
        }
    });
}

/// How far to scroll down so `area` stands between `top` and `bottom`, all in window
/// coordinates: its top first when it is taller than the room, nothing when it already fits.
pub(crate) fn into_view(area: Bounds<Pixels>, top: Pixels, bottom: Pixels) -> Pixels {
    match (area.top() < top, area.bottom() > bottom) {
        (true, _) => area.top() - top,
        (false, true) => (area.bottom() - bottom).min(area.top() - top),
        (false, false) => Pixels::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::*;

    #[test]
    fn a_held_width_stands_in_only_at_rest() {
        let resting = Span::between(px(800.), px(800.));
        assert_eq!(resting.held(px(800.3)).now(), px(800.3));
        assert!(!resting.held(px(800.3)).sliding());

        let sliding = Span::between(px(700.), px(900.));
        assert_eq!(sliding.held(px(700.4)), sliding);
    }

    #[test]
    fn the_landing_keeps_the_inset_and_floor_of_the_page_it_lands_on() {
        // A right sidebar closing over a 740px window: the page widens from the floor to the
        // whole window, and the framed content lands 50px inside it, not at the window's width.
        let now = Pane {
            content: ui::MIN_CONTENT,
            page: ui::MIN_CONTENT,
        };
        let landed = Pane {
            content: px(740.),
            page: px(740.),
        };
        let inset = px(50.);
        assert_eq!(room(now, inset), ui::MIN_CONTENT);
        assert_eq!(room(landed, inset), px(690.));
    }
}
