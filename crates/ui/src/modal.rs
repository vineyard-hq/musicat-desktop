use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, FocusHandle, FontWeight, Global, MouseButton,
    Pixels, Point, ScrollEvent, SharedString, StyleRefinement, Subscription, WeakEntity, Window,
    WindowId, anchored, deferred, div, point, px,
};

use crate::button::Button;
use crate::form::{FORM_CONTEXT, NextField, PreviousField, Submit, step_focus};
use crate::input::FocusAfterFrame as _;
use crate::linger::Linger;
use crate::menu::{ESCAPE_KEY, menu_open};
use crate::metrics::{Rounding, Text, snapped};
use crate::motion::Rising as _;
use crate::scrollbar::Scrollbar;
use crate::scroller::MiddleScrolling as _;
use crate::shield::Shield;
use crate::theme::ActiveTheme as _;
use crate::window_drag::{CaptionButtons, WindowDrag as _};

/// How many covers wide a dialog is.
const WIDTH: f32 = 2.75;
/// How far the close button sits from the top and the end of the dialog. Its cross then sits
/// as far in as a small button's padding takes it.
const CLOSE_INSET: Pixels = px(11.);
/// How much of the close button shows until the pointer comes to it.
const CLOSE_FADE: f32 = 0.7;
/// How many times the theme radius a dialog's corners take. A surface this large reads square at
/// the radius a button uses, and scaling it keeps a dialog square when corners are set to square.
/// The scaled radius never passes what Rounded gives, since Round doubled bulges a dialog.
const ROUNDING: f32 = 2.;
/// How far down the room under the title bar a dialog that grows keeps its top, as a share of
/// that room's height.
const GROWING_TOP: f32 = 0.15;

/// The key context every dialog stands in, so the window's own shortcuts keep their keys off
/// the controls inside it: a key a dialog's control has no use for reaches nothing behind it.
pub const DIALOG_CONTEXT: &str = "Dialog";

type Dismiss = Rc<dyn Fn(&(), &mut Window, &mut App)>;

/// Holds a dialog's own focus handle and the handle focused before it opened, restoring focus
/// when the dialog closes.
pub struct ModalFocus {
    handle: FocusHandle,
    restore: Option<FocusHandle>,
    shown: bool,
}

impl ModalFocus {
    pub fn new(cx: &App) -> Self {
        Self {
            handle: cx.focus_handle(),
            restore: None,
            shown: false,
        }
    }

    pub fn handle(&self) -> &FocusHandle {
        &self.handle
    }

    /// Saves the current focus and focuses the dialog's handle after the frame draws, once per
    /// opening.
    pub fn enter(&mut self, window: &mut Window, cx: &mut App) {
        let handle = self.handle.clone();
        self.enter_with(&handle, window, cx);
    }

    /// Saves the current focus and focuses `target` after the frame draws, once per opening.
    pub fn enter_with(&mut self, target: &FocusHandle, window: &mut Window, cx: &mut App) {
        if !self.shown {
            self.restore = window.focused(cx);
            target.focus_after_frame(window, cx);
            self.shown = true;
        }
    }

    /// Saves the current focus and focuses the dialog's handle at once, for callers outside
    /// render.
    pub fn take_own(&mut self, window: &mut Window, cx: &mut App) {
        let handle = self.handle.clone();
        self.take(&handle, window, cx);
    }

    /// Saves the current focus and focuses `target` at once, for callers outside render. A
    /// dialog already open keeps the focus it saved when it opened, so one that turns into
    /// another still hands focus back to where the listener started.
    pub fn take(&mut self, target: &FocusHandle, window: &mut Window, cx: &mut App) {
        if !self.shown {
            self.restore = window.focused(cx);
        }
        window.focus(target, cx);
        self.shown = true;
    }

    /// Hands focus back at once, for click and action handlers outside render.
    pub fn release(&mut self, window: &mut Window, cx: &mut App) {
        if let Some(focus) = self.restore.take() {
            window.focus(&focus, cx);
        }
        self.shown = false;
    }

    /// Drops any saved focus without moving focus, for resets that run without a window.
    pub fn clear(&mut self) {
        self.restore = None;
        self.shown = false;
    }

    /// Hands focus back after the frame draws when the dialog closed outside a handler, returning
    /// whether it had been open.
    pub fn leave(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if !self.shown {
            return false;
        }
        self.shown = false;
        if let Some(focus) = self.restore.take() {
            focus.focus_after_frame(window, cx);
        }
        true
    }
}

thread_local! {
    /// The mark of the dialog rendered last. Dialogs render in the order they stack, so the one
    /// holding this mark is the topmost.
    static LATEST: Cell<u64> = const { Cell::new(0) };
}

/// Closes a dialog on escape, wherever the key focus is. It lives in the dialog's element state,
/// so it goes away with the dialog. Only the topmost dialog answers, and an open menu over it
/// takes the escape first.
struct EscapeGuard {
    mark: Rc<Cell<u64>>,
    dismiss: Rc<RefCell<Option<Dismiss>>>,
    _keys: Subscription,
}

impl EscapeGuard {
    fn new(window: WindowId, cx: &mut Context<Self>) -> Self {
        let mark = Rc::new(Cell::new(0));
        let dismiss: Rc<RefCell<Option<Dismiss>>> = Rc::default();
        let keys = cx.intercept_keystrokes({
            let (mark, dismiss) = (mark.clone(), dismiss.clone());
            move |event, target, cx| {
                let keystroke = &event.keystroke;
                if keystroke.key != ESCAPE_KEY
                    || keystroke.modifiers.modified()
                    || target.window_handle().window_id() != window
                    || LATEST.with(Cell::get) != mark.get()
                    || menu_open(cx)
                {
                    return;
                }
                let Some(dismiss) = dismiss.borrow().clone() else {
                    return;
                };
                cx.stop_propagation();
                dismiss(&(), target, cx);
            }
        });
        Self {
            mark,
            dismiss,
            _keys: keys,
        }
    }
}

/// Lives in a modal's element state for as long as the modal is drawn: its own focus, the
/// controls Tab walks and which of them last held the focus, so a control that goes away while
/// it holds the focus hands it to another control of the dialog rather than to the page behind.
#[derive(Default)]
struct Drawn {
    focus: Option<FocusHandle>,
    order: Vec<FocusHandle>,
    /// The place in `order` of the control that last held the focus.
    held: Option<usize>,
}

/// The modals currently drawn in each window, kept as weak handles to their element state so a
/// modal that stops rendering drops out automatically.
#[derive(Default)]
struct OpenModals(Vec<(WindowId, WeakEntity<Drawn>)>);

impl Global for OpenModals {}

#[derive(Default)]
struct Bars(HashMap<ElementId, Entity<Scrollbar>>);

impl Global for Bars {}

/// How much of the window's foot a bar standing along it covers, such as the player bar, which
/// a growing modal stops above.
#[derive(Default)]
struct Floor(Pixels);

impl Global for Floor {}

fn bar(id: &ElementId, cx: &mut App) -> Entity<Scrollbar> {
    if let Some(known) = cx.try_global::<Bars>().and_then(|bars| bars.0.get(id)) {
        return known.clone();
    }
    let bar = cx.new(|_| Scrollbar::inset());
    cx.default_global::<Bars>()
        .0
        .insert(id.clone(), bar.clone());
    bar
}

#[derive(IntoElement)]
pub struct Modal {
    base: Div,
    id: ElementId,
    title: SharedString,
    detail: Option<SharedString>,
    body: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    aside: Option<AnyElement>,
    focus: Option<FocusHandle>,
    /// The fields and answers Tab walks, in order, from wherever the focus is in the modal.
    order: Vec<FocusHandle>,
    dismiss: Option<Dismiss>,
    escape: Option<Dismiss>,
    submit: Option<Dismiss>,
    close_button: bool,
    pane: Option<AnyElement>,
    scrim: Option<gpui::Hsla>,
    window_inset: Option<Pixels>,
    grows: bool,
}

impl Modal {
    #[track_caller]
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            base: div(),
            id: id.into(),
            title: title.into(),
            detail: None,
            body: Vec::new(),
            actions: Vec::new(),
            aside: None,
            focus: None,
            order: Vec::new(),
            dismiss: None,
            escape: None,
            submit: None,
            close_button: false,
            pane: None,
            scrim: None,
            window_inset: None,
            grows: false,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Uses a caller-provided theme color for the scrim, including over the title bar.
    pub fn scrim(mut self, color: gpui::Hsla) -> Self {
        self.scrim = Some(color);
        self
    }

    /// Sets the space between the window edges and the dialog's frame.
    pub fn window_inset(mut self, inset: Pixels) -> Self {
        self.window_inset = Some(inset);
        self
    }

    /// Keeps the dialog's top in one place, a little way under the title bar, rather than
    /// centring it, so a dialog whose body grows or shrinks as the listener types, such as one
    /// that shows what a pasted link names, grows downwards instead of jumping.
    /// It grows no further than the room above the bar along the window's foot that
    /// [`Modal::set_floor`] gives, and its body scrolls past that with the answers kept in view.
    pub fn grows(mut self) -> Self {
        self.grows = true;
        self
    }

    /// Tells growing modals how much of the window's foot a bar along it covers, such as the
    /// player bar, so they stop above it. The app calls it whenever that bar's height changes.
    pub fn set_floor(floor: Pixels, cx: &mut App) {
        let floor = floor.max(Pixels::ZERO);
        if cx.try_global::<Floor>().map(|held| held.0) != Some(floor) {
            cx.set_global(Floor(floor));
        }
    }

    pub fn child(mut self, body: impl IntoElement) -> Self {
        self.body.push(body.into_any_element());
        self
    }

    /// Adds an answer to the row along the bottom, which stands as tall as a text field and
    /// outlines a ghost button.
    pub fn action(mut self, action: Button) -> Self {
        self.actions.push(action.answer().into_any_element());
        self
    }

    /// Puts `aside` at the start of the row along the bottom, apart from the answers at its end,
    /// for a choice that goes with them such as a checkbox.
    pub fn aside(mut self, aside: impl IntoElement) -> Self {
        self.aside = Some(aside.into_any_element());
        self
    }

    /// Draws a cross in the top corner, which dismisses the modal the same way clicking
    /// outside it does. For a modal the user is meant to be able to walk away from without
    /// reading the buttons.
    pub fn close_button(mut self) -> Self {
        self.close_button = true;
        self
    }

    /// Fills the panel with `pane` in place of the title row, the scrolling body, the action row
    /// and the close button, for a dialog that lays out its own inside, as settings do with their
    /// categories beside their pages. The title still names the dialog for screen readers, and
    /// the scrim, escape and entrance stay the modal's. Give the panel a size with `w` and `h`.
    pub fn pane(mut self, pane: impl IntoElement) -> Self {
        self.pane = Some(pane.into_any_element());
        self
    }

    /// Tracks `focus` in the form key context, routing Dismiss to `on_dismiss` and Submit to
    /// `on_submit` even while no field inside holds focus.
    pub fn focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    /// Overrides the Escape key for dialogs where it can cancel an edit. Clicks outside the
    /// dialog and the close button still use `on_dismiss`.
    pub fn on_escape(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.escape = Some(Rc::new(handler));
        self
    }

    /// The fields and answers Tab and Shift-Tab walk, in reading order, wrapping at either end.
    /// A form inside that lists the same answers after its fields hands the focus on to them, and
    /// from an answer the modal hands it on, since the answers sit outside any form. Needs
    /// `focus`, which puts the modal in the form context Tab is bound in.
    pub fn tab_order(mut self, order: impl IntoIterator<Item = FocusHandle>) -> Self {
        self.order.extend(order);
        self
    }

    pub fn on_dismiss(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.dismiss = Some(Rc::new(handler));
        self
    }

    /// Runs `handler` when Enter is pressed while the modal holds focus.
    pub fn on_submit(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.submit = Some(Rc::new(handler));
        self
    }

    /// Sends the body of an open modal back to the top, for a caller that swapped its content.
    pub fn rewind(id: impl Into<ElementId>, cx: &mut App) {
        let id = id.into();
        let Some(bar) = cx
            .try_global::<Bars>()
            .and_then(|bars| bars.0.get(&id).cloned())
        else {
            return;
        };
        bar.read(cx).scroll().set_offset(Point::default());
    }

    /// Gives the focus to the topmost dialog drawn in `window` after the control holding it went
    /// away or was turned off, answering whether there was a dialog to take it. The control that
    /// now stands where the lost one stood in the dialog's Tab order takes it, or the last when
    /// it stood last, and a dialog without one takes it itself. The window's focus-lost handler
    /// asks this before it falls back to the page, which a dialog's keys never reach.
    pub fn recover_focus(window: &mut Window, cx: &mut App) -> bool {
        let at = window.window_handle().window_id();
        let Some(drawn) = cx.try_global::<OpenModals>().and_then(|open| {
            open.0
                .iter()
                .rev()
                .filter(|(window, _)| *window == at)
                .find_map(|(_, drawn)| drawn.upgrade())
        }) else {
            return false;
        };
        let drawn = drawn.read(cx);
        // a dialog that closed in the frame just drawn is still listed until another opens, and
        // its controls, drawn no more, would leave the keyboard on nothing
        let next = heir(drawn.held, drawn.order.len())
            .and_then(|place| drawn.order.get(place))
            .or(drawn.focus.as_ref())
            .filter(|next| next.is_rendered(window))
            .cloned();
        match next {
            Some(next) => {
                window.focus(&next, cx);
                true
            }
            None => false,
        }
    }

    /// Whether any modal is currently drawn in `window`, with or without a focus handle.
    pub fn any_open(window: &Window, cx: &App) -> bool {
        let window = window.window_handle().window_id();
        cx.try_global::<OpenModals>().is_some_and(|open| {
            open.0
                .iter()
                .any(|(at, drawn)| *at == window && drawn.upgrade().is_some())
        })
    }
}

impl Styled for Modal {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = *cx.theme();
        let room = theme.metrics.inset;
        let gap = theme.metrics.pad * 2.;
        let heading = theme.text(Text::Heading);
        let Self {
            mut base,
            id,
            title,
            detail,
            body,
            actions,
            aside,
            focus,
            order,
            dismiss,
            escape,
            submit,
            close_button,
            pane,
            scrim,
            window_inset,
            grows,
        } = self;
        let scrim = scrim.unwrap_or(theme.overlay);
        let window_inset = window_inset.unwrap_or(theme.metrics.inset);
        let floor = cx
            .try_global::<Floor>()
            .map_or(Pixels::ZERO, |floor| floor.0);
        let outside = dismiss.clone();
        let window_id = window.window_handle().window_id();
        let drawn = window.use_keyed_state(
            ElementId::NamedChild(Arc::new(id.clone()), "open".into()),
            cx,
            |_, _| Drawn::default(),
        );
        let held = order
            .iter()
            .position(|control| control.contains_focused(window, cx));
        drawn.update(cx, |drawn, _| {
            drawn.focus = focus.clone();
            drawn.order = order.clone();
            // a control that left keeps its place, which its heir now holds
            if held.is_some() {
                drawn.held = held;
            }
        });
        track_open(window_id, drawn.downgrade(), cx);
        let mark = LATEST.with(|latest| {
            latest.set(latest.get() + 1);
            latest.get()
        });
        if let Some(dismiss) = escape.or_else(|| dismiss.clone()) {
            let guard = window.use_keyed_state(
                ElementId::NamedChild(Arc::new(id.clone()), "escape".into()),
                cx,
                |_, cx| EscapeGuard::new(window_id, cx),
            );
            let guard = guard.read(cx);
            guard.mark.set(mark);
            *guard.dismiss.borrow_mut() = Some(dismiss);
        }
        // with no action row under it the body carries the bottom padding itself, so the
        // panel is inset by the same amount all the way round. Above an action row it keeps
        // enough of it that the focus ring of a field at its foot is not cut off by the
        // scrolling body, and the row takes the rest.
        let tail = match actions.is_empty() {
            true => room,
            false => theme.metrics.pad,
        };
        let close = dismiss.clone().filter(|_| close_button);
        let overrides = std::mem::take(base.style());
        let scroller = bar(&id, cx);
        scroller.read(cx).sync();
        let body_id = SharedString::from(format!("modal-body-{id:?}"));
        // The panel carries its own node named for the title, since nothing
        // else in the frame has both an id and a role.
        let name = title.clone();
        let about = detail.clone();

        // The window is the modal's frame, not the pane that raised it: anchored to window
        // coordinates and deferred, so a page with chrome floating over it cannot cover the
        // modal or crop it. The scrim dims the title bar with the rest of the window, and the
        // panel centres in the room under the bar.
        let chrome = snapped(theme.metrics.title_bar, window);
        let viewport = window.viewport_size();
        let frame = div()
            .w(viewport.width)
            .h(viewport.height)
            .p(window_inset)
            .pt(chrome + window_inset)
            .flex()
            .map(|frame| match grows {
                true => frame
                    .items_start()
                    .pt(chrome + window_inset + (viewport.height - chrome) * GROWING_TOP)
                    .pb(window_inset + floor),
                false => frame.items_center(),
            })
            .justify_center()
            // The scrim and the panel leave separately. The panel shrinks a little as it fades,
            // and a scrim shrinking with it would bare the window's edges.
            .child(
                Linger::new(
                    ElementId::NamedChild(Arc::new(id.clone()), "scrim".into()),
                    div()
                        .absolute()
                        .inset_0()
                        .child(
                            Shield::new(id.clone())
                                .absolute()
                                .top(chrome)
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .bg(scrim)
                                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                    cx.stop_propagation();
                                    if let Some(outside) = &outside {
                                        outside(&(), window, cx);
                                    }
                                }),
                        )
                        .child(title_band(&id, chrome, scrim, window, cx)),
                )
                .fading(),
            )
            .child({
                let leaving = ElementId::NamedChild(Arc::new(id.clone()), "leave".into());
                let panel = base
                    .id((id, "panel"))
                    .role(gpui::accesskit::Role::Dialog)
                    .aria_label(name)
                    .when_some(about, |this, detail| this.aria_description(detail))
                    .relative()
                    .occlude()
                    .w(theme.metrics.cover * WIDTH)
                    .max_w_full()
                    .max_h_full()
                    .flex()
                    .flex_col()
                    .rounded(corners(theme.radius))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .overflow_hidden();
                let mut panel = match pane {
                    Some(pane) => panel.child(
                        div()
                            .relative()
                            .flex()
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .child(pane),
                    ),
                    None => panel
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_start()
                                .gap_2()
                                .pl(room)
                                .pt(room)
                                // the title keeps clear of the close button in the corner
                                .pr(match close.is_some() {
                                    true => CLOSE_INSET + theme.metrics.control_small + gap,
                                    false => room,
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_1()
                                        .min_w_0()
                                        .flex_col()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_size(heading)
                                                .line_height(heading)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(title),
                                        )
                                        .when_some(detail, |this, detail| {
                                            // a node of its own, so the message reads where the
                                            // dialog's description goes unread
                                            this.child(
                                                div()
                                                    .id("modal-detail")
                                                    .role(gpui::accesskit::Role::Label)
                                                    .aria_value(detail.clone())
                                                    .text_size(theme.text(Text::Body))
                                                    .text_color(theme.muted_foreground)
                                                    .child(detail),
                                            )
                                        }),
                                ),
                        )
                        .children(close.map(|close| {
                            div()
                                .absolute()
                                .top(CLOSE_INSET)
                                .right(CLOSE_INSET)
                                .opacity(CLOSE_FADE)
                                .hover(|this| this.opacity(1.))
                                .child(
                                    Button::new("modal-close")
                                        .icon("icons/x.svg")
                                        .small()
                                        .ghost()
                                        .hoverless()
                                        .tooltip("common-dismiss")
                                        .on_click(move |_, window, cx| close(&(), window, cx)),
                                )
                        }))
                        .when(!body.is_empty(), |this| {
                            this.child(
                                div()
                                    .relative()
                                    .flex()
                                    .flex_1()
                                    .w_full()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .middle_scroll(&scroller)
                                            .id(body_id.clone())
                                            .flex()
                                            .flex_col()
                                            .flex_1()
                                            .w_full()
                                            .min_w_0()
                                            .min_h_0()
                                            .gap(gap)
                                            .px(room)
                                            .pt(room)
                                            .pb(tail)
                                            .overflow_y_scroll()
                                            .track_scroll(scroller.read(cx).scroll())
                                            .on_scroll({
                                                let gliding = scroller.clone();
                                                move |event: &ScrollEvent, window, cx| {
                                                    if event.delta.precise() {
                                                        return;
                                                    }
                                                    gliding.update(cx, |bar, _| bar.nudge(window));
                                                }
                                            })
                                            .children(
                                                body.into_iter()
                                                    .map(|child| div().flex_none().child(child)),
                                            ),
                                    )
                                    .child(scroller.clone()),
                            )
                        })
                        .when(!actions.is_empty(), |this| {
                            this.child(
                                // the answers wrap onto a second line rather than run past the
                                // dialog's edge when a long translation or a third one leaves
                                // no room
                                div()
                                    .flex()
                                    .flex_none()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_end()
                                    .gap_2()
                                    .px(room)
                                    .pb(room)
                                    .pt(room - tail)
                                    .when_some(aside, |row, aside| {
                                        row.child(div().flex_1().min_w_0().child(aside))
                                    })
                                    .children(actions),
                            )
                        }),
                };
                panel.style().refine(&overrides);
                Linger::new(leaving, panel.rising("modal-rise"))
            });

        let popup = div().key_context(DIALOG_CONTEXT).child(deferred(
            anchored()
                .position(point(Pixels::ZERO, Pixels::ZERO))
                .child(frame),
        ));
        match focus {
            Some(focus) => div()
                .absolute()
                .inset_0()
                .key_context(FORM_CONTEXT)
                .track_focus(&focus)
                .when(!order.is_empty(), |this| {
                    let order = Rc::new(order);
                    let back = order.clone();
                    this.on_action(move |_: &NextField, window, cx| {
                        step_focus(&order, 1, window, cx)
                    })
                    .on_action(move |_: &PreviousField, window, cx| {
                        step_focus(&back, -1, window, cx)
                    })
                })
                .when_some(dismiss, |this, dismiss| {
                    this.on_action(move |_: &crate::Dismiss, window, cx| {
                        cx.stop_propagation();
                        dismiss(&(), window, cx);
                    })
                })
                .when_some(submit, |this, submit| {
                    this.on_action(move |_: &Submit, window, cx| {
                        cx.stop_propagation();
                        submit(&(), window, cx);
                    })
                })
                .child(popup)
                .into_any_element(),
            None => popup.into_any_element(),
        }
    }
}

/// The scrim over the title bar, `height` tall. It moves the window as the bar under it does, so
/// a dialog never pins the window in place, and it neither dismisses the dialog nor lets a press
/// through to the bar's buttons. Windows' caption buttons stay uncovered and keep working.
fn title_band(
    id: &ElementId,
    height: Pixels,
    scrim: gpui::Hsla,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let caption = CaptionButtons::room(height, window, cx);
    let gap = |leading: bool| {
        caption
            .filter(|(side, _)| *side == leading)
            .map(|(_, width)| div().flex_none().w(width).h_full().bg(scrim))
    };
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(height)
        .flex()
        .children(gap(true))
        .child(
            div()
                .id(ElementId::NamedChild(Arc::new(id.clone()), "band".into()))
                .flex_1()
                .h_full()
                .bg(scrim)
                .occlude()
                .window_drag(
                    ElementId::NamedChild(Arc::new(id.clone()), "band-grab".into()),
                    window,
                    cx,
                )
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation()),
        )
        .children(gap(false))
        .into_any_element()
}

/// The place in a dialog's Tab order of `count` controls that takes the focus from the control
/// that stood at `held` and went away: the one now standing there, the last when it stood last,
/// and the first when none held it. None for a dialog with no controls to walk.
fn heir(held: Option<usize>, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(held.unwrap_or(0).min(last))
}

/// Records `drawn` as an open modal in `window` and prunes any modals that stopped rendering.
fn track_open(window: WindowId, drawn: WeakEntity<Drawn>, cx: &mut App) {
    let open = cx.default_global::<OpenModals>();
    open.0.retain(|(_, existing)| existing.upgrade().is_some());
    if !open
        .0
        .iter()
        .any(|(at, existing)| *at == window && *existing == drawn)
    {
        open.0.push((window, drawn));
    }
}

/// The corner radius of a large floating surface for a theme radius: `ROUNDING` times it, capped
/// at what the Rounded setting gives. Dialogs, toasts and notices share it, so they round alike.
pub fn corners(radius: Pixels) -> Pixels {
    (radius * ROUNDING).min(Rounding::Rounded.radius() * ROUNDING)
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::Theme;

    #[test]
    fn a_dialog_control_that_goes_away_hands_the_focus_to_the_one_now_in_its_place() {
        // Remove cover stood second of four and went: the third, now second, takes the focus
        assert_eq!(heir(Some(1), 3), Some(1));
        // the last control went, so the one before it takes the focus
        assert_eq!(heir(Some(3), 3), Some(2));
        assert_eq!(heir(None, 3), Some(0));
        // with no controls left, the dialog keeps the focus itself
        assert_eq!(heir(Some(0), 0), None);
    }

    /// Draws up to two focusless modals while `first` and `second` are true.
    struct Host {
        first: bool,
        second: bool,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .when(self.first, |this| {
                    this.child(Modal::new("clear-history", "Clear history"))
                })
                .when(self.second, |this| {
                    this.child(Modal::new("second-modal", "Second"))
                })
        }
    }

    #[gpui::test]
    fn escape_override_leaves_scrim_clicks_to_dismiss(cx: &mut TestAppContext) {
        #[derive(Default)]
        struct Editor {
            cancelled: bool,
            dismissed: bool,
        }

        impl Render for Editor {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                Modal::new("editor", "Edit")
                    .on_escape(cx.listener(|this, _, _, _| this.cancelled = true))
                    .on_dismiss(cx.listener(|this, _, _, _| this.dismissed = true))
            }
        }

        cx.update(|cx| cx.set_global(Theme::dark()));
        let (editor, cx) = cx.add_window_view(|_, _| Editor::default());
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        editor.read_with(cx, |editor, _| {
            assert!(editor.cancelled);
            assert!(!editor.dismissed);
        });

        let outside = cx.update(|window, cx| {
            point(
                cx.theme().metrics.inset / 2.,
                window.viewport_size().height / 2.,
            )
        });
        cx.simulate_click(outside, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(editor.read_with(cx, |editor, _| editor.dismissed));
    }

    #[gpui::test]
    async fn modal_any_open_tracks_focusless_and_stacked_modals(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let (host, cx) = cx.add_window_view(|_, _| Host {
            first: false,
            second: false,
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| Modal::any_open(window, cx)));

        host.update(cx, |host, cx| {
            host.first = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, cx| {
            let has_form = window
                .context_stack()
                .iter()
                .any(|context| context.contains(FORM_CONTEXT));
            !has_form && Modal::any_open(window, cx)
        }));

        host.update(cx, |host, cx| {
            host.second = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, cx| Modal::any_open(window, cx)));

        host.update(cx, |host, cx| {
            host.second = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, cx| Modal::any_open(window, cx)));

        host.update(cx, |host, cx| {
            host.first = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| Modal::any_open(window, cx)));
    }

    /// A page with a button behind a dialog that lays out its own pane, as settings do, which
    /// walks Tab within the pane alone.
    struct Paned {
        main: FocusHandle,
        behind: FocusHandle,
        pane: FocusHandle,
        first: FocusHandle,
        second: FocusHandle,
        open: bool,
    }

    impl Render for Paned {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            use crate::{TabThroughWindow as _, TabsWithin as _};
            div()
                .size_full()
                .track_focus(&self.main)
                .key_context("Paned")
                .tabs_through_window()
                .child(
                    Button::new("behind")
                        .label("Behind")
                        .reachable()
                        .focus(&self.behind),
                )
                .when(self.open, |this| {
                    this.child(
                        Modal::new("paned", "Paned").pane(
                            div()
                                .size_full()
                                .track_focus(&self.pane)
                                .tabs_within(&self.pane)
                                .child(
                                    Button::new("first")
                                        .label("First")
                                        .reachable()
                                        .focus(&self.first),
                                )
                                .child(
                                    Button::new("second")
                                        .label("Second")
                                        .reachable()
                                        .focus(&self.second),
                                ),
                        ),
                    )
                })
        }
    }

    #[gpui::test]
    fn tab_from_the_stop_a_dialog_opens_on_stays_inside_it(cx: &mut TestAppContext) {
        use crate::{FocusAfterFrame as _, NextField, PreviousField};
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            cx.bind_keys([
                gpui::KeyBinding::new("tab", NextField, Some("Paned")),
                gpui::KeyBinding::new("shift-tab", PreviousField, Some("Paned")),
            ]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Paned {
            main: cx.focus_handle(),
            behind: cx.focus_handle().tab_stop(true),
            pane: cx.focus_handle(),
            first: cx.focus_handle().tab_stop(true),
            second: cx.focus_handle().tab_stop(true),
            open: false,
        });
        let (behind, first, second) = view.read_with(cx, |view, _| {
            (view.behind.clone(), view.first.clone(), view.second.clone())
        });
        cx.update(|window, cx| window.focus(&behind, cx));
        cx.run_until_parked();
        // the dialog opens and takes the keyboard on its first stop once it is drawn
        view.update_in(cx, |view, window, cx| {
            view.open = true;
            view.first.focus_after_frame(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, _| first.is_focused(window)));
        for _ in 0..3 {
            cx.simulate_keystrokes("tab");
            cx.run_until_parked();
            let inside =
                cx.update(|window, _| first.is_focused(window) || second.is_focused(window));
            assert!(inside, "tab left the dialog");
        }
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert!(cx.update(|window, _| first.is_focused(window) || second.is_focused(window)));
    }
}
