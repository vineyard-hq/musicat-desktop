use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyWeakEntity, App, Context, DispatchPhase, Entity, EntityId, Global, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, SpringConfig, Window,
    canvas, div, point, px,
};
use input::TOASTS_CONTEXT;
use router::{Destination, SettingsPage, navigate};
use state::{Outcome, Target, ToastAction, Toasts};
use ui::{
    ActiveTheme as _, Dismiss, FocusReturn, Landmark as _, Region, Regioned as _, Springs, Sprung,
    Toast, ToastFocus,
};

/// The toast width in multiples of the font size.
const WIDTH: f32 = 26.;
/// The space between toasts when the stack is spread out, and how far each one behind the front
/// peeks out above it when the stack is piled up.
const GAP: Pixels = px(14.);
/// How much smaller each toast piled behind the front one is drawn.
const SHRINK: f32 = 0.1;
/// How many toasts the pile shows. The rest wait out of sight behind the last one.
const VISIBLE: usize = 3;
/// How far back from the release a swipe's speed is read, so the toast leaves the hand at the
/// speed it was going at the end rather than on average.
const TRAIL: Duration = Duration::from_millis(80);
/// The shortest stretch of a swipe that tells its speed. Two moves closer together than this
/// came in one burst and say nothing about how fast the hand went.
const TRAIL_SHORTEST: Duration = Duration::from_millis(8);
/// How close a value in pixels has to come to its target to count as landed.
const PIXEL_REST: f32 = 0.1;
/// How close a scale or an opacity has to come to its target to count as landed.
const LEVEL_REST: f32 = 0.002;
/// How faint a dismissed toast has to fade before it is dropped.
const GONE: f32 = 0.01;
/// How far past the release point a swiped toast drifts while it fades, as a share of its width.
const DRIFT: f32 = 0.15;
/// How far a toast has to be dragged right to dismiss it.
const FLING: Pixels = px(45.);
/// How fast, in pixels per millisecond, a shorter drag right has to be to dismiss the toast.
const FLICK: f32 = 0.11;
/// How far below its place a toast that rises over open space sets off, and how far it sinks as
/// it fades out, as a share of its height.
const NUDGE: f32 = 0.4;
/// How much of an exponential ease-out's opening speed a toast sets off with when it is sent
/// somewhere. At 0 it gathers speed like a spring let go from rest, at 1 it starts at full speed,
/// which looks abrupt.
const ONSET: f32 = 0.5;

/// The band along the window's foot that the screen on show keeps for its own controls, which
/// the toasts stand above. Each shell declares its own through [`Shell`](crate::shells::Shell),
/// and an overlay with controls of its own at the foot raises the toasts over them while it is
/// open.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Footing {
    /// How far above the window's bottom edge the band reaches.
    height: Pixels,
    /// The stretch across the window the toasts centre on, as a left edge and a width. Without
    /// one they centre on the window.
    span: Option<(Pixels, Pixels)>,
    /// Whether a surface fills the band across the toasts' whole width, so they slide out from
    /// under its top edge. Over anything narrower a cut along that edge would show in thin air,
    /// so there they rise a little as they fade in instead.
    under: bool,
}

/// The footing an open overlay holds the toasts on, over whatever the shell under it declares,
/// and the overlay that holds it. Every such overlay opens over a workspace page, so it counts
/// only while the workspace is the shell on show.
#[derive(Default)]
struct Raised(Option<(EntityId, Footing)>);

impl Global for Raised {}

/// The toasts above the screen's own controls, piled with the newest in front. Pointing at the
/// pile spreads it out and stops every toast's clock, and a toast dragged right far or fast
/// enough is dismissed.
pub struct ToastStack {
    toasts: Entity<Toasts>,
    /// This stack as the toasts know it, which is whom its holds belong to.
    holder: AnyWeakEntity,
    /// The footing the shell on show declares, which root hands over every frame.
    footing: Footing,
    /// Whether the shell on show is the workspace, the only one an overlay raises the toasts
    /// over. A workspace page still drawn under fullscreen, as while fullscreen opens, may draw
    /// its viewer open and raise them, which fullscreen's footing has to win over.
    raisable: bool,
    /// Whether nobody is signed in, as on the welcome screen. Only a cleanup of this device is
    /// drawn there: whatever else is still up was said to the account that has just left.
    signed_out: bool,
    /// Where the pile stands, following the footing so the toasts glide when it changes under
    /// them rather than jump. It is set afresh whenever the pile empties, so a toast on its own
    /// enters at the footing.
    stand: Option<Stand>,
    slots: Vec<Slot>,
    measured: Rc<RefCell<HashMap<usize, Pixels>>>,
    hovered: bool,
    /// The toasts whose clocks the stack last stopped: the ones in sight while the pointer is
    /// over the stack or swiping, and any with keyboard focus on one of its buttons.
    held: Vec<usize>,
    swipe: Option<Swipe>,
    /// What held the focus before the keyboard came onto a toast's buttons, which Escape, a
    /// press of one of them or the toast going away hands it back to.
    before: FocusReturn,
}

/// One toast on screen, kept after the toast is dismissed for as long as it takes to fade out.
struct Slot {
    toast: state::Toast,
    /// The focus handles of the toast's buttons, which tell the stack when keyboard focus is on
    /// one of them.
    focus: ToastFocus,
    height: Option<Pixels>,
    index: usize,
    /// Whether the toast is fully shown and so takes presses. A toast piled behind the front one
    /// or waiting out of sight does not.
    active: bool,
    entered: bool,
    leaving: bool,
    flung: bool,
    rise: Spring,
    scale: Spring,
    opacity: Spring,
    shown: Spring,
    clip: Spring,
    drop: Spring,
    sway: Spring,
}

/// Where the pile stands on its footing, each edge on a spring of its own.
struct Stand {
    /// How far above the window's foot the pile stands.
    bottom: Spring,
    left: Spring,
    width: Spring,
    /// The window width the stand was laid out for. A resize puts it in place at once, since a
    /// pile that trailed the window's edges would lag every frame of the drag.
    viewport: Pixels,
    /// Whether the stand was just put in place. The workspace declares where its island stood
    /// the frame before, so the frame after a resize puts the stand in place once more rather
    /// than gliding from where the island was.
    fresh: bool,
}

/// A drag on a toast, measured from where the button went down.
struct Swipe {
    id: usize,
    origin: Point<Pixels>,
    began: Instant,
    vertical: Option<bool>,
    offset: Point<Pixels>,
    /// Where the toast was over the last moments of the drag, which tells how fast it was going
    /// when it was let go.
    trail: Vec<(Instant, Point<Pixels>)>,
}

/// One value of a toast on a spring: where it stands, where it heads and on which spring. Sent
/// somewhere new halfway, it turns with the speed it had rather than starting over.
#[derive(Clone, Copy)]
struct Spring {
    sprung: Sprung,
    target: f32,
    config: SpringConfig,
    /// How close to the target the value has to come to count as landed.
    rest: f32,
}

impl Footing {
    /// A bar `height` tall along the window's foot that spans the toasts, which they slide out
    /// from under. The window's own edge is a bar of no height.
    pub(crate) fn bar(height: Pixels) -> Self {
        Self {
            height,
            span: None,
            under: true,
        }
    }

    /// Controls reaching `height` above the window's foot with open space around them, which the
    /// toasts rise over as they fade in.
    pub(crate) fn open(height: Pixels) -> Self {
        Self {
            height,
            span: None,
            under: false,
        }
    }

    /// Centres the toasts on the stretch `width` wide from `left` rather than on the window.
    pub(crate) fn across(mut self, left: Pixels, width: Pixels) -> Self {
        self.span = Some((left, width));
        self
    }

    /// Holds the toasts on this footing for as long as the overlay `owner` keeps it raised,
    /// whatever the shell under the overlay declares. Raising the same footing again changes
    /// nothing, so an overlay can raise it every frame it renders open.
    pub(crate) fn raise(self, owner: EntityId, cx: &mut App) {
        let raised = Some((owner, self));
        if cx
            .try_global::<Raised>()
            .is_some_and(|held| held.0 == raised)
        {
            return;
        }
        cx.set_global(Raised(raised));
    }

    /// Hands the toasts back to the shell's footing, if the overlay `owner` was the one that
    /// raised them.
    pub(crate) fn lower(owner: EntityId, cx: &mut App) {
        let held = cx
            .try_global::<Raised>()
            .is_some_and(|held| held.0.is_some_and(|(by, _)| by == owner));
        if held {
            cx.set_global(Raised(None));
        }
    }

    /// How far below its resting place a toast `height` tall sets off, and how far it sinks
    /// as it leaves: all the way under the surface it slides from, or a nudge over open space.
    fn travel(&self, height: f32, below: f32) -> f32 {
        match self.under {
            true => height + below,
            false => height * NUDGE,
        }
    }
}

impl ToastStack {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let toasts = Toasts::entity(cx);
        cx.observe(&toasts, |_, _, cx| cx.notify()).detach();
        let holder: AnyWeakEntity = cx.weak_entity().into();
        // A stack holds nothing as it begins, and says so, which also lets go of whatever a
        // stack before it was still holding when its window went.
        toasts.update(cx, |toasts, cx| toasts.hold(&holder, &[], cx));
        // Nor does a hold outlive the stack: when it goes, as when the window closes into the
        // tray with the pointer resting on a toast, the clocks it stopped run again.
        cx.on_release(|this, cx| {
            let holder = this.holder.clone();
            this.toasts
                .update(cx, |toasts, cx| toasts.hold(&holder, &[], cx));
        })
        .detach();
        // a button that opens a page comes and goes as that page is left or reached
        cx.observe(&router::trail(cx), |_, _, cx| cx.notify())
            .detach();
        if cx.try_global::<Raised>().is_none() {
            cx.set_global(Raised::default());
        }
        cx.observe_global::<Raised>(|_, cx| cx.notify()).detach();
        Self {
            toasts,
            holder,
            footing: Footing::bar(Pixels::ZERO),
            raisable: true,
            signed_out: false,
            stand: None,
            slots: Vec::new(),
            measured: Rc::new(RefCell::new(HashMap::new())),
            hovered: false,
            held: Vec::new(),
            swipe: None,
            before: FocusReturn::default(),
        }
    }

    /// Notes what holds the focus while no toast does, so a keyboard that comes onto a toast
    /// can be sent back there. Read every frame, since moving the focus redraws the window.
    fn follow_focus(&mut self, window: &Window, cx: &App) {
        let held = self.slots.iter().any(|slot| slot.focus.holds(window));
        self.before.note(held, window, cx);
    }

    /// Takes the footing of the shell on show, which an open overlay's raised one still
    /// overrides while that shell is the workspace, as `raisable` says.
    pub(crate) fn stand(&mut self, footing: Footing, raisable: bool, cx: &mut Context<Self>) {
        if self.footing != footing || self.raisable != raisable {
            self.footing = footing;
            self.raisable = raisable;
            cx.notify();
        }
    }

    /// Says whether the stack stands over the welcome screen, with nobody signed in.
    pub(crate) fn over_welcome(&mut self, signed_out: bool, cx: &mut Context<Self>) {
        if self.signed_out != signed_out {
            self.signed_out = signed_out;
            cx.notify();
        }
    }

    /// The footing the toasts stand on this frame.
    fn footing(&self, cx: &App) -> Footing {
        cx.try_global::<Raised>()
            .and_then(|raised| raised.0)
            .filter(|_| self.raisable)
            .map_or(self.footing, |(_, footing)| footing)
    }

    fn expanded(&self) -> bool {
        self.hovered || self.swipe.is_some()
    }

    fn hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.hovered == hovered {
            return;
        }
        self.hovered = hovered;
        cx.notify();
    }

    /// Stops the clocks of the toasts the listener holds and runs every other one, read every
    /// frame once the slots are arranged, since moving focus redraws the window. While the
    /// pointer is over the stack or swiping, the toasts in sight are held, and those waiting out
    /// of sight keep running so they never pile up; a toast with keyboard focus on one of its
    /// buttons is held on its own.
    fn hold(&mut self, window: &Window, cx: &mut Context<Self>) {
        let expanded = self.expanded();
        let held: Vec<usize> = self
            .slots
            .iter()
            .filter(|slot| !slot.leaving)
            .filter(|slot| (expanded && slot.index < VISIBLE) || slot.focus.holds(window))
            .map(|slot| slot.toast.id)
            .collect();
        self.release_to(held, cx);
    }

    /// Holds only the toasts in `held` from here on, running the clock of every other one, and
    /// tells the toasts so when that changes what is held.
    fn release_to(&mut self, held: Vec<usize>, cx: &mut Context<Self>) {
        if self.held != held {
            let holder = &self.holder;
            self.toasts
                .update(cx, |toasts, cx| toasts.hold(holder, &held, cx));
            self.held = held;
        }
    }

    fn grab(&mut self, id: usize, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.swipe = Some(Swipe {
            id,
            origin: event.position,
            began: now,
            vertical: None,
            offset: Point::default(),
            trail: vec![(now, Point::default())],
        });
        cx.notify();
    }

    /// Follows the pointer. Right is the way out, so a drag right moves the toast one to one while
    /// a drag any other way only stretches it a little. The first real move picks the axis.
    fn drag(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(swipe) = &mut self.swipe else {
            return;
        };
        let moved = position - swipe.origin;
        if swipe.vertical.is_none() && (moved.x.abs() > px(1.) || moved.y.abs() > px(1.)) {
            swipe.vertical = Some(moved.y.abs() >= moved.x.abs());
        }
        swipe.offset = match swipe.vertical {
            None => Point::default(),
            Some(false) if moved.x > Pixels::ZERO => point(moved.x, Pixels::ZERO),
            Some(false) => point(damped(moved.x), Pixels::ZERO),
            Some(true) => point(Pixels::ZERO, damped(moved.y)),
        };
        let now = Instant::now();
        swipe
            .trail
            .retain(|(at, _)| now.duration_since(*at) <= TRAIL);
        swipe.trail.push((now, swipe.offset));
        cx.notify();
    }

    /// Ends a drag: far or fast enough right dismisses the toast, anything else springs it back.
    /// Either way the toast leaves the hand at the speed it was going, so a flung one carries on
    /// and one let go on its way back keeps its pace into the return.
    fn release(&mut self, cx: &mut Context<Self>) {
        let Some(swipe) = self.swipe.take() else {
            return;
        };
        let travel = swipe.offset.x / px(1.);
        let millis = swipe.began.elapsed().as_secs_f32() * 1000.;
        let speed = travel / millis.max(1.);
        let flung = swipe.offset.x >= FLING || (travel > 0. && speed > FLICK);
        let thrown = thrown(&swipe.trail, Instant::now());
        let snap = Springs::RESPONSIVE;
        let drift = Springs::FLIGHT;
        let width = cx.theme().font_size * WIDTH / px(1.);

        if let Some(slot) = self.slots.iter_mut().find(|slot| slot.toast.id == swipe.id) {
            slot.drop.launch(swipe.offset.y / px(1.), thrown.y);
            slot.drop.aim(0., snap);
            match flung {
                true => {
                    // a run sets off faster the further it has to go, so the toast heads on far
                    // enough to leave the hand at least as fast as it was thrown, and a nudge on
                    // at the least
                    let rate = ONSET * drift.canonical().0;
                    let reach = (thrown.x.max(0.) / rate).max(width * DRIFT);
                    slot.flung = true;
                    slot.sway.jump(travel);
                    slot.sway.aim(travel + reach, drift);
                }
                false => {
                    slot.sway.launch(travel, thrown.x);
                    slot.sway.aim(0., snap);
                }
            }
        }
        if flung {
            Toasts::discard(swipe.id, cx);
        }
        cx.notify();
    }

    /// Brings the slots in line with the toasts that are up: new ones get a slot, and the
    /// dismissed ones start leaving and are dropped once they have faded out.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let shown = drawn(self.toasts.read(cx).shown(), self.signed_out);
        // Over the welcome screen nothing of the account that left is drawn or read out, not
        // even for the moment a toast takes to fade, so its slots go at once, the ones already
        // on their way out included.
        if self.signed_out {
            self.slots.retain(|slot| slot.toast.is_device_retry());
            // A toast whose slot went this way is still up for the account to come, and its
            // clock must run again: nothing holds a toast that is not drawn.
            let held: Vec<usize> = self
                .held
                .iter()
                .copied()
                .filter(|id| self.slots.iter().any(|slot| slot.toast.id == *id))
                .collect();
            self.release_to(held, cx);
        }
        let expanded = self.expanded();
        // a leaving toast fades quicker than it slides, so it is gone partway through the slide
        let slide = Springs::FLIGHT;
        let fade = Springs::SWAP_OUT;
        let below = clearance(cx) / px(1.);
        let footing = self.footing(cx);

        for slot in &mut self.slots {
            if slot.leaving || shown.iter().any(|toast| toast.id == slot.toast.id) {
                continue;
            }
            slot.leaving = true;
            let height = slot.height.map_or(0., |height| height / px(1.));
            match (slot.flung, expanded || slot.index == 0) {
                // the swipe already sent it on its way
                (true, _) => slot.opacity.aim(0., fade),
                (false, true) => {
                    slot.drop.aim(footing.travel(height, below), slide);
                    slot.opacity.aim(0., fade);
                }
                (false, false) => {
                    slot.drop.aim(height * NUDGE, slide);
                    slot.opacity.aim(0., fade);
                }
            }
        }
        self.slots.retain(|slot| !slot.gone());

        for toast in shown {
            match self.slots.iter_mut().find(|slot| slot.toast.id == toast.id) {
                Some(slot) => slot.toast = toast,
                None => self.slots.push(Slot::new(toast, cx)),
            }
        }
        // the toast shown or settled last is in front
        self.slots.sort_by_key(|slot| slot.toast.order());

        let mut measured = self.measured.borrow_mut();
        measured.retain(|id, _| self.slots.iter().any(|slot| slot.toast.id == *id));
        for slot in &mut self.slots {
            slot.height = measured.get(&slot.toast.id).copied();
        }
    }

    /// Sends every measured toast toward its place: spread out one above another when the stack
    /// is expanded, or piled behind the front one, smaller and with its contents hidden.
    fn arrange(&mut self, cx: &mut Context<Self>) -> Pixels {
        let expanded = self.expanded();
        // no spring here overshoots: a toast covers most of the way at once and slows into place
        let settle = Springs::RESPONSIVE;
        let below = clearance(cx) / px(1.);
        let footing = self.footing(cx);
        let mut order: Vec<usize> = (0..self.slots.len())
            .filter(|at| {
                let slot = &self.slots[*at];
                !slot.leaving && slot.height.is_some()
            })
            .collect();
        order.reverse();

        let front = order
            .first()
            .and_then(|at| self.slots[*at].height)
            .map_or(0., |height| height / px(1.));
        let gap = GAP / px(1.);
        let mut reach = 0.;
        let mut last = 0.;

        for (index, at) in order.iter().enumerate() {
            let slot = &mut self.slots[*at];
            let Some(height) = slot.height else {
                continue;
            };
            let height = height / px(1.);
            // A toast past the visible ones waits behind the last of them, so when one ahead
            // leaves it fades in where it belongs instead of dropping in from far above.
            let parked = index >= VISIBLE;
            let piled = index.min(VISIBLE - 1) as f32;
            let leading = (expanded || index == 0) && !parked;

            let rise = match (expanded, parked) {
                (true, false) => reach,
                (true, true) => last,
                (false, _) => piled * gap,
            };
            let scale = match expanded {
                true => 1.,
                false => 1. - piled * SHRINK,
            };
            let clip = match leading {
                true => height,
                false => front,
            };
            let shown = match leading {
                true => 1.,
                false => 0.,
            };
            let opacity = match parked {
                true => 0.,
                false => 1.,
            };
            if !parked {
                last = reach;
                reach += height + gap;
            }
            slot.index = index;
            slot.active = leading;

            if !slot.entered {
                slot.entered = true;
                slot.rise.jump(rise - footing.travel(height, below));
                slot.rise.aim(rise, settle);
                slot.opacity.aim(opacity, settle);
                slot.scale.jump(scale);
                slot.shown.jump(shown);
                slot.clip.jump(clip);
                continue;
            }
            slot.rise.aim(rise, settle);
            slot.scale.aim(scale, settle);
            slot.clip.aim(clip, settle);
            slot.shown.aim(shown, settle);
            slot.opacity.aim(opacity, settle);
        }

        let piled = order.len().clamp(1, VISIBLE) as f32 - 1.;
        px(match expanded {
            true => (reach - gap).max(0.),
            false => front + piled * gap,
        })
    }

    fn card(&self, slot: &Slot, cx: &mut Context<Self>) -> Toast {
        let toast = &slot.toast;
        let id = toast.id;
        let mut args = i18n::FluentArgs::new();
        if let Some(name) = &toast.name {
            args.set("name", i18n::Value::value(name.as_ref()));
        }
        if let Some(count) = toast.count {
            args.set("count", i18n::Value::value(count));
        }
        for (name, value) in &toast.numbers {
            args.set(*name, i18n::Value::value(*value));
        }
        let message = i18n::lookup(&toast.key, Some(&args));
        // a button that only opens the page on screen has nowhere to go, so it is left out
        let here = router::trail(cx).read(cx).current();
        let action = toast
            .action
            .clone()
            .filter(|action| !leads_here(action, &here));
        let cancel = toast
            .cancel
            .clone()
            .filter(|cancel| !leads_here(cancel, &here));
        // a button beside the action that only opens a page looks as it does on its own
        let leads_on = cancel.as_ref().is_some_and(|cancel| cancel.only_opens);
        let swiped = self.swipe.as_ref().filter(|swipe| swipe.id == id);
        let (sway, drop) = match swiped {
            Some(swipe) => (swipe.offset.x / px(1.), swipe.offset.y / px(1.)),
            None => (slot.sway.now(), slot.drop.now()),
        };
        let scale = slot.scale.now().max(0.01);
        let theme = *cx.theme();

        let card = Toast::new(("toast", id), message)
            .focus(&slot.focus)
            .when(leads_on, Toast::outlined_cancel)
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(slot.rise.now()))
            .opacity(slot.opacity.now().clamp(0., 1.))
            .contents(slot.shown.now().clamp(0., 1.))
            .when(slot.entered, |card| card.h(px(slot.clip.now().max(0.))))
            .when(!slot.entered, |card| card.opacity(0.))
            .when(scale != 1., |card| {
                card.layer_scale(scale).layer_scale_origin(point(0.5, 0.))
            })
            .when(sway != 0. || drop != 0., |card| {
                card.layer_translate(point(px(sway), px(drop)))
            })
            .when_some(toast.name.clone(), Toast::strong)
            .when(toast.single_line, Toast::single_line)
            .when_some(
                toast.detail.clone().or_else(|| {
                    toast
                        .note
                        .as_ref()
                        .map(|key| i18n::lookup(key, Some(&args)))
                }),
                Toast::detail,
            )
            // only an action that opens a web page wears the arrow out; one that goes somewhere
            // in the app reads as a plain button
            .when_some(
                action.as_ref().filter(|action| action.url.is_some()),
                |card, _| card.action_icon("icons/square-arrow-out-up-right.svg"),
            )
            .map(|card| match toast.outcome {
                Outcome::Plain => card,
                Outcome::Done => card
                    .icon("icons/circle-check.svg")
                    .tint(theme.status_success),
                Outcome::Info => card.icon("icons/info.svg").tint(theme.status_info),
                Outcome::Warning => card
                    .icon("icons/triangle-alert.svg")
                    .tint(theme.status_warning),
                Outcome::Failed => card
                    .icon("icons/octagon-x.svg")
                    .tint(theme.status_error)
                    .urgent(),
                Outcome::Loading => match toast.progress {
                    Some(done) => card.progress(done),
                    None => card.loading(),
                },
            })
            .on_measure({
                let measured = self.measured.clone();
                let stack = cx.entity().downgrade();
                move |height, window, _| {
                    if measured.borrow_mut().insert(id, height) == Some(height) {
                        return;
                    }
                    let stack = stack.clone();
                    window.on_next_frame(move |_, cx| {
                        stack.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            });

        // A leaving toast keeps every button so its text does not reflow, but lets every press
        // through to the toast in front and answers nothing.
        if slot.leaving {
            return card
                .inert()
                .on_dismiss(|_, _, _| {})
                .when_some(cancel, |card, cancel| {
                    card.cancel(i18n::lookup(&cancel.key, Some(&args)), |_, _, _| {})
                })
                .when_some(action, |card, action| {
                    card.action(i18n::lookup(&action.key, Some(&args)), |_, _, _| {})
                });
        }

        // A covered toast lets every press through to the toast in front too, but a screen
        // reader, which hears the whole stack, can still press its buttons.
        let toasts = self.toasts.clone();
        let card = match slot.active {
            true => card.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.grab(id, event, cx)
                }),
            ),
            false => card.inert(),
        };
        // A press of a button the keyboard holds sends the focus back to where it was, since the
        // toast it is on goes away.
        let focus = slot.focus.clone();
        let before = self.before.clone();
        let back = move |window: &mut Window, cx: &mut App| {
            if focus.holds(window) {
                before.give_back(window, cx);
            }
        };
        let (on_dismiss, on_cancel, on_action) = (back.clone(), back.clone(), back);
        let card = card
            .on_dismiss(move |_, window, cx| {
                on_dismiss(window, cx);
                Toasts::discard(id, cx)
            })
            // the name in a covered toast's message is a link no pointer should reach
            .when_some(
                toast
                    .target
                    .clone()
                    .filter(|_| slot.active)
                    .map(destination),
                |card, dest| card.on_open(move |_, cx| navigate(dest.clone(), cx)),
            );
        let card = match cancel {
            Some(cancel) => {
                let toasts = toasts.clone();
                card.cancel(
                    i18n::lookup(&cancel.key, Some(&args)),
                    move |_, window, cx| {
                        on_cancel(window, cx);
                        cancel.run(cx);
                        if let Some(target) = cancel.target.clone() {
                            navigate(destination(target), cx);
                        }
                        toasts.update(cx, |this, cx| this.dismiss(id, cx));
                    },
                )
            }
            None => card,
        };
        match action {
            Some(action) => card.action(
                i18n::lookup(&action.key, Some(&args)),
                move |_, window, cx| {
                    on_action(window, cx);
                    action.run(cx);
                    match action.target.clone() {
                        Some(Target::Search(query)) => {
                            crate::shared::powerbar::Powerbar::search_for(query.to_string(), cx);
                        }
                        Some(target) => navigate(destination(target), cx),
                        None => {}
                    }
                    if let Some(url) = &action.url {
                        cx.open_url(url);
                    }
                    toasts.update(cx, |this, cx| this.dismiss(id, cx));
                },
            ),
            None => card,
        }
    }

    /// Listens to the pointer across the whole window while a toast is held, so the drag keeps
    /// following it off the toast and ends wherever the button comes up.
    fn tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let stack = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let moved = stack.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        moved
                            .update(cx, |this, cx| this.drag(event.position, cx))
                            .ok();
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        stack.update(cx, |this, cx| this.release(cx)).ok();
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }
}

impl Render for ToastStack {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        self.sync(cx);
        if self.slots.is_empty() {
            self.hovered = false;
            self.swipe = None;
            self.release_to(Vec::new(), cx);
            self.stand = None;
            return div();
        }
        let footing = self.footing(cx);
        let viewport = window.viewport_size().width;
        let (left, width) = footing.span.unwrap_or((Pixels::ZERO, viewport));
        let stand = match self.stand.take() {
            Some(stand) if stand.viewport == viewport && !stand.fresh => stand,
            stand => Stand {
                bottom: Spring::at(footing.height / px(1.), PIXEL_REST),
                left: Spring::at(left / px(1.), PIXEL_REST),
                width: Spring::at(width / px(1.), PIXEL_REST),
                viewport,
                fresh: stand.is_none_or(|stand| stand.viewport != viewport),
            },
        };
        let stand = self.stand.insert(stand);
        for (spring, to) in [
            (&mut stand.bottom, footing.height),
            (&mut stand.left, left),
            (&mut stand.width, width),
        ] {
            spring.aim(to / px(1.), Springs::RESPONSIVE);
            spring.step(window, cx);
        }
        let fresh = stand.fresh;
        let (bottom, left, width) = (
            px(stand.bottom.now()),
            px(stand.left.now()),
            px(stand.width.now()),
        );
        let height = self.arrange(cx);
        self.hold(window, cx);
        self.follow_focus(window, cx);
        // every spring asks for the next frame while it moves; a toast waiting to be measured or
        // to be dropped once it has faded asks here, since under reduced motion nothing moves,
        // and so does a stand just put in place, which the next frame settles
        for slot in &mut self.slots {
            slot.step(window, cx);
        }
        if fresh
            || self.swipe.is_some()
            || self.slots.iter().any(|slot| !slot.entered || slot.leaving)
        {
            window.request_animation_frame();
        }

        let cards: Vec<Toast> = self.slots.iter().map(|slot| self.card(slot, cx)).collect();

        // The stack hangs from the top of the band the screen keeps at its foot. Over a bar it
        // clips there, across the whole window so a toast swiped away is cut only along the bar,
        // and a toast entering or leaving slides out from under the bar rather than across it.
        let viewport = window.viewport_size().height;
        let span = div()
            .region(Region::Toasts)
            .absolute()
            .top_0()
            .bottom_0()
            .left(left)
            .w(width)
            .flex()
            .flex_col()
            .justify_end()
            .items_center()
            .px(theme.metrics.pad * 2)
            .pb(clearance(cx))
            .child(
                div()
                    .id("toast-stack")
                    .landmark(Region::Toasts)
                    .key_context(TOASTS_CONTEXT)
                    // Escape on a toast's button hands the focus back to where it was.
                    .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                        match this.slots.iter().any(|slot| slot.focus.holds(window)) {
                            true => this.before.give_back(window, cx),
                            false => cx.propagate(),
                        }
                    }))
                    .relative()
                    .occlude()
                    .w(theme.font_size * WIDTH)
                    .max_w_full()
                    .h(height)
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| this.hover(*hovered, cx)))
                    .children(cards)
                    .when(self.swipe.is_some(), |stack| stack.child(self.tracker(cx))),
            );
        let band = div()
            .absolute()
            .bottom(bottom)
            .left_0()
            .right_0()
            .h(viewport)
            .when(footing.under, |this| this.overflow_hidden())
            .child(span);
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .h(viewport)
            .child(band)
    }
}

impl Slot {
    fn new(toast: state::Toast, cx: &App) -> Self {
        Self {
            toast,
            focus: ToastFocus::new(cx),
            height: None,
            index: 0,
            active: false,
            entered: false,
            leaving: false,
            flung: false,
            rise: Spring::at(0., PIXEL_REST),
            scale: Spring::at(1., LEVEL_REST),
            opacity: Spring::at(0., LEVEL_REST),
            shown: Spring::at(1., LEVEL_REST),
            clip: Spring::at(0., PIXEL_REST),
            drop: Spring::at(0., PIXEL_REST),
            sway: Spring::at(0., PIXEL_REST),
        }
    }

    /// Moves every value of the toast one frame on.
    fn step(&mut self, window: &Window, cx: &App) {
        for spring in [
            &mut self.rise,
            &mut self.scale,
            &mut self.opacity,
            &mut self.shown,
            &mut self.clip,
            &mut self.drop,
            &mut self.sway,
        ] {
            spring.step(window, cx);
        }
    }

    /// Whether a dismissed toast has faded out far enough to drop.
    fn gone(&self) -> bool {
        self.leaving && self.opacity.now() <= GONE
    }
}

impl Spring {
    /// A value resting at `at`. Until it is aimed somewhere the spring it moves on does not
    /// matter.
    fn at(at: f32, rest: f32) -> Self {
        Self {
            sprung: Sprung::at(at),
            target: at,
            config: Springs::RESPONSIVE,
            rest,
        }
    }

    fn now(&self) -> f32 {
        self.sprung.position()
    }

    /// Heads for `to` on `config` from wherever the value stands. It sets off already moving and
    /// slows into place, the way an ease-out curve does, rather than gathering speed first the
    /// way a spring let go from rest would, and keeps whatever speed a throw gave it on top.
    /// Aiming where it already heads changes nothing, so calling this every frame keeps one
    /// smooth run.
    fn aim(&mut self, to: f32, config: SpringConfig) {
        if to == self.target && config == self.config {
            return;
        }
        let carry = self.sprung.velocity() - self.ease();
        self.target = to;
        self.config = config;
        self.sprung.set_velocity(carry + self.ease());
    }

    /// Puts the value at `at` at once, resting there.
    fn jump(&mut self, at: f32) {
        self.sprung.jump(at);
        self.target = at;
    }

    /// Puts the value at `at` easing back to where it was aimed, moving `speed` units a second
    /// faster than that, as a toast let go of after a swipe. A hand that stopped before letting go
    /// leaves it easing straight back, and one thrown back towards the target carries at most as
    /// much speed as still lands there without passing it.
    fn launch(&mut self, at: f32, speed: f32) {
        self.sprung.jump(at);
        let gap = self.target - at;
        let most = (1. - ONSET) * self.config.canonical().0 * gap.abs();
        let speed = match speed * gap > 0. {
            true => speed.clamp(-most, most),
            false => speed,
        };
        self.sprung.set_velocity(speed + self.ease());
    }

    /// How fast the value sets off on a run from where it stands to its target: [`ONSET`] of the
    /// speed at which a critically damped spring closes the gap at an exponential rate.
    fn ease(&self) -> f32 {
        ONSET * self.config.canonical().0 * (self.target - self.now())
    }

    /// Moves the value one frame towards its target, asking for the next frame while it moves.
    /// It lands at once under reduced motion.
    fn step(&mut self, window: &Window, cx: &App) {
        self.sprung
            .follow(self.target, self.config, self.rest, window, cx);
    }
}

/// The toasts the stack draws out of the ones that are up. With nobody signed in, as on the
/// welcome screen, that is only a cleanup of this device, which belongs to no account: whatever
/// else is still up was said to the account that has just left, and may name what was theirs.
fn drawn(up: &[state::Toast], signed_out: bool) -> Vec<state::Toast> {
    up.iter()
        .filter(|toast| !signed_out || toast.is_device_retry())
        .cloned()
        .collect()
}

/// The space between the front toast and the top of the band the screen keeps at its foot.
fn clearance(cx: &Context<ToastStack>) -> Pixels {
    cx.theme().metrics.pad * 2
}

/// How fast a swiped toast was moving as it was let go at `now`, in pixels a second, read from
/// the last stretch of the drag up to the release. A hand that slowed before letting go throws
/// less, and one that stopped throws nothing.
fn thrown(trail: &[(Instant, Point<Pixels>)], now: Instant) -> Point<f32> {
    let start = trail.partition_point(|(at, _)| now.duration_since(*at) > TRAIL);
    let (Some((first, from)), Some((last, to))) = (trail[start..].first(), trail.last()) else {
        return Point::default();
    };
    if last.duration_since(*first) < TRAIL_SHORTEST {
        return Point::default();
    }
    let moved = *to - *from;
    let seconds = now.duration_since(*first).as_secs_f32();
    point(moved.x / px(1.) / seconds, moved.y / px(1.) / seconds)
}

/// Shrinks a drag the wrong way so the toast gives a little and then stiffens.
fn damped(moved: Pixels) -> Pixels {
    let distance = moved / px(1.);
    px(distance / (1.5 + distance.abs() / 20.))
}

/// Whether `action` does nothing but open `here`, the page already on screen.
fn leads_here(action: &ToastAction, here: &Destination) -> bool {
    action.only_opens
        && match action.target.clone() {
            None | Some(Target::Search(_)) => false,
            Some(target) => destination(target) == *here,
        }
}

fn destination(target: Target) -> Destination {
    match target {
        Target::Song(id) => Destination::Song(id),
        Target::Album(id) => Destination::Album(id),
        Target::Artist(id) => Destination::Artist(id),
        Target::Playlist(id) => Destination::Playlist(id),
        Target::MusicFolders => Destination::Settings(SettingsPage::MusicFolders),
        Target::Account => Destination::Settings(SettingsPage::Account),
        Target::Search(_) => Destination::Search,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn the_accounts_toasts_leave_the_welcome_screen_at_once(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            router::init(Destination::Home, cx);
        });
        let stack = cx.new(ToastStack::new);
        let fading = cx.update(|cx| {
            let failed = |key: &'static str, name: &'static str| {
                state::Toast::new(Outcome::Failed, key).name(name)
            };
            Toasts::post(failed("toast-import-failed", "Private mix"), cx);
            let fading = Toasts::post(failed("toast-restore-failed", "Another mix"), cx);
            let cleanup = failed("toast-linked-remove-failed", "YouTube Music")
                .action("trouble-retry", |_| {})
                .device_retry()
                .lasting();
            Toasts::post(cleanup, cx);
            fading
        });
        stack.update(cx, |stack, cx| {
            stack.sync(cx);
            assert_eq!(stack.slots.len(), 3);
            // all three have come fully into view, as a drawn frame leaves them
            for slot in &mut stack.slots {
                slot.opacity = Spring::at(1., LEVEL_REST);
            }
            // one of the account's toasts is already fading out as the account signs out
            Toasts::close(fading, cx);
            stack.sync(cx);
            assert_eq!(stack.slots.len(), 3);
            assert!(stack.slots.iter().any(|slot| slot.leaving));

            stack.over_welcome(true, cx);
            stack.sync(cx);
            let left: Vec<String> = stack
                .slots
                .iter()
                .map(|slot| slot.toast.key.to_string())
                .collect();
            assert_eq!(left, ["toast-linked-remove-failed"]);
        });
    }

    #[gpui::test]
    fn a_toast_held_when_its_stack_goes_runs_out_on_its_own(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            router::init(Destination::Home, cx);
        });
        let stack = cx.new(ToastStack::new);
        let undo = cx.update(|cx| {
            let removed = state::Toast::new(Outcome::Plain, "toast-queue-cleared");
            Toasts::post(removed.undo(|_| {}), cx)
        });
        let held = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                let toasts = Toasts::entity(cx);
                let shown = toasts.read(cx).shown();
                shown
                    .iter()
                    .find(|toast| toast.id == undo)
                    .map(state::Toast::is_held)
            })
        };
        stack.update(cx, |stack, cx| {
            stack.sync(cx);
            // the keyboard is on Undo, which stops the toast's clock
            stack.release_to(vec![undo], cx);
        });
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert_eq!(held(cx), Some(true));

        // the window closes into the tray and its stack goes with it, still holding
        drop(stack);
        cx.update(|_| {});
        cx.run_until_parked();
        assert_eq!(held(cx), Some(false));

        // with nobody touching anything, the toast is gone once its ten seconds are up
        cx.executor().advance_clock(Duration::from_secs(9));
        cx.run_until_parked();
        assert_eq!(held(cx), Some(false));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(held(cx), None);

        // and the stack of the window opened again holds nothing it did not take itself
        let again = cx.update(|cx| Toasts::post(state::Toast::new(Outcome::Plain, "plain"), cx));
        let stack = cx.new(ToastStack::new);
        stack.update(cx, |stack, cx| {
            stack.sync(cx);
            assert!(stack.held.is_empty());
        });
        let running = cx.update(|cx| {
            let toasts = Toasts::entity(cx);
            let shown = toasts.read(cx).shown();
            shown
                .iter()
                .any(|toast| toast.id == again && !toast.is_held())
        });
        assert!(running);
    }

    #[gpui::test]
    fn a_toast_dropped_from_the_welcome_screen_is_not_left_held(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            router::init(Destination::Home, cx);
        });
        let stack = cx.new(ToastStack::new);
        let import = cx.update(|cx| {
            let import = state::Toast::new(Outcome::Failed, "toast-import-failed");
            Toasts::post(import.name("Private mix"), cx)
        });
        let held = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                let toasts = Toasts::entity(cx);
                let shown = toasts.read(cx).shown();
                shown
                    .iter()
                    .find(|toast| toast.id == import)
                    .map(state::Toast::is_held)
            })
        };
        stack.update(cx, |stack, cx| {
            stack.sync(cx);
            // the pointer rests on the toast, which stops its clock
            stack.release_to(vec![import], cx);
        });
        assert_eq!(held(cx), Some(true));

        // the account signs out with no cleanup toast up: the stack over the welcome is empty
        stack.update(cx, |stack, cx| {
            stack.over_welcome(true, cx);
            stack.sync(cx);
            assert!(stack.slots.is_empty());
            assert!(stack.held.is_empty());
        });
        // the plain message is still up for the next account, with its clock running again
        assert_eq!(held(cx), Some(false));

        stack.update(cx, |stack, cx| {
            stack.over_welcome(false, cx);
            stack.sync(cx);
            assert_eq!(stack.slots.len(), 1);
        });
        assert_eq!(held(cx), Some(false));
    }

    #[test]
    fn the_welcome_screen_shows_only_cleanups_of_this_device() {
        let cleanup = || {
            state::Toast::new(Outcome::Failed, "toast-linked-remove-failed")
                .name("YouTube Music")
                .action("trouble-retry", |_| {})
                .device_retry()
                .lasting()
        };
        // what a failed import leaves up for a moment names the listener's playlist
        let import =
            || state::Toast::new(Outcome::Failed, "toast-import-failed").name("Private mix");
        let up = [import(), cleanup()];

        let signed_in: Vec<_> = drawn(&up, false);
        assert_eq!(signed_in.len(), 2);

        let welcome = drawn(&up, true);
        let [only] = welcome.as_slice() else {
            panic!("the welcome screen draws {} toasts", welcome.len());
        };
        assert_eq!(only.key.as_ref(), "toast-linked-remove-failed");
        assert!(only.action.is_some());
    }
}
