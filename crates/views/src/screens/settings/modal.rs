use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, FocusHandle, Focusable as _, Pixels, Render,
    ScrollHandle, Window, div,
};
use i18n::t;
use input::{NAV_LIST_CONTEXT, NextSettingsTab, PreviousSettingsTab, SETTINGS_CONTEXT};
use router::{Destination, SettingsGroup, SettingsPage, SettingsTab, navigate};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Button, Label, Modal, NextField, PreviousField, Roving, Scrollbar, Scroller,
    SelectFirst, SelectLast, SelectNext, SelectPrevious, Step, TabsWithin as _,
};

use super::layout::Nav;
use super::{Layout, SettingsView};
use crate::screens::equalizer::EqualizerView;
use crate::shared::nav::{nav_icon, nav_row};

/// How much stronger the settings scrim is than the standard dialog scrim.
const SCRIM_STRENGTH: f32 = 1.25;
/// How far a group's heading in the sidebar stands below the group above, in pads, so each
/// group reads as its own.
const HEADING_ROOM: f32 = 2.5;

/// The dialog settings open in, centred over the page they were opened on: the search and the
/// categories in a sidebar flush beside the page of the category on show, the way the app's
/// own sidebar stands beside its pages. A dialog whose sidebar would crowd the page puts the
/// search across its top and the categories in a rail of icons. Escape, the close button and a
/// click outside step out of whatever is open inside it first, and close it once nothing is,
/// back onto the page beneath.
pub struct SettingsModal {
    view: Entity<SettingsView>,
    /// The equalizer's page, which opens from Sound in the same pane.
    equalizer: Entity<EqualizerView>,
    /// The category clicked last, kept free of the hover shade until the pointer leaves it, so
    /// the change of selection never flashes.
    calm: Option<SettingsTab>,
    /// Scroll to a new selection once, then leave the list where the listener scrolls it.
    revealed: Option<(SettingsTab, Nav)>,
    /// What holds the keyboard while the equalizer is on show, since its page has no focus of
    /// its own to hold it in the dialog.
    focus: FocusHandle,
    /// Scrolls the categories where the dialog is too short to show them all.
    scrollbar: Entity<Scrollbar>,
    /// The categories, one stop for Tab that the arrows walk, entered on the one on show.
    rows: Roving<usize>,
}

impl SettingsModal {
    pub fn new(
        view: Entity<SettingsView>,
        equalizer: Entity<EqualizerView>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        cx.observe(&router::trail(cx), |_, _, cx| cx.notify())
            .detach();
        let me = cx.entity_id();
        Self {
            view,
            equalizer,
            calm: None,
            revealed: None,
            focus: cx.focus_handle(),
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).passive().watching(me)),
            rows: Roving::default(),
        }
    }

    /// What holds the keyboard while settings are open, so keys and Tab stay in the dialog: the
    /// settings page's own focus, or the dialog's while the equalizer is on show.
    pub(crate) fn dialog_focus(&self, cx: &App) -> FocusHandle {
        match router::trail(cx).read(cx).current() {
            Destination::Equalizer => self.focus.clone(),
            _ => self.view.read(cx).dialog_focus(),
        }
    }

    /// What takes the keyboard as the dialog opens: the category on show, a stop of its own that
    /// Tab and the arrows go on from, or the first category while a search chooses none.
    pub(crate) fn entry_focus(&mut self, cx: &mut App) -> FocusHandle {
        let chosen = router::trail(cx)
            .read(cx)
            .current()
            .settings_page()
            .map(SettingsPage::tab);
        let index = SettingsTab::ALL
            .iter()
            .position(|tab| Some(*tab) == chosen)
            .unwrap_or(0);
        self.rows.focus(&index, cx)
    }

    /// Whether one of the categories holds the keyboard, as it does after Enter or Space opened
    /// it, so a move to its page leaves the keyboard on the categories, as the sidebar does.
    pub(crate) fn holds_category(&self, window: &Window) -> bool {
        self.rows.holds_any(window)
    }

    /// Returns the category list to its first row each time Settings opens.
    pub(crate) fn reset_scroll(&mut self, cx: &mut Context<Self>) {
        self.calm = None;
        self.revealed = None;
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        cx.notify();
    }

    /// Steps from the current tab, including from a drill-in or the equalizer, wrapping at either end.
    fn step(&self, forward: bool, cx: &mut Context<Self>) {
        let view = self.view.read(cx);
        if view.grabbed || view.recording.is_some() || view.popovers.any() {
            return;
        }
        let current = router::trail(cx).read(cx).current();
        if matches!(current, Destination::Equalizer) && self.equalizer.read(cx).holds_keyboard() {
            return;
        }
        let Some(page) = current.settings_page() else {
            return;
        };
        self.view.update(cx, |view, cx| view.clear_search(cx));
        navigate(Destination::Settings(adjacent(page, forward)), cx);
    }

    /// Moves the keyboard `step` along the categories, scrolling the one it reaches into view.
    /// Nothing opens until Enter or Space presses it.
    fn walk_categories(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rows.step(step, window, cx) {
            cx.propagate();
            return;
        }
        if let Some(index) =
            (0..SettingsTab::ALL.len()).find(|index| self.rows.focus(index, cx).is_focused(window))
        {
            self.scrollbar.read(cx).scroll().scroll_to_item(index);
        }
        cx.notify();
    }

    /// The categories as buttons, the one on show lit as the app's sidebar lights the page that
    /// is open. A search chooses none, since its results come from all of them. A sidebar sets
    /// each group of categories under its heading, and a rail, too narrow for words, sets the
    /// groups apart by a gap alone.
    fn categories(&mut self, nav: Nav, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = *cx.theme();
        let chosen = match self.view.read(cx).searching() {
            true => None,
            false => router::trail(cx)
                .read(cx)
                .current()
                .settings_page()
                .map(SettingsPage::tab),
        };
        let calm = self.calm;
        let tabs = SettingsTab::ALL;
        let count = tabs.len();
        let accent = theme.sidebar_accent;

        let reveal = chosen.map(|tab| (tab, nav));
        if self.revealed != reveal {
            self.revealed = reveal;
            if let Some(index) = tabs.iter().position(|tab| Some(*tab) == chosen) {
                self.scrollbar.read(cx).scroll().scroll_to_item(index);
            }
        }

        // Tab enters the categories on the one on show and the arrows walk them
        let home = tabs.iter().position(|tab| Some(*tab) == chosen);
        self.rows.arrange((0..count).collect(), home, window);
        let mut shown = Vec::with_capacity(count);
        for (index, tab) in tabs.into_iter().enumerate() {
            let on = chosen == Some(tab);
            let button = match nav {
                Nav::Column => nav_row(tab.id(), tab.key(), theme.muted_foreground, accent)
                    .icon(tab.icon())
                    .w_full(),
                Nav::Rail => nav_icon(
                    tab.id(),
                    tab.key(),
                    tab.icon(),
                    theme.muted_foreground,
                    accent,
                ),
            };
            // the chosen category is announced as selected but lit, not filled, the way the
            // sidebar marks where the app is
            let button = button
                .tab()
                .reachable()
                .focus(&self.rows.focus(&index, cx))
                .selected(on)
                .backgroundless()
                .lit(on, accent)
                .tint(match on {
                    true => theme.foreground,
                    false => theme.muted_foreground,
                })
                .set_index(index)
                .when(calm == Some(tab), Button::hoverless)
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if !hovered && this.calm == Some(tab) {
                        this.calm = None;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.calm = Some(tab);
                    this.view.update(cx, |view, cx| view.clear_search(cx));
                    navigate(Destination::Settings(tab.lead()), cx);
                }));

            // One scroll child per tab. A heading and its first button must come into view
            // together, even when only the heading currently fits at the bottom.
            let group = tab.group();
            let leads = group.tabs().first() == Some(&tab);
            shown.push(match (nav, leads) {
                (Nav::Column, true) => div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w_full()
                    .gap_px()
                    .child(heading(group, cx))
                    .child(button)
                    .into_any_element(),
                (Nav::Rail, true) if group != SettingsGroup::ALL[0] => {
                    button.mt(theme.metrics.pad).into_any_element()
                }
                _ => button.into_any_element(),
            });
        }
        shown
    }
}

impl Render for SettingsModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = Layout::of(window, cx);
        let theme = *cx.theme();
        let metrics = theme.metrics;
        let gutter = layout.gutter;
        let search = self
            .view
            .update(cx, |view, cx| view.search_field(window, cx));
        let categories = self.categories(layout.nav, window, cx);
        // a list cut short by a short dialog fades at the end that has more, so it reads as one
        // that scrolls
        let list = div()
            .id("settings-categories")
            .role(Role::TabList)
            .set_size(SettingsTab::ALL.len())
            .aria_label(t!("nav-settings"))
            .key_context(NAV_LIST_CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                this.walk_categories(Step::Next, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
                this.walk_categories(Step::Previous, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectFirst, window, cx| {
                this.walk_categories(Step::First, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLast, window, cx| {
                this.walk_categories(Step::Last, window, cx)
            }))
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                Scroller::new("settings-categories-scroll", &self.scrollbar)
                    .fade_ends(metrics.pad * 2.)
                    .flex()
                    .flex_col()
                    .gap_px()
                    .map(|list| match layout.nav {
                        Nav::Column => list.px(gutter).pb(gutter),
                        Nav::Rail => list.items_center().py(metrics.pad),
                    })
                    .children(categories),
            );
        let page: AnyView = match router::trail(cx).read(cx).current() {
            Destination::Equalizer => self.equalizer.clone().into(),
            _ => self.view.clone().into(),
        };
        let close = {
            let (view, equalizer) = (self.view.clone(), self.equalizer.clone());
            Button::new("settings-close")
                .icon("icons/x.svg")
                .small()
                .ghost()
                .tint(theme.muted_foreground)
                .tooltip("settings-close")
                .reachable()
                .on_click(move |_, _, cx| dismiss(&view, &equalizer, "the close button", cx))
        };
        // The dialog covers the page under it rather than the desktop or the window's picture,
        // so its two surfaces stay solid on a see-through window, where the theme thins both
        // colours and the page would read through the settings. An opaque window keeps the
        // colours as the theme gives them, whatever alpha a custom theme set.
        let (side, ground) = match theme.transparent {
            true => (theme.sidebar.alpha(1.), theme.background.alpha(1.)),
            false => (theme.sidebar, theme.background),
        };
        // the page stands flush on the main surface, a hairline from the sidebar, with the close
        // button at the end of the line the title and the search share
        let radius = ui::corners(theme.radius);
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(ground)
            .rounded_br(radius)
            .when(layout.nav == Nav::Column, |pane| pane.rounded_tr(radius))
            .border_color(theme.sidebar_border)
            .border_l_1()
            .when(layout.nav == Nav::Rail, |pane| pane.border_t_1())
            .child(page)
            .child(
                div()
                    .absolute()
                    .top(gutter + (metrics.field - metrics.control_small) / 2.)
                    .right(gutter)
                    .child(close),
            );

        let body: AnyElement = match layout.nav {
            Nav::Column => div()
                .flex()
                .size_full()
                .child(
                    div()
                        .flex_none()
                        .w(layout.side)
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap(gutter)
                        .child(div().flex_none().px(gutter).pt(gutter).child(search))
                        .child(list),
                )
                .child(pane)
                .into_any_element(),
            Nav::Rail => div()
                .flex()
                .flex_col()
                .size_full()
                .child(div().flex_none().p(gutter).child(search))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .child(
                            div()
                                .flex_none()
                                .w(layout.side)
                                .h_full()
                                .flex()
                                .flex_col()
                                .child(list),
                        )
                        .child(pane),
                )
                .into_any_element(),
        };

        Modal::new("settings-dialog", t!("nav-settings"))
            .bg(side)
            .window_inset(Layout::window_inset(&metrics))
            .scrim(gpui::Hsla {
                a: (theme.overlay.a * SCRIM_STRENGTH).min(1.),
                ..theme.overlay
            })
            .pane(
                div()
                    .size_full()
                    .track_focus(&self.focus)
                    .key_context(SETTINGS_CONTEXT)
                    // Tab walks the dialog's own controls and wraps round, and the page builds
                    // every group so it reaches those below the fold
                    .capture_action(cx.listener(|this, _: &NextField, _, cx| {
                        this.view.update(cx, |view, cx| view.walk(cx))
                    }))
                    .capture_action(cx.listener(|this, _: &PreviousField, _, cx| {
                        this.view.update(cx, |view, cx| view.walk(cx))
                    }))
                    .tabs_within(&self.focus)
                    .on_action(cx.listener(|this, _: &NextSettingsTab, _, cx| this.step(true, cx)))
                    .on_action(
                        cx.listener(|this, _: &PreviousSettingsTab, _, cx| this.step(false, cx)),
                    )
                    .child(body),
            )
            .on_dismiss(
                cx.listener(|this, _, _, cx| dismiss(&this.view, &this.equalizer, "a dismiss", cx)),
            )
            .on_escape(cx.listener(|this, _, window, cx| {
                // The modal intercepts Escape before the field's own form can handle it.
                // Leave the keyboard in Settings when cancelling a numeric or address edit.
                match router::trail(cx).read(cx).current() {
                    Destination::Equalizer if !this.equalizer.read(cx).holds_keyboard() => {
                        if this
                            .equalizer
                            .update(cx, |view, cx| view.revert_focused(window, cx))
                        {
                            window.focus(&this.focus, cx);
                            return;
                        }
                    }
                    Destination::Settings(SettingsPage::Discord) => {
                        let view = this.view.read(cx);
                        if view
                            .cover_server
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                        {
                            window.focus(&view.dialog_focus(), cx);
                            return;
                        }
                    }
                    _ => {}
                }
                dismiss(&this.view, &this.equalizer, "escape", cx);
            }))
            .w(layout.dialog.width)
            .h(layout.dialog.height)
    }
}

/// Steps out of whatever is open in the page on show, a dialog, a menu, the search or a shortcut
/// being recorded, and closes settings once nothing is. The equalizer's own menus go first, then
/// the search the dialog shares across its pages. `by` names what closed them, for the log.
fn dismiss(view: &Entity<SettingsView>, equalizer: &Entity<EqualizerView>, by: &str, cx: &mut App) {
    let equalized = match router::trail(cx).read(cx).current() {
        Destination::Equalizer => equalizer.update(cx, |view, cx| {
            let stepped = view.escape();
            if stepped {
                cx.notify();
            }
            stepped
        }),
        _ => false,
    };
    let stepped = equalized || view.update(cx, |view, cx| view.escape(cx));
    if !stepped {
        log::debug!(target: "focus", "focus: {by} closes settings");
        router::close_settings(cx);
    }
}

/// The heading over a group of categories in the sidebar: its name, small and muted, standing
/// clear of the group above. The first heading stands close under the search. It stays out of
/// the accessibility tree, since the tab list holds tabs alone and each tab is counted across
/// every group.
fn heading(group: SettingsGroup, cx: &App) -> gpui::Div {
    let metrics = cx.theme().metrics;
    let first = group == SettingsGroup::ALL[0];
    div()
        .flex()
        .flex_none()
        .items_end()
        .px(metrics.pad)
        .pb(metrics.pad * 0.75)
        .when(!first, |heading| heading.pt(metrics.pad * HEADING_ROOM))
        .when(first, |heading| heading.pt(metrics.pad * 0.5))
        .child(
            Label::new(i18n::lookup(group.key(), None))
                .eyebrow()
                .truncate(),
        )
}

/// Follows the visible tab order even when the current page is nested inside a tab.
fn adjacent(page: SettingsPage, forward: bool) -> SettingsPage {
    let tabs = SettingsTab::ALL;
    let Some(at) = tabs.iter().position(|tab| *tab == page.tab()) else {
        return page;
    };
    let next = match forward {
        true => (at + 1) % tabs.len(),
        false => (at + tabs.len() - 1) % tabs.len(),
    };
    tabs[next].lead()
}

#[cfg(test)]
mod tests {
    use router::SettingsPage;

    use super::adjacent;

    #[test]
    fn stepping_wraps_across_the_first_and_last_groups() {
        assert_eq!(
            adjacent(SettingsPage::Account, false),
            SettingsPage::Scrobbling
        );
        assert_eq!(
            adjacent(SettingsPage::Scrobbling, true),
            SettingsPage::Account
        );
    }

    #[test]
    fn stepping_from_a_drill_in_starts_at_its_sidebar_tab() {
        assert_eq!(
            adjacent(SettingsPage::MusicFolders, true),
            SettingsPage::Keybinds
        );
        assert_eq!(
            adjacent(SettingsPage::PlayerBar, false),
            SettingsPage::Keybinds
        );
    }
}
