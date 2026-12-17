//! Roving focus: a column or row of controls that is one stop for Tab, with the arrow keys
//! moving the focus between its controls, as WAI-ARIA has it for toolbars, tab lists and lists
//! of links. Each control keeps its own focus handle, so a screen reader hears the control the
//! keys reached as focused, and only one of the handles is a tab stop at a time.

use std::collections::HashMap;
use std::hash::Hash;

use gpui::prelude::*;
use gpui::{App, ElementId, Entity, FocusHandle, Window};

use crate::{SelectFirst, SelectLast, SelectNext, SelectPrevious};

/// The key context of a set of choices the keyboard walks as one stop, see [`Choices`]: every
/// arrow moves between its choices and Home and End go to either end.
pub const CHOICES_CONTEXT: &str = "Choices";

/// One move of the keys through a set of controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Next,
    Previous,
    First,
    Last,
}

/// The focus handles of a set of controls, `K` naming each one, and which of them Tab stops
/// on: the one the keys last reached while the focus is in the set, and otherwise the one the
/// owner calls its home, such as the row of the page on show, or else the first.
pub struct Roving<K> {
    handles: HashMap<K, FocusHandle>,
    order: Vec<K>,
    held: Option<K>,
    home: Option<K>,
}

impl<K> Default for Roving<K> {
    fn default() -> Self {
        Self {
            handles: HashMap::new(),
            order: Vec::new(),
            held: None,
            home: None,
        }
    }
}

impl<K: Clone + Eq + Hash> Roving<K> {
    /// Sets the controls drawn this frame, in the order the keys walk them, and the one Tab
    /// enters the set on. Once the focus has left the set, Tab comes back to `home` rather than
    /// to where the keys last were.
    pub fn arrange(&mut self, order: Vec<K>, home: Option<K>, window: &Window) {
        if !self.order.iter().any(|key| {
            self.handles
                .get(key)
                .is_some_and(|handle| handle.is_focused(window))
        }) {
            self.held = None;
        }
        self.order = order;
        self.home = home;
    }

    /// The control Tab stops on.
    fn stop(&self) -> Option<&K> {
        [self.held.as_ref(), self.home.as_ref()]
            .into_iter()
            .flatten()
            .find(|key| self.order.contains(key))
            .or_else(|| self.order.first())
    }

    /// The focus handle the control `key` holds, a stop for Tab only while it is the one Tab
    /// stops on. Hand it to the control with [`crate::Button::focus`] or `track_focus`.
    pub fn focus(&mut self, key: &K, cx: &mut App) -> FocusHandle {
        let stop = self.stop() == Some(key);
        self.handles
            .entry(key.clone())
            .or_insert_with(|| cx.focus_handle())
            .clone()
            .tab_stop(stop)
    }

    /// Whether the control `key` holds the focus.
    pub fn holds(&self, key: &K, window: &Window) -> bool {
        self.handles
            .get(key)
            .is_some_and(|handle| handle.is_focused(window))
    }

    /// Whether any of the controls holds the focus.
    pub fn holds_any(&self, window: &Window) -> bool {
        self.handles
            .values()
            .any(|handle| handle.is_focused(window))
    }

    /// Moves the focus to the control `key`, which Tab then stops on, for a control that goes
    /// away under the keyboard and hands it to a neighbour.
    pub fn focus_on(&mut self, key: K, window: &mut Window, cx: &mut App) {
        self.held = Some(key.clone());
        let handle = self.focus(&key, cx);
        window.focus(&handle, cx);
    }

    /// Moves the focus `step` along the set from the control that holds it, and answers whether
    /// one of the set's controls held it. With the focus elsewhere the keys are not the set's.
    pub fn step(&mut self, step: Step, window: &mut Window, cx: &mut App) -> bool {
        let Some(at) = self.order.iter().position(|key| {
            self.handles
                .get(key)
                .is_some_and(|handle| handle.is_focused(window))
        }) else {
            return false;
        };
        if let Some(to) = stepped(self.order.len(), at, step) {
            let key = self.order[to].clone();
            self.held = Some(key.clone());
            let handle = self.focus(&key, cx);
            window.focus(&handle, cx);
        }
        true
    }
}

/// A radio group of choices, such as a rail of option cards, that is one stop for Tab: Tab enters
/// it on the chosen one, the arrows move between them, and Enter or Space choose the one the
/// keys reached, so walking past a choice never picks it. Its owner keeps it, arranges it once a
/// frame, hands each choice its [`Choices::focus`] and puts [`WalksChoices::walks`] on the group.
#[derive(Clone)]
pub struct Choices(Entity<Roving<usize>>);

impl Choices {
    pub fn new(cx: &mut App) -> Self {
        Self(cx.new(|_| Roving::default()))
    }

    /// Choices kept in the window under `id`, for an element without a view of its own to keep
    /// them in.
    pub fn keyed(id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> Self {
        Self(window.use_keyed_state(id, cx, |_, _| Roving::default()))
    }

    /// Sets the choices at `places` that can be chosen this frame, in the order the keys walk
    /// them, Tab entering the group on `chosen`.
    pub fn arrange(
        &self,
        places: impl IntoIterator<Item = usize>,
        chosen: Option<usize>,
        window: &Window,
        cx: &mut App,
    ) {
        let order = places.into_iter().collect();
        self.0
            .update(cx, |roving, _| roving.arrange(order, chosen, window));
    }

    /// The focus handle the choice at `place` holds, a stop for Tab only while it is the one Tab
    /// enters the group on.
    pub fn focus(&self, place: usize, cx: &mut App) -> FocusHandle {
        self.0.update(cx, |roving, cx| roving.focus(&place, cx))
    }
}

/// Lets the arrow keys walk a group of [`Choices`] while one of them holds the focus.
pub trait WalksChoices: InteractiveElement + Sized {
    fn walks(self, choices: &Choices) -> Self {
        let step = |step: Step, choices: &Choices| {
            let roving = choices.0.clone();
            move |window: &mut Window, cx: &mut App| {
                if !roving.update(cx, |roving, cx| roving.step(step, window, cx)) {
                    cx.propagate();
                }
            }
        };
        let (next, previous) = (step(Step::Next, choices), step(Step::Previous, choices));
        let (first, last) = (step(Step::First, choices), step(Step::Last, choices));
        self.key_context(CHOICES_CONTEXT)
            .on_action(move |_: &SelectNext, window, cx| next(window, cx))
            .on_action(move |_: &SelectPrevious, window, cx| previous(window, cx))
            .on_action(move |_: &SelectFirst, window, cx| first(window, cx))
            .on_action(move |_: &SelectLast, window, cx| last(window, cx))
    }
}

impl<E: InteractiveElement> WalksChoices for E {}

/// Where `step` takes the keys from control `at` of `count`: on to its neighbour, staying put at
/// either end, or to the first or the last. `None` for a set without controls.
pub fn stepped(count: usize, at: usize, step: Step) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match step {
        Step::Next => (at + 1).min(last),
        Step::Previous => at.saturating_sub(1).min(last),
        Step::First => 0,
        Step::Last => last,
    })
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, KeyBinding, TestAppContext, VisualTestContext, div};

    use super::*;
    use crate::{NextField, PreviousField, SelectFirst, SelectLast, SelectNext, SelectPrevious};
    use crate::{TabThroughWindow as _, button::Button};

    #[test]
    fn the_keys_walk_to_a_neighbour_and_stay_at_either_end() {
        assert_eq!(stepped(4, 1, Step::Next), Some(2));
        assert_eq!(stepped(4, 3, Step::Next), Some(3));
        assert_eq!(stepped(4, 1, Step::Previous), Some(0));
        assert_eq!(stepped(4, 0, Step::Previous), Some(0));
        assert_eq!(stepped(4, 2, Step::First), Some(0));
        assert_eq!(stepped(4, 0, Step::Last), Some(3));
        assert_eq!(stepped(0, 0, Step::Next), None);
    }

    /// A button before a list of four rows and a button after it, the list's third row being the
    /// page on show.
    struct Page {
        main: FocusHandle,
        before: FocusHandle,
        after: FocusHandle,
        rows: Roving<usize>,
    }

    impl Render for Page {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.rows.arrange((0..4).collect(), Some(2), window);
            let rows: Vec<_> = (0..4)
                .map(|row| {
                    Button::new(("row", row))
                        .label(format!("Row {row}"))
                        .reachable()
                        .focus(&self.rows.focus(&row, cx))
                        .on_click(|_, _, _| {})
                })
                .collect();
            let step = |step: Step| {
                cx.listener(move |page: &mut Page, _: &dyn gpui::Action, window, cx| {
                    page.rows.step(step, window, cx);
                })
            };
            let (next, previous, first, last) = (
                step(Step::Next),
                step(Step::Previous),
                step(Step::First),
                step(Step::Last),
            );
            div()
                .key_context("Page")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(
                    Button::new("before")
                        .label("Before")
                        .reachable()
                        .focus(&self.before)
                        .on_click(|_, _, _| {}),
                )
                .child(
                    div()
                        .key_context("Rows")
                        .on_action(move |action: &SelectNext, window, cx| next(action, window, cx))
                        .on_action(move |action: &SelectPrevious, window, cx| {
                            previous(action, window, cx)
                        })
                        .on_action(move |action: &SelectFirst, window, cx| {
                            first(action, window, cx)
                        })
                        .on_action(move |action: &SelectLast, window, cx| last(action, window, cx))
                        .children(rows),
                )
                .child(
                    Button::new("after")
                        .label("After")
                        .reachable()
                        .focus(&self.after)
                        .on_click(|_, _, _| {}),
                )
        }
    }

    fn page(cx: &mut TestAppContext) -> (Entity<Page>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Page")),
                KeyBinding::new("shift-tab", PreviousField, Some("Page")),
                KeyBinding::new("down", SelectNext, Some("Rows")),
                KeyBinding::new("up", SelectPrevious, Some("Rows")),
                KeyBinding::new("home", SelectFirst, Some("Rows")),
                KeyBinding::new("end", SelectLast, Some("Rows")),
            ])
        });
        let (page, cx) = cx.add_window_view(|_, cx| Page {
            main: cx.focus_handle(),
            before: cx.focus_handle().tab_stop(true),
            after: cx.focus_handle().tab_stop(true),
            rows: Roving::default(),
        });
        let main = page.read_with(cx, |page, _| page.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        (page, cx)
    }

    /// Which row holds the focus, if any.
    fn row(page: &Entity<Page>, cx: &mut VisualTestContext) -> Option<usize> {
        let handles: Vec<FocusHandle> = page.update(cx, |page, cx| {
            (0..4).map(|row| page.rows.focus(&row, cx)).collect()
        });
        cx.update(|window, _| handles.iter().position(|handle| handle.is_focused(window)))
    }

    #[gpui::test]
    fn a_list_walked_with_the_arrows_is_one_stop_for_tab(cx: &mut TestAppContext) {
        let (page, cx) = page(cx);
        let after = page.read_with(cx, |page, _| page.after.clone());

        cx.simulate_keystrokes("tab tab");
        // Tab enters the list on the page on show
        assert_eq!(row(&page, cx), Some(2));
        cx.simulate_keystrokes("down");
        assert_eq!(row(&page, cx), Some(3));
        cx.simulate_keystrokes("down");
        assert_eq!(row(&page, cx), Some(3));
        cx.simulate_keystrokes("home");
        assert_eq!(row(&page, cx), Some(0));
        cx.simulate_keystrokes("up");
        assert_eq!(row(&page, cx), Some(0));
        cx.simulate_keystrokes("end up");
        assert_eq!(row(&page, cx), Some(2));
        cx.simulate_keystrokes("up");
        assert_eq!(row(&page, cx), Some(1));
        // one Tab leaves the list from wherever the keys are in it
        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| after.is_focused(window)));
        // and coming back, the list is entered on the page on show again
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(row(&page, cx), Some(2));
    }

    #[gpui::test]
    fn a_control_handed_the_focus_is_where_the_arrows_and_tab_go_on_from(cx: &mut TestAppContext) {
        let (page, cx) = page(cx);
        cx.simulate_keystrokes("tab tab");
        assert_eq!(row(&page, cx), Some(2));
        // the row holding the focus goes, handing it to the last row first
        page.update_in(cx, |page, window, cx| {
            assert!(page.rows.holds(&2, window));
            page.rows.focus_on(3, window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(row(&page, cx), Some(3));
        cx.simulate_keystrokes("up");
        assert_eq!(row(&page, cx), Some(2));
        // and Tab out and back in comes to the page on show, as before
        cx.simulate_keystrokes("tab shift-tab");
        assert_eq!(row(&page, cx), Some(2));
    }

    /// A button, a radio group of three choices with the second chosen, and a button after.
    struct Group {
        main: FocusHandle,
        after: FocusHandle,
        choices: Choices,
        chosen: usize,
        presses: usize,
    }

    impl Render for Group {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.choices.arrange(0..3, Some(self.chosen), window, cx);
            let cards: Vec<_> = (0..3)
                .map(|place| {
                    Button::new(("choice", place))
                        .label(format!("Choice {place}"))
                        .reachable()
                        .focus(&self.choices.focus(place, cx))
                        .on_click(cx.listener(move |group, _, _, cx| {
                            group.chosen = place;
                            group.presses += 1;
                            cx.notify();
                        }))
                })
                .collect();
            div()
                .key_context("Page")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(div().walks(&self.choices).children(cards))
                .child(
                    Button::new("after")
                        .label("After")
                        .reachable()
                        .focus(&self.after)
                        .on_click(|_, _, _| {}),
                )
        }
    }

    fn group(cx: &mut TestAppContext) -> (Entity<Group>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Page")),
                KeyBinding::new("shift-tab", PreviousField, Some("Page")),
                KeyBinding::new("right", SelectNext, Some(CHOICES_CONTEXT)),
                KeyBinding::new("down", SelectNext, Some(CHOICES_CONTEXT)),
                KeyBinding::new("left", SelectPrevious, Some(CHOICES_CONTEXT)),
                KeyBinding::new("home", SelectFirst, Some(CHOICES_CONTEXT)),
                KeyBinding::new("end", SelectLast, Some(CHOICES_CONTEXT)),
                KeyBinding::new("enter", gpui::NoAction, Some(crate::PRESSABLE_CONTEXT)),
            ])
        });
        let (group, cx) = cx.add_window_view(|_, cx| Group {
            main: cx.focus_handle(),
            after: cx.focus_handle().tab_stop(true),
            choices: Choices::new(cx),
            chosen: 1,
            presses: 0,
        });
        let main = group.read_with(cx, |group, _| group.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        (group, cx)
    }

    /// Which choice holds the focus, if any.
    fn choice(group: &Entity<Group>, cx: &mut VisualTestContext) -> Option<usize> {
        let choices = group.read_with(cx, |group, _| group.choices.clone());
        let handles: Vec<FocusHandle> =
            cx.update(|_, cx| (0..3).map(|place| choices.focus(place, cx)).collect());
        cx.update(|window, _| handles.iter().position(|handle| handle.is_focused(window)))
    }

    #[gpui::test]
    fn a_group_of_choices_is_one_stop_entered_on_the_chosen_one(cx: &mut TestAppContext) {
        let (group, cx) = group(cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(choice(&group, cx), Some(1));
        // the arrows walk without choosing
        cx.simulate_keystrokes("right");
        assert_eq!(choice(&group, cx), Some(2));
        cx.simulate_keystrokes("down");
        assert_eq!(choice(&group, cx), Some(2));
        cx.simulate_keystrokes("home");
        assert_eq!(choice(&group, cx), Some(0));
        assert_eq!(group.read_with(cx, |group, _| group.presses), 0);
        // Enter chooses the one the keys reached
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").expect("a keystroke"),
        });
        cx.run_until_parked();
        assert_eq!(
            group.read_with(cx, |group, _| (group.chosen, group.presses)),
            (0, 1)
        );
        // one Tab leaves the group, and coming back enters it on the new choice
        cx.simulate_keystrokes("tab");
        let after = group.read_with(cx, |group, _| group.after.clone());
        assert!(cx.update(|window, _| after.is_focused(window)));
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(choice(&group, cx), Some(0));
    }
}
