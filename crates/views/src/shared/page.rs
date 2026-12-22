use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ContentMask, Element, ElementId, Entity, Global, GlobalElementId,
    InspectorElementId, Interactivity, LayoutId, Pixels, SharedString, StyleRefinement, WeakEntity,
    Window, div, px,
};

use ui::ActiveTheme as _;
use ui::{
    Listing, Scrollbar, Scroller, Table, TableSource, TableState, Viewport, blurring, scrolled,
};

use crate::chrome::{Chrome, Pane, SheetTint};
use crate::shared::hero::{FoldHeights, PageHero};
use crate::shared::stage::{Fold, Stage, StickyHero};

/// The width of the border around a framed table, which starts its rows this much lower than
/// the box the page measures the scroll from.
pub(crate) const TABLE_BORDER: Pixels = px(1.);

/// How wide a page's content stands this frame and once every sliding sidebar has landed. A
/// card grid packs its columns for the landing and stretches them across the width it has now,
/// so they change once as a slide starts. Both widths come from one reading of the pane, so the
/// landing keeps the insets and the floor the content has at rest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Span {
    now: Pixels,
    landing: Pixels,
}

/// Draws the page's table once the page knows how it stands, see [`bleed`].
type DrawTable = Box<dyn FnOnce(Frame, &App) -> AnyElement>;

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
///
/// A page given a `sticky_header` pins its hero over the top of the page, where it folds into a
/// compact header as the page scrolls under it, and a table's head then sticks below that.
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
    frame_table: bool,
    /// The hero pinned over the top of the page.
    sticky: Option<Sticky>,
}

/// The scrollbar of the page drawn last, which a part of it the keyboard comes onto scrolls
/// into view, see [`Page::reveal`].
#[derive(Default)]
struct ShownPage(Option<WeakEntity<Scrollbar>>);

impl Global for ShownPage {}

/// One child of a page, in order.
enum Part {
    /// The stage that keeps the pinned hero's room and lays its banner behind it.
    Stage(AnyElement),
    Element(AnyElement),
    Table(DrawTable),
}

/// How the page's table stands on the page.
#[derive(Clone, Copy)]
struct Frame {
    framed: bool,
    /// Whether a hero is pinned over the page.
    pinned: bool,
    /// How round a framed table's top corners are.
    top: Pixels,
}

/// A hero the page pins over its top, and the heights it folds between.
struct Sticky {
    hero: PageHero,
    /// How far below the page's top padding the hero's cover stands at rest.
    rise: Pixels,
    heights: FoldHeights,
}

impl Sticky {
    /// The scroll offsets across which the pinned hero folds, which a scroll glides straight
    /// through, so the hero folds or opens in one motion. Reduced motion folds it in one step and
    /// needs none.
    fn folding(&self, lead: Pixels, cx: &App) -> Option<Range<Pixels>> {
        if cx.reduce_motion() {
            return None;
        }
        let resting = self.heights.resting(lead + self.rise);
        Some(Fold::span(
            resting.start,
            resting.height,
            self.heights.compact,
        ))
    }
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
            frame_table: false,
            sticky: None,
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

    /// Starts the page with `stage` and pins `hero` over it. The hero scrolls with the page until
    /// it reaches the top, then folds into a compact header by as much as the page scrolls on,
    /// and stays there with the content passing under it. The stage keeps the hero's room at
    /// rest the whole time, so the content below moves with the scroll alone.
    pub(crate) fn sticky_header(
        mut self,
        stage: Stage,
        hero: PageHero,
        window: &Window,
        cx: &App,
    ) -> Self {
        let heights = hero.fold_heights(window, cx);
        let rise = stage.rise(window, cx);
        self.parts
            .push(Part::Stage(stage.room(heights.rest).into_any_element()));
        self.sticky = Some(Sticky {
            hero,
            rise,
            heights,
        });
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
        self.parts.push(Part::Table(Box::new(move |frame, cx| {
            bleed(table, frame, cx).into_any_element()
        })));
        self
    }

    /// Keeps a table framed even when the page fills a narrow sheet.
    pub(crate) fn framed_table(mut self) -> Self {
        self.frame_table = true;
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
        Self::width_in(pane, pane.margin() > Pixels::ZERO, cx)
    }

    /// The width of a table that fills the page of `pane`, framed when `framed` is true.
    fn width_in(pane: Pane, framed: bool, cx: &App) -> Pixels {
        match framed {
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

    /// Where the pinned hero stands at the scroll shown now, which a glide under way still
    /// carries toward where the scroll has landed, and the room it keeps above its cover.
    fn fold(&self, sticky: &Sticky, lead: Pixels, cx: &App) -> (Fold, Pixels) {
        let bar = self.bar.read(cx);
        let scroll = bar.offset() - bar.presentation().y;
        let resting = sticky.heights.resting(lead + sticky.rise);
        let fold = Fold::at(
            scroll,
            resting.start,
            resting.height,
            sticky.heights.compact,
            cx.reduce_motion(),
        );
        (fold, resting.above)
    }

    /// The room the page keeps under its last child so that a page which scrolls into the
    /// hero's fold can scroll all the way through it, and the hero never has to rest half folded
    /// at the foot of a short page. It is measured against the scroll range of the frame before.
    fn fold_room(&self, folding: &Range<Pixels>, window: &mut Window, cx: &mut App) -> Pixels {
        let spare = window.use_keyed_state((self.id.clone(), "fold-room"), cx, |_, _| Pixels::ZERO);
        let held = *spare.read(cx);
        let reach = self.bar.read(cx).hidden() - held;
        let scale = window.scale_factor();
        let pixel = px(1. / scale);
        // Layout and the scroll range round the spacer by a fraction of a device pixel, so a
        // room that stands keeps within a device pixel of what it measures, or it would flicker.
        let slack = match held > Pixels::ZERO {
            true => pixel,
            false => Pixels::ZERO,
        };
        let wanted = match reach + slack > folding.start {
            true => px(((folding.end - reach).max(Pixels::ZERO).as_f32() * scale).ceil() / scale),
            false => Pixels::ZERO,
        };
        let wanted = match wanted < held && held - wanted <= pixel {
            true => held,
            false => wanted,
        };
        if wanted != held {
            spare.update(cx, |spare, _| *spare = wanted);
            window.request_animation_frame();
        }
        wanted
    }

    /// Fits the table to the page and tells it which of its rows show below the `covered` top
    /// of the viewport, which a pinned hero takes. Answers how far below that the table's top
    /// stands, which goes negative once the table passes under the hero.
    fn follow_table(
        &self,
        place: usize,
        table: &dyn Listing,
        lead: Pixels,
        covered: Pixels,
        window: &Window,
        cx: &mut App,
    ) -> Pixels {
        let framed = self.frame_table || Self::framed(window, cx);
        table.set_width(Self::width_in(Chrome::pane(window, cx), framed, cx), cx);
        table.claim(cx);
        let scroll = self.bar.read(cx).scroll();
        let above = scroll
            .bounds_for_item(0)
            .zip(scroll.bounds_for_item(place))
            .map_or(Pixels::ZERO, |(first, table)| table.top() - first.top());
        let passed = scrolled(scroll) - lead - above + covered;
        let mut viewport = Viewport::measured(passed, scroll.bounds().size.height, window)
            .covered(Chrome::bottom(cx));
        // Measured whole first, since a hero taller than a short window leaves the rows less
        // than nothing, which is no reason to take the window for not laid out yet. The height
        // stays below zero then: the table finds the window's bottom edge from it.
        viewport.height -= covered;
        viewport.covered_top = covered;
        if framed {
            viewport.top = (viewport.top - TABLE_BORDER).max(Pixels::ZERO);
        }
        table.set_viewport(viewport, cx);
        -passed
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

impl InteractiveElement for Page {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.scroller.interactivity()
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
        let framed = self.frame_table || Self::framed(window, cx);
        let lead = self.lead(window);
        let sticky = self.sticky.take();
        // The table's rows land on whole pixels, and the hero has to follow the scroll they
        // land at.
        if self.table.is_some() {
            self.bar.read(cx).quantize(window);
        }
        let fold = sticky.as_ref().map(|sticky| self.fold(sticky, lead, cx));
        let folding = sticky.as_ref().and_then(|sticky| sticky.folding(lead, cx));
        let spare = folding
            .as_ref()
            .map_or(Pixels::ZERO, |folding| self.fold_room(folding, window, cx));
        if spare > Pixels::ZERO {
            self.parts
                .push(Part::Element(div().h(spare).into_any_element()));
        }
        // A glide springs the page between frames of its own, and the hero follows each.
        if fold.is_some() && self.bar.read(cx).presentation().y != Pixels::ZERO {
            window.request_animation_frame();
        }
        let covered = fold.map_or(Pixels::ZERO, |(fold, _)| fold.covered);
        let mut gap = Pixels::MAX;
        let head = match &self.table {
            Some((place, table)) => {
                gap = self.follow_table(*place, table.as_ref(), lead, covered, window, cx);
                // The table is measured where last frame laid it out, so when a child that comes
                // or goes above it moves it to another place, the next frame measures it again.
                let laid = window.use_keyed_state((self.id.clone(), "table"), cx, |_, _| *place);
                if *laid.read(cx) != *place {
                    laid.update(cx, |laid, _| *laid = *place);
                    window.request_animation_frame();
                }
                Some(below_head(window, cx))
            }
            None => None,
        };
        // Under a pinned hero the scrollbar starts below the compact header, and below the
        // table's head that sticks under it, the same at every step of the fold.
        let top = match (&sticky, head) {
            (Some(sticky), head) => sticky.heights.compact + head.unwrap_or_default(),
            (None, Some(head)) => head,
            (None, None) => Chrome::sheet_corners(cx).top_right,
        };
        // Frosted or opaque, the header hides what passes under it. A see-through window
        // without blurs would let it show, so the content is cut off below the header there.
        // A see-through window also shows it past the curve of the sheet's top corners, whose
        // cut paints the chrome's see-through colour over it, so with blurs the content still
        // stops short of the band the corners round across, which the header covers anyway.
        let cut = fold.filter(|_| cx.theme().transparent).map(|(fold, _)| {
            let corners = Chrome::sheet_corners(cx);
            let band = corners.top_left.max(corners.top_right);
            let edge = match blurring(cx) {
                true => band,
                false => fold.covered.max(band),
            };
            // The glide moves the content's drawing, its mask included, by its presentation,
            // so the cut is set that much the other way to stand at `edge` on screen.
            edge - self.bar.read(cx).presentation().y
        });
        let centred = Self::framed(window, cx);
        let radius = cx.theme().radius;
        // On a centred page the header's ground meets the framed table edge to edge, so the
        // table's top squares off as that ground fades in and as the table comes up to it.
        let rounding = match fold.filter(|_| centred) {
            Some((fold, _)) => {
                let near = gap.clamp(Pixels::ZERO, radius);
                near.max(radius * (1. - fold.frost()))
            }
            None => radius,
        };
        let frame = Frame {
            framed,
            pinned: sticky.is_some(),
            top: rounding,
        };
        let parts = self.parts.into_iter().map(|part| {
            let child = match part {
                Part::Stage(stage) => return stage,
                Part::Element(element) => element,
                Part::Table(draw) => draw(frame, cx),
            };
            match cut {
                Some(cut) => BelowHeader { child, cut }.into_any_element(),
                None => child,
            }
        });
        let sides = match self.snapped {
            true => Chrome::snapped_sides(self.side, window, cx),
            false => Chrome::sides(self.side, window, cx),
        };
        let hero = sticky.zip(fold).map(|(sticky, (fold, above))| {
            let pad = sticky.heights.pad;
            StickyHero::new(sticky.hero, fold, above, &self.bar, sides, pad).centred(centred)
        });
        let scroller = self
            .scroller
            .bottom_inset(Chrome::track_bottom(cx))
            .top_inset(top)
            .children(parts)
            .when_some(folding, Scroller::snap_past)
            .when_some(hero, Scroller::overlay);

        sides.pad(scroller)
    }
}

/// Wraps a table that fills the page, framed as `frame` says. Under a pinned hero an unframed
/// head sticks below the hero rather than to the page's rounded top.
fn bleed<S: TableSource>(table: Table<S>, frame: Frame, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .when(frame.framed, |this| this.px(theme.metrics.inset))
        .child(match frame.framed {
            true => table
                .rounded(theme.radius)
                .rounded_t(frame.top)
                .border_1()
                .border_color(theme.border),
            // Unframed, the head sticks to the top of the page, so it rounds with the page.
            false => table.when(!frame.pinned, |table| {
                table.stuck_corners(crate::chrome::inner_corners(cx))
            }),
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

/// Keeps scrolling content and its hitboxes below a pinned hero without changing layout, for a
/// see-through window, whose header without blurs or whose rounded top corners would otherwise
/// let it show through.
struct BelowHeader {
    child: AnyElement,
    /// How far below the top of the scroller's own clip the content starts to show.
    cut: Pixels,
}

impl BelowHeader {
    /// The scroller's clip with `cut` taken off its top. It is read from the frame being drawn,
    /// since the scroll handle only learns the scroller's bounds as it is laid out.
    fn mask(&self, window: &Window) -> ContentMask<Pixels> {
        let mut bounds = window.content_mask().bounds;
        let cut = self.cut.clamp(Pixels::ZERO, bounds.size.height);
        bounds.origin.y += cut;
        bounds.size.height -= cut;
        ContentMask { bounds }
    }
}

impl Element for BelowHeader {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mask = self.mask(window);
        window.with_content_mask(Some(mask), |window| self.child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mask = self.mask(window);
        window.with_content_mask(Some(mask), |window| self.child.paint(window, cx));
    }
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
/// than the room, and never under a hero or table head the page pins over its top. A glide an
/// earlier key set off stops when the part needs no scroll, so it cannot carry the part away.
pub(crate) fn keep_in_view(
    bar: &Entity<Scrollbar>,
    area: Bounds<Pixels>,
    head: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let head = head.max(bar.read(cx).covered_top());
    let foot = Chrome::bottom(cx) + cx.theme().metrics.inset;
    ui::bring_into_view(bar, area, head, foot, window, cx);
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
