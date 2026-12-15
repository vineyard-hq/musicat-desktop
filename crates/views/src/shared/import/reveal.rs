//! Keeping the part of the review that holds the keyboard focus in view.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{App, Div, ElementId, FocusHandle, Window, canvas};

use super::entry::Reveal;

/// One part of the review that scrolls into view when the focus moves into it: whether it held
/// the focus last frame, and whether it waits to be shown once it is laid out this frame.
#[derive(Clone)]
struct Spot {
    held: Rc<Cell<bool>>,
    due: Rc<Cell<bool>>,
}

/// Brings a part of the review into view when the keyboard focus moves into it, so Tab never
/// leaves the focused control below the fold or under the player bar.
pub(super) trait KeepsInView: Sized {
    /// Follows `focus` over this part, which tells whether a control inside holds the focus,
    /// and asks `reveal` to show the part, by its bounds as laid out on the first frame one does.
    /// Bounds from the frame before would be stale for a part that has just opened, or moved as
    /// the page scrolled, and would scroll it past the view. `key` names the part among its
    /// siblings and stays the same across frames.
    fn keeps_in_view(
        self,
        key: ElementId,
        focus: &FocusHandle,
        reveal: Option<&Reveal>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self;

    /// Like [`Self::keeps_in_view`], but shows the part only when `focus` itself takes the
    /// focus, not a control inside it, as a review row does when Up and Down reach it.
    fn keeps_self_in_view(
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
        let holds = focus.contains_focused(window, cx);
        watch(self.track_focus(focus), key, holds, reveal, window, cx)
    }

    fn keeps_self_in_view(
        self,
        key: ElementId,
        focus: &FocusHandle,
        reveal: Option<&Reveal>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let holds = focus.is_focused(window);
        watch(self.track_focus(focus), key, holds, reveal, window, cx)
    }
}

/// Asks `reveal` to show `tracked` on the first frame it is laid out after `holds` turned true.
fn watch(
    tracked: Div,
    key: ElementId,
    holds: bool,
    reveal: Option<&Reveal>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let Some(reveal) = reveal.cloned() else {
        return tracked;
    };
    let spot = window
        .use_keyed_state(key, cx, |_, _| Spot {
            held: Rc::new(Cell::new(false)),
            due: Rc::new(Cell::new(false)),
        })
        .read(cx)
        .clone();
    if holds && !spot.held.get() {
        spot.due.set(true);
    }
    spot.held.set(holds);
    let due = spot.due;
    tracked.relative().child(
        canvas(
            move |bounds, window, _| {
                if due.replace(false) {
                    let reveal = reveal.clone();
                    window.on_next_frame(move |window, cx| reveal(bounds, window, cx));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0(),
    )
}
