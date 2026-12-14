use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, BoxShadow, Context, ElementId, FocusHandle, Hsla, Pixels, Window, actions, point, px,
};

use crate::input::FocusFallback;

actions!(control, [NextControl, PreviousControl]);

/// The key context of a button, switch or slider the keyboard has reached. Enter and Space
/// press the control there rather than running the shortcut they are bound to elsewhere.
pub const CONTROL_CONTEXT: &str = "Control";
/// The key context of a slider the keyboard has reached, where the arrow keys step it.
pub const SLIDER_CONTEXT: &str = "Slider";
/// The contexts a reached slider sets: a control, so Enter and Space run nothing else, and a
/// slider, so the arrow keys step it.
pub(crate) const SLIDER_CONTEXTS: &str = "Control Slider";

/// How far the ring a keyboard focus draws reaches beyond the control.
const RING: Pixels = px(2.);

/// The focus handle a control keeps between frames. When the control stops being drawn while it
/// holds the keyboard, the keyboard goes to the focus fallback, so shortcuts keep working.
struct Reach(FocusHandle);

/// Lets Tab reach a control and draws a ring around it while the keyboard holds it.
pub(crate) trait Reachable: InteractiveElement + Sized {
    /// Puts the element in the window's Tab order under `focus`, from [`focus_of`], with the
    /// ring a keyboard focus draws in `color` following `radius`. A press of the pointer leaves
    /// the keyboard where it was, so clicking a control never takes the keyboard away from a
    /// list or a page.
    fn reachable(self, focus: &FocusHandle, radius: Pixels, color: Hsla) -> Self {
        let ring = BoxShadow {
            color,
            offset: point(Pixels::ZERO, Pixels::ZERO),
            blur_radius: Pixels::ZERO,
            spread_radius: RING,
            inset: false,
        };
        self.track_focus(focus)
            .key_context(CONTROL_CONTEXT)
            .focus_visible(move |style| style.rounded(radius).shadow(vec![ring]))
            // Any button: GPUI focuses a focusable element on every press, and a right or middle
            // press must leave the keyboard where it was as much as a left one.
            .on_any_mouse_down(|_, window, _| window.prevent_default())
    }
}

impl<E: InteractiveElement> Reachable for E {}

/// The focus handle kept for the control `id` while it is drawn. Tab stops on it only while
/// `enabled`, but a control that turns disabled under the keyboard keeps it.
pub(crate) fn focus_of(
    id: &ElementId,
    enabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> FocusHandle {
    let key = ElementId::NamedChild(Arc::new(id.clone()), "reach".into());
    let reach = window.use_keyed_state(key, cx, |window, cx: &mut Context<Reach>| {
        cx.on_release_in(window, |reach, window, cx| {
            if reach.0.is_focused(window) {
                FocusFallback::release(window, cx);
            }
        })
        .detach();
        Reach(cx.focus_handle())
    });
    reach.read(cx).0.clone().tab_stop(enabled)
}
