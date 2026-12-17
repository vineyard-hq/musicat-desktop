//! Keeping the part of the review that holds the keyboard focus in view.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{App, Div, ElementId, FocusHandle, Global, Window, canvas};

use super::entry::Reveal;

/// One part of the review that scrolls into view when the focus moves into it: which of its
/// controls held the focus last frame, if any, and whether it waits to be shown once it is laid
/// out this frame.
#[derive(Clone)]
struct Spot {
    held: Rc<RefCell<Option<FocusHandle>>>,
    due: Rc<Cell<bool>>,
    /// The `Again` count this part last saw.
    again: Rc<Cell<u64>>,
}

/// How many times the page asked the part holding the focus to show itself again, as after
/// the review moved down the page under it.
#[derive(Default)]
struct Again(u64);

impl Global for Again {}

/// Asks the part of the review that holds the focus to show itself again from where it is laid
/// out on the next frame, which scrolls nothing while it is still in view.
pub(crate) fn reveal_again(cx: &mut App) {
    cx.default_global::<Again>().0 += 1;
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
        // Tab from one control of the part to the next shows the part again, since the page may
        // have moved it since the focus came in
        let held = holds.then(|| window.focused(cx)).flatten();
        watch(self.track_focus(focus), key, held, reveal, window, cx)
    }

    fn keeps_self_in_view(
        self,
        key: ElementId,
        focus: &FocusHandle,
        reveal: Option<&Reveal>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let held = focus.is_focused(window).then(|| focus.clone());
        watch(self.track_focus(focus), key, held, reveal, window, cx)
    }
}

/// Asks `reveal` to show `tracked` on the first frame it is laid out after the focus came to
/// `held`, a control inside it or the part itself, from anywhere else or from another control
/// of the part.
fn watch(
    tracked: Div,
    key: ElementId,
    held: Option<FocusHandle>,
    reveal: Option<&Reveal>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let Some(reveal) = reveal.cloned() else {
        return tracked;
    };
    let spot = window
        .use_keyed_state(key, cx, |_, _| Spot {
            held: Rc::default(),
            due: Rc::new(Cell::new(false)),
            again: Rc::default(),
        })
        .read(cx)
        .clone();
    let again = cx.try_global::<Again>().map_or(0, |again| again.0);
    let asked = spot.again.replace(again) != again;
    if arrives(spot.held.borrow().as_ref(), held.as_ref()) || (asked && held.is_some()) {
        spot.due.set(true);
    }
    spot.held.replace(held);
    let due = spot.due;
    tracked.relative().child(
        canvas(
            move |bounds, window, cx| {
                // the page reads its own scroll alongside these bounds, so it can tell how far
                // it moved by the time it acts on them
                if due.replace(false) {
                    reveal(bounds, window, cx);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0(),
    )
}

/// Whether the focus came to `now` from `was`, the control or part that held it last frame: from
/// outside the part, or from another control of it.
fn arrives<T: PartialEq>(was: Option<&T>, now: Option<&T>) -> bool {
    now.is_some() && was != now
}

#[cfg(test)]
mod tests {
    use super::arrives;

    #[test]
    fn tab_between_the_controls_of_a_part_shows_it_again() {
        // into the part from elsewhere, and on from Accept to Find another
        assert!(arrives(None, Some(&1)));
        assert!(arrives(Some(&1), Some(&2)));
        // the same control frame after frame, or the focus gone, asks nothing
        assert!(!arrives(Some(&1), Some(&1)));
        assert!(!arrives(Some(&1), None));
    }
}
