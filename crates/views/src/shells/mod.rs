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

/// Lets Tab and Shift-Tab walk the controls under `root`, in the order they are drawn. The
/// window's root carries it, so every control in the window passes Tab on.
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpui::prelude::*;
    use gpui::{Context, FocusHandle, TestAppContext, VisualTestContext, Window, div};
    use input::{WINDOW_CONTEXT, WORKSPACE_CONTEXT};
    use ui::Button;

    use super::*;

    /// A window laid out as the root lays it: a title bar beside the shell, which holds focus as
    /// the workspace does, under the root that carries the Tab handlers.
    struct Frame {
        shell: FocusHandle,
    }

    impl Render for Frame {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let button = |id: &'static str| Button::new(id).label(id).on_click(|_, _, _| {});
            div()
                .size_full()
                .key_context(shell_context(WINDOW_CONTEXT))
                .map(tab_through)
                .child(div().child(button("title-sidebar")))
                .child(
                    div()
                        .key_context(shell_context(WORKSPACE_CONTEXT))
                        .track_focus(&self.shell)
                        .child(button("page-play"))
                        .child(button("page-shuffle")),
                )
        }
    }

    /// Presses `keys` and returns the focus they leave.
    fn press(cx: &mut VisualTestContext, keys: &str) -> Option<FocusHandle> {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        cx.update(|window, cx| window.focused(cx))
    }

    #[gpui::test]
    async fn tab_moves_on_from_the_title_bar_and_comes_back_round(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            let bindings = input::bindings(&BTreeMap::new(), cx);
            cx.bind_keys(bindings);
        });
        let (frame, cx) = cx.add_window_view(|_, cx| Frame {
            shell: cx.focus_handle(),
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let shell = frame.read(cx).shell.clone();
            shell.focus(window, cx);
        });
        cx.run_until_parked();

        // three controls, the title bar's first, and the fourth Tab comes back to it
        let title = press(cx, "tab");
        let play = press(cx, "tab");
        let shuffle = press(cx, "tab");
        assert!(title.is_some() && play.is_some() && shuffle.is_some());
        assert!(title != play && play != shuffle && shuffle != title);
        assert_eq!(press(cx, "tab"), title);
        // and Shift-Tab leaves the title bar as well
        assert_eq!(press(cx, "shift-tab"), shuffle);
        assert_eq!(press(cx, "shift-tab"), play);
        assert_eq!(press(cx, "shift-tab"), title);
    }
}
