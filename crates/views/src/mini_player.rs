//! The mini player: a compact card in a window of its own that keeps the playing track, its
//! progress and the basic controls on screen while the main window is away. The cover, blurred,
//! fills the card behind a scrim, the progress washes across it from the left, and a slim strip
//! of synced lyrics runs under it. The cover and title move the window, a scroll over it seeks, and
//! its corner restores the main window or closes the card.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, Pixels, Render, ScrollDelta, ScrollEvent, SharedString, Size, Task,
    TouchPhase, Window, div, size,
};
use i18n::t;
use state::{Musicat, Playback};
use ui::{
    ActiveTheme as _, Artwork, Button, Sprung, TabsWithin as _, WindowDrag as _, clock,
    motion::spring,
};

use crate::mini_lyrics::MiniLyrics;
use crate::shared::seek::fraction;
use crate::shared::transport::{LikeButton, Transport};

const SCRIM: f32 = 0.52;
const WASH: f32 = 0.08;
const SETTLE: Duration = Duration::from_millis(220);
/// Leave time for the command to travel before a remote player can repeat.
const REMOTE_END_GUARD: Duration = Duration::from_secs(1);
/// Small corrections to a remote clock need not invalidate the gesture.
const CLOCK_SLOP: Duration = Duration::from_millis(250);
const STEP: Duration = Duration::from_secs(5);
const REST: f32 = 0.001;

/// All dimensions follow the control and padding metrics. At the default text size
/// the window is 320 by 56, with four pixels of clear space around the card.
struct Layout {
    width: Pixels,
    height: Pixels,
    margin: Pixels,
    inset: Pixels,
    radius: Pixels,
    tray: Pixels,
}

impl Layout {
    fn new(cx: &App) -> Self {
        let m = cx.theme().metrics;
        Self {
            width: m.control * 10. - m.pad,
            height: m.control * 1.5,
            margin: m.pad / 2.,
            inset: m.pad * 0.625,
            radius: m.control / 2.,
            tray: m.control - m.pad / 4.,
        }
    }

    fn window_size(&self, expanded: bool) -> Size<Pixels> {
        let extra = match expanded {
            true => self.tray,
            false => Pixels::ZERO,
        };
        size(
            self.width + self.margin * 2.,
            self.height + self.margin * 2. + extra,
        )
    }
}

/// A repeat finishes one play even if the track and queue row stay the same.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Playthrough {
    Local {
        starts: u64,
        ends: u64,
    },
    Remote {
        device: String,
        position: Duration,
        observed: Instant,
        playing: bool,
    },
}

impl Playthrough {
    fn current(player: &Playback, cx: &App) -> Self {
        match player.steered(cx) {
            Some(remote) => Self::Remote {
                device: remote.device.id,
                position: remote.state.live_position(),
                observed: Instant::now(),
                playing: remote.state.playing,
            },
            None => Self::Local {
                starts: player.starts(),
                ends: player.ends(),
            },
        }
    }

    /// A remote clock can move forward normally while the gesture settles.
    /// Reject jumps in either direction beyond elapsed time and clock jitter.
    fn continues_as(&self, current: &Self) -> bool {
        match (self, current) {
            (
                Self::Remote {
                    device,
                    position,
                    observed,
                    playing,
                },
                Self::Remote {
                    device: now,
                    position: at,
                    observed: sampled,
                    ..
                },
            ) => {
                let advance = match playing {
                    true => sampled.saturating_duration_since(*observed),
                    false => Duration::ZERO,
                };
                device == now
                    && position.saturating_sub(*at) <= CLOCK_SLOP
                    && at.saturating_sub(*position) <= advance + CLOCK_SLOP
            }
            _ => self == current,
        }
    }

    /// Avoid adding the debounce delay when a remote track is about to end.
    fn seek_immediately(&self, total: Duration) -> bool {
        matches!(self, Self::Remote { position, playing: true, .. }
            if total.saturating_sub(*position) <= REMOTE_END_GUARD)
    }
}

/// Fractional motion belongs to the track and playthrough where it began,
/// even before enough motion accumulates to create a seek preview.
#[derive(Default)]
struct WheelMotion {
    owner: Option<(music::TrackId, Playthrough)>,
    remainder: f32,
}

impl WheelMotion {
    fn step(
        &mut self,
        track: &music::TrackId,
        playthrough: &Playthrough,
        delta: ScrollDelta,
        unit: Pixels,
    ) -> Option<bool> {
        if !self
            .owner
            .as_ref()
            .is_some_and(|(id, prior)| id == track && prior.continues_as(playthrough))
        {
            self.remainder = 0.;
        }
        let direction = seek_step(&mut self.remainder, delta, unit);
        self.owner = (self.remainder != 0.).then(|| (track.clone(), playthrough.clone()));
        direction
    }
}

/// A wheel gesture previews the new position immediately and seeks once it settles.
struct Scrub {
    track: music::TrackId,
    playthrough: Playthrough,
    seeks: u64,
    target: Duration,
    _commit: Task<()>,
}

impl Scrub {
    /// A newer explicit seek wins even when playback stays on the same track.
    fn matches(
        &self,
        track: Option<&music::TrackId>,
        playthrough: &Playthrough,
        seeks: u64,
    ) -> bool {
        self.seeks == seeks
            && track == Some(&self.track)
            && self.playthrough.continues_as(playthrough)
    }
}

/// The platform reports failure after releasing the app borrow for native resize calls.
type Resize = fn(&mut Window, Size<Pixels>, &mut App) -> Task<bool>;

/// The compact playback window. The desktop supplies the platform resize operation
/// so opening the lyric tray never needs to activate the window.
pub struct MiniPlayer {
    playback: Entity<Playback>,
    lyrics: Entity<MiniLyrics>,
    resize: Resize,
    /// The size last asked of the platform and the interface scale it was asked at, since the
    /// platform sizes the window in its own points and a new scale needs another size.
    requested: Option<(Size<Pixels>, f32)>,
    resizing: Option<Task<()>>,
    hovered: bool,
    focus: gpui::FocusHandle,
    tray: Sprung,
    progress: Sprung,
    cover: Option<Arc<str>>,
    previous: Option<Arc<str>>,
    fade: Sprung,
    motion: WheelMotion,
    scrub: Option<Scrub>,
    second: u64,
}

impl MiniPlayer {
    /// The platform resizer preserves focus as timed lyrics appear or disappear.
    pub fn new(resize: Resize, cx: &mut Context<Self>) -> Self {
        let musicat = Musicat::global(cx);
        let playback = musicat.playback.clone();
        let (library, session, devices, lines, settings, listening) = (
            musicat.library.clone(),
            musicat.session.clone(),
            musicat.devices.clone(),
            musicat.lyrics.clone(),
            musicat.settings.clone(),
            musicat.listening.clone(),
        );
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        cx.observe(&devices, |_, _, cx| cx.notify()).detach();
        cx.observe(&lines, |_, _, cx| cx.notify()).detach();
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        // the transport waits while a listen together session holds playback here, and a wheel
        // seek still settling is let go
        cx.observe(&listening, |this, _, cx| {
            if this.held(cx) {
                this.scrub = None;
            }
            cx.notify();
        })
        .detach();
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| {
            let second = this.playback.read(cx).shown_time(cx).0.as_secs();
            if second != this.second {
                this.second = second;
                cx.notify();
            }
        })
        .detach();
        let lyrics = cx.new(MiniLyrics::new);
        let (elapsed, total) = playback.read(cx).shown_time(cx);
        let zoom = settings.read(cx).interface_scale();
        Self {
            playback,
            lyrics,
            resize,
            requested: Some((Self::size(cx), zoom)),
            resizing: None,
            hovered: false,
            focus: cx.focus_handle(),
            tray: Sprung::at(0.),
            progress: Sprung::at(fraction(elapsed, total)),
            cover: None,
            previous: None,
            fade: Sprung::at(1.),
            motion: WheelMotion::default(),
            scrub: None,
            second: elapsed.as_secs(),
        }
    }

    /// Start collapsed until the lyrics entity has a timed line to show. The size is the
    /// window's own, which the platform draws larger by the interface scale.
    pub fn size(cx: &App) -> Size<Pixels> {
        Layout::new(cx).window_size(false)
    }

    /// Whether a listen together session holds this app's own playback for a song that cannot
    /// play here, which takes the wheel's seeking with it.
    fn held(&self, cx: &App) -> bool {
        Musicat::global(cx)
            .listening
            .read(cx)
            .held_here(self.playback.read(cx), cx)
            .is_some()
    }

    /// Accumulate wheel events against the preview, discarding a seek if playback moves on.
    fn scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let player = self.playback.read(cx);
        let (elapsed, total) = player.shown_time(cx);
        if total.is_zero() || player.shown_listen_mode(cx).live() || self.held(cx) {
            return;
        }
        let Some(track) = player.shown_track(cx).and_then(|track| track.id) else {
            return;
        };
        let playthrough = Playthrough::current(player, cx);
        let direction = self.motion.step(
            &track,
            &playthrough,
            event.delta,
            cx.theme().metrics.control,
        );
        if matches!(event.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.motion = WheelMotion::default();
        }
        let Some(forward) = direction else { return };
        let seeks = player.seek_revision();
        let from = self
            .scrub
            .as_ref()
            .filter(|s| s.matches(Some(&track), &playthrough, seeks))
            .map_or(elapsed, |s| s.target);
        let target = match forward {
            true => from.saturating_add(STEP).min(total),
            false => from.saturating_sub(STEP),
        };
        if playthrough.seek_immediately(total) {
            self.scrub = None;
            self.playback
                .update(cx, |player, cx| player.seek(target, cx));
            cx.notify();
            return;
        }
        let commit = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            this.update(cx, |this, cx| {
                let held = this.held(cx);
                let player = this.playback.read(cx);
                if let Some(scrub) = this.scrub.take()
                    && !held
                    && scrub.matches(
                        player.shown_track(cx).and_then(|t| t.id).as_ref(),
                        &Playthrough::current(player, cx),
                        player.seek_revision(),
                    )
                {
                    this.playback
                        .update(cx, |player, cx| player.seek(scrub.target, cx));
                }
                cx.notify();
            })
            .ok();
        });
        self.scrub = Some(Scrub {
            track,
            playthrough,
            seeks,
            target,
            _commit: commit,
        });
        cx.notify();
    }

    /// Draw both layers with their own corners. GPUI clips children to rectangles.
    fn art(&self, layout: &Layout, backdrop: bool, fade: f32) -> impl IntoElement {
        let tile = layout.height - layout.inset * 2.;
        let (width, height, radius) = match backdrop {
            true => (layout.width, layout.height, layout.radius),
            false => (tile, tile, layout.inset * 2.),
        };
        let layer = |cover, opacity| {
            Artwork::new(cover)
                .size(width)
                .when(backdrop, |art| {
                    art.wide(height)
                        .sampled_at(layout.inset * 4.)
                        .soft(true)
                        .overlay()
                })
                .corner_radius(radius)
                .absolute()
                .inset_0()
                .opacity(opacity)
        };
        div()
            .relative()
            .flex_none()
            .w(width)
            .h(height)
            .when_some(self.previous.clone(), |base, prior| {
                base.child(layer(Some(prior), 1.))
            })
            .when_some(self.cover.clone(), |base, cover| {
                base.child(layer(Some(cover), fade))
            })
            .when(!backdrop && self.cover.is_none(), |base| {
                base.child(layer(None, 1.))
            })
    }

    /// The track and artist share the space between the cover and the controls.
    fn details(&self, track: Option<&music::Track>, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.foreground.opacity(0.62);
        let Some(track) = track else {
            return div()
                .id("mini-player-idle")
                .role(Role::Status)
                .aria_label(t!("mini-player-idle"))
                .min_w_0()
                .truncate()
                .text_color(muted)
                .child(t!("mini-player-idle"))
                .into_any_element();
        };
        let name = SharedString::from(track.name.clone());
        let artists = SharedString::from(track.artists.clone());
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .line_height(gpui::relative(ui::STACKED_LEADING))
            .child(
                div()
                    .id("mini-player-track")
                    .role(Role::Label)
                    .aria_value(name.clone())
                    .min_w_0()
                    .truncate()
                    .child(name),
            )
            .when(!artists.is_empty(), |this| {
                this.child(
                    div()
                        .id("mini-player-artists")
                        .role(Role::Label)
                        .aria_value(artists.clone())
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text(ui::Text::Tiny))
                        .text_color(muted)
                        .child(artists),
                )
            })
            .into_any_element()
    }

    /// The window actions appear beside the metadata on hover.
    fn corner(&self, shown: bool) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .when(!shown, |row| row.absolute().left_0())
            .child(
                Button::new("mini-player-restore")
                    .ghost()
                    .frosted()
                    .small()
                    .icon("icons/maximize.svg")
                    .name(t!("mini-player-restore"))
                    .reachable()
                    .hidden_until_hover("mini-player", !shown)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(input::RestorePlayer), cx)
                    }),
            )
            .child(
                Button::new("mini-player-close")
                    .ghost()
                    .frosted()
                    .small()
                    .icon("icons/x.svg")
                    .name(t!("mini-player-close"))
                    .reachable()
                    .hidden_until_hover("mini-player", !shown)
                    .on_click(|_, window, _| window.remove_window()),
            )
    }
}

impl Render for MiniPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        window.set_rem_size(theme.font_size);
        let zoom = Musicat::global(cx).settings.read(cx).interface_scale();
        window.set_zoom(zoom, cx);
        let layout = Layout::new(cx);
        let player = self.playback.read(cx);
        let track = player.shown_track(cx);
        let id = track.as_ref().and_then(|track| track.id.as_ref());
        if self.scrub.as_ref().is_some_and(|s| {
            !s.matches(
                id,
                &Playthrough::current(player, cx),
                player.seek_revision(),
            )
        }) {
            self.scrub = None;
        }
        let (elapsed, total) = self.playback.read(cx).shown_time(cx);
        let elapsed = self.scrub.as_ref().map_or(elapsed, |s| s.target);
        let timed = !total.is_zero() && !self.playback.read(cx).shown_listen_mode(cx).live();
        let target = fraction(elapsed, total);
        let cover = track.as_ref().and_then(|track| track.cover.clone());
        if self.cover != cover {
            self.previous = std::mem::replace(&mut self.cover, cover);
            if self.cover.is_some() && self.previous.is_some() {
                self.fade.jump(0.);
            } else {
                self.fade.jump(1.);
            }
            self.progress.jump(target);
        }
        let fade = self.fade.follow(1., spring(0.7, 0.), REST, window, cx);
        if self.fade.resting() {
            self.previous = None;
        }
        let pace = match self.scrub.is_some() {
            true => 0.2,
            false => 0.6,
        };
        let progress = self.progress.follow(
            target,
            spring(pace, 0.),
            0.5 / (f32::from(layout.width) * window.scale_factor()),
            window,
            cx,
        );
        let open = self.lyrics.read(cx).available(cx);
        let level = self.tray.follow(
            match open {
                true => 1.,
                false => 0.,
            },
            spring(0.36, 0.),
            REST,
            window,
            cx,
        );
        let size = layout.window_size(open || !self.tray.resting());
        // A new scale reaches the window on the frame after this one, and the platform is asked
        // for the size once the window measures in it.
        if window.zoom() == zoom && self.requested != Some((size, zoom)) {
            self.requested = Some((size, zoom));
            let applied = (self.resize)(window, size, cx);
            self.resizing = Some(cx.spawn(async move |this, cx| {
                if !applied.await {
                    // Back off on persistent platform failures. Superseding requests
                    // cancel this task, including a retry waiting for the timer.
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    this.update(cx, |this, cx| {
                        this.requested = None;
                        cx.notify();
                    })
                    .ok();
                }
            }));
        }
        let radius = layout.radius;
        let margin = layout.margin;
        let gap = layout.inset * 2.;
        let tile_fade = (fade * 1.6).min(1.);
        // A transparent workspace must not remove contrast over the desktop.
        let mut surface = theme.background;
        surface.a = 1.;
        let card = div()
            .absolute()
            .left(margin)
            .top(margin)
            .w(layout.width)
            .h(layout.height)
            .rounded(radius)
            .bg(surface)
            .child(self.art(&layout, true, fade))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius)
                    .bg(surface.opacity(SCRIM)),
            )
            .when(timed, |card| {
                card.child(
                    div()
                        .id("mini-player-position")
                        .role(Role::ProgressIndicator)
                        .aria_label(t!("song-position"))
                        .aria_value(clock(elapsed))
                        .absolute()
                        .left_0()
                        .top_0()
                        .h_full()
                        .w(layout.width * progress)
                        .overflow_hidden()
                        .child(
                            div()
                                .w(layout.width)
                                .h_full()
                                .rounded(radius)
                                .bg(theme.foreground.opacity(WASH)),
                        ),
                )
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .pl(layout.inset)
                    .pr(gap)
                    .gap(theme.metrics.pad / 4.)
                    .child(
                        div()
                            .id("mini-player-drag")
                            .role(Role::Group)
                            .aria_label(t!("mini-player-move"))
                            .window_drag("mini-player-drag", window, cx)
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .gap(gap)
                            .child(self.art(&layout, false, tile_fade))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(self.details(track.as_ref(), cx)),
                            ),
                    )
                    .child(self.corner(
                        self.hovered
                            || (window.is_window_active() && window.last_input_was_keyboard()),
                    ))
                    .children(LikeButton::new(track.as_ref(), &self.playback, cx).compact())
                    .child(Transport::new(&self.playback).compact()),
            );
        div()
            .id("mini-player")
            .group("mini-player")
            .track_focus(&self.focus)
            .key_context(input::MINI_PLAYER_CONTEXT)
            // Tab walks the window's own controls and wraps round
            .tabs_within(&self.focus)
            .on_action(|_: &input::CloseWindow, window, _| window.remove_window())
            .role(Role::Group)
            .aria_label(t!("mini-player-title"))
            .relative()
            .size_full()
            .overflow_hidden()
            .font(crate::root::window_font(cx))
            .text_color(theme.foreground)
            .text_size(theme.text(ui::Text::Label))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.hovered = *hovered;
                cx.notify();
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| this.scroll(event, cx)))
            // Keep the lyrics entity mounted while collapsed so deferred lookups can start.
            .child(
                div()
                    .absolute()
                    .left(margin)
                    .top(margin + layout.height - radius)
                    .w(layout.width)
                    .h(radius + layout.tray * level)
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .bottom_0()
                            .w_full()
                            .h(radius + layout.tray)
                            .rounded_b(radius)
                            .bg(surface)
                            .pt(radius)
                            .child(self.lyrics.clone()),
                    ),
            )
            .child(card)
    }
}

/// Windows multiplies wheel notches by the user's lines-per-notch preference.
/// Issue at most one seek per event and accumulate fractional touchpad motion.
fn seek_step(remainder: &mut f32, delta: ScrollDelta, unit: Pixels) -> Option<bool> {
    let distance = match delta {
        ScrollDelta::Lines(lines) => lines.y + lines.x,
        ScrollDelta::Pixels(pixels) => (pixels.y + pixels.x) / unit,
    };
    *remainder += distance.clamp(-1., 1.);
    if remainder.abs() < 1. {
        return None;
    }
    let forward = *remainder > 0.;
    *remainder = remainder.fract();
    Some(forward)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    const UNIT: Pixels = px(32.);

    #[test]
    fn repeat_one_invalidates_a_pending_scrub_even_without_an_explicit_start() {
        let track = music::TrackId::from("song");
        let pending = Scrub {
            track: track.clone(),
            playthrough: Playthrough::Local { starts: 3, ends: 1 },
            seeks: 4,
            target: Duration::from_secs(175),
            _commit: Task::ready(()),
        };
        assert!(pending.matches(Some(&track), &pending.playthrough, 4));
        assert!(!pending.matches(Some(&track), &pending.playthrough, 5));
        assert!(!pending.matches(Some(&track), &Playthrough::Local { starts: 3, ends: 2 }, 4));
        assert!(!pending.matches(Some(&track), &remote(15, true), 4));
    }

    fn remote(seconds: u64, playing: bool) -> Playthrough {
        Playthrough::Remote {
            device: "speaker".into(),
            position: Duration::from_secs(seconds),
            observed: Instant::now(),
            playing,
        }
    }

    #[test]
    fn remote_scrub_yields_to_restarts_and_newer_seeks_but_tolerates_clock_corrections() {
        let pending = Scrub {
            track: music::TrackId::from("song"),
            playthrough: remote(238, true),
            seeks: 7,
            target: Duration::from_secs(233),
            _commit: Task::ready(()),
        };
        let valid =
            |current: &Playthrough, seeks| pending.matches(Some(&pending.track), current, seeks);
        assert!(valid(&remote(238, true), 7));
        assert!(!valid(&remote(1, true), 7));
        assert!(!valid(&remote(238, true), 8));
        assert!(valid(
            &Playthrough::Remote {
                device: "speaker".into(),
                position: Duration::from_millis(237_900),
                observed: Instant::now(),
                playing: true,
            },
            7
        ));
        assert!(!valid(
            &Playthrough::Remote {
                device: "phone".into(),
                position: Duration::from_secs(238),
                observed: Instant::now(),
                playing: true,
            },
            7
        ));
    }

    #[test]
    fn a_remote_forward_seek_supersedes_the_preview_but_elapsed_time_does_not() {
        let initial = remote(40, true);
        let Playthrough::Remote { observed, .. } = &initial else {
            unreachable!()
        };
        let after = |seconds| Playthrough::Remote {
            device: "speaker".into(),
            position: Duration::from_secs(seconds),
            observed: *observed + Duration::from_secs(1),
            playing: true,
        };
        assert!(initial.continues_as(&after(41)));
        assert!(!initial.continues_as(&after(120)));
        assert!(!remote(40, false).continues_as(&after(41)));
    }

    #[test]
    fn fractional_motion_does_not_cross_tracks_or_repeats() {
        let a = music::TrackId::from("first");
        let b = music::TrackId::from("second");
        let mut motion = WheelMotion::default();
        let mut step = |id, ends, fraction: f32| {
            motion.step(
                id,
                &Playthrough::Local { starts: 1, ends },
                ScrollDelta::Pixels(point(Pixels::ZERO, UNIT * fraction)),
                UNIT,
            )
        };
        assert_eq!(step(&a, 0, 0.75), None);
        assert_eq!(step(&b, 0, 0.25), None);
        assert_eq!(step(&b, 0, 0.75), Some(true));
        assert_eq!(step(&b, 0, 0.75), None);
        assert_eq!(step(&b, 1, 0.25), None);
        assert_eq!(step(&b, 1, 0.75), Some(true));
    }

    #[test]
    fn only_a_playing_remote_near_the_end_skips_the_delay() {
        let total = Duration::from_secs(240);
        assert!(!remote(238, true).seek_immediately(total));
        assert!(remote(239, true).seek_immediately(total));
        assert!(remote(240, true).seek_immediately(total));
        assert!(!remote(239, false).seek_immediately(total));
        assert!(!Playthrough::Local { starts: 1, ends: 0 }.seek_immediately(total));
    }

    #[test]
    fn wheel_preferences_cannot_multiply_a_seek() {
        let mut remainder = 0.;
        for lines in [1., 3., u32::MAX as f32] {
            assert_eq!(
                seek_step(&mut remainder, ScrollDelta::Lines(point(0., lines)), UNIT),
                Some(true)
            );
            assert_eq!(
                seek_step(&mut remainder, ScrollDelta::Lines(point(-lines, 0.)), UNIT),
                Some(false)
            );
        }
        assert_eq!(remainder, 0.);
    }

    #[test]
    fn trackpad_motion_accumulates_and_can_reverse() {
        let mut remainder = 0.;
        let mut step = |amount: f32| {
            seek_step(
                &mut remainder,
                ScrollDelta::Pixels(point(Pixels::ZERO, UNIT * amount)),
                UNIT,
            )
        };
        assert_eq!(step(0.5), None);
        assert_eq!(step(-0.5), None);
        assert_eq!(step(-0.75), None);
        assert_eq!(step(-0.25), Some(false));
    }
}
