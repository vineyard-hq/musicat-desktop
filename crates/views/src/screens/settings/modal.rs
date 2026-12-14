use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, FocusHandle, Pixels, Render, ScrollHandle, Window,
    div,
};
use i18n::t;
use input::{NextSettingsTab, PreviousSettingsTab, SETTINGS_CONTEXT};
use router::{Destination, SettingsPage, SettingsTab, navigate};
use ui::{ActiveTheme as _, Button, Modal, Scrollbar, Scroller};

use super::layout::Nav;
use super::{Layout, SettingsView};
use crate::screens::equalizer::EqualizerView;
use crate::shared::nav::{nav_icon, nav_row};

/// How much stronger the settings scrim is than the standard dialog scrim.
const SCRIM_STRENGTH: f32 = 1.25;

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
    /// What holds the keyboard while the equalizer is on show, since its page has no focus of
    /// its own to hold it in the dialog.
    focus: FocusHandle,
    /// Scrolls the categories where the dialog is too short to show them all.
    scrollbar: Entity<Scrollbar>,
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
            focus: cx.focus_handle(),
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).passive().watching(me)),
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

    /// Returns the category list to its first row each time Settings opens.
    pub(crate) fn reset_scroll(&self, cx: &mut Context<Self>) {
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        cx.notify();
    }

    /// Keyboard navigation follows the same categories the listener can see.
    fn tabs(cx: &App) -> Vec<SettingsTab> {
        let studio = super::studio::uploads_open(cx);
        SettingsTab::ALL
            .into_iter()
            .filter(|tab| *tab != SettingsTab::Studio || studio)
            .collect()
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
        let tabs = Self::tabs(cx);
        let Some(at) = tabs.iter().position(|tab| *tab == page.tab()) else {
            return;
        };
        let next = match forward {
            true => (at + 1) % tabs.len(),
            false => (at + tabs.len() - 1) % tabs.len(),
        };
        self.scrollbar.read(cx).scroll().scroll_to_item(next);
        self.view.update(cx, |view, cx| view.clear_search(cx));
        navigate(Destination::Settings(tabs[next].lead()), cx);
    }

    /// The categories as buttons, the one on show lit as the app's sidebar lights the page that
    /// is open. A search chooses none, since its results come from all of them.
    fn categories(&self, nav: Nav, cx: &mut Context<Self>) -> Vec<Button> {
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
        let tabs = Self::tabs(cx);
        let count = tabs.len();
        let accent = theme.sidebar_accent;

        tabs.into_iter()
            .enumerate()
            .map(|(index, tab)| {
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
                button
                    .tab()
                    .selected(on)
                    .backgroundless()
                    .lit(on, accent)
                    .tint(match on {
                        true => theme.foreground,
                        false => theme.muted_foreground,
                    })
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(count)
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
                    }))
            })
            .collect()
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
        let categories = self.categories(layout.nav, cx);
        // a list cut short by a short dialog fades at the end that has more, so it reads as one
        // that scrolls
        let list = div()
            .id("settings-categories")
            .role(Role::TabList)
            .aria_label(t!("nav-settings"))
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
                .on_click(move |_, _, cx| dismiss(&view, &equalizer, cx))
        };
        // the page stands flush on the main surface, a hairline from the sidebar, with the close
        // button at the end of the line the title and the search share
        let radius = ui::corners(theme.radius);
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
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

        let view = self.view.clone();
        let equalizer = self.equalizer.clone();
        Modal::new("settings-dialog", t!("nav-settings"))
            .bg(theme.sidebar)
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
                    .on_action(cx.listener(|this, _: &NextSettingsTab, _, cx| this.step(true, cx)))
                    .on_action(
                        cx.listener(|this, _: &PreviousSettingsTab, _, cx| this.step(false, cx)),
                    )
                    .child(body),
            )
            .on_dismiss(move |_, _, cx| dismiss(&view, &equalizer, cx))
            .w(layout.dialog.width)
            .h(layout.dialog.height)
    }
}

/// Steps out of whatever is open in the page on show, a dialog, a menu, the search or a shortcut
/// being recorded, and closes settings once nothing is. The equalizer's own menus go first, then
/// the search the dialog shares across its pages.
fn dismiss(view: &Entity<SettingsView>, equalizer: &Entity<EqualizerView>, cx: &mut App) {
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
        router::close_settings(cx);
    }
}
