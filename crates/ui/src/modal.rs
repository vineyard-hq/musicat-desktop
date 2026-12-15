use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, FocusHandle, FontWeight, Global, KeyContext,
    MouseButton, Pixels, Point, ScrollEvent, SharedString, StyleRefinement, Subscription,
    WeakEntity, Window, WindowId, anchored, deferred, div, point, px,
};

use crate::button::Button;
use crate::form::{FORM_CONTEXT, Submit};
use crate::input::{FocusAfterFrame as _, FocusFallback};
use crate::linger::Linger;
use crate::menu::{ESCAPE_KEY, menu_open};
use crate::metrics::{Rounding, Text, snapped};
use crate::motion::Rising as _;
use crate::reach::{NextControl, PreviousControl};
use crate::scrollbar::Scrollbar;
use crate::scroller::MiddleScrolling as _;
use crate::shield::Shield;
use crate::theme::ActiveTheme as _;
use crate::window_drag::{CaptionButtons, WindowDrag as _};

/// The key context of an open dialog, where Tab walks the dialog's own controls.
pub const DIALOG_CONTEXT: &str = "Dialog";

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

/// Lives in a modal's element state for as long as the modal is drawn, with the focus handle
/// whose subtree holds the dialog's controls.
struct Drawn {
    /// The id the dialog was drawn under, so a caller can ask whether it is on top.
    id: ElementId,
    own: FocusHandle,
    /// The caller's focus handle, which stands for the dialog when it has one.
    given: RefCell<Option<FocusHandle>>,
    /// Where focus was before a dialog that has no focus of its own took it, handed back when
    /// the dialog closes. A caller's focus handle restores focus itself.
    opener: RefCell<Option<FocusHandle>>,
    /// Whether focus was inside the dialog when it last drew, so its closing settles the
    /// keyboard.
    held: Cell<bool>,
    /// Whether the dialog has drawn before, so it takes the keyboard only as it opens.
    shown: Cell<bool>,
    /// The `LATEST` mark of the frame that drew it last. Dialogs draw in the order they stack,
    /// so the highest mark is the one on top, however the dialogs came to open.
    mark: Cell<u64>,
}

impl Drawn {
    /// The focus handle whose subtree holds the dialog's controls.
    fn scope(&self) -> FocusHandle {
        self.given
            .borrow()
            .clone()
            .unwrap_or_else(|| self.own.clone())
    }
}

/// The modals currently drawn in each window, kept as weak handles to their element state so a
/// modal that stops rendering drops out automatically.
#[derive(Default)]
struct OpenModals(Vec<(WindowId, WeakEntity<Drawn>)>);

impl Global for OpenModals {}

#[derive(Default)]
struct Bars(HashMap<ElementId, Entity<Scrollbar>>);

impl Global for Bars {}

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
    dismiss: Option<Dismiss>,
    submit: Option<Dismiss>,
    close_button: bool,
    pane: Option<AnyElement>,
    scrim: Option<gpui::Hsla>,
    window_inset: Option<Pixels>,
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
            dismiss: None,
            submit: None,
            close_button: false,
            pane: None,
            scrim: None,
            window_inset: None,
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

    /// Moves the keyboard to the next control of the topmost dialog in `window`, or with
    /// `forward` false the one before, wrapping inside the dialog. Focus outside it moves in.
    /// With no control to reach, focus rests on the dialog itself.
    pub fn step(forward: bool, window: &mut Window, cx: &mut App) {
        let Some(drawn) = topmost(window, cx) else {
            return;
        };
        let scope = drawn.read(cx).scope();
        let owned = drawn.read(cx).given.borrow().is_none();
        let from = window.focused(cx);
        let outside = !scope.contains_focused(window, cx);
        if !step_within(&scope, forward, window, cx) {
            window.focus(&scope, cx);
        }
        if owned && outside {
            drawn.read(cx).opener.replace(from);
        }
    }

    /// Whether the keyboard is free to move where it stands: no modal is drawn in `window`, or
    /// the focus is inside the topmost one. A form in a dialog beneath another asks before it
    /// steps between its fields, so Tab goes to the dialog on top.
    pub fn holds_focus(window: &Window, cx: &App) -> bool {
        topmost(window, cx).is_none_or(|drawn| drawn.read(cx).scope().contains_focused(window, cx))
    }

    /// Counts an overlay that is not a `Modal` but covers the page as one, such as a viewer or a
    /// quick search, as a dialog holding the keyboard for the frame being drawn. Call it from
    /// the overlay's render while it is shown, with the focus handle its root tracks: Tab then
    /// walks the overlay alone, focus left behind it moves in, page shortcuts that ask
    /// `any_open` stay away, and a dialog it covers gets the keyboard back when it closes. The
    /// overlay focuses itself as it opens and hands focus back as it closes, as a dialog with
    /// its own focus handle does.
    pub fn hold_keyboard(
        id: impl Into<ElementId>,
        scope: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        drawn_as_open(&id.into(), Some(scope.clone()), window, cx);
    }

    /// Moves the keyboard onto the dialog on top in `window`, returning whether one is open, for
    /// a key that would otherwise hand focus to the page behind it.
    pub fn focus_top(window: &mut Window, cx: &mut App) -> bool {
        let Some(top) = topmost(window, cx) else {
            return false;
        };
        let scope = top.read(cx).scope();
        window.focus(&scope, cx);
        true
    }

    /// Whether the dialog drawn under `id` is the one on top in `window`, so a shortcut that
    /// belongs to it may act.
    pub fn is_on_top(id: impl Into<ElementId>, window: &Window, cx: &App) -> bool {
        let id = id.into();
        topmost(window, cx).is_some_and(|top| top.read(cx).id == id)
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
            dismiss,
            submit,
            close_button,
            pane,
            scrim,
            window_inset,
        } = self;
        let scrim = scrim.unwrap_or(theme.overlay);
        let window_inset = window_inset.unwrap_or(theme.metrics.inset);
        let outside = dismiss.clone();
        let window_id = window.window_handle().window_id();
        let drawn = drawn_as_open(&id, focus.clone(), window, cx);
        let own = drawn.read(cx).own.clone();
        // A dialog with no focus of its own takes the keyboard as it opens, so a key never
        // presses the control behind it that held focus.
        let owns = focus.is_none();
        if owns && !drawn.read(cx).shown.replace(true) {
            take_keyboard(drawn.downgrade(), window, cx);
        }
        let mark = drawn.read(cx).mark.get();
        if let Some(dismiss) = dismiss.clone() {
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
            .items_center()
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
                // A dialog with no focus of its own holds it on its named panel, so a screen
                // reader announces the dialog when it opens.
                let panel = base
                    .id((id, "panel"))
                    .when(owns, |this| this.track_focus(&own))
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
                                            this.child(
                                                div()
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
                                div()
                                    .flex()
                                    .flex_none()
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

        let popup = deferred(
            anchored()
                .position(point(Pixels::ZERO, Pixels::ZERO))
                .child(frame),
        );
        // Tab walks the topmost dialog's own controls and wraps inside it, never reaching the
        // page behind, even when focus sits in a dialog beneath it.
        let mut context = KeyContext::default();
        context.add(DIALOG_CONTEXT);
        let walked = |this: Div| {
            this.on_action(|_: &NextControl, window, cx| Modal::step(true, window, cx))
                .on_action(|_: &PreviousControl, window, cx| Modal::step(false, window, cx))
        };
        match focus {
            Some(focus) => div()
                .absolute()
                .inset_0()
                .key_context({
                    context.add(FORM_CONTEXT);
                    context
                })
                .track_focus(&focus)
                .map(walked)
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
            // The wrapper carries the dialog's keys, and its named panel holds the focus.
            None => div()
                .key_context(context)
                .map(walked)
                // Enter on the dialog itself gives its default answer, or nothing, never the
                // page's. On a control inside, the key goes on, so the control presses.
                .on_action(move |_: &Submit, window, cx| match &submit {
                    Some(submit) if own.is_focused(window) => submit(&(), window, cx),
                    _ if own.is_focused(window) => {}
                    _ => cx.propagate(),
                })
                .child(popup)
                .into_any_element(),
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

/// Moves the keyboard through the window's Tab order to the next control inside `scope`, or
/// with `forward` false the one before, returning whether it found one. The window's order
/// wraps, so the walk wraps inside the dialog. Stops outside `scope` are passed over, and when
/// none is inside it the walk gives up after one round, leaving focus for the caller to place.
fn step_within(scope: &FocusHandle, forward: bool, window: &mut Window, cx: &mut App) -> bool {
    let mut first = None;
    loop {
        match forward {
            true => window.focus_next(cx),
            false => window.focus_prev(cx),
        }
        let Some(focused) = window.focused(cx) else {
            return false;
        };
        if focused != *scope && scope.contains_focused(window, cx) {
            return true;
        }
        match &first {
            Some(first) if *first == focused => return false,
            Some(_) => {}
            None => first = Some(focused),
        }
    }
}

/// Moves the keyboard onto a dialog with no focus of its own once its first frame has drawn,
/// keeping where it was to hand back when the dialog closes. Focus already inside stays put,
/// and a dialog that opened beneath another leaves it with the one on top, which hands it on
/// when it closes. Running after the frame lets every open dialog stamp its place in the
/// stack first, and lets a menu that opened the dialog hand its own focus back, so the dialog
/// keeps the menu's trigger rather than the closed menu. It runs once, as the dialog opens.
fn take_keyboard(drawn: WeakEntity<Drawn>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        let Some(drawn) = drawn.upgrade() else {
            return;
        };
        if topmost(window, cx).is_some_and(|top| top != drawn) {
            return;
        }
        let own = drawn.read(cx).own.clone();
        if own.contains_focused(window, cx) {
            return;
        }
        let from = window.focused(cx);
        window.focus(&own, cx);
        drawn.read(cx).opener.replace(from);
    });
}

/// Settles the keyboard once a dialog that held it has closed. A dialog still open takes it:
/// back on the control of its own that `opener` names, else on the dialog itself, and it keeps
/// the place behind every dialog to hand back in turn. With none left, a dialog with no focus
/// of its own hands focus to `opener`, or to the focus fallback when that is gone, unless
/// something else has taken it since. A caller's focus handle restores focus itself.
fn settle(opener: Option<FocusHandle>, owned: bool, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        let opener = opener.filter(|opener| opener.is_rendered(window));
        let fallback = FocusFallback::get(cx);
        // focus on something still drawn that is not the fallback has been placed on purpose
        let placed = window
            .focused(cx)
            .filter(|focused| focused.is_rendered(window) && Some(focused) != fallback.as_ref());
        if let Some(open) = topmost(window, cx) {
            let scope = open.read(cx).scope();
            if !scope.contains_focused(window, cx) {
                match opener
                    .as_ref()
                    .filter(|opener| scope.contains(opener, window))
                {
                    Some(opener) => window.focus(opener, cx),
                    None => window.focus(&scope, cx),
                }
            }
            let behind = opener
                .filter(|opener| !scope.contains(opener, window))
                .or_else(|| placed.filter(|placed| !scope.contains(placed, window)));
            let open = open.read(cx);
            let saved = open
                .opener
                .borrow()
                .as_ref()
                .is_some_and(|saved| saved.is_rendered(window));
            if open.given.borrow().is_none() && !saved && behind.is_some() {
                open.opener.replace(behind);
            }
            return;
        }
        if !owned || placed.is_some() {
            return;
        }
        match opener {
            Some(opener) => window.focus(&opener, cx),
            None => FocusFallback::release(window, cx),
        }
    });
}

/// Keeps the state of a dialog drawn under `id` for this frame: what holds its focus, whether
/// focus is inside it, and its place in the stack, and lists it among the open dialogs.
fn drawn_as_open(
    id: &ElementId,
    given: Option<FocusHandle>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Drawn> {
    let drawn = window.use_keyed_state(
        ElementId::NamedChild(Arc::new(id.clone()), "open".into()),
        cx,
        |window, cx: &mut Context<Drawn>| {
            cx.on_release_in(window, |drawn, window, cx| {
                if drawn.held.get() {
                    let owned = drawn.given.borrow().is_none();
                    settle(drawn.opener.take(), owned, window, cx);
                }
            })
            .detach();
            Drawn {
                id: id.clone(),
                own: cx.focus_handle(),
                given: RefCell::default(),
                opener: RefCell::default(),
                held: Cell::new(false),
                shown: Cell::new(false),
                mark: Cell::new(0),
            }
        },
    );
    drawn.read(cx).given.replace(given);
    let held = drawn.read(cx).scope().contains_focused(window, cx);
    drawn.read(cx).held.set(held);
    track_open(window.window_handle().window_id(), drawn.downgrade(), cx);
    let mark = LATEST.with(|latest| {
        latest.set(latest.get() + 1);
        latest.get()
    });
    drawn.read(cx).mark.set(mark);
    drawn
}

/// The open dialog drawn on top in `window`: the one with the latest mark, since each frame
/// draws the dialogs it holds in the order they stack. One that opened later beneath another
/// draws before it and so carries a lower mark.
fn topmost(window: &Window, cx: &App) -> Option<Entity<Drawn>> {
    let id = window.window_handle().window_id();
    cx.try_global::<OpenModals>().and_then(|open| {
        open.0
            .iter()
            .filter(|(at, _)| *at == id)
            .filter_map(|(_, drawn)| drawn.upgrade())
            .max_by_key(|drawn| drawn.read(cx).mark.get())
    })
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

    /// Binds Tab the way the app does: a form steps its fields and a dialog takes the key from
    /// there, and `Page` stands for the shell that hands Tab to the dialog over it.
    fn bind_tab(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            cx.bind_keys([
                gpui::KeyBinding::new("tab", NextControl, Some("Page")),
                gpui::KeyBinding::new("shift-tab", PreviousControl, Some("Page")),
                gpui::KeyBinding::new("tab", NextControl, Some(DIALOG_CONTEXT)),
                gpui::KeyBinding::new("shift-tab", PreviousControl, Some(DIALOG_CONTEXT)),
                gpui::KeyBinding::new("tab", crate::NextField, Some(FORM_CONTEXT)),
                gpui::KeyBinding::new("shift-tab", crate::PreviousField, Some(FORM_CONTEXT)),
            ]);
        });
    }

    /// Presses `keys` and returns the focus they leave, asserting it is inside a dialog.
    fn walk(cx: &mut VisualTestContext, keys: &str) -> Option<FocusHandle> {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let inside = window
                .context_stack()
                .iter()
                .any(|context| context.contains(DIALOG_CONTEXT));
            assert!(inside, "{keys} left the dialog");
            window.focused(cx)
        })
    }

    /// Focuses `focus` and lets the frame settle.
    fn focus_on(cx: &mut VisualTestContext, focus: &FocusHandle) {
        cx.update(|window, cx| focus.focus(window, cx));
        cx.run_until_parked();
    }

    /// A button that acts, so the keyboard can reach it.
    fn button(name: &'static str) -> Button {
        Button::new(name).label(name).on_click(|_, _, _| {})
    }

    /// A page with a focus of its own and one button, under a focusless dialog while `open`,
    /// which holds a button when `controls`.
    struct Page {
        focus: FocusHandle,
        open: bool,
        controls: bool,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .key_context("Page")
                .track_focus(&self.focus)
                .on_action(|_: &NextControl, window, cx| Modal::step(true, window, cx))
                .on_action(|_: &PreviousControl, window, cx| Modal::step(false, window, cx))
                .child(button("behind"))
                .when(self.open, |this| {
                    this.child(
                        Modal::new("clear", "Clear")
                            .when(self.controls, |modal| modal.action(button("cancel"))),
                    )
                })
        }
    }

    fn page(cx: &mut TestAppContext, controls: bool) -> (Entity<Page>, &mut VisualTestContext) {
        bind_tab(cx);
        let (page, cx) = cx.add_window_view(|_, cx| Page {
            focus: cx.focus_handle(),
            open: true,
            controls,
        });
        cx.run_until_parked();
        let focus = page.read_with(cx, |page, _| page.focus.clone());
        focus_on(cx, &focus);
        (page, cx)
    }

    #[gpui::test]
    async fn tab_rests_on_a_dialog_with_nothing_to_reach(cx: &mut TestAppContext) {
        let (page, cx) = page(cx, false);
        let page_focus = page.read_with(cx, |page, _| page.focus.clone());
        let rest = walk(cx, "tab");
        assert_ne!(rest.as_ref(), Some(&page_focus));
        assert_eq!(walk(cx, "tab"), rest);
        assert_eq!(walk(cx, "shift-tab"), rest);
    }

    #[gpui::test]
    async fn a_focusless_dialog_hands_focus_back_when_it_closes(cx: &mut TestAppContext) {
        let (page, cx) = page(cx, true);
        let page_focus = page.read_with(cx, |page, _| page.focus.clone());
        walk(cx, "tab");
        page.update(cx, |page, cx| {
            page.open = false;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, _| page_focus.is_focused(window)));
    }

    /// A page control that holds focus and answers Enter, under a focusless dialog while
    /// `open`, whose default answer is recorded in `submitted`.
    struct Opener {
        target: FocusHandle,
        open: bool,
        pressed: Rc<Cell<bool>>,
        submitted: Rc<Cell<bool>>,
    }

    impl Render for Opener {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let pressed = self.pressed.clone();
            let submitted = self.submitted.clone();
            div()
                .size_full()
                .child(
                    div()
                        .key_context("Target")
                        .track_focus(&self.target)
                        .on_action(move |_: &crate::Activate, _, _| pressed.set(true))
                        .size_4(),
                )
                .when(self.open, |this| {
                    this.child(
                        Modal::new("clear", "Clear")
                            .action(button("cancel"))
                            .on_submit(move |_, _, _| submitted.set(true)),
                    )
                })
        }
    }

    #[gpui::test]
    async fn a_focusless_dialog_takes_the_keyboard_and_hands_it_back(cx: &mut TestAppContext) {
        bind_tab(cx);
        cx.update(|cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("enter", crate::Activate, Some("Target")),
                gpui::KeyBinding::new("enter", Submit, Some(DIALOG_CONTEXT)),
            ])
        });
        let (host, cx) = cx.add_window_view(|_, cx| Opener {
            target: cx.focus_handle().tab_stop(true),
            open: false,
            pressed: Rc::default(),
            submitted: Rc::default(),
        });
        cx.run_until_parked();
        let target = host.read_with(cx, |host, _| host.target.clone());
        focus_on(cx, &target);

        host.update(cx, |host, cx| {
            host.open = true;
            cx.notify();
        });
        cx.run_until_parked();
        // Enter reaches the dialog's default answer, never the control behind it
        walk(cx, "enter");
        host.read_with(cx, |host, _| {
            assert!(!host.pressed.get());
            assert!(host.submitted.get());
        });

        host.update(cx, |host, cx| {
            host.open = false;
            cx.notify();
        });
        // the frame without the dialog draws on the next update, and the focus moves after it
        cx.run_until_parked();
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert!(cx.update(|window, _| target.is_focused(window)));
    }

    /// A focusless dialog holding a focusable row that is not a `Button`, as an account picker
    /// draws, which records its presses in `pressed`.
    struct Picker {
        pressed: Rc<Cell<u32>>,
    }

    impl Render for Picker {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let pressed = self.pressed.clone();
            Modal::new("picker", "Pick").child(
                div()
                    .id("account-row")
                    .focusable()
                    .tab_index(0)
                    .size_4()
                    .on_click(move |_, _, _| pressed.set(pressed.get() + 1)),
            )
        }
    }

    #[gpui::test]
    async fn enter_presses_a_focusable_row_inside_a_focusless_dialog(cx: &mut TestAppContext) {
        bind_tab(cx);
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new("enter", Submit, Some(DIALOG_CONTEXT))])
        });
        let (host, cx) = cx.add_window_view(|_, _| Picker {
            pressed: Rc::default(),
        });
        cx.run_until_parked();
        cx.update(|_, _| {});
        cx.run_until_parked();

        // the dialog holds focus once it opens, and Tab reaches the row
        walk(cx, "tab");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        host.read_with(cx, |host, _| assert_eq!(host.pressed.get(), 1));
    }

    /// A page control under a focusless prompt that opens first, and a dialog with a focus of
    /// its own that opens after it beneath the prompt.
    struct Prompted {
        target: FocusHandle,
        beneath: FocusHandle,
        /// Whether the dialog beneath goes without a focus of its own.
        focusless: bool,
        prompt: bool,
        second: bool,
    }

    impl Render for Prompted {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(div().track_focus(&self.target).size_4())
                .when(self.second, |this| {
                    this.child(
                        Modal::new("code", "Code")
                            .when(!self.focusless, |modal| modal.focus(&self.beneath))
                            .action(button("join")),
                    )
                })
                .when(self.prompt, |this| {
                    this.child(Modal::new("invite", "Invite").action(button("install")))
                })
        }
    }

    #[gpui::test]
    async fn a_closing_dialog_hands_focus_to_one_still_open(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Prompted {
            target: cx.focus_handle().tab_stop(true),
            beneath: cx.focus_handle(),
            focusless: false,
            prompt: false,
            second: false,
        });
        cx.run_until_parked();
        let (target, beneath) =
            host.read_with(cx, |host, _| (host.target.clone(), host.beneath.clone()));
        focus_on(cx, &target);
        let set = |cx: &mut VisualTestContext, prompt: bool, second: bool| {
            host.update(cx, |host, cx| {
                host.prompt = prompt;
                host.second = second;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|_, _| {});
            cx.run_until_parked();
        };
        set(cx, true, false);
        // the dialog that opened beneath the prompt keeps out of the keyboard's way
        set(cx, true, true);
        for keys in ["tab", "shift-tab"] {
            walk(cx, keys);
            cx.update(|window, cx| {
                assert!(Modal::holds_focus(window, cx));
                assert!(!beneath.contains_focused(window, cx), "{keys} went beneath");
            });
        }
        set(cx, false, true);
        cx.update(|window, cx| {
            assert!(!target.is_focused(window));
            assert!(beneath.contains_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn a_focusless_dialog_opened_beneath_waits_for_the_one_on_top(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Prompted {
            target: cx.focus_handle().tab_stop(true),
            beneath: cx.focus_handle(),
            focusless: true,
            prompt: false,
            second: false,
        });
        cx.run_until_parked();
        let target = host.read_with(cx, |host, _| host.target.clone());
        focus_on(cx, &target);
        let set = |cx: &mut VisualTestContext, prompt: bool, second: bool| {
            host.update(cx, |host, cx| {
                host.prompt = prompt;
                host.second = second;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|_, _| {});
            cx.run_until_parked();
        };
        let on_top = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| !target.is_focused(window) && Modal::holds_focus(window, cx))
        };
        set(cx, true, false);
        assert!(on_top(cx));
        // the dialog opening beneath leaves the keyboard with the prompt, on every redraw
        set(cx, true, true);
        assert!(on_top(cx), "the dialog beneath took the keyboard");
        set(cx, true, true);
        assert!(
            on_top(cx),
            "the dialog beneath took the keyboard on a redraw"
        );
        // the prompt hands it down as it closes, and the last dialog hands it back to the page
        set(cx, false, true);
        assert!(on_top(cx), "the dialog left open did not take the keyboard");
        set(cx, false, false);
        assert!(cx.update(|window, _| target.is_focused(window)));
    }

    /// A focusless dialog under one with a focus of its own, shown while `upper` is set.
    struct Covered {
        upper_focus: FocusHandle,
        upper: bool,
    }

    impl Render for Covered {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(Modal::new("history", "History").action(button("clear")))
                .when(self.upper, |this| {
                    this.child(
                        Modal::new("rename", "Rename")
                            .focus(&self.upper_focus)
                            .action(button("save")),
                    )
                })
        }
    }

    #[gpui::test]
    async fn a_closing_dialog_with_its_own_focus_hands_the_keyboard_down(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Covered {
            upper_focus: cx.focus_handle(),
            upper: false,
        });
        cx.run_until_parked();
        host.update(cx, |host, cx| {
            host.upper = true;
            cx.notify();
        });
        cx.run_until_parked();
        let upper = host.read_with(cx, |host, _| host.upper_focus.clone());
        focus_on(cx, &upper);
        host.update(cx, |host, cx| {
            host.upper = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|_, _| {});
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!upper.is_focused(window));
            assert!(Modal::holds_focus(window, cx));
        });
    }

    /// A focusless dialog with one control, under a focusless confirmation while `upper` is set.
    struct Confirming {
        upper: bool,
    }

    impl Render for Confirming {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(Modal::new("history", "History").action(button("clear")))
                .when(self.upper, |this| {
                    this.child(Modal::new("sure", "Sure").action(button("yes")))
                })
        }
    }

    #[gpui::test]
    async fn a_closing_dialog_returns_to_the_control_beneath_that_opened_it(
        cx: &mut TestAppContext,
    ) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, _| Confirming { upper: false });
        cx.run_until_parked();
        cx.update(|_, _| {});
        cx.run_until_parked();
        let clear = walk(cx, "tab");
        let set = |cx: &mut VisualTestContext, upper: bool| {
            host.update(cx, |host, cx| {
                host.upper = upper;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|_, _| {});
            cx.run_until_parked();
        };
        set(cx, true);
        assert_ne!(cx.update(|window, cx| window.focused(cx)), clear);
        set(cx, false);
        assert_eq!(cx.update(|window, cx| window.focused(cx)), clear);
    }

    /// A page under an overlay that is not a `Modal`, such as the cover viewer: it tracks its
    /// own focus, holds the keyboard while drawn, and has two controls.
    struct Viewer {
        page: FocusHandle,
        scope: FocusHandle,
    }

    impl Render for Viewer {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            Modal::hold_keyboard("viewer", &self.scope, window, cx);
            div()
                .size_full()
                .key_context("Page")
                .track_focus(&self.page)
                .on_action(|_: &NextControl, window, cx| Modal::step(true, window, cx))
                .on_action(|_: &PreviousControl, window, cx| Modal::step(false, window, cx))
                .child(button("behind"))
                .child(
                    div()
                        .key_context(DIALOG_CONTEXT)
                        .track_focus(&self.scope)
                        .child(button("zoom"))
                        .child(button("close")),
                )
        }
    }

    #[gpui::test]
    async fn tab_stays_in_an_overlay_that_holds_the_keyboard(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Viewer {
            page: cx.focus_handle(),
            scope: cx.focus_handle(),
        });
        cx.run_until_parked();
        let (page, scope) = host.read_with(cx, |host, _| (host.page.clone(), host.scope.clone()));
        focus_on(cx, &scope);
        let zoom = walk(cx, "tab");
        let close = walk(cx, "tab");
        assert_ne!(zoom, close);
        assert_eq!(walk(cx, "tab"), zoom);
        assert_eq!(walk(cx, "shift-tab"), close);
        // focus left on the page behind moves into the overlay, either way round
        for keys in ["tab", "shift-tab"] {
            focus_on(cx, &page);
            walk(cx, keys);
        }
    }

    /// An editor that answers Tab around the whole dialog from its own field order, as the
    /// smart playlist and tag editors do, with Cancel and Save outside that order.
    struct Editor {
        dialog: FocusHandle,
        name: Entity<crate::Input>,
    }

    impl Render for Editor {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let order = vec![gpui::Focusable::focus_handle(self.name.read(cx), cx)];
            let back = order.clone();
            div()
                .size_full()
                .on_action(move |_: &crate::NextField, window, cx| {
                    cx.stop_propagation();
                    crate::step_focus(&order, 1, window, cx);
                })
                .on_action(move |_: &crate::PreviousField, window, cx| {
                    cx.stop_propagation();
                    crate::step_focus(&back, -1, window, cx);
                })
                .child(
                    Modal::new("editor", "Edit")
                        .focus(&self.dialog)
                        .child(self.name.clone())
                        .action(button("cancel"))
                        .action(button("save")),
                )
        }
    }

    #[gpui::test]
    async fn tab_from_an_editor_button_reaches_the_next_button(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Editor {
            dialog: cx.focus_handle(),
            name: cx.new(|cx| crate::Input::new("name", cx)),
        });
        cx.run_until_parked();
        let name = host.read_with(cx, |host, cx| {
            gpui::Focusable::focus_handle(host.name.read(cx), cx)
        });
        focus_on(cx, &name);
        let cancel = walk(cx, "tab");
        let save = walk(cx, "tab");
        assert!(
            ![&cancel, &save].contains(&&Some(name.clone())),
            "Tab skipped Save"
        );
        assert_ne!(cancel, save);
        assert_eq!(walk(cx, "tab").as_ref(), Some(&name));
        assert_eq!(walk(cx, "shift-tab"), save);
        assert_eq!(walk(cx, "shift-tab"), cancel);
    }

    /// A form whose field order keeps a field it does not draw, as a filter that hides its gain.
    struct Hidden {
        shown: [Entity<crate::Input>; 2],
        hidden: Entity<crate::Input>,
    }

    impl Render for Hidden {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let focus =
                |input: &Entity<crate::Input>| gpui::Focusable::focus_handle(input.read(cx), cx);
            let order = vec![
                focus(&self.shown[0]),
                focus(&self.hidden),
                focus(&self.shown[1]),
            ];
            div()
                .size_full()
                .key_context(FORM_CONTEXT)
                .on_action(move |_: &crate::NextField, window, cx| {
                    crate::step_focus(&order, 1, window, cx);
                })
                .children(self.shown.clone())
        }
    }

    #[gpui::test]
    async fn tab_passes_over_a_field_that_is_not_drawn(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Hidden {
            shown: [
                cx.new(|cx| crate::Input::new("frequency", cx)),
                cx.new(|cx| crate::Input::new("width", cx)),
            ],
            hidden: cx.new(|cx| crate::Input::new("gain", cx)),
        });
        cx.run_until_parked();
        let [frequency, width] = host.read_with(cx, |host, cx| {
            host.shown
                .clone()
                .map(|input| gpui::Focusable::focus_handle(input.read(cx), cx))
        });
        focus_on(cx, &frequency);
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert!(cx.update(|window, _| width.is_focused(window)));
    }

    /// A settings dialog with one control and a focusless confirmation drawn over it, each
    /// shown while its flag is set, so either can open first.
    struct Stacked {
        settings: FocusHandle,
        lower: bool,
        upper: bool,
    }

    impl Render for Stacked {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .when(self.lower, |this| {
                    this.child(
                        Modal::new("settings", "Settings")
                            .focus(&self.settings)
                            .action(button("setting")),
                    )
                })
                .when(self.upper, |this| {
                    this.child(
                        Modal::new("confirm", "Confirm")
                            .action(button("yes"))
                            .action(button("no")),
                    )
                })
        }
    }

    #[gpui::test]
    async fn tab_in_a_dialog_beneath_walks_the_one_on_top(cx: &mut TestAppContext) {
        bind_tab(cx);
        // the lower dialog opening first, then the upper one first with the lower beneath it
        for lower_first in [true, false] {
            let (host, cx) = cx.add_window_view(|_, cx| Stacked {
                settings: cx.focus_handle(),
                lower: lower_first,
                upper: !lower_first,
            });
            cx.run_until_parked();
            host.update(cx, |host, cx| {
                host.lower = true;
                host.upper = true;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|_, _| {});
            cx.run_until_parked();
            let settings = host.read_with(cx, |host, _| host.settings.clone());
            for keys in ["tab", "shift-tab"] {
                focus_on(cx, &settings);
                walk(cx, keys);
                assert!(
                    !cx.update(|window, cx| settings.contains_focused(window, cx)),
                    "{keys} stayed in the dialog beneath (lower first: {lower_first})"
                );
            }
        }
    }

    /// A naming dialog: a form with one field, and Cancel and Save.
    struct Naming {
        dialog: FocusHandle,
        name: Entity<crate::Input>,
    }

    impl Render for Naming {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            Modal::new("naming", "Name")
                .focus(&self.dialog)
                .child(crate::Form::new("name-form").field(crate::Field::new(&self.name, cx)))
                .action(button("cancel"))
                .action(button("save"))
        }
    }

    #[gpui::test]
    async fn tab_leaves_a_single_field_form_for_the_dialog_buttons(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Naming {
            dialog: cx.focus_handle(),
            name: cx.new(|cx| crate::Input::new("name", cx)),
        });
        cx.run_until_parked();
        let name = host.read_with(cx, |host, cx| {
            gpui::Focusable::focus_handle(host.name.read(cx), cx)
        });
        focus_on(cx, &name);

        // Tab leaves the field for the buttons, and wraps back into the field from either side
        let cancel = walk(cx, "tab");
        let save = walk(cx, "tab");
        assert!(cancel.is_some() && save.is_some() && cancel != save);
        assert!(![&cancel, &save].contains(&&Some(name.clone())));
        assert_eq!(walk(cx, "tab").as_ref(), Some(&name));
        assert_eq!(walk(cx, "shift-tab"), save);
        assert_eq!(walk(cx, "shift-tab"), cancel);
        assert_eq!(walk(cx, "shift-tab").as_ref(), Some(&name));
    }

    /// A page with one button behind an open dialog that holds two.
    struct Behind {
        focus: FocusHandle,
    }

    impl Render for Behind {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(button("behind")).child(
                Modal::new("walked", "Walked")
                    .focus(&self.focus)
                    .action(button("keep"))
                    .action(button("drop")),
            )
        }
    }

    #[gpui::test]
    async fn tab_walks_a_dialog_and_wraps_inside_it(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (host, cx) = cx.add_window_view(|_, cx| Behind {
            focus: cx.focus_handle(),
        });
        cx.run_until_parked();
        let focus = host.read_with(cx, |host, _| host.focus.clone());
        focus_on(cx, &focus);

        // each Tab lands inside the dialog, and the third wraps back to its first control
        let first = walk(cx, "tab");
        let second = walk(cx, "tab");
        assert_ne!(first, second);
        assert_eq!(walk(cx, "tab"), first);
        assert_eq!(walk(cx, "shift-tab"), second);
    }
}
