#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use gpui::Decorations;
use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, SharedString, Window, div, px};
use gpui::{
    AnyView, Context, Entity, EventEmitter, MouseButton, MouseDownEvent, Pixels, Point, Render,
};
use ui::TabThroughWindow as _;
use ui::TrafficLightControls;
use ui::WindowControls;
use ui::WindowDrag as _;
use ui::{
    ActiveTheme as _, Badge, Button, Menu, MenuItem, Picker, Popovers, Popup, RailScroll, Spin,
};
use ui::{Landmark as _, Region, Regioned as _};

use crate::chrome::downloads::DownloadsButton;
use crate::chrome::panels;
use crate::chrome::{Chrome, SidebarRight};
use crate::shared::confirm::Confirm;
use crate::shared::powerbar::Powerbar;
use i18n::t;
use input::{Refresh, WORKSPACE_CONTEXT};
use router::{Destination, Navigation, navigate, open_settings};
use state::{AppSettings, Item, Musicat, Slot};

/// The rule between the current screen's controls and the account and sidebar segment.
const SEGMENT_RULE: Pixels = px(1.);
/// The room the scrolling tools row leaves before its first tool, as wide as a focus ring.
const TOOLS_RING_ROOM: Pixels = px(2.);
/// The branch a debug build was compiled from, as `build.rs` found it, or `None` when it found none.
/// An empty `MUSICAT_BRANCH` set for the build reaches rustc as it is, so it counts as none.
const BRANCH: Option<&str> = match option_env!("MUSICAT_BRANCH") {
    Some(branch) if !branch.is_empty() => Some(branch),
    _ => None,
};

/// Tells whether the page a refresh reloaded is still waiting for its data.
pub(crate) type Busy = Box<dyn Fn(&App) -> bool>;

/// The height of AppKit's traffic-light buttons, which the bar centres them by. It is in screen
/// points, which the interface scale does not enlarge.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS_SIZE: f32 = 14.;
/// The extra room round corners leave before the traffic lights, since their wider curve
/// otherwise crowds the close button.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS_ROUND_PAD: f32 = 4.;
/// The bar's bottom border, which sits inside its height and so out of the centring.
#[cfg(target_os = "macos")]
const TITLE_BAR_BORDER: f32 = 1.;
/// Where hidden traffic lights go: past the window's left edge, where nothing draws or hits them.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS_HIDDEN: f32 = -200.;
/// The width of the three traffic lights and the gap the title bar leaves after them, in screen
/// points like their height.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS_SPAN: f32 = 65.;

#[derive(Clone, PartialEq)]
pub(crate) struct TitleBarOptions {
    pub navigation: bool,
    pub sidebar_open: bool,
    pub sidebar_right: Option<bool>,
    pub border: bool,
    /// Gives the bar the chrome's colour, for a shell whose page lies on it as a sheet.
    pub sheet: bool,
    pub content: Option<AnyView>,
    /// Lets the fullscreen ambient background show through behind the controls.
    pub transparent: bool,
}

impl Default for TitleBarOptions {
    fn default() -> Self {
        Self {
            navigation: false,
            sidebar_open: false,
            sidebar_right: None,
            border: true,
            sheet: false,
            content: None,
            transparent: false,
        }
    }
}

pub(crate) enum TitleBarEvent {
    ToggleSidebar,
    ToggleSidebarRight,
}

pub(crate) struct TitleBar {
    navigation: Entity<Navigation>,
    search: Entity<Powerbar>,
    settings: Entity<AppSettings>,
    options: TitleBarOptions,
    /// Set by a refresh and dropped once the page has its data or the user moves on, so the
    /// refresh button turns for exactly that long.
    busy: Option<Busy>,
    /// The refresh icon's turn, which springs back to rest once `busy` is gone.
    spin: Spin,
    downloads: Entity<DownloadsButton>,
    /// The account menu's group, so it closes when another of the bar's menus opens.
    popovers: Popovers,
    /// Where a right click on the bar opened its menu.
    context_menu: Option<Point<Pixels>>,
}

impl EventEmitter<TitleBarEvent> for TitleBar {}

impl TitleBar {
    pub fn new(search: Entity<Powerbar>, cx: &mut Context<Self>) -> Self {
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let navigation = router::trail(cx);
        let settings = Musicat::global(cx).settings.clone();

        cx.observe(&navigation, |this, _, cx| {
            this.busy = None;
            cx.notify();
        })
        .detach();
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        cx.observe(&Musicat::global(cx).session.clone(), |_, _, cx| cx.notify())
            .detach();
        // a Comments item placed here shows while a song can carry them
        cx.observe(&Musicat::global(cx).comments.clone(), |_, _, cx| {
            cx.notify()
        })
        .detach();
        Self {
            navigation,
            search,
            settings,
            options: TitleBarOptions::default(),
            busy: None,
            spin: Spin::default(),
            downloads: cx.new(DownloadsButton::new),
            popovers: Popovers::default(),
            context_menu: None,
        }
    }

    /// Whether both side columns have space for the usual page controls.
    pub(crate) fn fits_tools(window: &Window, cx: &App) -> bool {
        search_gutter(window, cx.theme().metrics.cover) * 2. >= ui::Room::Roomy.least()
    }

    /// Turns the refresh button until `busy` says the reloaded page has its data.
    pub fn refreshing(&mut self, busy: Busy, cx: &mut Context<Self>) {
        self.busy = Some(busy);
        cx.notify();
    }

    pub fn set_options(&mut self, options: TitleBarOptions, cx: &mut Context<Self>) {
        if self.options == options {
            return;
        }
        self.options = options;
        cx.notify();
    }

    /// Turns the refresh icon while a reloaded page waits for its data, and answers how far it
    /// is turned now.
    fn turn(&mut self, window: &Window, cx: &mut Context<Self>) -> f32 {
        if self.busy.as_ref().is_some_and(|busy| !busy(cx)) {
            self.busy = None;
        }
        match self.busy.is_some() {
            true => self.spin.start(),
            false => self.spin.stop(),
        }
        self.spin.turn(window, cx)
    }

    /// Keep refresh in its slot on every page so navigation never moves the search field.
    fn refresh(&self, slot: Slot, turn: f32, cx: &App) -> AnyElement {
        let id = SharedString::from(format!("{}-refresh", slot.id()));
        panels::face(Item::Refresh, slot, slot.variant(), id, cx)
            .reachable()
            .turned(turn)
            .disabled(!self.navigation.read(cx).current().refreshes())
            .on_click(|_, window, cx| window.dispatch_action(Box::new(Refresh), cx))
            .into_any_element()
    }

    /// The items of one of the bar's slots: working controls, or tiles while the bars are
    /// arranged.
    fn items(&self, slot: Slot, turn: f32, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let base = div()
            .id(SharedString::from(format!("titlebar-{}", slot.id())))
            .flex()
            .flex_none()
            .items_center()
            .gap(panels::spacing(window))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if panels::tiled(cx) {
            let tiles = panels::tiles(slot, slot.variant(), window, cx);
            return panels::frame(slot, base, window, cx)
                .children(tiles)
                .into_any_element();
        }
        let drawn = panels::items(slot, cx)
            .into_iter()
            .map(|item| {
                let element = match item {
                    Item::Refresh => Some(self.refresh(slot, turn, cx)),
                    item => panels::control(item, slot, slot.variant(), window, cx)
                        .map(IntoElement::into_any_element),
                };
                (item, element)
            })
            .collect();
        base.role(Role::Toolbar)
            .aria_label(i18n::lookup(slot.key(), None))
            .children(panels::lay_out(slot, drawn, cx))
            .into_any_element()
    }

    /// Opens the bar's menu at `position`. The bars have nothing to offer while they are being
    /// arranged.
    fn open_menu(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if panels::tiled(cx) || !self.options.navigation {
            return;
        }
        self.context_menu = Some(position);
        cx.notify();
    }

    /// The menu a right click on the bar opened: the sidebars to show or hide, and the way to the
    /// customize page.
    fn menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<Popup> {
        let position = self.context_menu?;
        let mut items = Vec::new();
        items.push(
            MenuItem::new("toolbar-sidebar", t!("toolbar-sidebar"))
                .checked(self.options.sidebar_open)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(TitleBarEvent::ToggleSidebar))),
        );
        if let Some(open) = self
            .options
            .sidebar_right
            .filter(|_| SidebarRight::available(window))
        {
            items.push(
                MenuItem::new("toolbar-sidebar-right", t!("toolbar-sidebar-right"))
                    .checked(open)
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(TitleBarEvent::ToggleSidebarRight)),
                    ),
            );
        }
        items.push(MenuItem::separator("toolbar-rule"));
        items.push(
            MenuItem::new("toolbar-customize", t!("panels-customize"))
                .icon("icons/pencil.svg")
                .on_click(|_, _, cx| navigate(Destination::Customize, cx)),
        );
        let menu = Menu::new("toolbar-menu")
            .name(t!("toolbar-menu"))
            .items(items);
        Some(
            Popup::new(position, menu).on_close(cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            })),
        )
    }

    fn lyrics_toggle(&self, open: bool, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new("sidebar-right-toggle")
                    .ghost()
                    .small()
                    .icon(match open {
                        true => "icons/panel-right-close.svg",
                        false => "icons/panel-right-open.svg",
                    })
                    .tooltip("nav-sidebar-right")
                    .reachable()
                    .reveals(open)
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(TitleBarEvent::ToggleSidebarRight)),
                    ),
            )
    }

    /// The account button and the menu it opens: Profile, the listener's own profile page, then
    /// Settings, then Log Out, which signs the Musicat account out and comes back
    /// to the welcome. Other services and kept accounts are managed in settings, not here.
    fn account(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Picker::icon("account", &self.popovers, "icons/circle-user-round.svg")
                    .tooltip("tool-account")
                    .name(t!("tool-account"))
                    .width(Picker::REGULAR)
                    .item(
                        MenuItem::new("account-profile", t!("account-profile"))
                            .icon("icons/user-round.svg")
                            .on_click(|_, _, cx| navigate(Destination::Profile, cx)),
                    )
                    .item(
                        MenuItem::new("account-settings", t!("nav-settings"))
                            .icon("icons/settings.svg")
                            .on_click(|_, _, cx| open_settings(cx)),
                    )
                    .item(MenuItem::separator("account-leave"))
                    .item(
                        MenuItem::new("account-log-out", t!("account-log-out"))
                            .icon("icons/log-out.svg")
                            .on_click(|_, _, cx| Confirm::sign_out(cx)),
                    ),
            )
    }

    /// The thin upright rule that sets the account and sidebar segment apart from the controls
    /// of the current screen.
    fn segment_rule(cx: &App) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .flex_none()
            .w(SEGMENT_RULE)
            .h(theme.metrics.control_small / 2.)
            .mx_1()
            .bg(theme.border)
    }

    fn toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let icon = match self.options.sidebar_open {
            true => "icons/panel-left-close.svg",
            false => "icons/panel-left-open.svg",
        };

        div()
            .flex()
            .flex_none()
            .items_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new("sidebar-toggle")
                    .ghost()
                    .flex()
                    .small()
                    .icon(icon)
                    .tooltip("nav-sidebar")
                    .reachable()
                    .reveals(self.options.sidebar_open)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(TitleBarEvent::ToggleSidebar))),
            )
    }
}

impl Render for TitleBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        panels::animate(window, cx);
        let turn = self.turn(window, cx);
        let start = self.items(Slot::TitleStart, turn, window, cx);
        let end = self.items(Slot::TitleEnd, turn, window, cx);
        let menu = self.menu(window, cx);
        let theme = *cx.theme();
        let height = ui::snapped(theme.metrics.title_bar, window);
        let navigation = self.options.navigation;
        let gutter = navigation.then(|| search_gutter(window, theme.metrics.cover));
        let sidebar_right = self
            .options
            .sidebar_right
            .filter(|_| SidebarRight::available(window));
        let content = self.options.content.clone();
        let window_fullscreen = window.is_fullscreen();
        let settings = self.settings.read(cx);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let controls =
            matches!(window.window_decorations(), Decorations::Client { .. }) && !window_fullscreen;
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let controls = settings.window_controls() && !window_fullscreen;
        // Fullscreen hides the traffic lights, so the toggle sits as far from the left edge as
        // the right sidebar's toggle does from the right.
        let inset =
            traffic_lights_inset(settings, height, window.zoom()).filter(|_| !window_fullscreen);
        let decorated = cfg!(not(target_os = "macos")) && controls;
        let leading = decorated && settings.controls_on_left();
        #[cfg(not(target_os = "macos"))]
        let traffic_light = settings
            .traffic_light_controls()
            .then(|| settings.traffic_light_reversed());
        #[cfg(target_os = "macos")]
        let traffic_light = None;
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let radius = crate::chrome::window_radius(settings, cx, window);
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let radius: Option<Pixels> = None;
        // a modal over the window leaves Windows' own caption buttons uncovered
        let caption = (cfg!(target_os = "windows") && decorated && traffic_light.is_none())
            .then_some(leading);
        cx.set_global(ui::CaptionButtons { leading: caption });

        div()
            .id("title-bar")
            .landmark(Region::TitleBar)
            // The bar's controls answer the window's shortcuts as the page's do, so Space still
            // plays and pauses with the keyboard on one of them.
            .when(navigation, |this| this.key_context(WORKSPACE_CONTEXT))
            .flex()
            .items_center()
            .w_full()
            .h(height)
            .flex_none()
            .when_some(radius, |this, radius| this.rounded_t(radius))
            // A sheet's bar is chrome, which paints its own part of any window. The page colour
            // a see-through window gets from the root, under every shell without a sheet.
            .when(
                !self.options.transparent && (self.options.sheet || !theme.transparent),
                |this| {
                    this.bg(match self.options.sheet {
                        true => theme.sidebar,
                        false => theme.background,
                    })
                },
            )
            // The height is a border box, so a bar that drops its border centres its controls
            // one pixel lower than one that keeps it. The edge is always an edge; only its
            // colour goes, and fullscreen's controls land where the workspace's do.
            .border_b_1()
            .border_color(match self.options.border {
                true => theme.title_bar_border,
                false => gpui::transparent_black(),
            })
            .window_drag("title-bar-grab", window, cx)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.open_menu(event.position, cx);
                }),
            )
            .child(
                title_side(gutter)
                    .region(Region::TitleBar)
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .map(|this| match (leading, inset) {
                                (true, _) => this.pl_2(),
                                (false, Some(inset)) => this.pl(inset),
                                (false, None) => this.pl_3(),
                            })
                            // The sidebar toggle sits as close to the history buttons as they sit to
                            // each other.
                            .map(|this| match navigation {
                                true => this.pr_1(),
                                false => this.pr_3(),
                            })
                            .gap_1()
                            .when(leading, |this| {
                                this.child(window_controls(true, traffic_light))
                            })
                            .when(navigation, |this| this.child(self.toggle(cx))),
                    )
                    .when(navigation, |this| {
                        let rail = RailScroll::open("title-start", window, cx);
                        this.child(rail.surface(
                            div().flex().min_w_0().child(start),
                            "title-start-scroll",
                            Pixels::ZERO,
                        ))
                    })
                    .when(dev_badge_shown(), |this| {
                        this.child(div().min_w_0().child(dev_badge()))
                    }),
            )
            // the search field is a stop of the title bar, read between its two sides
            .when(navigation, |bar| {
                bar.child(
                    div().region(Region::TitleBar).flex_1().min_w_0().child(
                        div()
                            .w_full()
                            .key_context(input::WORKSPACE_CONTEXT)
                            .tabs_through_window()
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(self.search.clone()),
                    ),
                )
            })
            .child(
                title_side(gutter)
                    .h_full()
                    .justify_end()
                    // The row scrolls sideways and so clips at its edges: it stands as tall as
                    // the bar and leaves room at its start, so a tool's focus ring stays whole.
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .h_full()
                            .pl(TOOLS_RING_ROOM)
                            .items_center()
                            .gap(panels::spacing(window))
                            .when(navigation, |this| {
                                this.child(
                                    div()
                                        .region(Region::TitleBar)
                                        .flex_none()
                                        .occlude()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation()
                                        })
                                        .child(self.downloads.clone()),
                                )
                            })
                            // The page's own controls stand in the bar, and the keyboard reaches
                            // them with the page, ahead of what the page shows.
                            .map(|this| match (navigation, content) {
                                (true, Some(content)) => this
                                    .child(
                                        div()
                                            .region(Region::Page)
                                            .flex()
                                            .flex_none()
                                            .child(content),
                                    )
                                    .child(Self::segment_rule(cx)),
                                (_, content) => this.when_some(content, |row, tools| {
                                    row.child(
                                        div().region(Region::Page).flex().flex_none().child(tools),
                                    )
                                }),
                            })
                            .when(navigation, |this| {
                                this.child(
                                    div()
                                        .region(Region::TitleBar)
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(panels::spacing(window))
                                        .child(end),
                                )
                            })
                            .map(|this| match navigation || sidebar_right.is_some() {
                                true => this.pr_1(),
                                false => this.pr_3(),
                            })
                            // Keep every tool reachable even when the full toolbar cannot fit.
                            .map(|row| {
                                RailScroll::open("title-tools", window, cx).surface(
                                    row,
                                    "title-tools-scroll",
                                    Pixels::ZERO,
                                )
                            }),
                    )
                    .when(navigation || sidebar_right.is_some(), |this| {
                        this.child(
                            div()
                                .region(Region::TitleBar)
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .pr_3()
                                .when(navigation, |this| this.child(self.account(cx)))
                                .when_some(sidebar_right, |this, open| {
                                    this.child(self.lyrics_toggle(open, cx))
                                }),
                        )
                    })
                    .when(decorated && !leading, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .when(
                                    cfg!(target_os = "windows") && traffic_light.is_none(),
                                    |this| this.h_full().self_stretch(),
                                )
                                .when(
                                    !cfg!(target_os = "windows") || traffic_light.is_some(),
                                    |this| this.pr_2(),
                                )
                                .child(window_controls(false, traffic_light)),
                        )
                    }),
            )
            .children(menu)
    }
}

/// The two runs of controls have the same width when they flank search.
fn title_side(gutter: Option<Pixels>) -> gpui::Div {
    div()
        .flex()
        .min_w_0()
        .items_center()
        .map(|row| match gutter {
            Some(width) => row.flex_none().w(width),
            None => row.flex_1(),
        })
}

/// Snap one margin for both sides of the window. The field takes the remaining
/// pixels, so neither a page's tools nor rounding an odd width can shift its center.
fn search_gutter(window: &Window, cover: Pixels) -> Pixels {
    let width = ui::snapped(Chrome::window_width(window), window);
    ui::snapped((width - search_span(width, cover)) / 2., window)
}

/// Equal columns flank the field. Keep a Roomy span between them for the controls
/// until the field reaches a quarter of the window, then let the tools wrap.
fn search_span(width: Pixels, cover: Pixels) -> Pixels {
    (width / 3.)
        .min(cover * 3.)
        .min((width - ui::Room::Roomy.least()).max(width / 4.))
}

/// Where AppKit's traffic lights sit for the current settings and a title bar of `height`,
/// measured from the window's top-left corner. They are centred in the bar and kept as far from
/// the left edge as from the top, which centres them in the corner, with a little more room for
/// round corners. Hidden controls are moved off the window, since AppKit rebuilds them. `zoom`
/// is the window's interface scale, which grows the bar but not AppKit's buttons.
#[cfg(target_os = "macos")]
pub fn traffic_lights(settings: &AppSettings, height: Pixels, zoom: f32) -> gpui::Point<Pixels> {
    let left = match settings.window_controls() {
        true => traffic_lights_left(settings, height, zoom),
        false => gpui::px(TRAFFIC_LIGHTS_HIDDEN),
    };
    gpui::point(left, traffic_lights_offset(height, zoom))
}

#[cfg(target_os = "macos")]
fn traffic_lights_left(settings: &AppSettings, height: Pixels, zoom: f32) -> Pixels {
    let pad = match settings.window_rounding() {
        ui::Rounding::Round => gpui::px(TRAFFIC_LIGHTS_ROUND_PAD / zoom),
        _ => Pixels::ZERO,
    };
    traffic_lights_offset(height, zoom) + pad
}

#[cfg(target_os = "macos")]
fn traffic_lights_offset(height: Pixels, zoom: f32) -> Pixels {
    let room = height - gpui::px(TITLE_BAR_BORDER + TRAFFIC_LIGHTS_SIZE / zoom);
    room / 2.
}

/// How far past the traffic lights the title bar's content starts while macOS shows them, or
/// `None` when it takes the same padding as the right edge.
fn traffic_lights_inset(settings: &AppSettings, height: Pixels, zoom: f32) -> Option<Pixels> {
    #[cfg(target_os = "macos")]
    if settings.window_controls() {
        let span = gpui::px(TRAFFIC_LIGHTS_SPAN / zoom);
        return Some(traffic_lights_left(settings, height, zoom) + span);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (settings, height, zoom);
    None
}

/// Whether the title bar shows the dev badge. A debug build shows it unless `MUSICAT_DEV_BADGE=0`
/// hides it, for screenshots that should look like a release.
fn dev_badge_shown() -> bool {
    static SHOWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(debug_assertions)
        && *SHOWN.get_or_init(|| std::env::var("MUSICAT_DEV_BADGE").as_deref() != Ok("0"))
}

/// The tag a debug build carries in its title bar, so it is never mistaken for a release. It names
/// the branch the build came from, or says "dev" when the build saw no branch. A long branch is cut
/// off at the badge's edge, which gives way before the bar's other controls do.
fn dev_badge() -> impl IntoElement {
    let (label, text) = match BRANCH {
        Some(branch) => (
            t!("app-dev-build-branch", branch = branch),
            SharedString::new_static(branch),
        ),
        None => (t!("app-dev-build"), t!("app-dev-badge")),
    };
    div()
        .id("dev-badge")
        .role(Role::Label)
        .aria_value(label)
        .min_w_0()
        .ml_1()
        .child(Badge::text(text).justify_start().overflow_hidden())
}

/// The window controls Musicat draws. `traffic_light` holds whether the dots are reversed when
/// they are drawn as traffic lights, and is `None` for the plain controls.
fn window_controls(leading: bool, traffic_light: Option<bool>) -> AnyElement {
    match traffic_light {
        Some(reversed) => TrafficLightControls::new(leading)
            .reversed(reversed)
            .into_any_element(),
        None => WindowControls::new(leading).into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn search_stays_centered_when_page_tools_change(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let metrics = ui::Metrics::default();
        for scale in [1., 1.25, 1.5, 2.] {
            cx.simulate_scale_factor_change(scale);
            for physical in [480., 740., 827., 1024., 1181., 1920., 2561.] {
                let size = gpui::size(px(physical / scale), metrics.title_bar);
                cx.simulate_resize(size);
                let mut previous = None;
                for tools in [Pixels::ZERO, metrics.cover, size.width] {
                    let edges = std::rc::Rc::new(std::cell::Cell::new(None));
                    let measured = edges.clone();
                    cx.draw(gpui::Point::default(), size, |window, _| {
                        let gutter = Some(search_gutter(window, metrics.cover));
                        div()
                            .flex()
                            .size_full()
                            .child(title_side(gutter).child(div().w(metrics.control)))
                            .child(div().flex_1().min_w_0())
                            .child(title_side(gutter).child(div().flex_none().w(tools)))
                            .on_children_prepainted(move |bounds, _, _| {
                                measured.set(Some((bounds[1].left(), bounds[1].right())));
                            })
                    });
                    let (left, right) = edges.get().expect("search field laid out");
                    let left = (f32::from(left) * scale).round();
                    let right = (f32::from(right) * scale).round();
                    assert_eq!(left + right, physical);
                    if let Some(last) = previous.replace((left, right)) {
                        assert_eq!(last, (left, right));
                    }
                }
            }
        }
    }

    #[test]
    fn search_grows_without_crowding_out_the_side_controls() {
        let cover = ui::Metrics::default().cover;
        let narrow = ui::Room::Snug.least();
        let wide = ui::Room::Vast.least();
        let grand = ui::Room::Grand.least();
        assert_eq!(search_span(narrow, cover), narrow / 4.);
        assert_eq!(search_span(wide, cover), wide / 3.);
        assert_eq!(search_span(grand, cover), search_span(grand * 2., cover));
        for step in 1..=100 {
            let width = narrow + (grand - narrow) * (step as f32 / 100.);
            let field = search_span(width, cover);
            assert!(field >= search_span(narrow, cover));
            assert!(field <= width / 3.);
            assert!(width - field >= ui::Room::Roomy.least() || field == width / 4.);
        }
    }
}
