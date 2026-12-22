use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FocusHandle, MouseUpEvent, Pixels, ScrollEvent, SharedString, Window,
    deferred, div, px, relative,
};
use i18n::t;
use state::Playback;
use ui::{
    ActiveTheme as _, Button, GLASS_FILL, Glass as _, NextField, Notches as _, PreviousField,
    Rising as _, Scrubber, ScrubberState,
};

use crate::shared::format::percent;

/// How far one wheel notch or arrow press turns the volume.
const NOTCH: f32 = state::VOLUME_STEP;
/// How tall the slider stands once it has risen.
pub(crate) const VOLUME_RISE: f32 = 132.;
/// How far the level bubble floats from the slider.
pub(crate) const VOLUME_BUBBLE_LIFT: Pixels = px(18.);
/// How far around the risen panel the pointer may stray before it closes.
const ZONE: f32 = 14.;
/// The space between the button and the panel over it.
const GAP: f32 = 2.;

/// What a view keeps for a volume button whose slider rises over it while the pointer is on
/// the button, the slider or the space between them.
pub(crate) struct RisingVolume {
    over_button: bool,
    over_zone: bool,
    over_panel: bool,
    /// Whether the slider is being dragged, which keeps it up wherever the pointer goes.
    pub(crate) held: bool,
    slider: ScrubberState,
    /// The mute button's focus and the risen slider's, which keep the slider up while the
    /// keyboard holds either.
    button: FocusHandle,
    knob: FocusHandle,
}

impl RisingVolume {
    pub(crate) fn new(id: &'static str, cx: &mut App) -> Self {
        Self {
            over_button: false,
            over_zone: false,
            over_panel: false,
            held: false,
            slider: ScrubberState::new(id),
            // the button is a stop for Tab, which leads on from it into the risen slider
            button: cx.focus_handle().tab_stop(true),
            knob: cx.focus_handle(),
        }
    }

    /// Whether the keyboard holds the mute button or the slider, which keeps the slider up.
    fn keyed(&self, window: &Window) -> bool {
        self.button.is_focused(window) || self.knob.is_focused(window)
    }

    /// Whether the slider is up.
    pub(crate) fn open(&self) -> bool {
        self.parked() || self.held
    }

    /// Whether the pointer rests on any part of the control.
    pub(crate) fn parked(&self) -> bool {
        self.over_button || self.over_zone || self.over_panel
    }

    /// Forgets where the pointer was, for a view that is shown again and hears hover afresh.
    pub(crate) fn unpark(&mut self) {
        self.over_button = false;
        self.over_zone = false;
        self.over_panel = false;
    }
}

/// A view that draws a [`rising_volume`].
pub(crate) trait VolumeHost: Sized + 'static {
    fn volume(&mut self) -> &mut RisingVolume;
    fn playback(&self) -> &Entity<Playback>;
}

/// Turns the volume by one notch for each notch of the wheel, and by a touchpad as far as it would
/// scroll a page, up with the fingers moving up however the platform scrolls pages. Keeps the
/// wheel from the page.
pub(crate) fn turn_volume<V: VolumeHost>(
    host: &mut V,
    event: &ScrollEvent,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let shown = host.playback().read(cx).shown_volume(cx);
    let Some(level) = turned(shown, event, ui::notch_travel(window)) else {
        return;
    };
    cx.stop_propagation();
    // Where gpui coasts a flick itself, the volume stops where the fingers lift.
    window.stop_scroll_coast();

    host.playback()
        .update(cx, |playback, cx| playback.set_volume(level, cx));
}

/// The mute button with a horizontal slider `width` wide beside it, for a place with room for
/// one. `slider` is the host's own, `over` is where the pointer hovers the slider if it does,
/// and the drag shares `RisingVolume::held` with the slider that rises.
pub(crate) fn volume_slider<V: VolumeHost>(
    slider: &ScrubberState,
    over: Option<f32>,
    held: bool,
    width: Pixels,
    playback: &Entity<Playback>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let theme = *cx.theme();
    let level = playback.read(cx).shown_volume(cx);
    let muted = playback.read(cx).muted(cx);
    // Hover and drag alike show the current level over the thumb, not the level under the
    // pointer the way the seek bar shows a time.
    let bubble = (over.is_some() || held).then(|| (level, percent(level)));

    div()
        .id("player-volume")
        .role(Role::Group)
        .aria_label(t!("equalizer-status-volume"))
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .on_scroll(cx.listener(turn_volume))
        .child(
            mute_button(level, cx)
                .tooltip_above(match muted {
                    true => "player-unmute",
                    false => "player-mute",
                })
                .tint(theme.muted_foreground),
        )
        .child(
            div()
                .w(width)
                .flex_none()
                .child(volume_scrubber(slider, level, bubble, cx).reachable()),
        )
}

/// The mute button with a vertical slider that rises over it on hover, for a place with no room
/// for a slider beside the button. `volume` and `playback` are the host's own. A `frosted` button and
/// panel float over artwork and blur what is under them. The slider also rises while the
/// keyboard holds the button, and Tab goes from the button into it, where Up, Down, Home and
/// End turn the volume, and on out of it.
pub(crate) fn rising_volume<V: VolumeHost>(
    volume: &RisingVolume,
    playback: &Entity<Playback>,
    frosted: bool,
    window: &Window,
    cx: &mut Context<V>,
) -> gpui::Div {
    let theme = *cx.theme();
    let hazy = frosted && ui::blurring(cx);
    let zone = px(ZONE);
    let level = playback.read(cx).shown_volume(cx);
    let muted = playback.read(cx).muted(cx);
    let open = volume.open() || volume.keyed(window);
    let span = theme.metrics.control_small + zone * 2.;
    let reach = Scrubber::bubble_reach(VOLUME_BUBBLE_LIFT, cx);
    // The level shows for as long as the pointer is anywhere over the control, not only on
    // the track, and goes with it.
    let bubble = open.then(|| (level, percent(level)));

    leads_into_rise(div(), &volume.button, &volume.knob)
        .relative()
        .flex()
        .flex_none()
        .on_scroll(cx.listener(turn_volume))
        .child(
            div()
                .id("volume-hover")
                .on_hover(cx.listener(|this: &mut V, hovering: &bool, _, cx| {
                    this.volume().over_button = *hovering;
                    cx.notify();
                }))
                .child(
                    mute_button(level, cx)
                        .focus(&volume.button)
                        .when(frosted, Button::frosted)
                        // No tooltip: it would sit over the slider rising from the same spot,
                        // so the button carries its name for screen readers alone.
                        .name(match muted {
                            true => t!("player-unmute"),
                            false => t!("player-mute"),
                        })
                        .tint(match open {
                            true => theme.foreground,
                            false => theme.muted_foreground,
                        }),
                ),
        )
        .when(open, |this| {
            // The panel rises the way a menu does. A paint filter drops any backdrop
            // inside it, so the frost is a sibling underneath that fades in on the same
            // curve rather than arriving only once the rise is over.
            let panel = div()
                .id("volume-panel")
                .role(Role::Group)
                .aria_label(t!("equalizer-status-volume"))
                .occlude()
                .flex()
                .justify_center()
                .p_1()
                .py_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .map(|this| match hazy {
                    true => this.bg(theme.popover.opacity(GLASS_FILL)),
                    false => this.bg(theme.popover),
                })
                .on_scroll(cx.listener(turn_volume))
                .on_hover(cx.listener(|this: &mut V, hovering: &bool, _, cx| {
                    this.volume().over_panel = *hovering;
                    cx.notify();
                }))
                .child(
                    div().h(px(VOLUME_RISE)).flex().child(
                        volume_scrubber(&volume.slider, level, bubble, cx)
                            .vertical()
                            .reachable()
                            .focus(&volume.knob),
                    ),
                );

            this.child(deferred(
                div()
                    .id("volume-zone")
                    .absolute()
                    .bottom_0()
                    .left(relative(0.5))
                    .ml(Pixels::ZERO - span / 2.)
                    .w(span)
                    .pt(zone)
                    .pb(theme.metrics.control_small + px(GAP) * 2.)
                    .flex()
                    .justify_center()
                    .on_scroll(cx.listener(turn_volume))
                    .on_hover(cx.listener(|this: &mut V, hovering: &bool, _, cx| {
                        this.volume().over_zone = *hovering;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .relative()
                            .when(hazy, |this| this.frost_under(theme.radius, "volume-frost"))
                            // The rise composites what it carries as one layer the size of
                            // its bounds, so the wrapper reaches out as far as the level
                            // bubble can, and gives the room back with its margins.
                            .child(
                                div()
                                    .px(reach)
                                    .mx(Pixels::ZERO - reach)
                                    .child(panel)
                                    .rising("volume-rise"),
                            ),
                    ),
            ))
        })
}

/// Leads Tab from the mute button `button` into the risen slider `knob` and on out of it to the
/// stop after the button, and Shift-Tab from the slider back to the button, since the slider
/// rises in a layer drawn after the rest of the window. Each step it takes is the key's whole
/// effect: the window's own walk never runs on top of it.
fn leads_into_rise(control: gpui::Div, button: &FocusHandle, knob: &FocusHandle) -> gpui::Div {
    let (button, knob) = (button.clone(), knob.clone());
    let (back, out) = (button.clone(), knob.clone());
    control
        .capture_action(move |_: &NextField, window, cx| {
            if button.is_focused(window) {
                window.focus(&knob, cx);
            } else if knob.is_focused(window) {
                window.focus(&button, cx);
                window.focus_next(cx);
            } else {
                return;
            }
            cx.stop_propagation();
        })
        .capture_action(move |_: &PreviousField, window, cx| {
            if out.is_focused(window) {
                window.focus(&back, cx);
                cx.stop_propagation();
            }
        })
}

fn mute_button<V: VolumeHost>(level: f32, cx: &mut Context<V>) -> Button {
    Button::new("volume")
        .ghost()
        .small()
        .icon(volume_icon(level))
        .snapping()
        .reachable()
        .on_click(cx.listener(|this: &mut V, _, _, cx| {
            this.playback()
                .update(cx, |playback, cx| playback.toggle_muted(cx));
        }))
}

fn volume_scrubber<V: VolumeHost>(
    slider: &ScrubberState,
    level: f32,
    bubble: Option<(f32, SharedString)>,
    cx: &mut Context<V>,
) -> Scrubber {
    let theme = *cx.theme();
    let empty = theme.muted_foreground.opacity(0.3);
    Scrubber::new(slider, level)
        .name(t!("equalizer-status-volume"))
        .value(percent(level))
        .colors(theme.progress_bar, empty, theme.foreground)
        .lift(VOLUME_BUBBLE_LIFT)
        .when_some(bubble, |this, (at, text)| this.bubble(at, text))
        .on_move(cx.listener(|this: &mut V, fraction: &f32, _, cx| {
            let level = *fraction;
            this.volume().held = true;
            this.playback()
                .update(cx, |playback, cx| playback.slide_volume(level, cx));
            cx.notify();
        }))
        .on_release(cx.listener(|this: &mut V, _: &MouseUpEvent, _, cx| {
            this.volume().held = false;
            this.playback()
                .update(cx, |playback, cx| playback.end_volume_slide(cx));
            cx.notify();
        }))
}

/// The level a scroll turns the volume to from `level`, where a touchpad turns one notch for every
/// `travel` it moves, or `None` for a scroll that does not turn it, such as a sideways one. One
/// event turns it a notch at most, however many lines the platform makes of a notch, and the
/// level stops at silence and at full volume.
fn turned(level: f32, event: &ScrollEvent, travel: Pixels) -> Option<f32> {
    // Windows scales a notch by the lines its settings scroll, or by a whole page, and macOS
    // speeds a spun wheel up, so one event never turns more than one notch.
    let notches = event.notches(travel).clamp(-1., 1.);
    (notches != 0.).then(|| (level + notches * NOTCH).clamp(0., 1.))
}

/// The speaker glyph for a volume `level` from 0 to 1, crossed out when silent.
fn volume_icon(level: f32) -> &'static str {
    match level {
        level if level <= 0.0001 => "icons/volume-x.svg",
        level if level < 0.25 => "icons/volume.svg",
        level if level < 0.5 => "icons/volume-1.svg",
        _ => "icons/volume-2.svg",
    }
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBinding, ScrollDelta, TestAppContext, VisualTestContext, point};
    use ui::TabThroughWindow as _;

    use super::*;

    /// How far a touchpad moves to turn one notch in these tests.
    const TRAVEL: Pixels = px(60.);
    /// A wheel notch on every platform: three lines, which macOS would make three notches of
    /// and one event cuts back to one.
    const WHEEL_NOTCH: f32 = 3.;

    /// A touchpad scroll of `pixels`, positive toward the start of a page.
    fn swipe(pixels: f32, inverted: bool) -> ScrollEvent {
        ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.), px(pixels))),
            inverted,
            ..ScrollEvent::default()
        }
    }

    /// A wheel scroll of `lines`, positive for the wheel rolled away.
    fn wheel(lines: f32, inverted: bool) -> ScrollEvent {
        ScrollEvent {
            delta: ScrollDelta::Lines(point(0., lines)),
            inverted,
            ..ScrollEvent::default()
        }
    }

    /// Whether a scroll turned the volume to `level`, give or take rounding.
    fn turns_to(turned: Option<f32>, level: f32) -> bool {
        turned.is_some_and(|turned| (turned - level).abs() < 1e-6)
    }

    #[test]
    fn a_wheel_click_turns_one_notch_either_way() {
        assert!(turns_to(
            turned(0.5, &wheel(WHEEL_NOTCH, false), TRAVEL),
            0.5 + NOTCH
        ));
        assert!(turns_to(
            turned(0.5, &wheel(-WHEEL_NOTCH, false), TRAVEL),
            0.5 - NOTCH
        ));
    }

    #[test]
    fn a_touchpad_turns_by_how_far_the_fingers_move_either_way() {
        assert!(turns_to(
            turned(0.5, &swipe(15., false), TRAVEL),
            0.5 + NOTCH / 4.
        ));
        assert!(turns_to(
            turned(0.5, &swipe(-15., false), TRAVEL),
            0.5 - NOTCH / 4.
        ));
    }

    #[test]
    fn small_swipes_add_up_to_a_notch() {
        let level = (0..4).fold(0.5, |level, _| {
            turned(level, &swipe(15., false), TRAVEL).expect("each swipe turns the volume")
        });
        assert!((level - (0.5 + NOTCH)).abs() < 1e-6);
        let level = (0..120).fold(0.5, |level, _| {
            turned(level, &swipe(-0.5, false), TRAVEL).expect("each swipe turns the volume")
        });
        assert!((level - (0.5 - NOTCH)).abs() < 1e-5);
    }

    #[test]
    fn one_event_never_turns_more_than_a_notch() {
        assert!(turns_to(
            turned(0.5, &wheel(WHEEL_NOTCH * 10., false), TRAVEL),
            0.5 + NOTCH
        ));
        assert!(turns_to(
            turned(0.5, &swipe(-600., false), TRAVEL),
            0.5 - NOTCH
        ));
    }

    #[test]
    fn natural_scrolling_turns_up_with_the_fingers() {
        // Fingers moving up under natural scrolling scroll a page toward its end, a negative
        // delta, yet the volume goes up with them.
        assert!(turns_to(
            turned(0.5, &swipe(-30., true), TRAVEL),
            0.5 + NOTCH / 2.
        ));
        assert!(turns_to(
            turned(0.5, &swipe(30., true), TRAVEL),
            0.5 - NOTCH / 2.
        ));
        assert!(turns_to(
            turned(0.5, &wheel(-WHEEL_NOTCH, true), TRAVEL),
            0.5 + NOTCH
        ));
    }

    #[test]
    fn the_volume_stops_at_silence_and_at_full() {
        assert_eq!(turned(0.98, &wheel(WHEEL_NOTCH, false), TRAVEL), Some(1.));
        assert_eq!(turned(0.02, &wheel(-WHEEL_NOTCH, false), TRAVEL), Some(0.));
        assert_eq!(turned(0.99, &swipe(600., false), TRAVEL), Some(1.));
        assert_eq!(turned(0.01, &swipe(-600., false), TRAVEL), Some(0.));
        // A scroll past either end is still the volume's, so it never reaches the page.
        assert_eq!(turned(1., &swipe(15., false), TRAVEL), Some(1.));
        assert_eq!(turned(0., &swipe(-15., false), TRAVEL), Some(0.));
    }

    #[test]
    fn a_scroll_with_no_height_is_left_to_the_page() {
        assert_eq!(turned(0.5, &swipe(0., false), TRAVEL), None);
        assert_eq!(turned(0.5, &wheel(0., true), TRAVEL), None);
        let sideways = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(40.), px(0.))),
            ..ScrollEvent::default()
        };
        assert_eq!(turned(0.5, &sideways, TRAVEL), None);
    }

    /// A stop, the mute button with its slider risen in a deferred layer, and a stop after.
    struct Bar {
        main: FocusHandle,
        before: FocusHandle,
        button: FocusHandle,
        knob: FocusHandle,
        after: FocusHandle,
    }

    impl Render for Bar {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Bar")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(div().id("before").track_focus(&self.before))
                .child(
                    leads_into_rise(div(), &self.button, &self.knob)
                        .child(div().id("mute").track_focus(&self.button))
                        .child(deferred(div().id("knob").track_focus(&self.knob))),
                )
                .child(div().id("after").track_focus(&self.after))
        }
    }

    #[gpui::test]
    fn tab_goes_from_the_mute_button_through_the_risen_slider_and_on_in_one_step(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Bar")),
                KeyBinding::new("shift-tab", PreviousField, Some("Bar")),
            ]);
        });
        let (bar, cx) = cx.add_window_view(|_, cx| Bar {
            main: cx.focus_handle(),
            before: cx.focus_handle().tab_stop(true),
            button: cx.focus_handle().tab_stop(true),
            knob: cx.focus_handle().tab_stop(true),
            after: cx.focus_handle().tab_stop(true),
        });
        let before = bar.read_with(cx, |bar, _| bar.before.clone());
        cx.update(|window, cx| window.focus(&before, cx));
        cx.run_until_parked();
        let on = |cx: &mut VisualTestContext, pick: fn(&Bar) -> &FocusHandle| {
            let handle = bar.read_with(cx, |bar, _| pick(bar).clone());
            cx.update(|window, _| handle.is_focused(window))
        };
        cx.simulate_keystrokes("tab");
        assert!(
            on(cx, |bar| &bar.button),
            "the mute button after the stop before"
        );
        cx.simulate_keystrokes("tab");
        assert!(on(cx, |bar| &bar.knob), "the slider after the mute button");
        cx.simulate_keystrokes("tab");
        assert!(
            on(cx, |bar| &bar.after),
            "and out to the stop after the control"
        );
        cx.simulate_keystrokes("shift-tab");
        assert!(
            on(cx, |bar| &bar.button),
            "Shift-Tab comes back onto the mute button"
        );
        cx.simulate_keystrokes("tab shift-tab");
        assert!(
            on(cx, |bar| &bar.button),
            "and from the slider back to the mute button"
        );
        cx.simulate_keystrokes("shift-tab");
        assert!(on(cx, |bar| &bar.before), "and on back to the stop before");
    }
}
