pub(crate) mod fullscreen;
pub(crate) mod workspace;

use gpui::{AnyView, App, InteractiveElement, KeyContext, Window};
use ui::{Modal, NextControl, PreviousControl};

use crate::chrome::{Footing, TitleBarOptions};

/// What a shell asks of the chrome root draws around it.
pub(crate) trait Shell {
    fn title_bar(&self, content: Option<AnyView>, cx: &App) -> TitleBarOptions;

    /// The band along the window's foot the shell keeps for its controls, which the toasts
    /// stand above.
    fn footing(&self, window: &Window, cx: &App) -> Footing;
}

/// The key context a shell sets on its root, built from the bare name. A shell renders every frame
/// an animation in it runs, and parsing the name each time would copy it every frame.
pub(crate) fn shell_context(name: &'static str) -> KeyContext {
    let mut context = KeyContext::default();
    context.add(name);
    context
}

/// Lets Tab and Shift-Tab walk the buttons, switches and sliders of a shell's `root`, in the
/// order they are drawn.
pub(crate) fn tab_through<E: InteractiveElement>(root: E) -> E {
    root.on_action(|_: &NextControl, window, cx| step_controls(true, window, cx))
        .on_action(|_: &PreviousControl, window, cx| step_controls(false, window, cx))
}

/// Moves the keyboard to the next control, or with `forward` false the one before. While a
/// modal is drawn over the shell, Tab walks the modal's controls and never the ones behind it.
pub(crate) fn step_controls(forward: bool, window: &mut Window, cx: &mut App) {
    if Modal::any_open(window, cx) {
        Modal::step(forward, window, cx);
        return;
    }
    match forward {
        true => window.focus_next(cx),
        false => window.focus_prev(cx),
    }
}
