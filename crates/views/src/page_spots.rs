use std::mem;

use gpui::{App, Window};
use router::Destination;
use ui::{KeyboardSpot, Region};

/// How many pages left from the page region keep where the keyboard stood on them.
const KEPT: usize = 8;

/// Where the keyboard stood on the pages last left from the page region, so a move back or
/// forward through history gives it back there rather than to the window.
#[derive(Default)]
pub(crate) struct PageSpots {
    /// Whether the next arrival is a move through history. The router reports a move only once
    /// the call that made it has returned, so the arrival takes this rather than the caller
    /// clearing it.
    moving: bool,
    /// The page an arrival just left, whose stop the next frame notes before anything moves the
    /// keyboard.
    leaving: Option<Destination>,
    /// The stops noted on pages left behind, newest last.
    spots: Vec<(Destination, KeyboardSpot)>,
}

impl PageSpots {
    /// Notes that the move about to be made goes back or forward through history.
    pub(crate) fn through_history(&mut self) {
        self.moving = true;
    }

    /// Takes in an arrival on `page`, answering whether it came through history to a page the
    /// keyboard was noted on as it was left.
    pub(crate) fn arrive(&mut self, page: &Destination) -> bool {
        mem::take(&mut self.moving) && self.spots.iter().any(|(left, _)| left == page)
    }

    /// Notes that the page shown last was `left` for another.
    pub(crate) fn leave(&mut self, left: Option<Destination>) {
        self.leaving = left;
    }

    /// Notes where the keyboard stands on the page just left, read from the frame still showing
    /// it, when `noting`. A stop outside the page region is not kept, and the page left is
    /// forgotten either way.
    pub(crate) fn note_left(&mut self, noting: bool, window: &mut Window, cx: &mut App) {
        let Some(left) = self.leaving.take().filter(|_| noting) else {
            return;
        };
        let Some(spot) = KeyboardSpot::note(window, cx) else {
            return;
        };
        if spot.region() != Some(Region::Page) {
            return;
        }
        self.spots.retain(|(page, _)| *page != left);
        self.spots.push((left, spot));
        if self.spots.len() > KEPT {
            self.spots.remove(0);
        }
    }

    /// Gives the keyboard back on `page` once the frame being drawn shows it: to the stop it
    /// left the page from, else a stop beside it, else the page's first stop, and through
    /// `otherwise` when the page has none. Answers whether a stop was noted on the page.
    pub(crate) fn recall(
        &mut self,
        page: &Destination,
        otherwise: impl FnOnce(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(at) = self.spots.iter().position(|(left, _)| left == page) else {
            return false;
        };
        let (_, spot) = self.spots.remove(at);
        log::debug!(target: "focus", "focus: back on {page:?}, giving back {:?}", spot.held());
        // the page comes back in this frame, so its stops are looked for once it is drawn
        window.defer(cx, move |window, cx| {
            if !spot.give_back(window, cx) && !ui::enter_region(Region::Page, false, window, cx) {
                log::debug!(target: "focus", "focus: the page holds no stop, falling back");
                otherwise(window, cx);
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use gpui::prelude::*;
    use gpui::{Context, Entity, FocusHandle, TestAppContext, div};
    use router::{Navigation, NavigationEvent};
    use ui::{Button, Regioned as _, TabThroughWindow as _};

    use super::*;

    /// A window showing one of two pages as the router moves between them, noting and giving
    /// back the keyboard as the app's root does.
    struct Pages {
        navigation: Entity<Navigation>,
        page: Destination,
        spots: PageSpots,
        recalling: bool,
        main: FocusHandle,
        first: FocusHandle,
        second: FocusHandle,
        other: FocusHandle,
        /// Whether the home page still draws its second stop.
        second_drawn: bool,
    }

    impl Pages {
        fn new(navigation: Entity<Navigation>, cx: &mut Context<Self>) -> Self {
            cx.subscribe(&navigation, |this, _, event, cx| {
                let NavigationEvent::Moved(page) = event;
                this.recalling = this.spots.arrive(page);
                let left = mem::replace(&mut this.page, page.clone());
                this.spots.leave(Some(left));
                cx.notify();
            })
            .detach();
            Self {
                navigation,
                page: Destination::Home,
                spots: PageSpots::default(),
                recalling: false,
                main: cx.focus_handle(),
                first: cx.focus_handle().tab_stop(true),
                second: cx.focus_handle().tab_stop(true),
                other: cx.focus_handle().tab_stop(true),
                second_drawn: true,
            }
        }

        fn back(&mut self, cx: &mut Context<Self>) {
            self.spots.through_history();
            self.navigation
                .update(cx, |navigation, cx| navigation.back(cx));
        }
    }

    impl Render for Pages {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.spots.note_left(true, window, cx);
            if mem::take(&mut self.recalling) {
                let main = self.main.clone();
                let page = self.page.clone();
                self.spots
                    .recall(&page, move |window, cx| window.focus(&main, cx), window, cx);
            }
            let page = match self.page {
                Destination::Home => div()
                    .region(Region::Page)
                    .child(
                        Button::new("first")
                            .label("First")
                            .reachable()
                            .focus(&self.first),
                    )
                    .when(self.second_drawn, |this| {
                        this.child(
                            Button::new("second")
                                .label("Second")
                                .reachable()
                                .focus(&self.second),
                        )
                    }),
                _ => div().region(Region::Page).child(
                    Button::new("other")
                        .label("Other")
                        .reachable()
                        .focus(&self.other),
                ),
            };
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(page)
        }
    }

    /// Opens the window on the home page with the keyboard on its second stop, then moves on to
    /// search as the stop is pressed, the keyboard settling on the window there.
    fn leave_home(cx: &mut TestAppContext) -> (Entity<Pages>, &mut gpui::VisualTestContext) {
        cx.update(|cx| cx.set_global(ui::Theme::dark()));
        let navigation = cx.update(|cx| cx.new(|_| Navigation::new(Destination::Home)));
        let (view, cx) = cx.add_window_view(|_, cx| Pages::new(navigation.clone(), cx));
        let second = view.read_with(cx, |view, _| view.second.clone());
        cx.update(|window, cx| window.focus(&second, cx));
        cx.run_until_parked();
        navigation.update(cx, |navigation, cx| navigation.go(Destination::Search, cx));
        cx.run_until_parked();
        // the stop pressed is gone with its page, and the app settles the keyboard elsewhere
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn back_gives_the_keyboard_back_to_the_stop_the_page_was_left_from(cx: &mut TestAppContext) {
        let (view, cx) = leave_home(cx);
        view.update(cx, |view, cx| view.back(cx));
        cx.run_until_parked();
        let second = view.read_with(cx, |view, _| view.second.clone());
        assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(second));
    }

    #[gpui::test]
    fn back_to_a_page_whose_stop_went_gives_the_keyboard_to_the_page(cx: &mut TestAppContext) {
        let (view, cx) = leave_home(cx);
        view.update(cx, |view, cx| {
            view.second_drawn = false;
            view.back(cx);
        });
        cx.run_until_parked();
        let (main, first) = view.read_with(cx, |view, _| (view.main.clone(), view.first.clone()));
        let focused = cx.update(|window, cx| window.focused(cx));
        assert_ne!(
            focused.as_ref(),
            Some(&main),
            "the keyboard fell to the root"
        );
        assert_eq!(focused, Some(first));
    }

    #[gpui::test]
    fn a_move_that_is_not_through_history_gives_nothing_back(cx: &mut TestAppContext) {
        let (view, cx) = leave_home(cx);
        let navigation = view.read_with(cx, |view, _| view.navigation.clone());
        navigation.update(cx, |navigation, cx| navigation.go(Destination::Home, cx));
        cx.run_until_parked();
        let second = view.read_with(cx, |view, _| view.second.clone());
        assert_ne!(cx.update(|window, cx| window.focused(cx)), Some(second));
    }
}
