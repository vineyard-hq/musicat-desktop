use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    Anchor, AnyElement, App, Bounds, Context, DispatchPhase, Display, ElementId, ElementTooltip,
    EntityId, GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, InspectorElementId,
    LayoutId, MouseMoveEvent, Pixels, Point, Position, SharedString, Style, StyledText, Task,
    TooltipId, Window, anchored, canvas, div, point, px,
};

use crate::kbd::Kbd;
use crate::metrics::Text;
use crate::theme::ActiveTheme as _;

const MARGIN: Pixels = px(8.);
const OFFSET: Pixels = px(6.);
/// How long the pointer rests on an element before a perched tooltip shows. Long enough that
/// a pointer pausing on its way to a click raises none.
const DELAY: Duration = Duration::from_millis(800);
/// How soon after a tooltip closes the next one shows at once, so the pointer can run along a row
/// of buttons reading each without waiting out `DELAY` again.
const WARM: Duration = Duration::from_millis(400);
/// How a tooltip shown for a focused element is drawn against others deferred to the top.
const FOCUS_PRIORITY: usize = 8;
/// How wide a tooltip grows before its words wrap onto another line, so a long description
/// reads as a short paragraph rather than a strip across the window.
const MAX_WIDTH: Pixels = px(280.);

/// Where a tooltip sits relative to the element that owns it.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Perch {
    /// Centred below the element, or above it when the window has no room below.
    #[default]
    Below,
    /// Centred above the element, or below it when the window has no room above.
    Above,
    /// Centred to the right of the element, or to its left when the window has no room there.
    Trailing,
    /// Below and to the left of the pointer, shown the moment the pointer arrives and moved
    /// along with it.
    Follow,
}

thread_local! {
    /// How many tooltips show now, and when the last one closed.
    static SHOWING: Cell<(usize, Option<Instant>)> = const { Cell::new((0, None)) };
}

/// The bubble a hovered element shows. It is placed against the element's bounds as they were
/// when the pointer arrived, so it lands in the same spot wherever the pointer entered.
///
/// GPUI puts it up as soon as the pointer arrives and it draws nothing until `DELAY` has passed,
/// unless another tooltip shows or closed within `WARM`, when it shows at once.
pub struct Tooltip {
    text: SharedString,
    /// The keys bound to what the element does, drawn after the text.
    keys: Option<SharedString>,
    /// Whether the bubble draws yet, counted among the tooltips showing while it does.
    shown: Option<Shown>,
    /// Shows the bubble once `DELAY` has passed.
    _reveal: Option<Task<()>>,
    /// The text its element asks for this frame, read in place of `text` so a tooltip already up
    /// or about to show follows an element whose label changed under a resting pointer.
    live: Option<Live>,
    raw: bool,
    perch: Perch,
    /// The owning element in window coordinates. A following tooltip ignores it.
    host: Bounds<Pixels>,
}

/// Attaches a tooltip to an element with the show delay its perch calls for. A tooltip perched
/// below or above adds an invisible child that records where the element sits.
pub trait Tipped: Sized {
    /// Shows the Fluent string `key` on hover.
    fn tip(self, key: impl Into<SharedString>, perch: Perch) -> Self;
    /// Shows the Fluent string `key` on hover, with `keys` drawn after it as key caps.
    fn tip_keys(
        self,
        key: impl Into<SharedString>,
        keys: Option<SharedString>,
        perch: Perch,
    ) -> Self;
    /// Shows `text` on hover as it is, without a Fluent lookup.
    fn tip_label(self, text: impl Into<SharedString>, perch: Perch) -> Self;
}

/// A line of text that shows itself in full in a tooltip when a truncating parent cut it short,
/// such as a title that ends in an ellipsis. Text that fits takes no hitbox, listener or element
/// state, so it costs what plain text costs. `id` keeps the tooltip's state across frames and
/// only has to be unique among the siblings under the nearest parent with an id.
pub struct ClippedText {
    id: ElementId,
    text: SharedString,
    styled: StyledText,
    perch: Perch,
    quiet: bool,
    /// What the tooltip says in place of the text itself.
    tip: Option<SharedString>,
}

/// What a `ClippedText` keeps from prepaint to paint while its text is cut short.
pub struct ClippedTip {
    tooltip: ElementTooltip,
    tooltip_id: Option<TooltipId>,
    hitbox: Hitbox,
}

/// The text a perched tooltip's element asked for on its latest frame. It is kept in the
/// element's state, so every tooltip the element ever built reads the same, current one.
type Live = Rc<RefCell<SharedString>>;

/// Places a tooltip bubble centred against its host, on the preferred side when the window has
/// room there and on the other side otherwise, and keeps it inside the window margin.
struct Beside {
    host: Bounds<Pixels>,
    perch: Perch,
    child: AnyElement,
}

/// The tooltip of an element the keyboard has reached, shown at once beside it for as long as it
/// is drawn. It covers its parent, which it takes as the element to stand against.
pub struct FocusTip {
    key: SharedString,
    keys: Option<SharedString>,
    perch: Perch,
}

/// Counts a tooltip among those showing for as long as it is kept, and notes when it closed, so
/// the next tooltip within `WARM` shows at once. A focused element's tooltip keeps one in its
/// element state, so it counts as much as one the pointer raised.
struct Shown;

impl<E: StatefulInteractiveElement + ParentElement> Tipped for E {
    fn tip(self, key: impl Into<SharedString>, perch: Perch) -> Self {
        attach(self, key.into(), None, false, perch)
    }

    fn tip_keys(
        self,
        key: impl Into<SharedString>,
        keys: Option<SharedString>,
        perch: Perch,
    ) -> Self {
        attach(self, key.into(), keys, false, perch)
    }

    fn tip_label(self, text: impl Into<SharedString>, perch: Perch) -> Self {
        attach(self, text.into(), None, true, perch)
    }
}

impl Tooltip {
    fn new(text: SharedString, raw: bool, perch: Perch, host: Bounds<Pixels>) -> Self {
        Self {
            text,
            keys: None,
            shown: None,
            _reveal: None,
            live: None,
            raw,
            perch,
            host,
        }
    }

    fn keys(mut self, keys: Option<SharedString>) -> Self {
        self.keys = keys;
        self
    }

    fn live(mut self, live: Option<Live>) -> Self {
        self.live = live;
        self
    }

    /// Shows the bubble at once when `now` or while tooltips are warm, and after `DELAY`
    /// otherwise.
    fn armed(mut self, now: bool, cx: &mut Context<Self>) -> Self {
        if now || warm() {
            self.show();
            return self;
        }
        self._reveal = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DELAY).await;
            this.update(cx, |this, cx| {
                this.show();
                cx.notify();
            })
            .ok();
        }));
        self
    }

    fn show(&mut self) {
        if self.shown.is_none() {
            self.shown = Some(Shown::new());
        }
    }
}

impl Shown {
    fn new() -> Self {
        SHOWING.with(|showing| {
            let (count, closed) = showing.get();
            showing.set((count + 1, closed));
        });
        Self
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        SHOWING.with(|showing| {
            let (count, _) = showing.get();
            showing.set((count.saturating_sub(1), Some(Instant::now())));
        });
    }
}

impl FocusTip {
    pub(crate) fn new(key: impl Into<SharedString>, perch: Perch) -> Self {
        Self {
            key: key.into(),
            keys: None,
            perch: match perch {
                Perch::Follow => Perch::Below,
                perch => perch,
            },
        }
    }

    /// Draws `keys` after the text as key caps.
    pub(crate) fn keys(mut self, keys: Option<SharedString>) -> Self {
        self.keys = keys;
        self
    }
}

impl Element for FocusTip {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        style.inset.top = Pixels::ZERO.into();
        style.inset.right = Pixels::ZERO.into();
        style.inset.bottom = Pixels::ZERO.into();
        style.inset.left = Pixels::ZERO.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_global_id("focus-tip".into(), |global_id, window| {
            window.with_element_state(global_id, |shown: Option<Rc<Shown>>, _| {
                let shown = shown.unwrap_or_else(|| Rc::new(Shown::new()));
                ((), shown)
            })
        });
        let text = i18n::lookup(&self.key, None);
        let beside = Beside {
            host: bounds,
            perch: self.perch,
            child: bubble(text, self.keys.clone(), cx).into_any_element(),
        };
        window.defer_draw(
            beside.into_any_element(),
            Point::default(),
            FOCUS_PRIORITY,
            None,
        );
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

impl ClippedText {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        Self {
            id: id.into(),
            styled: StyledText::new(text.clone()),
            text,
            perch: Perch::Below,
            quiet: false,
            tip: None,
        }
    }

    /// Styles byte ranges of the text, as `StyledText::with_highlights` does.
    pub fn highlights(
        mut self,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Self {
        self.styled = self.styled.with_highlights(highlights);
        self
    }

    /// Where the tooltip sits. `Perch::Follow` is not meant for it and falls back to below.
    pub fn perch(mut self, perch: Perch) -> Self {
        self.perch = perch;
        self
    }

    /// With `quiet`, draws the text without a tooltip, for text under an element whose own
    /// tooltip says something more useful.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Shows `tip` in the tooltip in place of the text, such as the names a cut-short line of
    /// links left out after this one.
    pub fn tip(mut self, tip: Option<SharedString>) -> Self {
        self.tip = tip;
        self
    }
}

impl Element for ClippedText {
    type RequestLayoutState = ();
    type PrepaintState = Option<ClippedTip>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled.request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled
            .prepaint(None, inspector_id, bounds, state, window, cx);
        if self.quiet || !self.styled.layout().truncated() {
            return None;
        }
        // The global id and the element state are only made for text that is cut short. A
        // tooltip left over from a frame when it was is dropped with the unvisited state, and
        // one raised for other text is dropped when the text changes.
        let text = self.tip.clone().unwrap_or_else(|| self.text.clone());
        window.with_global_id(self.id.clone(), |global_id, window| {
            window.with_element_state(
                global_id,
                |state: Option<(SharedString, ElementTooltip)>, window| {
                    let tooltip = state
                        .filter(|(shown, _)| *shown == text)
                        .map(|(_, tooltip)| tooltip)
                        .unwrap_or_default();
                    let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                    let tip = ClippedTip {
                        tooltip_id: tooltip.prepaint(&hitbox, window),
                        hitbox,
                        tooltip: tooltip.clone(),
                    };
                    (Some(tip), (text, tooltip))
                },
            )
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        tip: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.styled
            .paint(None, inspector_id, bounds, state, &mut (), window, cx);
        let Some(tip) = tip.take() else {
            return;
        };
        let text = self.tip.clone().unwrap_or_else(|| self.text.clone());
        let perch = match self.perch {
            Perch::Follow => Perch::Below,
            perch => perch,
        };
        tip.tooltip.paint(
            tip.tooltip_id,
            &tip.hitbox,
            Some(Duration::ZERO),
            move |host, _, cx| {
                let text = text.clone();
                cx.new(|cx| Tooltip::new(text, true, perch, host).armed(false, cx))
                    .into()
            },
            window,
            cx,
        );
    }
}

impl Render for Tooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.shown.is_none() {
            return div().into_any_element();
        }
        let follow = self.perch == Perch::Follow;
        let text = self
            .live
            .as_ref()
            .map_or_else(|| self.text.clone(), |live| live.borrow().clone());
        let text = match self.raw {
            true => text,
            false => i18n::lookup(&text, None),
        };
        let bubble = bubble(text, self.keys.clone(), cx)
            .when(follow, |this| this.child(tracker(cx.entity_id())));

        match follow {
            true => anchored()
                .position(window.mouse_position() + point(-OFFSET, OFFSET))
                .anchor(Anchor::TopRight)
                .snap_to_window_with_margin(MARGIN)
                .child(bubble)
                .into_any_element(),
            false => Beside {
                host: self.host,
                perch: self.perch,
                child: bubble.into_any_element(),
            }
            .into_any_element(),
        }
    }
}

impl Element for Beside {
    type RequestLayoutState = LayoutId;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child = self.child.request_layout(window, cx);
        let style = Style {
            position: Position::Absolute,
            display: Display::Flex,
            ..Style::default()
        };
        (window.request_layout(style, [child], cx), child)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let size = window.layout_bounds(*child).size;
        let viewport = window.viewport_size();
        let margin = MARGIN + window.client_inset().unwrap_or_default();

        let (x, y) = match self.perch {
            Perch::Trailing => {
                let right = self.host.right() + OFFSET;
                let left = self.host.left() - OFFSET - size.width;
                let fits_right = right + size.width <= viewport.width - margin;
                let x = match fits_right || left < margin {
                    true => right,
                    false => left,
                };
                (x, self.host.center().y - size.height / 2.)
            }
            perch => {
                let below = self.host.bottom() + OFFSET;
                let above = self.host.top() - OFFSET - size.height;
                let fits_below = below + size.height <= viewport.height - margin;
                let fits_above = above >= margin;
                let up = match perch == Perch::Above {
                    true => fits_above || !fits_below,
                    false => fits_above && !fits_below,
                };
                let y = match up {
                    true => above,
                    false => below,
                };
                (self.host.center().x - size.width / 2., y)
            }
        };
        let origin = point(
            inside(x, size.width, viewport.width, margin).round(),
            inside(y, size.height, viewport.height, margin).round(),
        );

        window.with_element_offset(origin - bounds.origin, |window| {
            self.child.prepaint(window, cx)
        });
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// Wires a tooltip into `element`. A perched tooltip also lays a recorder over the element so
/// the tooltip knows where the element stood. GPUI puts the tooltip up the moment the pointer
/// arrives, and the tooltip itself waits out the delay unless it follows the pointer.
fn attach<E>(
    element: E,
    text: SharedString,
    keys: Option<SharedString>,
    raw: bool,
    perch: Perch,
) -> E
where
    E: StatefulInteractiveElement + ParentElement,
{
    match perch {
        Perch::Follow => element
            .tooltip_show_delay(Duration::ZERO)
            .tooltip(move |_, cx| {
                let (text, keys) = (text.clone(), keys.clone());
                cx.new(|cx| {
                    Tooltip::new(text, raw, perch, Bounds::default())
                        .keys(keys)
                        .armed(true, cx)
                })
                .into()
            }),
        Perch::Below | Perch::Above | Perch::Trailing => {
            let host = Rc::new(Cell::new(None));
            let live = Rc::new(RefCell::new(None));
            element
                .child(recorder(host.clone(), live.clone(), text.clone()))
                .tooltip_show_delay(Duration::ZERO)
                .tooltip(move |window, cx| {
                    let (text, keys) = (text.clone(), keys.clone());
                    let live = live.borrow().clone();
                    let host = host.get().unwrap_or_else(|| {
                        Bounds::new(window.mouse_position(), Default::default())
                    });
                    cx.new(|cx| {
                        Tooltip::new(text, raw, perch, host)
                            .keys(keys)
                            .live(live)
                            .armed(false, cx)
                    })
                    .into()
                })
        }
    }
}

/// The bubble a tooltip draws: `text`, and `keys` as key caps after it.
fn bubble(text: SharedString, keys: Option<SharedString>, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .flex()
        .items_center()
        .gap_2()
        .max_w(MAX_WIDTH)
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_size(theme.text(Text::Small))
        .text_color(theme.popover_foreground)
        .child(div().min_w_0().child(text))
        .when_some(keys, |this, keys| this.child(Kbd::new(keys).flex_none()))
}

/// Whether a tooltip shows now or closed within `WARM`, so the next one shows at once.
fn warm() -> bool {
    SHOWING.with(|showing| match showing.get() {
        (0, closed) => closed.is_some_and(|closed| closed.elapsed() < WARM),
        _ => true,
    })
}

/// Covers its parent without painting anything and stores the parent's bounds each frame. It
/// also writes this frame's `text` into the parent's lasting `Live` and hands that to `live`, so
/// a tooltip built from an earlier frame's builder, or shown before the text changed, says what
/// the element says now.
fn recorder(
    host: Rc<Cell<Option<Bounds<Pixels>>>>,
    live: Rc<RefCell<Option<Live>>>,
    text: SharedString,
) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            host.set(Some(bounds));
            let shared = window.with_global_id("tooltip-text".into(), |global_id, window| {
                window.with_element_state(global_id, |state: Option<Live>, _| {
                    let shared = state.unwrap_or_default();
                    *shared.borrow_mut() = text;
                    (shared.clone(), shared)
                })
            });
            *live.borrow_mut() = Some(shared);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Moves a span starting at `start` so it stays `margin` inside `0..limit`, keeping the start
/// edge visible when the span is too long to fit.
fn inside(start: Pixels, len: Pixels, limit: Pixels, margin: Pixels) -> Pixels {
    start.min(limit - margin - len).max(margin)
}

/// Notifies the tooltip `view` on every pointer move so a following tooltip renders at the new
/// position. Only the tooltip is dirtied, so cached views under it replay instead of rebuilding.
fn tracker(view: EntityId) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    cx.notify(view);
                }
            })
        },
    )
    .absolute()
}
