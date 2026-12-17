//! The window's regions for the keyboard: the title bar, the sidebar, the page, the panel beside
//! it, the player bar and the toasts. Tab walks their stops in that order whatever order they are
//! drawn in, and F6 jumps to the first stop of the next region.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, FocusHandle, KeyContext, SharedString, Window, actions};

actions!(region, [NextRegion, PreviousRegion]);

/// The key context every region sets, with the region's id under [`REGION_KEY`].
pub const REGION_CONTEXT: &str = "Region";
/// The key under which a region's context names it.
const REGION_KEY: &str = "region";

/// One part of the window the keyboard moves between as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    TitleBar,
    Sidebar,
    Page,
    /// The panel beside the page, with the lyrics, the queue and the rest.
    Panel,
    PlayerBar,
    Toasts,
}

impl Region {
    /// Every region, in the order Tab walks them.
    pub const ORDER: [Self; 6] = [
        Self::TitleBar,
        Self::Sidebar,
        Self::Page,
        Self::Panel,
        Self::PlayerBar,
        Self::Toasts,
    ];

    /// The id the region's key context carries.
    fn id(self) -> &'static str {
        match self {
            Self::TitleBar => "title-bar",
            Self::Sidebar => "sidebar",
            Self::Page => "page",
            Self::Panel => "panel",
            Self::PlayerBar => "player-bar",
            Self::Toasts => "toasts",
        }
    }

    /// The Fluent key of the name a screen reader gives the region's landmark.
    fn key(self) -> &'static str {
        match self {
            Self::TitleBar => "region-title-bar",
            Self::Sidebar => "region-sidebar",
            Self::Page => "region-page",
            Self::Panel => "region-panel",
            Self::PlayerBar => "region-player-bar",
            Self::Toasts => "region-toasts",
        }
    }

    /// The key binding predicate that holds inside the region, for bindings that apply only
    /// there or, behind a `!`, everywhere but there.
    pub fn predicate(self) -> String {
        format!("{REGION_KEY} == {}", self.id())
    }

    /// The name a screen reader gives the region, resolved now, so call it while rendering.
    pub fn name(self) -> SharedString {
        i18n::lookup(self.key(), None)
    }

    /// The landmark role a screen reader hears the region as: the page is the window's main
    /// landmark, and the toasts are a log, which reads out what is added to it.
    pub fn role(self) -> Role {
        match self {
            Self::TitleBar => Role::Banner,
            Self::Sidebar => Role::Navigation,
            // the window's one main landmark
            Self::Page => Role::Main,
            Self::Panel => Role::Complementary,
            Self::PlayerBar => Role::Toolbar,
            Self::Toasts => Role::Log,
        }
    }

    /// The region's place in the window's tab order. Stops outside every region sort before
    /// them all, at 0.
    fn tab_index(self) -> isize {
        Self::ORDER
            .iter()
            .position(|region| *region == self)
            .map_or(0, |at| at as isize + 1)
    }

    /// The key context the region sets on what it holds.
    fn context(self) -> KeyContext {
        let mut context = KeyContext::default();
        context.add(REGION_CONTEXT);
        context.set(REGION_KEY, self.id());
        context
    }

    /// The region `contexts`, a focused element's key contexts from the window inward, lies in.
    pub fn of(contexts: &[KeyContext]) -> Option<Self> {
        contexts.iter().rev().find_map(|context| {
            let id = context.get(REGION_KEY)?;
            Self::ORDER
                .into_iter()
                .find(|region| region.id() == id.as_ref())
        })
    }

    /// The region holding the window's focus, if any.
    pub fn focused(window: &Window) -> Option<Self> {
        Self::of(&window.context_stack())
    }
}

/// Lays out an element as one region of the window: its stops take the region's place in the
/// tab order wherever it is drawn, and keys pressed in it know the region they are in.
///
/// Only a plain `Div` can be a region. One with an id would become focusable itself and take
/// the focus from a click anywhere on it, so the landmark a screen reader hears goes on an
/// element with an id around or inside it, through [`Landmark::landmark`].
pub trait Regioned {
    fn region(self, region: Region) -> Self;
}

impl Regioned for Div {
    fn region(self, region: Region) -> Self {
        self.tab_index(region.tab_index())
            .tab_stop(false)
            .tab_group()
            .key_context(region.context())
    }
}

/// Names an element with an id as the landmark of a region: the region's role and its name from
/// Fluent. It goes on one element per region, inside or around the plain `Div` made a region with
/// [`Regioned::region`], and adds no tab stop. Call it while rendering, as it resolves the name.
pub trait Landmark: StatefulInteractiveElement {
    fn landmark(self, region: Region) -> Self {
        self.role(region.role()).aria_label(region.name())
    }
}

impl<E: StatefulInteractiveElement> Landmark for E {}

/// Lets F6 and Shift-F6 move the focus to the first stop of the next or the previous region
/// from anywhere inside the element. While a dialog, a menu or a popover is open they wait, as
/// Tab does.
pub trait JumpsRegions: InteractiveElement + Sized {
    fn jumps_regions(self) -> Self {
        self.on_action(|_: &NextRegion, window, cx| jump(true, window, cx))
            .on_action(|_: &PreviousRegion, window, cx| jump(false, window, cx))
    }
}

impl<E: InteractiveElement> JumpsRegions for E {}

/// Moves the focus to the first stop of the region after or before the focused one. The stops
/// come from the drawn tab order, walked once from its start, so an empty region is skipped and
/// the regions keep the order Tab gives them.
fn jump(forward: bool, window: &mut Window, cx: &mut App) {
    if crate::Modal::any_open(window, cx) || crate::menu::menu_open(cx) {
        return;
    }
    let from = Region::focused(window);
    let held = window.focused(cx);
    let stops = stops(window, cx);
    let order: Vec<Option<Region>> = stops.iter().map(|(_, region)| *region).collect();
    match target(&order, from, forward) {
        Some(at) => window.focus(&stops[at].0, cx),
        None => match held {
            Some(held) => window.focus(&held, cx),
            None => window.blur(cx),
        },
    }
}

/// Draws every view again once the frame being drawn has finished. A focus moved while the
/// window draws, from a view's render or a focus-lost listener, asks for no redraw, since gpui
/// refreshes the window only outside a draw, so a cached view holding the stop the focus moved
/// to would replay its last frame: no focus ring, and the accessibility tree's focus left off
/// the stop. Call it after any such move.
pub fn redraw_for_focus(window: &mut Window, cx: &mut App) {
    window.defer(cx, |window, _| window.refresh());
}

/// Moves the focus to the first stop of `region`, or its last when `last`, answering whether it
/// holds any. Without one the focus stays where it was.
pub fn enter_region(region: Region, last: bool, window: &mut Window, cx: &mut App) -> bool {
    let held = window.focused(cx);
    let stops = stops(window, cx);
    let mut inside = stops.iter().filter(|(_, at)| *at == Some(region));
    let found = match last {
        true => inside.next_back(),
        false => inside.next(),
    };
    match (found, held) {
        (Some((stop, _)), _) => {
            window.focus(stop, cx);
            true
        }
        (None, Some(held)) => {
            window.focus(&held, cx);
            false
        }
        (None, None) => {
            window.blur(cx);
            false
        }
    }
}

/// Where the keyboard stood before a dialog took it: the stop itself, the region it lay in and the
/// stops on either side of it there, so closing the dialog can give the focus back to that stop
/// or, once it is no longer drawn, as near it as the window still allows.
#[derive(Clone, Debug)]
pub struct KeyboardSpot {
    held: FocusHandle,
    region: Option<Region>,
    /// The stops of the same region after and before it in tab order, nearest first.
    near: Vec<FocusHandle>,
}

impl KeyboardSpot {
    /// Notes the focused stop and its neighbours in its region. The walk moves the focus and puts
    /// it back where it was, so call it before giving the focus to the dialog.
    pub fn note(window: &mut Window, cx: &mut App) -> Option<Self> {
        let held = window.focused(cx)?;
        let region = Region::focused(window);
        let stops = stops(window, cx);
        window.focus(&held, cx);
        let near = match stops.iter().position(|(stop, _)| *stop == held) {
            Some(at) => {
                let same = |(stop, at): &(FocusHandle, Option<Region>)| {
                    (region.is_some() && *at == region).then(|| stop.clone())
                };
                let after = stops[at + 1..].iter().filter_map(same);
                let before = stops[..at].iter().rev().filter_map(same);
                after.take(1).chain(before.take(1)).collect()
            }
            None => Vec::new(),
        };
        log::debug!(
            target: "focus",
            "focus: noted {held:?} in {region:?}, {} stop(s) beside it",
            near.len()
        );
        Some(Self { held, region, near })
    }

    /// The region the stop lay in.
    pub fn region(&self) -> Option<Region> {
        self.region
    }

    /// The stop that held the focus.
    pub fn held(&self) -> &FocusHandle {
        &self.held
    }

    /// Whether the stop that held the focus is still drawn.
    pub fn is_rendered(&self, window: &Window) -> bool {
        self.held.is_rendered(window)
    }

    /// Gives the focus back as [`KeyboardSpot::give_back`] does, for a dialog closing in this
    /// frame, which still stood over the page in the last one. A stop not drawn then is focused
    /// all the same, since it keeps the focus if it is drawn again in this frame, and once the
    /// frame is drawn its neighbours and its region's first stop are tried when it did not.
    /// `otherwise` runs when nothing of the spot took the focus.
    pub fn give_back_once_drawn(
        self,
        otherwise: impl FnOnce(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.is_rendered(window) {
            log::debug!(target: "focus", "focus: gave back {:?}, still drawn", self.held);
            window.focus(&self.held, cx);
            redraw_for_focus(window, cx);
            return;
        }
        log::debug!(
            target: "focus",
            "focus: {:?} was not drawn under the dialog, focused for this frame",
            self.held
        );
        window.focus(&self.held, cx);
        redraw_for_focus(window, cx);
        window.on_next_frame(move |window, cx| {
            if self.held.is_focused(window) && self.is_rendered(window) {
                log::debug!(target: "focus", "focus: {:?} kept it, drawn again", self.held);
                return;
            }
            if !self.give_back(window, cx) {
                log::debug!(target: "focus", "focus: nothing of the spot is drawn, falling back");
                otherwise(window, cx);
            }
        });
    }

    /// Gives the focus back to the stop, or when it is no longer drawn to the nearest stop beside
    /// it in its region, then to the region's first stop. Answers whether any of them took it.
    pub fn give_back(&self, window: &mut Window, cx: &mut App) -> bool {
        for (at, stop) in std::iter::once(&self.held).chain(&self.near).enumerate() {
            let drawn = stop.is_rendered(window);
            log::debug!(
                target: "focus",
                "focus: give back, {} {stop:?} drawn {drawn}",
                match at {
                    0 => "the stop",
                    _ => "its neighbour",
                }
            );
            if drawn {
                window.focus(stop, cx);
                return true;
            }
        }
        let entered = self
            .region
            .is_some_and(|region| enter_region(region, false, window, cx));
        log::debug!(
            target: "focus",
            "focus: give back, first stop of {:?} took it {entered}: {:?}",
            self.region,
            window.focused(cx)
        );
        entered
    }
}

/// Every tab stop of the drawn window in tab order, each with the region it lies in. The walk
/// starts with nothing focused, which is where the order starts, and stops once it comes round.
/// The focus moves along the way and the caller puts it where it belongs.
fn stops(window: &mut Window, cx: &mut App) -> Vec<(FocusHandle, Option<Region>)> {
    window.blur(cx);
    let mut stops: Vec<(FocusHandle, Option<Region>)> = Vec::new();
    loop {
        window.focus_next(cx);
        let Some(focused) = window.focused(cx) else {
            break;
        };
        if stops.iter().any(|(stop, _)| *stop == focused) {
            break;
        }
        stops.push((focused, Region::focused(window)));
    }
    stops
}

/// Which of `order`, the regions of the window's stops in tab order, F6 goes to from `from`:
/// the first stop of the next region holding any, or of the previous one going backwards, round
/// at either end. From outside every region it goes to the first region, or the last going
/// backwards. With only the focused region holding stops it goes to that region's first stop.
/// Stops outside every region are passed over, and `None` means there is nowhere to go.
pub fn target(order: &[Option<Region>], from: Option<Region>, forward: bool) -> Option<usize> {
    let present: Vec<Region> = Region::ORDER
        .into_iter()
        .filter(|region| order.contains(&Some(*region)))
        .collect();
    let count = present.len();
    let region = match from.and_then(|from| present.iter().position(|region| *region == from)) {
        Some(at) => match forward {
            true => present[(at + 1) % count],
            false => present[(at + count - 1) % count],
        },
        None => match (from, forward) {
            // a region with no stops of its own is passed over from its place in the order
            (Some(from), _) => {
                let rank = |region: &Region| Region::ORDER.iter().position(|r| r == region);
                let place = rank(&from);
                match forward {
                    true => present
                        .iter()
                        .find(|region| rank(region) > place)
                        .or_else(|| present.first()),
                    false => present
                        .iter()
                        .rev()
                        .find(|region| rank(region) < place)
                        .or_else(|| present.last()),
                }
                .copied()?
            }
            (None, true) => *present.first()?,
            (None, false) => *present.last()?,
        },
    };
    order.iter().position(|stop| *stop == Some(region))
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBinding, TestAppContext, VisualTestContext, div};

    use super::*;
    use crate::{NextField, PreviousField, TabThroughWindow as _};

    const T: Option<Region> = Some(Region::TitleBar);
    const S: Option<Region> = Some(Region::Sidebar);
    const P: Option<Region> = Some(Region::Page);
    const B: Option<Region> = Some(Region::PlayerBar);
    const O: Option<Region> = Some(Region::Toasts);

    #[test]
    fn f6_goes_to_the_first_stop_of_the_next_region_and_comes_round() {
        let order = [T, T, S, P, P, P, B, B];
        assert_eq!(target(&order, T, true), Some(2));
        assert_eq!(target(&order, S, true), Some(3));
        assert_eq!(target(&order, P, true), Some(6));
        // from the last region it comes round to the first
        assert_eq!(target(&order, B, true), Some(0));
    }

    #[test]
    fn shift_f6_goes_to_the_first_stop_of_the_previous_region() {
        let order = [T, T, S, P, P, P, B, B];
        assert_eq!(target(&order, B, false), Some(3));
        assert_eq!(target(&order, P, false), Some(2));
        assert_eq!(target(&order, S, false), Some(0));
        assert_eq!(target(&order, T, false), Some(6));
    }

    #[test]
    fn a_region_without_stops_is_passed_over() {
        // no panel and no toasts: the player bar comes after the page
        let order = [T, S, P, B];
        assert_eq!(target(&order, P, true), Some(3));
        // a focused region that holds no stop of its own, such as a page whose only control
        // just went away, still goes on from its place
        let order = [T, S, B];
        assert_eq!(target(&order, P, true), Some(2));
        assert_eq!(target(&order, P, false), Some(1));
    }

    #[test]
    fn toasts_come_last_and_f6_reaches_them_while_one_shows() {
        let order = [T, S, P, B, O, O];
        assert_eq!(target(&order, B, true), Some(4));
        assert_eq!(target(&order, O, true), Some(0));
        assert_eq!(target(&order, T, false), Some(4));
    }

    #[test]
    fn from_outside_every_region_f6_starts_at_either_end() {
        let order = [None, T, S, P];
        assert_eq!(target(&order, None, true), Some(1));
        assert_eq!(target(&order, None, false), Some(3));
        assert_eq!(target(&[None, None], None, true), None);
        assert_eq!(target(&[], Some(Region::Page), true), None);
    }

    #[test]
    fn a_lone_region_goes_to_its_own_first_stop() {
        let order = [P, P, P];
        assert_eq!(target(&order, P, true), Some(0));
        assert_eq!(target(&order, P, false), Some(0));
    }

    /// A window drawn out of order: the toasts first, the player bar before the page and the
    /// page's toolbar inside the title bar, as the real shell draws them.
    struct Shell {
        main: FocusHandle,
        back: FocusHandle,
        toolbar: FocusHandle,
        account: FocusHandle,
        nav: FocusHandle,
        grid: FocusHandle,
        play: FocusHandle,
        toast: FocusHandle,
        /// Whether a toast shows.
        toasting: bool,
    }

    impl Render for Shell {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let stop = |handle: &FocusHandle| div().track_focus(handle);
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .jumps_regions()
                .when(self.toasting, |this| {
                    this.child(div().region(Region::Toasts).child(stop(&self.toast)))
                })
                .child(
                    div()
                        .child(div().region(Region::TitleBar).child(stop(&self.back)))
                        .child(div().region(Region::Page).child(stop(&self.toolbar)))
                        .child(div().region(Region::TitleBar).child(stop(&self.account))),
                )
                .child(div().region(Region::PlayerBar).child(stop(&self.play)))
                .child(div().region(Region::Sidebar).child(stop(&self.nav)))
                .child(div().region(Region::Page).child(stop(&self.grid)))
        }
    }

    fn shell(cx: &mut TestAppContext) -> (gpui::Entity<Shell>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Shell")),
                KeyBinding::new("shift-tab", PreviousField, Some("Shell")),
                KeyBinding::new("f6", NextRegion, Some("Shell")),
                KeyBinding::new("shift-f6", PreviousRegion, Some("Shell")),
            ])
        });
        let (shell, cx) = cx.add_window_view(|_, cx| Shell {
            main: cx.focus_handle(),
            back: cx.focus_handle().tab_stop(true),
            toolbar: cx.focus_handle().tab_stop(true),
            account: cx.focus_handle().tab_stop(true),
            nav: cx.focus_handle().tab_stop(true),
            grid: cx.focus_handle().tab_stop(true),
            play: cx.focus_handle().tab_stop(true),
            toast: cx.focus_handle().tab_stop(true),
            toasting: false,
        });
        let main = shell.read_with(cx, |shell, _| shell.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        (shell, cx)
    }

    fn focused(
        shell: &gpui::Entity<Shell>,
        cx: &mut VisualTestContext,
        pick: fn(&Shell) -> &FocusHandle,
    ) -> bool {
        let handle = shell.read_with(cx, |shell, _| pick(shell).clone());
        cx.update(|window, _| handle.is_focused(window))
    }

    #[gpui::test]
    fn tab_walks_the_regions_in_order_whatever_order_they_are_drawn_in(cx: &mut TestAppContext) {
        let (shell, cx) = shell(cx);
        let walk: [fn(&Shell) -> &FocusHandle; 7] = [
            |shell| &shell.back,
            |shell| &shell.account,
            |shell| &shell.nav,
            |shell| &shell.toolbar,
            |shell| &shell.grid,
            |shell| &shell.play,
            |shell| &shell.back,
        ];
        for pick in walk {
            cx.simulate_keystrokes("tab");
            assert!(focused(&shell, cx, pick));
        }
        // and back the other way, round the end
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(&shell, cx, |shell| &shell.play));
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(&shell, cx, |shell| &shell.grid));
    }

    #[gpui::test]
    fn f6_cycles_through_the_first_stop_of_each_region(cx: &mut TestAppContext) {
        let (shell, cx) = shell(cx);
        let cycle: [fn(&Shell) -> &FocusHandle; 5] = [
            |shell| &shell.back,
            |shell| &shell.nav,
            |shell| &shell.toolbar,
            |shell| &shell.play,
            |shell| &shell.back,
        ];
        for pick in cycle {
            cx.simulate_keystrokes("f6");
            assert!(focused(&shell, cx, pick));
        }
        cx.simulate_keystrokes("shift-f6");
        assert!(focused(&shell, cx, |shell| &shell.play));
        // from inside a region Shift-F6 goes to the first stop of the one before it
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(&shell, cx, |shell| &shell.grid));
        cx.simulate_keystrokes("shift-f6");
        assert!(focused(&shell, cx, |shell| &shell.nav));

        // a toast that shows is a region of its own, after the player bar
        shell.update(cx, |shell, cx| {
            shell.toasting = true;
            cx.notify();
        });
        cx.run_until_parked();
        let play = shell.read_with(cx, |shell, _| shell.play.clone());
        cx.update(|window, cx| window.focus(&play, cx));
        cx.simulate_keystrokes("f6");
        assert!(focused(&shell, cx, |shell| &shell.toast));
        cx.simulate_keystrokes("f6");
        assert!(focused(&shell, cx, |shell| &shell.back));
    }

    actions!(region_tests, [Toggle]);

    /// A title bar with a text field and a button after it, a player bar with a play button that
    /// Space presses, and a toast with two buttons over a page button that held the focus.
    struct Window2 {
        main: FocusHandle,
        field: gpui::Entity<crate::Input>,
        after: FocusHandle,
        page: FocusHandle,
        play: FocusHandle,
        toast: ToastFocus,
        before: FocusReturn,
        /// Whether the toast still shows.
        toasting: bool,
        /// Whether the play button is drawn, as it is while a song is on.
        playing: bool,
        plays: usize,
        toggles: usize,
        opened: usize,
    }

    use crate::{Button, FocusReturn, Toast, ToastFocus};

    impl Render for Window2 {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let held = self.toast.holds(window);
            self.before.note(held, window, cx);
            let before = self.before.clone();
            let toast = self.toast.clone();
            let back = move |window: &mut Window, cx: &mut App| {
                if toast.holds(window) {
                    before.give_back(window, cx);
                }
            };
            let (on_open, on_dismiss) = (back.clone(), back);
            div()
                .key_context("Workspace")
                .track_focus(&self.main)
                .tabs_through_window()
                .jumps_regions()
                .on_action(cx.listener(|this, _: &Toggle, _, _| this.toggles += 1))
                .child(
                    div()
                        .region(Region::TitleBar)
                        .child(self.field.clone())
                        .child(div().track_focus(&self.after)),
                )
                .child(
                    div()
                        .region(Region::Page)
                        .child(div().track_focus(&self.page)),
                )
                .child(div().region(Region::PlayerBar).when(self.playing, |bar| {
                    bar.child(
                        Button::new("play")
                            .label("Play")
                            .reachable()
                            .focus(&self.play)
                            .on_click(cx.listener(|this, _, _, _| this.plays += 1)),
                    )
                }))
                .when(self.toasting, |this| {
                    this.child(
                        div().region(Region::Toasts).child(
                            div()
                                .id("toasts")
                                .key_context("Toasts")
                                .on_action(cx.listener(|this, _: &crate::Dismiss, window, cx| {
                                    this.before.give_back(window, cx)
                                }))
                                .child(
                                    Toast::new("toast", "Saved to Road trip")
                                        .focus(&self.toast)
                                        .action(
                                            "Open playlist",
                                            cx.listener(move |this, _, window, cx| {
                                                on_open(window, cx);
                                                this.opened += 1;
                                                this.toasting = false;
                                            }),
                                        )
                                        .on_dismiss(cx.listener(move |this, _, window, cx| {
                                            on_dismiss(window, cx);
                                            this.toasting = false;
                                        })),
                                ),
                        ),
                    )
                })
        }
    }

    fn window2(cx: &mut TestAppContext) -> (gpui::Entity<Window2>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([
                // as the app binds them: Tab in every region, F6 anywhere, Space to play and pause
                // away from a field, and left unbound on a button so gpui presses it
                KeyBinding::new("tab", NextField, Some(REGION_CONTEXT)),
                KeyBinding::new("shift-tab", PreviousField, Some(REGION_CONTEXT)),
                KeyBinding::new("f6", NextRegion, None),
                KeyBinding::new("space", Toggle, Some("Workspace && !Input")),
                KeyBinding::new("space", gpui::NoAction, Some(crate::PRESSABLE_CONTEXT)),
                KeyBinding::new("enter", gpui::NoAction, Some(crate::PRESSABLE_CONTEXT)),
                KeyBinding::new("space", crate::Space, Some(crate::INPUT_CONTEXT)),
                KeyBinding::new("escape", crate::Dismiss, Some("Toasts")),
            ])
        });
        let (view, cx) = cx.add_window_view(|_, cx| Window2 {
            main: cx.focus_handle(),
            field: cx.new(|cx| crate::Input::new("Search", cx)),
            after: cx.focus_handle().tab_stop(true),
            page: cx.focus_handle().tab_stop(true),
            play: cx.focus_handle().tab_stop(true),
            toast: ToastFocus::new(cx),
            before: FocusReturn::default(),
            toasting: false,
            playing: true,
            plays: 0,
            toggles: 0,
            opened: 0,
        });
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn tab_leaves_a_text_field_for_the_next_stop_and_types_nothing(cx: &mut TestAppContext) {
        let (view, cx) = window2(cx);
        let field = view.read_with(cx, |view, _| view.field.clone());
        cx.update(|window, cx| field.update(cx, |field, cx| field.focus(window, cx)));
        cx.run_until_parked();
        cx.simulate_input("ab");
        cx.simulate_keystrokes("tab");
        assert!(focused2(&view, cx, |view| &view.after));
        assert_eq!(
            field.read_with(cx, |field, _| field.text().to_owned()),
            "ab"
        );
        // and Space in the field still types a space rather than playing
        cx.update(|window, cx| field.update(cx, |field, cx| field.focus(window, cx)));
        cx.simulate_keystrokes("space");
        assert_eq!(view.read_with(cx, |view, _| view.toggles), 0);
    }

    #[gpui::test]
    fn space_on_a_focused_transport_button_presses_it_once(cx: &mut TestAppContext) {
        let (view, cx) = window2(cx);
        let play = view.read_with(cx, |view, _| view.play.clone());
        // away from any control Space plays and pauses
        cx.simulate_keystrokes("space");
        assert_eq!(
            view.read_with(cx, |view, _| (view.plays, view.toggles)),
            (0, 1)
        );
        cx.update(|window, cx| window.focus(&play, cx));
        cx.run_until_parked();
        press(cx, "space");
        // the button is pressed and play and pause does not run on top of it
        assert_eq!(
            view.read_with(cx, |view, _| (view.plays, view.toggles)),
            (1, 1)
        );
        press(cx, "enter");
        assert_eq!(
            view.read_with(cx, |view, _| (view.plays, view.toggles)),
            (2, 1)
        );
    }

    /// Presses and lets go of `key`, as gpui presses a focused button on the key's release.
    fn press(cx: &mut VisualTestContext, key: &'static str) {
        cx.simulate_keystrokes(key);
        let keystroke = gpui::Keystroke::parse(key).expect("a valid keystroke");
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
    }

    fn focused2(
        view: &gpui::Entity<Window2>,
        cx: &mut VisualTestContext,
        pick: fn(&Window2) -> &FocusHandle,
    ) -> bool {
        let handle = view.read_with(cx, |view, _| pick(view).clone());
        cx.update(|window, _| handle.is_focused(window))
    }

    /// Whether one of the toast's buttons holds the focus.
    fn on_toast(view: &gpui::Entity<Window2>, cx: &mut VisualTestContext) -> bool {
        let toast = view.read_with(cx, |view, _| view.toast.clone());
        cx.update(|window, _| toast.holds(window))
    }

    #[gpui::test]
    fn a_toasts_buttons_are_reached_last_and_hand_the_focus_back(cx: &mut TestAppContext) {
        let (view, cx) = window2(cx);
        let page = view.read_with(cx, |view, _| view.page.clone());
        view.update(cx, |view, cx| {
            view.toasting = true;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&page, cx));
        cx.run_until_parked();

        // after the player bar Tab comes onto the toast, the region after it
        cx.simulate_keystrokes("tab");
        assert!(focused2(&view, cx, |view| &view.play));
        cx.simulate_keystrokes("tab");
        assert!(on_toast(&view, cx));
        // Escape hands the focus back to the play button, which held it before
        cx.simulate_keystrokes("escape");
        assert!(focused2(&view, cx, |view| &view.play));

        // F6 from the page reaches the toast too, past the player bar
        cx.update(|window, cx| window.focus(&page, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("f6");
        assert!(focused2(&view, cx, |view| &view.play));
        cx.simulate_keystrokes("f6");
        assert!(on_toast(&view, cx));
        // pressing its action with the keys hands the focus back as the toast goes
        press(cx, "enter");
        assert_eq!(view.read_with(cx, |view, _| view.opened), 1);
        assert!(!view.read_with(cx, |view, _| view.toasting));
        assert!(focused2(&view, cx, |view| &view.play));
        // and with the toast gone, F6 from the player bar comes round to the title bar, on its
        // text field, the first of its stops
        cx.simulate_keystrokes("f6");
        let field = view.read_with(cx, |view, _| view.field.clone());
        assert!(cx.update(|window, cx| {
            gpui::Focusable::focus_handle(field.read(cx), cx).is_focused(window)
        }));
    }

    #[gpui::test]
    fn a_region_is_entered_on_its_first_or_last_stop(cx: &mut TestAppContext) {
        let (view, cx) = window2(cx);
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| super::enter_region(Region::Page, false, window, cx)));
        assert!(focused2(&view, cx, |view| &view.page));
        assert!(cx.update(|window, cx| super::enter_region(Region::TitleBar, true, window, cx)));
        assert!(focused2(&view, cx, |view| &view.after));
        // a region with no stops leaves the focus where it was
        assert!(!cx.update(|window, cx| super::enter_region(Region::Panel, false, window, cx)));
        assert!(focused2(&view, cx, |view| &view.after));
    }

    /// A reachable button alone at the window's corner.
    struct Lone {
        main: FocusHandle,
        button: FocusHandle,
        presses: usize,
    }

    impl Render for Lone {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().track_focus(&self.main).child(
                Button::new("lone")
                    .label("Mute")
                    .reachable()
                    .focus(&self.button)
                    .on_click(cx.listener(|this, _, _, _| this.presses += 1)),
            )
        }
    }

    #[gpui::test]
    fn no_press_of_any_pointer_button_gives_a_reachable_button_the_focus(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::Theme::dark()));
        let (view, cx) = cx.add_window_view(|_, cx| Lone {
            main: cx.focus_handle(),
            button: cx.focus_handle().tab_stop(true),
            presses: 0,
        });
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        let on = gpui::point(gpui::px(4.), gpui::px(4.));
        for button in [
            gpui::MouseButton::Right,
            gpui::MouseButton::Middle,
            gpui::MouseButton::Left,
        ] {
            cx.simulate_mouse_down(on, button, gpui::Modifiers::none());
            cx.simulate_mouse_up(on, button, gpui::Modifiers::none());
            cx.run_until_parked();
            assert!(
                cx.update(|window, _| main.is_focused(window)),
                "{button:?} left the focus where it was"
            );
        }
        // the left button still presses it
        assert_eq!(view.read_with(cx, |view, _| view.presses), 1);
    }

    #[gpui::test]
    fn escape_on_a_toast_goes_to_the_fallback_once_what_held_the_focus_is_gone(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = window2(cx);
        let (main, play) = view.read_with(cx, |view, _| (view.main.clone(), view.play.clone()));
        cx.update(|_, cx| crate::FocusFallback::set(Some(main.clone()), cx));
        view.update(cx, |view, cx| {
            view.toasting = true;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&play, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        assert!(on_toast(&view, cx));
        // the song ends while the keyboard is on the toast, and its play button goes with it
        view.update(cx, |view, cx| {
            view.playing = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(!cx.update(|window, _| play.is_focused(window)));
        assert!(cx.update(|window, _| main.is_focused(window)));
    }

    /// A page whose buttons hold focus handles of their own, kept under their ids, beside a
    /// player bar, with a dialog that can stand over them while the page goes on redrawing.
    struct Behind {
        main: FocusHandle,
        dialog: FocusHandle,
        /// Whether the dialog stands over the page.
        open: bool,
        /// Bumped to redraw the page's middle button under another id, as a page does that lays
        /// the stop out afresh while the dialog is up.
        generation: usize,
        /// Whether the page draws any button at all.
        filled: bool,
        frames: usize,
    }

    impl Render for Behind {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.frames += 1;
            let generation = self.generation;
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(div().region(Region::Page).when(self.filled, |page| {
                    page.child(Button::new("shuffle").label("Shuffle").reachable())
                        .child(
                            Button::new(("download", generation))
                                .label("Download")
                                .reachable(),
                        )
                        .child(Button::new("more").label("More").reachable())
                }))
                .child(
                    div()
                        .region(Region::PlayerBar)
                        .child(Button::new("heart").label("Like").reachable()),
                )
                .when(self.open, |this| {
                    this.child(div().id("dialog").track_focus(&self.dialog))
                })
        }
    }

    thread_local! {
        /// The window's first stop in the last round trip.
        static FIRST: std::cell::RefCell<Option<FocusHandle>> = const { std::cell::RefCell::new(None) };
    }

    /// Tabs to the `count`th stop of the window and opens the dialog over it, noting where the
    /// keyboard stood, redraws the page a few times, then closes the dialog and gives the focus
    /// back, answering the focus before the dialog and after it closed, the region it ended in
    /// and whether any stop took it back.
    fn round_trip(
        cx: &mut TestAppContext,
        count: usize,
        change: fn(&mut Behind),
    ) -> (
        Option<FocusHandle>,
        Option<FocusHandle>,
        Option<Region>,
        bool,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([KeyBinding::new("tab", NextField, Some("Shell"))]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Behind {
            main: cx.focus_handle(),
            dialog: cx.focus_handle(),
            open: false,
            generation: 0,
            filled: true,
            frames: 0,
        });
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        let first = cx.update(|window, cx| window.focused(cx));
        FIRST.with(|cell| *cell.borrow_mut() = first);
        for _ in 1..count {
            cx.simulate_keystrokes("tab");
        }
        let before = cx.update(|window, cx| window.focused(cx));
        let spot = cx.update(KeyboardSpot::note);
        assert_eq!(cx.update(|window, cx| window.focused(cx)), before);
        let dialog = view.read_with(cx, |view, _| view.dialog.clone());
        view.update(cx, |view, cx| {
            view.open = true;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&dialog, cx));
        cx.run_until_parked();
        for _ in 0..3 {
            view.update(cx, |view, cx| {
                change(view);
                cx.notify();
            });
            cx.run_until_parked();
        }
        assert!(view.read_with(cx, |view, _| view.frames) > 4);
        view.update(cx, |view, cx| {
            view.open = false;
            cx.notify();
        });
        cx.run_until_parked();
        let spot = spot.expect("a stop held the focus");
        let gave = cx.update(|window, cx| spot.give_back(window, cx));
        cx.run_until_parked();
        let after = cx.update(|window, cx| window.focused(cx));
        let region = cx.update(|window, _| Region::focused(window));
        (before, after, region, gave)
    }

    #[gpui::test]
    fn a_page_stop_a_dialog_opened_from_takes_the_focus_back(cx: &mut TestAppContext) {
        // the page redraws under the dialog and its buttons keep their ids
        let (before, after, _, gave) = round_trip(cx, 2, |_| {});
        assert!(before.is_some() && gave);
        assert_eq!(before, after);
    }

    #[gpui::test]
    fn a_page_stop_drawn_afresh_gives_the_focus_to_its_neighbour(cx: &mut TestAppContext) {
        // Download, laid out again under a new id, is not the stop it was, so the focus goes to
        // More beside it, still on the page
        let (before, after, region, gave) = round_trip(cx, 2, |view| view.generation += 1);
        assert!(gave);
        assert_ne!(before, after);
        // nor to Shuffle, the page's first stop, which only a page with no stop beside it gets
        assert_ne!(after, FIRST.with(|first| first.borrow().clone()));
        assert_eq!(region, Some(Region::Page));
        assert!(after.is_some());
    }

    #[gpui::test]
    fn a_page_that_lost_its_stops_hands_the_focus_on_as_it_can(cx: &mut TestAppContext) {
        // with the page empty nothing of it can take the focus, so the caller falls back
        let (_, _, region, gave) = round_trip(cx, 1, |view| view.filled = false);
        assert!(!gave);
        assert_ne!(region, Some(Region::Page));
    }

    /// A page drawn as a cached view of its own, as the app's pages are, holding a reachable
    /// button that keeps its focus under its id.
    struct CachedPage;

    impl Render for CachedPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .region(Region::Page)
                .child(Button::new("shuffle").label("Shuffle").reachable())
                .child(Button::new("more").label("More").reachable())
        }
    }

    /// A window over a cached page, with a dialog whose stop holds the keyboard while it is open,
    /// that gives the keyboard back from its own render as the dialog closes, as the app's root
    /// does, while a focus-lost fallback takes it to the window's root.
    struct Over {
        main: FocusHandle,
        dialog: FocusHandle,
        page: gpui::Entity<CachedPage>,
        open: bool,
        spot: Option<KeyboardSpot>,
        restore: bool,
    }

    impl Render for Over {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if std::mem::take(&mut self.restore)
                && let Some(spot) = self.spot.take()
            {
                spot.give_back(window, cx);
            }
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(
                    gpui::AnyView::from(self.page.clone()).cached(gpui::StyleRefinement::default()),
                )
                .when(self.open, |this| {
                    this.child(div().id("dialog").track_focus(&self.dialog))
                })
        }
    }

    #[gpui::test]
    fn a_stop_on_a_cached_page_takes_the_keyboard_back_as_the_dialog_over_it_closes(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([KeyBinding::new("tab", NextField, Some("Shell"))]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Over {
            main: cx.focus_handle(),
            dialog: cx.focus_handle(),
            page: cx.new(|_| CachedPage),
            open: false,
            spot: None,
            restore: false,
        });
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| {
            window.focus(&main, cx);
            let fallback = main.clone();
            view.update(cx, |_, cx| {
                cx.on_focus_lost(window, move |_, window, cx| window.focus(&fallback, cx))
                    .detach();
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab tab");
        let before = cx.update(|window, cx| window.focused(cx));
        let spot = cx.update(KeyboardSpot::note);
        let dialog = view.read_with(cx, |view, _| view.dialog.clone());
        view.update(cx, |view, cx| {
            view.open = true;
            view.spot = spot;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&dialog, cx));
        cx.run_until_parked();
        // the dialog goes, taking its focused stop with it, and the root gives the keyboard back
        // in the same frame
        view.update(cx, |view, cx| {
            view.open = false;
            view.restore = true;
            cx.notify();
        });
        cx.run_until_parked();
        let after = cx.update(|window, cx| window.focused(cx));
        assert_ne!(after.as_ref(), Some(&main), "the keyboard fell to the root");
        assert_eq!(after, before);
    }

    /// A window whose page is drawn only while no dialog stands over it, its one stop holding a
    /// focus of its own, and a dialog that Escape closes, giving the keyboard back as the app's
    /// root does.
    struct Covered {
        main: FocusHandle,
        stop: FocusHandle,
        dialog: FocusHandle,
        open: bool,
        spot: Option<KeyboardSpot>,
        restore: bool,
    }

    impl Render for Covered {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if std::mem::take(&mut self.restore)
                && let Some(spot) = self.spot.take()
            {
                spot.give_back_once_drawn(|_, _| {}, window, cx);
            }
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .when(!self.open, |this| {
                    this.child(
                        div().region(Region::Page).child(
                            Button::new("shuffle")
                                .label("Shuffle")
                                .reachable()
                                .focus(&self.stop),
                        ),
                    )
                })
                .when(self.open, |this| {
                    this.child(
                        div()
                            .id("dialog")
                            .key_context("Dialog")
                            .track_focus(&self.dialog)
                            .on_action(cx.listener(|this, _: &crate::Dismiss, _, cx| {
                                this.open = false;
                                this.restore = true;
                                cx.notify();
                            })),
                    )
                })
        }
    }

    #[gpui::test]
    fn escape_closing_a_dialog_gives_the_keyboard_back_to_the_page_stop_it_covered(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([KeyBinding::new("escape", crate::Dismiss, Some("Dialog"))]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Covered {
            main: cx.focus_handle(),
            stop: cx.focus_handle().tab_stop(true),
            dialog: cx.focus_handle(),
            open: false,
            spot: None,
            restore: false,
        });
        let (main, stop, dialog) = view.read_with(cx, |view, _| {
            (view.main.clone(), view.stop.clone(), view.dialog.clone())
        });
        cx.update(|window, cx| {
            window.focus(&stop, cx);
            let fallback = main.clone();
            view.update(cx, |_, cx| {
                cx.on_focus_lost(window, move |_, window, cx| window.focus(&fallback, cx))
                    .detach();
            });
        });
        cx.run_until_parked();
        let spot = cx.update(KeyboardSpot::note);
        view.update(cx, |view, cx| {
            view.open = true;
            view.spot = spot;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&dialog, cx));
        cx.run_until_parked();
        // the page comes back in the frame the dialog leaves, so its stop is not drawn yet as
        // the dialog closes
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        let after = cx.update(|window, cx| window.focused(cx));
        assert_ne!(after.as_ref(), Some(&main), "the keyboard fell to the root");
        assert_eq!(after, Some(stop));
    }

    /// A page drawn as a cached view, counting its renders, holding two reachable buttons.
    struct CountedPage {
        renders: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Render for CountedPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div()
                .region(Region::Page)
                .child(Button::new("shuffle").label("Shuffle").reachable())
                .child(Button::new("more").label("More").reachable())
        }
    }

    /// A window over a cached page with a dialog Escape closes, giving the keyboard back from
    /// its own render as the app's root does.
    struct OverCached {
        main: FocusHandle,
        dialog: FocusHandle,
        page: gpui::Entity<CountedPage>,
        open: bool,
        spot: Option<KeyboardSpot>,
        restore: bool,
    }

    impl Render for OverCached {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if std::mem::take(&mut self.restore)
                && let Some(spot) = self.spot.take()
            {
                spot.give_back_once_drawn(|_, _| {}, window, cx);
            }
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(
                    gpui::AnyView::from(self.page.clone()).cached(gpui::StyleRefinement::default()),
                )
                .when(self.open, |this| {
                    this.child(
                        div()
                            .id("dialog")
                            .key_context("Dialog")
                            .track_focus(&self.dialog)
                            .on_action(cx.listener(|this, _: &crate::Dismiss, _, cx| {
                                this.open = false;
                                this.restore = true;
                                cx.notify();
                            })),
                    )
                })
        }
    }

    #[gpui::test]
    fn a_stop_on_a_cached_page_draws_its_ring_and_takes_the_reader_back_as_a_dialog_closes(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([KeyBinding::new("escape", crate::Dismiss, Some("Dialog"))]);
        });
        let renders = std::rc::Rc::new(std::cell::Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, cx| OverCached {
            main: cx.focus_handle(),
            dialog: cx.focus_handle(),
            page: cx.new(|_| CountedPage {
                renders: renders.clone(),
            }),
            open: false,
            spot: None,
            restore: false,
        });
        cx.update(|window, _| {
            window.set_a11y_active_for_test(true);
            window.refresh();
        });
        cx.run_until_parked();
        assert!(cx.update(|window, cx| enter_region(Region::Page, false, window, cx)));
        cx.run_until_parked();
        let before = cx.update(|window, cx| window.focused(cx));
        let spot = cx.update(KeyboardSpot::note);
        let dialog = view.read_with(cx, |view, _| view.dialog.clone());
        view.update(cx, |view, cx| {
            view.open = true;
            view.spot = spot;
            cx.notify();
        });
        cx.update(|window, cx| window.focus(&dialog, cx));
        cx.run_until_parked();
        let drawn = renders.get();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cx.update(|window, cx| window.focused(cx)), before);
        // the page was drawn again once the focus came back into it, so its ring shows
        assert!(
            renders.get() > drawn,
            "the cached page replayed its last frame"
        );
        // and the reader hears the stop focused, not the window
        let json = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("a frame drawn with a screen reader connected sends its tree");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("the tree is JSON");
        let focused = tree["gpui_focus"]
            .as_str()
            .unwrap_or_else(|| panic!("nothing is focused for the reader: {json}"));
        assert_eq!(
            tree["nodes"][focused]["aria"]["label"], "Shuffle",
            "the reader's focus is elsewhere: {json}"
        );
    }
}
