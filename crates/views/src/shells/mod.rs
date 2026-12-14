pub(crate) mod fullscreen;
pub(crate) mod workspace;

use gpui::{AnyView, App, InteractiveElement, KeyContext, Window};
use ui::{NextControl, PreviousControl};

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
    root.on_action(|_: &NextControl, window, cx| window.focus_next(cx))
        .on_action(|_: &PreviousControl, window, cx| window.focus_prev(cx))
}
