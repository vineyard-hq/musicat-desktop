//! Keeping the part of the review that holds the keyboard focus in view.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{App, Bounds, Div, ElementId, FocusHandle, Pixels, Window, canvas};

use super::entry::Reveal;

/// One part of the review that scrolls into view when the focus moves into it: where it was last
/// drawn and whether it held the focus last frame.
#[derive(Clone)]
struct Spot {
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    held: Rc<Cell<bool>>,
}

/// Brings a part of the review into view when the keyboard focus moves into it, so Tab never
/// leaves the focused control below the fold or under the player bar.
pub(super) trait KeepsInView: Sized {
    /// Follows `focus` over this part, which tells whether a control inside holds the focus,
    /// and asks `reveal` to show the part, by its bounds as last drawn, on the first frame one
    /// does. `key` names the part among its siblings and stays the same across frames.
    fn keeps_in_view(
        self,
        key: ElementId,
        focus: &FocusHandle,
        reveal: Option<&Reveal>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self;
}

impl KeepsInView for Div {
    fn keeps_in_view(
        self,
        key: ElementId,
        focus: &FocusHandle,
        reveal: Option<&Reveal>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let tracked = self.track_focus(focus);
        let Some(reveal) = reveal.cloned() else {
            return tracked;
        };
        let spot = window
            .use_keyed_state(key, cx, |_, _| Spot {
                bounds: Rc::new(Cell::new(None)),
                held: Rc::new(Cell::new(false)),
            })
            .read(cx)
            .clone();
        let holds = focus.contains_focused(window, cx);
        if holds
            && !spot.held.get()
            && let Some(bounds) = spot.bounds.get()
        {
            window.on_next_frame(move |window, cx| reveal(bounds, window, cx));
        }
        spot.held.set(holds);
        let drawn = spot.bounds.clone();
        tracked.relative().child(
            canvas(move |bounds, _, _| drawn.set(Some(bounds)), |_, _, _, _| {})
                .absolute()
                .inset_0(),
        )
    }
}
