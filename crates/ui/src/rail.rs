use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, Div, ElementId, FocusHandle, Pixels,
    ScrollEvent, ScrollHandle, SharedString, Stateful, StyleRefinement, Window, canvas, div, point,
    px, relative, svg,
};

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use i18n::t;

use crate::InSet as _;
use crate::glide::Glide;
use crate::motion::{Glowing as _, ease_out_cubic, paced};
use crate::theme::ActiveTheme as _;

/// How far the items fade out towards a side of the rail, and how far the rail reaches past
/// its column on either side to make room for that fade.
const FADE: Pixels = px(48.);
/// The diameter of the buttons that move the items along.
const ARROW: Pixels = px(28.);
/// How large the chevron draws inside an arrow.
const CHEVRON: Pixels = px(14.);
/// How long an arrow takes to fade in or out.
const ARROW_FADE: Duration = Duration::from_millis(160);
/// How much of the rail's width one arrow press moves it.
const STEP: f32 = 0.75;
/// How close to an end the rail has to be to count as resting there.
const EDGE: Pixels = px(0.5);
/// The height a wheel line is measured at, only to tell which way the wheel turned.
const LINE: Pixels = px(1.);

/// The scroll handle and glide of a sideways rail, kept between frames in keyed window state.
#[derive(Clone)]
pub struct RailScroll {
    scroll: ScrollHandle,
    glide: Glide,
}

/// A row of items that scrolls sideways, with a touchpad, Shift and the wheel, or the round
/// arrow over either end. It reaches past its column by the width of its fade on both sides and
/// pads its items back in by as much, so at rest the fades lie over empty room and an item dims
/// gradually as it scrolls into one. An arrow stays out until it is first needed and then fades
/// in and out as the rail reaches or leaves its end. Items keep their own width.
#[derive(IntoElement)]
pub struct Rail {
    id: ElementId,
    base: Div,
    children: Vec<AnyElement>,
    arrows_at: Option<Pixels>,
    contained: bool,
    set: Option<Set>,
    /// What follows the items on the rail without being one of them, kept out of the set.
    beside: Vec<AnyElement>,
    /// The focus of each item and then of each thing beside them, see [`Rail::reveals`].
    focuses: Vec<Option<FocusHandle>>,
}

/// Where each item of a rail that reveals the focused one stood when it was last drawn, in
/// window coordinates with how far the rail had scrolled then, and which item the rail last
/// brought into view, kept between frames.
#[derive(Default)]
struct Revealed {
    spots: Vec<Option<(Bounds<Pixels>, Pixels)>>,
    shown: Option<usize>,
}

/// What a rail tells screen readers about the items on it: the role of the set, its name and
/// how many items it holds in all, when that is known.
struct Set {
    role: Role,
    name: SharedString,
    count: Option<usize>,
}

impl RailScroll {
    /// Fetches or creates the scroll state for `key`, watches the current view for glide frames
    /// and syncs the glide with the handle.
    pub fn open(key: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> Self {
        let view = window.current_view();
        let state = window.use_keyed_state(key, cx, |_, _| {
            let mut glide = Glide::default();
            glide.watch(view);
            Self {
                scroll: ScrollHandle::new(),
                glide,
            }
        });
        let rail = state.read(cx).clone();
        rail.glide.sync(&rail.scroll);
        rail
    }

    pub fn handle(&self) -> &ScrollHandle {
        &self.scroll
    }

    /// Where the rail is heading along the horizontal axis, or where it rests when not gliding.
    pub fn goal(&self) -> Pixels {
        self.glide.goal(&self.scroll).x
    }

    /// Glides the rail sideways by `step`, toward the trailing end when `forward` is true.
    pub fn slide(&self, forward: bool, step: Pixels, window: &mut Window) {
        let at = self.glide.goal(&self.scroll);
        let next = match forward {
            true => at.x - step,
            false => at.x + step,
        };
        self.glide.aim(&self.scroll, point(next, at.y), window);
    }

    /// Glides the rail until it has scrolled `depth` from its leading end, for a key that
    /// brings an item into view.
    pub fn glide_to(&self, depth: Pixels, window: &mut Window) {
        let at = self.glide.goal(&self.scroll);
        self.glide.aim(&self.scroll, point(-depth, at.y), window);
    }

    /// Configures `base` as a sideways scroller tracked by this rail, with side fades of `fade`
    /// and smooth wheel gliding that yields to touchpads and holds page-turn swipes.
    pub fn surface(&self, base: Div, id: impl Into<ElementId>, fade: Pixels) -> Stateful<Div> {
        let (scroll, glide) = (self.scroll.clone(), self.glide.clone());
        base.id(id)
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll)
            .fade_sides(fade, fade)
            .on_scroll(move |event: &ScrollEvent, window, cx| {
                crate::Swipe::hold(event, &scroll, cx);
                if event.delta.pixel_delta(LINE).x == Pixels::ZERO {
                    return;
                }
                match event.delta.precise() {
                    true => glide.jump(&scroll, scroll.offset()),
                    false => glide.nudge(&scroll, window),
                }
            })
    }
}

impl Rail {
    #[track_caller]
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            base: div(),
            children: Vec::new(),
            arrows_at: None,
            contained: false,
            set: None,
            beside: Vec::new(),
            focuses: Vec::new(),
        }
    }

    /// Glides the rail to whichever item the keyboard holds, as it comes onto the rail and on
    /// every move along it, so a focused item never stands outside the clip. `focuses` holds the
    /// focus of each item in order, then of each thing [`Rail::beside`] them, `None` for one the
    /// keyboard cannot reach.
    pub fn reveals(mut self, focuses: impl IntoIterator<Item = Option<FocusHandle>>) -> Self {
        self.focuses = focuses.into_iter().collect();
        self
    }

    /// Reads the rail as the list `name` of `count` items placed with `set_index`, or of an
    /// unknown number when `None`. The arrows over its ends stay outside the list.
    pub fn list(mut self, name: impl Into<SharedString>, count: Option<usize>) -> Self {
        self.set = Some(Set {
            role: Role::List,
            name: name.into(),
            count,
        });
        self
    }

    /// Reads the rail as the radio group `name` of `count` choices, the way `list` does.
    pub fn choices(mut self, name: impl Into<SharedString>, count: Option<usize>) -> Self {
        self.set = Some(Set {
            role: Role::RadioGroup,
            name: name.into(),
            count,
        });
        self
    }

    /// Adds `child` after the items, scrolling with them but outside the list or radio group
    /// they form, for a control such as a card that opens a folder rather than a choice.
    pub fn beside(mut self, child: impl IntoElement) -> Self {
        self.beside.push(child.into_any_element());
        self
    }

    /// Keeps the items and arrows inside the column and fades only the ends with more to see.
    pub fn contained(mut self) -> Self {
        self.contained = true;
        self
    }

    /// Centres the arrows `y` below the rail's top edge, such as on the middle of a card's
    /// picture rather than of the card with its name. They sit in the middle of the rail unless
    /// set.
    pub fn arrows_at(mut self, y: Pixels) -> Self {
        self.arrows_at = Some(y);
        self
    }
}

impl ParentElement for Rail {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl Styled for Rail {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Rail {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            children,
            arrows_at,
            contained,
            set,
            beside,
            focuses,
        } = self;

        let rail = RailScroll::open((id.clone(), "rail"), window, cx);
        let scroll = rail.handle();
        let revealed = (!focuses.is_empty()).then(|| {
            window.use_keyed_state((id.clone(), "rail-revealed"), cx, |_, _| {
                Rc::new(RefCell::new(Revealed::default()))
            })
        });
        let spots = revealed.map(|revealed| {
            let revealed = revealed.read(cx).clone();
            let focused = focuses
                .iter()
                .position(|focus| focus.as_ref().is_some_and(|focus| focus.is_focused(window)));
            let mut held = revealed.borrow_mut();
            if focused != held.shown {
                held.shown = focused;
                let spot = focused.and_then(|at| held.spots.get(at).copied().flatten());
                if let Some((bounds, then)) = spot {
                    let view = scroll.bounds();
                    let start = bounds.left() - view.left() + then;
                    let hidden = -rail.goal();
                    let depth = reveal_depth(
                        (start, start + bounds.size.width),
                        hidden,
                        view.size.width,
                        scroll.max_offset().x,
                        FADE,
                    );
                    if let Some(depth) = depth {
                        rail.glide_to(depth, window);
                    }
                }
            }
            held.spots.resize(focuses.len(), None);
            drop(held);
            revealed
        });
        // each item measures where it stands as it is drawn, for the next key that reaches it
        let place = |at: usize, item: Div| match &spots {
            Some(spots) => {
                let (spots, scroll) = (spots.clone(), scroll.clone());
                item.relative().child(
                    canvas(
                        move |bounds, _, _| {
                            if let Some(spot) = spots.borrow_mut().spots.get_mut(at) {
                                *spot = Some((bounds, -scroll.offset().x));
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
            }
            None => item,
        };
        let held = children.len();
        // A rail that does not reveal its items itself brings in a stop the keyboard reaches
        // on it, clear of its fades.
        let entered = focuses.is_empty().then(|| {
            let rail = rail.clone();
            let bring: crate::Bring = Rc::new(move |area, window, _| {
                let scroll = rail.handle();
                let view = scroll.bounds();
                let hidden = -scroll.offset().x;
                let start = area.left() - view.left() + hidden;
                let goal = -rail.goal();
                let depth = reveal_depth(
                    (start, start + area.size.width),
                    goal,
                    view.size.width,
                    scroll.max_offset().x,
                    FADE,
                );
                let Some(depth) = depth else {
                    return point(Pixels::ZERO, Pixels::ZERO);
                };
                rail.glide_to(depth, window);
                point(hidden - depth, Pixels::ZERO)
            });
            crate::reveal::entered(bring)
        });
        let reveals = entered.is_some();

        // Before the rail is first laid out its width is unknown, so neither arrow is wanted
        // yet. Its layout asks for one more frame once it has a width, which a rail in a column
        // that is collapsed or hidden never gets, so there it asks for no frames at all.
        let measured = scroll.bounds().size.width > Pixels::ZERO;
        let hidden = -scroll.offset().x;
        let wanted = [
            measured && hidden > EDGE,
            measured && scroll.max_offset().x - hidden > EDGE,
        ];
        let seen = window
            .use_keyed_state((id.clone(), "rail-seen"), cx, |_, _| [false; 2])
            .update(cx, |seen, _| {
                for (seen, wanted) in seen.iter_mut().zip(wanted) {
                    *seen |= wanted;
                }
                *seen
            });

        let overrides = std::mem::take(base.style());
        let inset = match contained {
            true => cx.theme().metrics.pad,
            false => -ARROW / 2.,
        };
        let mut row = rail
            .surface(base, id.clone(), FADE)
            .flex()
            .gap_3()
            .map(|row| match contained {
                true => {
                    let [left, right] = wanted.map(|show| match show {
                        true => FADE,
                        false => Pixels::ZERO,
                    });
                    row.fade_sides(left, right)
                }
                false => row.mx(-FADE).px(FADE),
            })
            .map(|row| {
                let items = children
                    .into_iter()
                    .enumerate()
                    .map(|(at, child)| place(at, div().flex_none().child(child)));
                match set {
                    // The set is a node of its own, so what stands beside it reads no count.
                    Some(set) => row.child(
                        div()
                            .id((id.clone(), "set"))
                            .list(set.name, set.count)
                            .role(set.role)
                            .flex()
                            .flex_none()
                            .gap_3()
                            .children(items),
                    ),
                    None => row.children(items),
                }
            })
            .children(
                beside
                    .into_iter()
                    .enumerate()
                    .map(|(at, child)| place(held + at, div().flex_none().child(child))),
            );
        row.style().refine(&overrides);

        let arrows = [false, true]
            .into_iter()
            .filter(|forward| seen[usize::from(*forward)])
            .map(|forward| Arrow {
                rail: id.clone(),
                forward,
                wanted: wanted[usize::from(forward)],
                at: arrows_at,
                inset,
                scroll: rail.clone(),
            });

        div()
            .relative()
            .when(!measured, |this| {
                // the row follows the marker of a rail that reveals what the keyboard reaches
                this.on_children_prepainted(move |children, window, _| {
                    if children
                        .get(usize::from(reveals))
                        .is_some_and(|row| row.size.width > Pixels::ZERO)
                    {
                        window.request_animation_frame();
                    }
                })
            })
            .children(entered)
            .child(row)
            .when(reveals, |this| this.child(crate::reveal::left()))
            .children(arrows)
    }
}

/// The round button over one end of a rail that glides it most of a view further, towards the
/// end it sits on. It sits over the fade, inside the column or centred on its edge. While
/// not `wanted` it fades out and lets the pointer through to the items under it.
#[derive(IntoElement)]
struct Arrow {
    rail: ElementId,
    forward: bool,
    wanted: bool,
    at: Option<Pixels>,
    inset: Pixels,
    scroll: RailScroll,
}

impl RenderOnce for Arrow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            rail,
            forward,
            wanted,
            at,
            inset,
            scroll,
        } = self;
        let theme = *cx.theme();
        // the active wash is translucent, so it is laid over the button's own fill to keep the
        // cards under the arrow hidden
        let hover = theme.secondary.blend(theme.secondary_active);
        let (side, icon) = match forward {
            true => ("forward", "icons/chevron-right.svg"),
            false => ("back", "icons/chevron-left.svg"),
        };
        let button = div()
            .id((rail.clone(), side))
            .absolute()
            .map(|this| match at {
                Some(y) => this.top(y - ARROW / 2.),
                None => this.top(relative(0.5)).mt(-ARROW / 2.),
            })
            .when(forward, |this| this.right(inset))
            .when(!forward, |this| this.left(inset))
            .size(ARROW)
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .shadow_md()
            .child(
                svg()
                    .path(icons::path(icon))
                    .size(CHEVRON)
                    .text_color(theme.foreground),
            )
            // a hidden arrow takes no clicks, so only one that is showing reaches screen readers
            .when(wanted, |this| {
                this.role(gpui::accesskit::Role::Button)
                    .aria_label(match forward {
                        true => t!("rail-forward"),
                        false => t!("rail-back"),
                    })
                    .cursor_pointer()
                    .occlude()
                    .glow(hover, window, cx)
                    .on_click(move |_, window, _| {
                        let step = scroll.handle().bounds().size.width * STEP;
                        scroll.slide(forward, step, window);
                    })
            });

        if cx.reduce_motion() {
            return button
                .opacity(f32::from(u8::from(wanted)))
                .into_any_element();
        }
        // a new id on each change starts the fade again
        let fade = SharedString::from(format!("{side}-{}", if wanted { "in" } else { "out" }));
        button
            .with_animation(
                (rail, fade),
                Animation::new(paced(ARROW_FADE)).with_easing(ease_out_cubic),
                move |button, delta| match wanted {
                    true => button.opacity(delta),
                    false => button.opacity(1. - delta),
                },
            )
            .into_any_element()
    }
}

/// How far from its leading end a rail `width` wide, scrolled `hidden` of the most it can,
/// `max`, glides so the item spanning `span` along its content stands clear of the fades
/// `margin` wide at either side, or `None` when it already does. An item wider than the room
/// shows its start.
fn reveal_depth(
    (start, end): (Pixels, Pixels),
    hidden: Pixels,
    width: Pixels,
    max: Pixels,
    margin: Pixels,
) -> Option<Pixels> {
    let room = (hidden + margin, hidden + width - margin);
    let depth = match (start < room.0, end > room.1) {
        (true, _) => start - margin,
        (false, true) => (end - width + margin).min(start - margin),
        (false, false) => return None,
    };
    Some(depth.clamp(Pixels::ZERO, max.max(Pixels::ZERO)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_focused_item_past_either_side_glides_clear_of_the_fade() {
        let (width, max, margin) = (px(300.), px(700.), px(48.));
        // in view already: no glide
        assert_eq!(
            reveal_depth((px(60.), px(200.)), px(0.), width, max, margin),
            None
        );
        // the last item, past the trailing side, brings its end in clear of the fade
        assert_eq!(
            reveal_depth((px(860.), px(1000.)), px(0.), width, max, margin),
            Some(px(700.))
        );
        assert_eq!(
            reveal_depth((px(400.), px(540.)), px(0.), width, max, margin),
            Some(px(288.))
        );
        // back past the leading side, its start comes in
        assert_eq!(
            reveal_depth((px(100.), px(240.)), px(400.), width, max, margin),
            Some(px(52.))
        );
        // the first item goes all the way back
        assert_eq!(
            reveal_depth((px(0.), px(140.)), px(400.), width, max, margin),
            Some(px(0.))
        );
        // an item wider than the room shows its start
        assert_eq!(
            reveal_depth((px(400.), px(800.)), px(0.), width, max, margin),
            Some(px(352.))
        );
    }
}
