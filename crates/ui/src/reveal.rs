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
            // each scroller around the stop has measured itself for this frame before its
            // content is prepainted, so the glides are aimed now, innermost first
            let around = reach.around.clone();
            let mut area = bounds;
            for bring in around.iter().rev() {
                area.origin += bring(area, window, cx);
            }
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
        // The bar carries a glide that would end inside a band it snaps past on to the end it
        // is heading for. Coming up from past the band that is its start, where whatever folded
        // over the region's top stands open again. In a room too short for that and the area,
        // the area would end under the foot, so the glide stops at the band's end instead,
        // where the area stands in view below what has folded away.
        let goal = match bar.snap_ends(goal, window) {
            Some(ends)
                if scrolled >= ends.end
                    && area.bottom() + (scrolled - ends.start) > view.bottom() - foot =>
            {
                ends.end
            }
            _ => goal,
        };
        match goal == scrolled {
            true if bar.gliding() => bar.place(-scrolled),
            true => {}
            false => bar.aim(-goal, window),
        }
        // The bar carries a glide that would end inside a band it snaps past on to the band's
        // end, so the area moves by where the glide is headed rather than by what was asked.
        point(Pixels::ZERO, scrolled + bar.goal())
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
    use gpui::{
        Context, KeyBinding, ScrollHandle, TestAppContext, VisualTestContext, div, px, size,
    };

    use std::ops::Range;

    use super::*;
    use crate::theme::ActiveTheme as _;
    use crate::{Button, NextField, PreviousField, Scroller, TabThroughWindow as _};

    /// A short scroller with a button at its top and another far below its fold.
    struct Tall {
        main: FocusHandle,
        above: FocusHandle,
        below: FocusHandle,
        far: FocusHandle,
        bar: Entity<Scrollbar>,
        /// The offsets the scroller never rests in, with room under the lower button to
        /// scroll through them and a third button further down still.
        band: Option<Range<Pixels>>,
        /// How tall the scroller's room is.
        room: Pixels,
    }

    impl Render for Tall {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .track_focus(&self.main)
                .key_context("Tall")
                .tabs_through_window()
                .child(
                    div().w(px(300.)).h(self.room).child(
                        Scroller::new("tall", &self.bar)
                            .child(
                                Button::new("above")
                                    .label("Above")
                                    .reachable()
                                    .focus(&self.above),
                            )
                            .child(div().h(px(1000.)))
                            .child(
                                Button::new("below")
                                    .label("Below")
                                    .reachable()
                                    .focus(&self.below),
                            )
                            .when_some(self.band.clone(), |scroller, band| {
                                scroller
                                    .child(div().h(px(1000.)))
                                    .child(
                                        Button::new("far")
                                            .label("Far")
                                            .reachable()
                                            .focus(&self.far),
                                    )
                                    .child(div().h(px(1000.)))
                                    .snap_past(band)
                            }),
                    ),
                )
        }
    }

    fn tall(cx: &mut TestAppContext) -> (Entity<Tall>, &mut VisualTestContext) {
        tall_with(None, cx)
    }

    fn tall_with(
        band: Option<Range<Pixels>>,
        cx: &mut TestAppContext,
    ) -> (Entity<Tall>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Tall")),
                KeyBinding::new("shift-tab", PreviousField, Some("Tall")),
            ]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Tall {
            main: cx.focus_handle(),
            above: cx.focus_handle().tab_stop(true),
            below: cx.focus_handle().tab_stop(true),
            far: cx.focus_handle().tab_stop(true),
            bar: cx.new(|_| Scrollbar::new(ScrollHandle::new())),
            band,
            room: px(200.),
        });
        cx.run_until_parked();
        (view, cx)
    }

    /// How far down the scroller is headed, once any glide lands.
    fn headed(view: &Entity<Tall>, cx: &mut VisualTestContext) -> Pixels {
        let bar = view.read_with(cx, |view, _| view.bar.clone());
        -bar.read_with(cx, |bar, _| bar.goal())
    }

    #[gpui::test]
    fn tab_onto_a_stop_below_the_fold_scrolls_it_into_view(cx: &mut TestAppContext) {
        let (view, cx) = tall(cx);
        let above = view.read_with(cx, |view, _| view.above.clone());
        cx.update(|window, cx| window.focus(&above, cx));
        cx.run_until_parked();
        assert_eq!(headed(&view, cx), px(0.));

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        let below = view.read_with(cx, |view, _| view.below.clone());
        assert!(cx.update(|window, _| below.is_focused(window)));
        // the button stands 1000px and a button down, so the scroller heads far enough down
        // that it shows inside the 200px room, clear of the foot by the inset
        let inset = cx.update(|_, cx| cx.theme().metrics.inset);
        let headed_to = headed(&view, cx);
        assert!(headed_to > px(1000.) - px(200.) + inset, "{headed_to:?}");
        assert!(headed_to < px(1000.) + inset * 2., "{headed_to:?}");

        // and Shift-Tab back to the button at the top heads back up to it
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert!(cx.update(|window, _| above.is_focused(window)));
        assert_eq!(headed(&view, cx), px(0.));
    }

    /// Where the lower button stands below the top of the scroller's room once any glide lands.
    fn lands(view: &Entity<Tall>, cx: &mut VisualTestContext) -> Range<Pixels> {
        let bar = view.read_with(cx, |view, _| view.bar.clone());
        bar.read_with(cx, |bar, _| {
            let scroll = bar.scroll();
            let button = scroll
                .bounds_for_item(2)
                .expect("the lower button is laid out");
            let room = scroll.bounds();
            // the button's bounds are where it is laid out, before the scroll moves it
            let moves = bar.goal();
            button.top() - room.top() + moves..button.bottom() - room.top() + moves
        })
    }

    #[gpui::test]
    fn a_reveal_that_would_end_inside_a_snap_band_goes_on_through_it(cx: &mut TestAppContext) {
        // The band is the one a page has: the 1000px a header pinned over the top folds away
        // across, with the lower button the first thing below it. Bringing that button in would
        // leave the scroller a little past 800px down, inside the band.
        let (view, cx) = tall_with(Some(px(0.)..px(1000.)), cx);
        let above = view.read_with(cx, |view, _| view.above.clone());
        cx.update(|window, cx| window.focus(&above, cx));
        cx.run_until_parked();

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        let below = view.read_with(cx, |view, _| view.below.clone());
        assert!(cx.update(|window, _| below.is_focused(window)));
        assert_eq!(headed(&view, cx), px(1000.));
        // and the button it went there for still stands whole inside the 200px room
        let lands = lands(&view, cx);
        assert!(lands.start >= px(0.) && lands.end <= px(200.), "{lands:?}");

        // the way back up ends at the top, clear of the band, and is left as it is
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(headed(&view, cx), px(0.));
    }

    /// Ends the band where the lower button stands at the room's top, as a page's fold ends
    /// with its first control right under the folded header, in a room `room` tall. Then walks
    /// the keyboard down to the third button and back up onto the lower one.
    fn back_up_to_the_first_stop_below_the_band(
        room: Pixels,
        view: &Entity<Tall>,
        cx: &mut VisualTestContext,
    ) -> Pixels {
        let end = view.read_with(cx, |view, cx| {
            let scroll = view.bar.read(cx).scroll();
            let button = scroll
                .bounds_for_item(2)
                .expect("the lower button is laid out");
            button.top() - scroll.bounds().top()
        });
        view.update(cx, |view, cx| {
            view.band = Some(px(0.)..end);
            view.room = room;
            cx.notify();
        });
        cx.run_until_parked();
        let above = view.read_with(cx, |view, _| view.above.clone());
        cx.update(|window, cx| window.focus(&above, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("tab tab");
        cx.run_until_parked();
        // the glide down has landed before the way back up is asked for
        let bar = view.read_with(cx, |view, _| view.bar.clone());
        bar.update(cx, |bar, _| bar.place(bar.goal()));
        cx.run_until_parked();
        assert!(headed(view, cx) >= end, "the third button is past the band");

        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        let below = view.read_with(cx, |view, _| view.below.clone());
        assert!(cx.update(|window, _| below.is_focused(window)));
        end
    }

    #[gpui::test]
    fn a_reveal_back_up_stops_at_the_end_of_the_band_in_a_room_too_short_for_its_start(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = tall_with(Some(px(0.)..px(1000.)), cx);
        let end = back_up_to_the_first_stop_below_the_band(px(200.), &view, cx);
        // Bringing the lower button clear of the top by the inset would end a little inside
        // the band. At the band's start it would stand a thousand pixels down a 200px room,
        // so the scroller stops at the band's end, with the button whole inside the room.
        assert_eq!(headed(&view, cx), end);
        let lands = lands(&view, cx);
        assert!(lands.start >= px(0.) && lands.end <= px(200.), "{lands:?}");
    }

    #[gpui::test]
    fn a_reveal_back_up_goes_through_the_band_in_a_room_tall_enough_for_its_start(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = tall_with(Some(px(0.)..px(1000.)), cx);
        back_up_to_the_first_stop_below_the_band(px(1200.), &view, cx);
        // with room for the button under whatever stands open at the band's start, the glide
        // goes on up through the band as any other does
        assert_eq!(headed(&view, cx), px(0.));
        let lands = lands(&view, cx);
        assert!(lands.start >= px(0.) && lands.end <= px(1200.), "{lands:?}");
    }

    #[gpui::test]
    fn a_stop_the_pointer_focuses_stays_where_it_is(cx: &mut TestAppContext) {
        let (view, cx) = tall(cx);
        let below = view.read_with(cx, |view, _| view.below.clone());
        cx.update(|window, cx| window.focus(&below, cx));
        cx.run_until_parked();
        assert_eq!(headed(&view, cx), px(0.));
    }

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
