//! Brings a stop the keyboard reaches into view in every scroller around it.
//!
//! Every [`crate::Scroller`] and every [`crate::Rail`] that does not reveal its own items
//! announces itself while its content is prepainted, so a stop knows the scrollers it stands
//! in as it is drawn. A stop that carries a [`reached`] marker asks each of them, innermost
//! first, to bring it into view the first frame the keyboard holds it. A stop the pointer
//! focused stays where it is, and a stop already in view moves nothing.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Entity, FocusHandle, Global, Pixels, Point, Window, WindowId, canvas,
    point,
};

use std::collections::HashMap;
use std::rc::Rc;

use crate::Scrollbar;

/// Brings an area, in window coordinates, into view in one scroller and answers how far that
/// moves the area, so a scroller further out brings it in where it will stand.
pub type Bring = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App) -> Point<Pixels>>;

/// The scrollers around whatever is being prepainted now, innermost last, and the stop each
/// window's focus was last seen on, kept so a stop is brought into view once per arrival.
#[derive(Default)]
struct Reach {
    around: Vec<Bring>,
    reached: HashMap<WindowId, FocusHandle>,
}

impl Global for Reach {}

/// An element that, prepainted ahead of a scroller's content, tells every stop in that content
/// how to bring itself into view there. Pair it with [`left`] after the content.
pub(crate) fn entered(bring: Bring) -> AnyElement {
    canvas(
        move |_, _, cx| cx.default_global::<Reach>().around.push(bring.clone()),
        |_, _, _, _| {},
    )
    .absolute()
    .into_any_element()
}

/// The element prepainted after a scroller's content that [`entered`] opened.
pub(crate) fn left() -> AnyElement {
    canvas(
        |_, _, cx| {
            cx.default_global::<Reach>().around.pop();
        },
        |_, _, _, _| {},
    )
    .absolute()
    .into_any_element()
}

/// An element laid over a stop holding `focus` that brings the stop into view in every scroller
/// around it once the keyboard brings the focus onto it. Give it to the stop as a child; it
/// takes the stop's bounds and nothing of its layout.
pub fn reached(focus: &FocusHandle) -> AnyElement {
    let focus = focus.clone();
    canvas(
        move |bounds, window, cx| {
            let focused = focus.is_focused(window);
            let held = window.window_handle().window_id();
            let reach = cx.default_global::<Reach>();
            match (focused, reach.reached.get(&held) == Some(&focus)) {
                (true, false) => _ = reach.reached.insert(held, focus.clone()),
                (false, true) => {
                    reach.reached.remove(&held);
                    return;
                }
                _ => return,
            }
            if !window.last_input_was_keyboard() || reach.around.is_empty() {
                return;
            }
            let around = reach.around.clone();
            window.on_next_frame(move |window, cx| {
                let mut area = bounds;
                for bring in around.iter().rev() {
                    let moved = bring(area, window, cx);
                    area.origin += moved;
                }
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// Brings `area`, in window coordinates, into the room `bar` scrolls in, `head` below its top
/// and `foot` above its bottom, gliding there. A glide an earlier key set off stops when the
/// area needs no scroll, so it cannot carry the area away. Answers how far the area moves.
pub fn bring_into_view(
    bar: &Entity<Scrollbar>,
    area: Bounds<Pixels>,
    head: Pixels,
    foot: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Point<Pixels> {
    bar.update(cx, |bar, _| {
        let scroll = bar.scroll().clone();
        let view = scroll.bounds();
        let shift = into_view(area, view.top() + head, view.bottom() - foot);
        let scrolled = -scroll.offset().y;
        let goal = (scrolled + shift)
            .min(scroll.max_offset().y)
            .max(Pixels::ZERO);
        match goal == scrolled {
            true if bar.gliding() => bar.place(-scrolled),
            true => {}
            false => bar.aim(-goal, window),
        }
        point(Pixels::ZERO, scrolled - goal)
    })
}

/// How far to scroll down so `area` stands between `top` and `bottom`, all in window
/// coordinates: its top first when it is taller than the room, nothing when it already fits.
pub fn into_view(area: Bounds<Pixels>, top: Pixels, bottom: Pixels) -> Pixels {
    match (area.top() < top, area.bottom() > bottom) {
        (true, _) => area.top() - top,
        (false, true) => (area.bottom() - bottom).min(area.top() - top),
        (false, false) => Pixels::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use gpui::{px, size};

    use super::*;

    fn area(top: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(10.), px(height)))
    }

    #[test]
    fn an_area_in_view_needs_no_scroll() {
        assert_eq!(into_view(area(100., 40.), px(50.), px(500.)), px(0.));
    }

    #[test]
    fn an_area_below_the_fold_scrolls_up_to_its_foot() {
        assert_eq!(into_view(area(600., 40.), px(50.), px(500.)), px(140.));
    }

    #[test]
    fn an_area_above_the_top_scrolls_down_to_its_top() {
        assert_eq!(into_view(area(10., 40.), px(50.), px(500.)), px(-40.));
    }

    #[test]
    fn an_area_taller_than_the_room_shows_its_top() {
        assert_eq!(into_view(area(300., 900.), px(50.), px(500.)), px(250.));
    }
}
