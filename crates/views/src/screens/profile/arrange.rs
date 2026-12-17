//! Arranging the listener's own cards: the shown cards in two columns, and the Hidden tray that
//! floats over the foot of the page while the cards are being arranged. The owner drags a card
//! to a new place: onto another card they trade places, into the room under a column it goes
//! last there, and onto the tray, which lights up, it is hidden. The layout follows the pointer
//! as it rests, the card's place shows as an outline, and a drop outside the cards or Escape
//! puts everything back. The lifted card grows a little, the others glide to their new places
//! and the dropped card settles into its own, all at once under reduced motion. A chip in the
//! tray brings a hidden card back, and each card's menu still moves and hides it for the
//! keyboard.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, DragMoveEvent, ElementId, Pixels, Point, SharedString,
    SpringConfig, Task, WeakEntity, Window, div, point, svg,
};
use i18n::t;
use logic::profile::{CardKind, Column, Drag, Layout, Over};
use ui::{ActiveTheme as _, Button, Flight, Label, Sprung, Text, Vacancy, spring};

use super::cards::{card_key, title_key};
use super::{Frame, ProfileView, tray_corners};

/// How long the pointer rests over a place before the layout makes room there, so passing over
/// cards on the way does not shuffle them.
const REST: Duration = Duration::from_millis(120);
/// How often the profile scrolls a step while a card is held near its top or bottom edge, and
/// how far each step goes, as a part of a list row.
const EDGE_TICK: Duration = Duration::from_millis(16);
const EDGE_STEP: f32 = 0.12;
/// How much larger a lifted card draws than its place.
const LIFT: f32 = 1.02;
/// How a card glides to a new place, and how the dropped one settles into its own.
const SETTLE: SpringConfig = spring(0.22, 0.);
/// How the Hidden tray lights up as a card is held over it, and how close counts as lit.
const GLOW: SpringConfig = spring(0.16, 0.);
const GLOW_REST: f32 = 0.01;
/// How much of the accent tints the lit Hidden tray's fill.
const GLOW_FILL: f32 = 0.1;
/// How long after a card was moved the others still glide rather than jump, which covers a
/// drop and a move from a card's menu.
const GLIDING: Duration = Duration::from_millis(600);
/// The name the lifted card is seen as, which the dropped card settles from.
const LIFTED: &str = "profile-lifted";

/// A card in the owner's hand, as GPUI carries it.
#[derive(Clone, Copy)]
pub(super) struct DraggedCard(CardKind);

/// What the dialog keeps while a card is dragged.
pub(super) struct Dragging {
    drag: Drag,
    /// The layout on show, which a drop keeps.
    layout: Layout,
    /// Where each place a card can land is drawn, as the places note themselves during a move.
    zones: HashMap<Over, Bounds<Pixels>>,
    /// Where each place was drawn at the last move, moved along by any scroll since.
    places: HashMap<Over, Bounds<Pixels>>,
    /// Where the pointer was at the last move.
    pointer: Option<Point<Pixels>>,
    /// The place the pointer rests over, and the wait before the layout makes room there.
    resting: Over,
    /// Where the place the pointer rests over was drawn.
    resting_at: Option<Bounds<Pixels>>,
    settle: Option<Task<()>>,
    /// Where the last place the layout made room at was drawn. Cards of other heights shift
    /// under a pointer that stays put, so nothing else counts until the pointer leaves it.
    anchor: Option<Bounds<Pixels>>,
    /// Where the pointer stood when the Hidden section took the card. The section's cards shift
    /// under a pointer that stays put, so nothing else counts until the pointer moves on.
    caught_at: Option<Point<Pixels>>,
    /// Whether the pointer is in or near the Hidden section, which lights it and makes a drop
    /// there hide the card.
    over_hidden: bool,
    /// Whether the layout on show has made room where the pointer rests.
    settled: bool,
    /// The ticker scrolling the profile while the pointer rests near an edge.
    _edging: Task<()>,
}

/// What the cards' motion keeps between frames.
#[derive(Default)]
pub(super) struct Motion {
    /// How lit the Hidden section is, from 0 to 1.
    glow: Option<Sprung>,
    /// When a card was last moved, while the others glide to their new places.
    moved: Option<Instant>,
    /// The card just dropped, which settles from where the lifted card was drawn.
    landing: Option<CardKind>,
    /// Where the profile was scrolled at the last frame. A scroll moves every card, which a
    /// glide would trail behind, so a frame that scrolled glides nothing.
    scrolled: Point<Pixels>,
}

/// The card drawn under the pointer while it is dragged, lifted off the profile.
struct Lifted {
    page: WeakEntity<ProfileView>,
    kind: CardKind,
    width: Pixels,
    /// How large the card draws, growing from its place's size as it is picked up.
    scale: Sprung,
}

impl Render for Lifted {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let kind = self.kind;
        let width = self.width;
        let card = self
            .page
            .update(cx, |page, cx| page.own_card(kind, width, window, cx))
            .ok();
        let scale = self.scale.follow(LIFT, SETTLE, 1e-4, window, cx);
        Flight::new(
            LIFTED,
            div()
                .w(self.width)
                .font(crate::root::window_font(cx))
                .text_color(theme.foreground)
                .rounded(theme.radius)
                .bg(theme.popover)
                .shadow_lg()
                .children(card),
        )
        .follows(false)
        .seen_as(LIFTED)
        .presents_at(scale)
    }
}

impl ProfileView {
    /// The layout the owner sees: the one a drag shows while it is under way.
    pub(super) fn arranged(&self, cx: &App) -> Layout {
        match &self.dragging {
            Some(dragging) => dragging.layout.clone(),
            None => self.kept(cx).layout,
        }
    }

    /// Whether a card of the listener's own is being dragged.
    pub(super) fn dragging(&self) -> bool {
        self.dragging.is_some()
    }

    /// Moves the cards to `layout`, from a card's menu, gliding the others to their new places.
    pub(super) fn rearrange(
        &mut self,
        cx: &mut Context<Self>,
        layout: impl FnOnce(&Layout) -> Layout,
    ) {
        self.motion.moved = Some(Instant::now());
        self.keep(cx, |kept| kept.layout = layout(&kept.layout));
    }

    /// Lets go of a drag without keeping where it got to, for Escape.
    pub(super) fn cancel_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dragging = None;
        cx.stop_active_drag(window);
        cx.notify();
    }

    /// The owner's cards in their columns, which they drag to a new place while the cards are
    /// being arranged. A profile with every card hidden says so, and how to bring one back.
    pub(super) fn arrangement(
        &mut self,
        frame: Frame,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let gap = theme.metrics.pad * 2.;
        let layout = self.arranged(cx);
        let editable = self.customizing;
        let held = self.dragging.is_some();
        // cards glide while one is held and just after one moved, unless the page scrolled
        let scrolled = self.scroll(cx).offset();
        let glides = scrolled == self.motion.scrolled
            && (held
                || self
                    .motion
                    .moved
                    .is_some_and(|moved| moved.elapsed() < GLIDING));
        self.motion.scrolled = scrolled;
        // the width a card is drawn at, which is a column's or the page's
        let width = match frame.columns {
            true => (frame.width - gap) / 2.,
            false => frame.width,
        };

        let shown = match layout.nothing_shown() {
            true => self.nothing_shown(cx),
            false => self.grid(
                split(&layout, frame.columns),
                editable,
                glides,
                width,
                window,
                cx,
            ),
        };

        div()
            .id("profile-arrangement")
            .flex()
            .flex_col()
            .when(held, |this| this.cursor_grabbing())
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedCard>, _, cx| {
                    this.hover(event.event.position, cx)
                }),
            )
            .on_drop(cx.listener(|this, _: &DraggedCard, _, cx| this.drop_card(cx)))
            .child(shown)
            .into_any_element()
    }

    /// What stands in for the cards while every one is hidden: that none is shown, and where to
    /// bring one back from.
    fn nothing_shown(&self, cx: &mut Context<Self>) -> AnyElement {
        let vacancy = Vacancy::new(t!("profile-shown-empty-title"))
            .icon("icons/layout-grid.svg")
            .spoken("profile-shown-empty");
        match self.customizing {
            true => vacancy
                .detail(t!("profile-shown-empty-customizing"))
                .into_any_element(),
            false => vacancy
                .detail(t!("profile-shown-empty"))
                .action(
                    Button::new("profile-shown-customize")
                        .outline()
                        .small()
                        .icon("icons/sliders-horizontal.svg")
                        .label(t!("profile-customize"))
                        .on_click(cx.listener(|this, _, _, cx| this.customize(true, cx))),
                )
                .into_any_element(),
        }
    }

    /// The Hidden tray, which floats over the foot of the page while the cards are being
    /// arranged: a chip for each hidden card that brings it back, and the place to drop a card
    /// to hide it, lit while one is held over it.
    pub(super) fn tray(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let layout = self.arranged(cx);
        let held = self.dragging.is_some();
        let lit = self
            .dragging
            .as_ref()
            .is_some_and(|dragging| dragging.over_hidden);
        let glow = self
            .motion
            .glow
            .get_or_insert_with(|| Sprung::at(0.))
            .follow(
                match lit {
                    true => 1.,
                    false => 0.,
                },
                GLOW,
                GLOW_REST,
                window,
                cx,
            );
        let edge = match held {
            true => theme.muted_foreground,
            false => theme.border,
        };
        let ink = theme.muted_foreground.blend(theme.foreground.opacity(glow));
        let chips: Vec<Button> = layout
            .single_hidden()
            .into_iter()
            .map(|kind| {
                let title = i18n::lookup(title_key(kind), None);
                Button::new(SharedString::from(format!("{}-show", card_key(kind))))
                    .outline()
                    .small()
                    .icon("icons/plus.svg")
                    .label(title.clone())
                    .tooltip("profile-menu-show")
                    .name(t!("profile-show-named", card = title.to_string()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.rearrange(cx, |layout| layout.show(kind))
                    }))
            })
            .collect();

        div()
            .id("profile-hidden")
            .role(Role::Group)
            .aria_label(t!("profile-hidden"))
            .occlude()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .p(theme.metrics.pad * 1.5)
            .rounded(tray_corners(cx))
            .border_1()
            .border_color(edge.blend(theme.primary.opacity(glow)))
            .bg(theme.popover.blend(theme.primary.opacity(GLOW_FILL * glow)))
            .shadow_lg()
            // the tray takes a card that is let go over it
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedCard>, _, _| {
                    this.track(Over::Hidden, event.bounds)
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme.metrics.pad * 0.75)
                    .pr(theme.metrics.pad * 0.5)
                    .child(
                        svg()
                            .path(icons::path("icons/eye-off.svg"))
                            .flex_none()
                            .size(theme.text(Text::Body))
                            .text_color(ink),
                    )
                    .child(Label::new(t!("profile-hidden")).eyebrow().text_color(ink)),
            )
            .children(chips)
            .child(div().flex_1())
            .child(
                Label::new(t!("profile-hidden-empty"))
                    .spoken("profile-hidden-hint")
                    .text_color(theme.muted_foreground)
                    .text_size(theme.text(Text::Small)),
            )
            .into_any_element()
    }

    /// Columns of cards, each with the room under its last card a card can land in while the
    /// cards are being arranged.
    fn grid(
        &mut self,
        columns: Vec<(Column, Vec<CardKind>)>,
        editable: bool,
        glides: bool,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let gap = theme.metrics.pad * 2.;
        let mut built = Vec::new();
        for (column, kinds) in columns {
            let slots: Vec<AnyElement> = kinds
                .into_iter()
                .map(|kind| self.slot(kind, editable, glides, width, window, cx))
                .collect();
            let tail = editable.then(|| {
                div()
                    .id(SharedString::from(format!("profile-tail-{}", column.index)))
                    .role(Role::Group)
                    .aria_label(t!("profile-drop-end", column = column.index + 1))
                    .flex_1()
                    .min_h(theme.metrics.pad)
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedCard>, _, _| {
                            this.track(Over::ColumnEnd(column), event.bounds)
                        },
                    ))
            });
            built.push(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(gap)
                    .children(slots)
                    .children(tail),
            );
        }
        div().flex().gap(gap).children(built).into_any_element()
    }

    /// One card in its place, which the owner can pick up. The card being dragged leaves an
    /// outline where it will land, drawn around an invisible copy so the outline keeps its size.
    /// A card that layout moves glides there from where it was drawn, and the card just dropped
    /// settles from where it was let go.
    fn slot(
        &mut self,
        kind: CardKind,
        editable: bool,
        glides: bool,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let key = card_key(kind);
        let lifted = self
            .dragging
            .as_ref()
            .is_some_and(|dragging| dragging.drag.card == kind);
        let card = self.own_card(kind, width, window, cx);
        let me = cx.entity().downgrade();
        let seen = SharedString::from(format!("{key}-seen"));
        // the place and the card are told apart, so the card drawn after a drop starts afresh
        let flight = |id: &str, child: AnyElement| {
            Flight::new(ElementId::Name(format!("{key}-{id}").into()), child)
                .unscaled()
                .follows(glides)
                .spring(SETTLE)
                .recent()
                .seen_as(seen.clone())
        };
        let landing = self.motion.landing == Some(kind);
        div()
            .id(SharedString::from(format!("{key}-slot")))
            .when(editable, |this| {
                this.role(Role::Group)
                    .aria_label(t!(
                        "profile-card-slot",
                        card = i18n::lookup(title_key(kind), None).to_string()
                    ))
                    .cursor_grab()
                    .on_drag(DraggedCard(kind), move |dragged, _, _, cx| {
                        let kind = dragged.0;
                        me.update(cx, |this, cx| this.pick_up(kind, cx)).ok();
                        let page = me.clone();
                        cx.new(|cx| {
                            let released = page.clone();
                            cx.on_release(move |_: &mut Lifted, cx| {
                                released.update(cx, |this, cx| this.let_go(cx)).ok();
                            })
                            .detach();
                            Lifted {
                                page,
                                kind,
                                width,
                                scale: Sprung::at(1.),
                            }
                        })
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedCard>, _, _| {
                            this.track(Over::Card(kind), event.bounds)
                        },
                    ))
            })
            .map(|this| match lifted {
                true => this.child(
                    flight(
                        "place",
                        div()
                            .rounded(theme.radius)
                            .border_1()
                            .border_dashed()
                            .border_color(theme.muted_foreground)
                            .bg(theme.secondary.opacity(0.3))
                            .child(
                                div()
                                    .id(SharedString::from(format!("{key}-held")))
                                    .opacity(0.)
                                    .child(card),
                            )
                            .into_any_element(),
                    )
                    .lands_from(seen.clone()),
                ),
                false => this.child(flight("card", card).lands_from(match landing {
                    true => SharedString::from(LIFTED),
                    false => seen.clone(),
                })),
            })
            .into_any_element()
    }

    /// Starts a drag of `kind` from the layout the account kept, with the ticker that scrolls
    /// the profile while the pointer rests near its top or bottom edge.
    fn pick_up(&mut self, kind: CardKind, cx: &mut Context<Self>) {
        let start = self.kept(cx).layout;
        let edging = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(EDGE_TICK).await;
                if this.update(cx, |this, cx| this.edge_scroll(cx)).is_err() {
                    break;
                }
            }
        });
        self.dragging = Some(Dragging {
            drag: Drag::new(kind, start.clone()),
            layout: start,
            zones: HashMap::new(),
            places: HashMap::new(),
            pointer: None,
            resting: Over::Nothing,
            resting_at: None,
            settle: None,
            anchor: None,
            caught_at: None,
            over_hidden: false,
            settled: true,
            _edging: edging,
        });
        self.motion.landing = None;
        self.popovers.close();
        self.choosing = false;
        cx.notify();
    }

    /// Notes where a place a card can land is drawn.
    fn track(&mut self, over: Over, bounds: Bounds<Pixels>) {
        if let Some(dragging) = self.dragging.as_mut() {
            dragging.zones.insert(over, bounds);
        }
    }

    /// Follows the pointer to `position`. The cards hear the same move only after the profile
    /// does, so the place under the pointer is found once they all noted where they are drawn,
    /// and the very first move of a drag already has a target.
    fn hover(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(dragging) = self.dragging.as_mut() else {
            return;
        };
        dragging.pointer = Some(position);
        let me = cx.entity().downgrade();
        cx.defer(move |cx| {
            me.update(cx, |this, cx| {
                if let Some(dragging) = this.dragging.as_mut() {
                    dragging.places = std::mem::take(&mut dragging.zones);
                }
                this.aim(cx);
            })
            .ok();
        });
    }

    /// Finds the place under the pointer and waits for it to rest there before making room.
    fn aim(&mut self, cx: &mut Context<Self>) {
        let theme = *cx.theme();
        let view = self.scroll(cx).bounds();
        let Some(dragging) = self.dragging.as_mut() else {
            return;
        };
        let Some(position) = dragging.pointer else {
            return;
        };
        // a place scrolled out of the page is drawn under its edge, and takes no card there
        let seen = view.contains(&position);
        let tray = dragging
            .places
            .get(&Over::Hidden)
            .copied()
            .filter(|bounds| bounds.contains(&position));
        let over_hidden = tray.is_some();
        // the tray floats over the cards, so over it nothing drawn under it counts
        let found = match tray {
            Some(bounds) => Some((Over::Hidden, bounds)),
            None => dragging
                .places
                .iter()
                .filter(|(over, bounds)| {
                    **over != Over::Hidden && seen && bounds.contains(&position)
                })
                .min_by_key(|(over, _)| rank(**over))
                .map(|(over, bounds)| (*over, *bounds)),
        };
        if over_hidden != dragging.over_hidden {
            dragging.over_hidden = over_hidden;
            cx.notify();
        }
        let caught = match dragging.caught_at {
            Some(caught) if (position - caught).magnitude() < f64::from(theme.metrics.pad) => true,
            Some(_) => {
                dragging.caught_at = None;
                false
            }
            None => false,
        };
        match dragging.anchor {
            Some(anchor) if anchor.contains(&position) => {}
            Some(_) => {
                // out of the anchor, the place under the pointer counts afresh
                dragging.anchor = None;
                dragging.resting = Over::Nothing;
            }
            None => {}
        }
        let over = match found.map(|(over, _)| over) {
            // a card the tray already holds stays where it is over the tray
            Some(Over::Hidden) if dragging.layout.is_hidden(dragging.drag.card) => Over::Nothing,
            Some(over) => over,
            None => Over::Nothing,
        };
        if dragging.anchor.is_none() && !caught && over != dragging.resting {
            dragging.resting = over;
            dragging.resting_at = found.map(|(_, bounds)| bounds);
            dragging.settled = dragging.drag.target(over).is_none();
            dragging.settle = dragging.drag.target(over).map(|_| {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(REST).await;
                    this.update(cx, |this, cx| this.settle(over, Some(position), cx))
                        .ok();
                })
            });
        }
    }

    /// Scrolls the profile a step while the pointer rests near its top or bottom edge. The
    /// cards move under a pointer that stays put, so the places move with them and the place
    /// under the pointer is found again, letting go of the one the layout made room at.
    fn edge_scroll(&mut self, cx: &mut Context<Self>) {
        let theme = *cx.theme();
        // the tray stands at the foot of the page, and a card held over it is there to be hidden
        if self
            .dragging
            .as_ref()
            .is_some_and(|dragging| dragging.over_hidden)
        {
            return;
        }
        let Some(position) = self.dragging.as_ref().and_then(|dragging| dragging.pointer) else {
            return;
        };
        let view = self.scroll(cx).bounds();
        let edge = theme.metrics.list_row;
        let step = theme.metrics.list_row * EDGE_STEP;
        let offset = self.scroll(cx).offset();
        let lowest = -self.scroll(cx).max_offset().y;
        let next = match (
            position.y < view.top() + edge,
            position.y > view.bottom() - edge,
        ) {
            (true, _) => (offset.y + step).min(Pixels::ZERO),
            (_, true) => (offset.y - step).max(lowest),
            _ => offset.y,
        };
        if next == offset.y {
            return;
        }
        // the edge moves the profile itself, so a wheel's glide still under way stops first
        self.scrollbar.update(cx, |bar, _| bar.stirred());
        self.scroll(cx).set_offset(point(offset.x, next));
        let shift = point(Pixels::ZERO, next - offset.y);
        if let Some(dragging) = self.dragging.as_mut() {
            for bounds in dragging.places.values_mut() {
                bounds.origin += shift;
            }
            dragging.anchor = None;
            dragging.caught_at = None;
        }
        self.aim(cx);
        cx.notify();
    }

    /// Makes room where the pointer came to rest, at `position`.
    fn settle(&mut self, over: Over, position: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let Some(dragging) = self.dragging.as_mut() else {
            return;
        };
        if dragging.resting != over || dragging.settled {
            return;
        }
        dragging.settled = true;
        if let Some(layout) = dragging.drag.enter(over) {
            dragging.layout = layout;
            match over {
                Over::Hidden => dragging.caught_at = position,
                _ => dragging.anchor = dragging.resting_at,
            }
            cx.notify();
        }
    }

    /// Keeps where a card dropped over the cards got to. A drop before the layout made room
    /// where the pointer rests makes it there, and one while the Hidden section is lit hides the
    /// card, wherever in the section it was let go.
    fn drop_card(&mut self, cx: &mut Context<Self>) {
        let resting = self.dragging.as_ref().map(|dragging| dragging.resting);
        if let Some(resting) = resting {
            self.settle(resting, None, cx);
        }
        let Some(mut dragging) = self.dragging.take() else {
            return;
        };
        if dragging.over_hidden
            && !dragging.layout.is_hidden(dragging.drag.card)
            && let Some(layout) = dragging.drag.target(Over::Hidden)
        {
            dragging.layout = layout;
        }
        self.motion.landing = Some(dragging.drag.card);
        self.motion.moved = Some(Instant::now());
        if dragging.layout != dragging.drag.start {
            self.keep(cx, |kept| kept.layout = dragging.layout);
        }
        cx.notify();
    }

    /// Ends a drag that was not dropped over the cards, putting everything back, unless the
    /// Hidden section was lit, whose room around it takes the card as the section does.
    fn let_go(&mut self, cx: &mut Context<Self>) {
        match &self.dragging {
            Some(dragging) if dragging.over_hidden => self.drop_card(cx),
            Some(_) => {
                self.dragging = None;
                cx.notify();
            }
            None => {}
        }
    }
}

/// Which of two places under the pointer counts, the lower first: a card, then the room under a
/// column, then the Hidden section around them.
fn rank(over: Over) -> u8 {
    match over {
        Over::Card(_) => 0,
        Over::ColumnEnd(_) => 1,
        Over::Hidden => 2,
        Over::Nothing => 3,
    }
}

/// The columns the grid draws: both, or on a narrow page one read across their rows, whose room
/// at the foot takes a card into the column holding the last card, so it lands last.
fn split(layout: &Layout, columns: bool) -> Vec<(Column, Vec<CardKind>)> {
    if columns {
        return (0..2)
            .map(|index| {
                let column = Column::shown(index);
                (column, layout.column(column).to_vec())
            })
            .collect();
    }
    let single = layout.single();
    let last = single
        .last()
        .and_then(|kind| layout.locate(*kind))
        .map(|(column, _)| column.index)
        .unwrap_or(0);
    vec![(Column::shown(last), single)]
}
