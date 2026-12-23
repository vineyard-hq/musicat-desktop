use gpui::accesskit::Toggled;
use gpui::prelude::*;
use gpui::{App, Entity, SharedString, Window, div};
use i18n::t;
use music::MediaKind;
use state::{ListenMode, Musicat, Playback, Repeat, Shelf, Shuffle};
use ui::{ActiveTheme as _, Button, Side};

use crate::shared::ambient;

/// The heart that shows whether `track` is saved. A click toggles the track shown at click time.
#[derive(IntoElement)]
pub(crate) struct LikeButton {
    /// Whether the track has an id the library could hold, which an outside song has not.
    known: bool,
    /// Whether the provider holding the track can favorite songs. Where it cannot, the heart
    /// keeps its room but is hidden, like a station's.
    saves: bool,
    saved: bool,
    /// Whether the track is a radio station, which is kept on the Radio page and never in a
    /// library.
    station: bool,
    playback: Entity<Playback>,
    frosted: bool,
    compact: bool,
}

/// The shuffle, previous, play, next and repeat buttons of a player. `big` is only true in
/// fullscreen, where these buttons float over the ambient background and so blur their hover
/// fills. Without that background, and on the flat player bar, the blur would show nothing.
#[derive(IntoElement)]
pub(crate) struct Transport {
    playback: Entity<Playback>,
    big: bool,
    compact: bool,
}

impl LikeButton {
    pub(crate) fn new(track: Option<&music::Track>, playback: &Entity<Playback>, cx: &App) -> Self {
        let id = track.and_then(|track| track.id.as_ref());
        let musicat = Musicat::global(cx);
        let library = musicat.library.read(cx);
        let shelf = id.and_then(Shelf::of_track);
        Self {
            known: shelf.is_some(),
            saves: shelf
                .is_none_or(|shelf| musicat.session.read(cx).saves(shelf, MediaKind::Track)),
            saved: id.is_some_and(|id| library.saved(id)),
            station: ListenMode::of(track).live(),
            playback: playback.clone(),
            frosted: false,
            compact: false,
        }
    }

    /// Leave the space for the title when the mini player cannot save this track.
    pub(crate) fn compact(mut self) -> Option<Self> {
        self.compact = true;
        (self.known && self.saves && !self.station).then(|| self.frosted(true))
    }

    /// Blurs the hover fill, for a heart floating over the ambient background.
    pub(crate) fn frosted(mut self, frosted: bool) -> Self {
        self.frosted = frosted;
        self
    }
}

impl RenderOnce for LikeButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = *cx.theme();
        let library = Musicat::global(cx).library.clone();
        let playback = self.playback;
        let saved = self.saved;
        // a hidden heart keeps its room so the controls beside it stay where they are
        let hidden = self.station || !self.saves;

        Button::new("toggle-liked-track")
            .reachable()
            .ghost()
            .backgroundless()
            .small()
            .icon(match saved {
                true => "icons/heart-filled.svg",
                false => "icons/heart.svg",
            })
            .tooltip_above(match saved {
                true => "menu-remove-from-library",
                false => "menu-add-to-library",
            })
            .tint(match saved {
                true => theme.primary,
                false => theme.muted_foreground,
            })
            .when(self.frosted, Button::frosted)
            .when(self.compact, Button::name_only)
            .disabled(!self.known || hidden)
            .when(hidden, |button| button.invisible())
            .on_click(move |_, _, cx| {
                // `track` always returns the local track, which is not the currently played track
                // if remote playback has taken over. Use `shown_track` instead.
                if let Some(track) = playback.read(cx).shown_track(cx) {
                    library.update(cx, |library, cx| library.toggle(track, cx));
                }
            })
    }
}

impl Transport {
    pub(crate) fn new(playback: &Entity<Playback>) -> Self {
        Self {
            playback: playback.clone(),
            big: false,
            compact: false,
        }
    }

    /// Keep only the three playback buttons over the mini player's artwork.
    pub(crate) fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub(crate) fn big(mut self, big: bool) -> Self {
        self.big = big;
        self
    }
}

/// Why the transport is off while a listen together session plays a song that cannot play
/// here, and whether moving to another song waits too. Only the host may move the session off
/// such a song, so for everyone else the whole transport waits.
struct Waiting {
    said: SharedString,
    moving_on: bool,
}

impl RenderOnce for Transport {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let (playback, big) = (&self.playback, self.big);
        let frosted = self.compact || (big && ambient::shown(cx));
        let waiting = waiting(cx);
        let moving_on = waiting.as_ref().filter(|waiting| waiting.moving_on);

        div()
            .flex()
            .items_center()
            .when(!self.compact, |row| row.gap_2())
            .when(!self.compact, |row| {
                row.child(shuffle(playback, frosted, cx))
            })
            .child(
                waited(previous(playback, frosted, cx), moving_on)
                    .when(self.compact, Button::name_only),
            )
            .child(
                // play and pause wait for every member, the host included: the session stays on
                // the song, and nothing played here would be heard by anyone else
                waited(toggle(playback, big, frosted, cx), waiting.as_ref())
                    .when(self.compact, Button::name_only),
            )
            .child(
                waited(next(playback, frosted, cx), moving_on)
                    .when(self.compact, Button::name_only),
            )
            .when(!self.compact, |row| {
                row.child(repeat(playback, frosted, cx))
            })
    }
}

/// What the transport waits for while the listen together session plays a song that cannot play
/// here.
fn waiting(cx: &App) -> Option<Waiting> {
    let musicat = Musicat::global(cx);
    let held = musicat
        .listening
        .read(cx)
        .held_here(musicat.playback.read(cx), cx)?;
    Some(Waiting {
        said: match held.name {
            Some(name) => t!("player-session-held", name = name),
            None => t!("player-session-held-unnamed"),
        },
        moving_on: held.moving_on,
    })
}

/// Turns `button` off with what the session waits for as its reason, while `waiting` says it
/// waits.
fn waited(button: Button, waiting: Option<&Waiting>) -> Button {
    match waiting {
        Some(waiting) => button.disabled(true).reason(waiting.said.clone()),
        None => button,
    }
}

fn toggle(playback: &Entity<Playback>, big: bool, frosted: bool, cx: &App) -> Button {
    let held = playback.read(cx);
    let steered = Musicat::global(cx).devices.read(cx).steered();
    let playing = steered
        .as_ref()
        .map_or_else(|| held.wants_playing(), |remote| remote.state.playing);
    let idle = held.track().is_none() && steered.is_none() && !held.can_restart_queue(cx);
    // A station stops rather than pauses, since there is nothing to come back to
    let live = held.shown_listen_mode(cx).live();
    let playback = playback.clone();

    let (icon, tooltip) = match (playing, live) {
        (true, true) => ("icons/stop.svg", "play-stop"),
        (true, false) => ("icons/pause.svg", "play-pause"),
        (false, _) => ("icons/play.svg", "play-resume"),
    };

    // One id for both states, so the button keeps its press and swaps one icon for the other.
    Button::new("play-pause")
        .reachable()
        .ghost()
        .when(frosted, Button::frosted)
        .when(!big, Button::small)
        .icon(icon)
        .tooltip_above(tooltip)
        .disabled(idle)
        .on_click(move |_, _, cx| {
            playback.update(cx, |playback, cx| playback.toggle_play(cx));
        })
}

/// The shuffle button, which a press moves from off to shuffle, to smart shuffle where the
/// queue can take it, and off again. One id for all three, so the button keeps its press and
/// its place in the tab order while the icon and the name change.
fn shuffle(playback: &Entity<Playback>, frosted: bool, cx: &App) -> Button {
    let theme = *cx.theme();
    let mode = playback.read(cx).shown_shuffle_mode(cx);
    let on = mode.shuffles();
    let live = playback.read(cx).shown_listen_mode(cx).live();
    let playback = playback.clone();

    Button::new("shuffle")
        .reachable()
        .ghost()
        .when(frosted, Button::frosted)
        .small()
        .icon(match mode {
            Shuffle::Smart => "icons/shuffle-smart.svg",
            Shuffle::Off | Shuffle::On => "icons/shuffle.svg",
        })
        .blending()
        .indicator(on)
        .aria_toggled(Toggled::from(on))
        .tooltip_above(match mode {
            Shuffle::Off => "player-shuffle",
            Shuffle::On => "player-shuffle-on",
            Shuffle::Smart => "player-shuffle-smart",
        })
        .tint(match on {
            true => theme.primary,
            false => theme.muted_foreground,
        })
        .disabled(live)
        .on_click(move |_, _, cx| {
            playback.update(cx, |playback, cx| playback.cycle_shuffle(cx));
        })
}

fn repeat(playback: &Entity<Playback>, frosted: bool, cx: &App) -> Button {
    let theme = *cx.theme();
    let repeat = playback.read(cx).shown_repeat(cx);
    let live = playback.read(cx).shown_listen_mode(cx).live();
    let playback = playback.clone();

    Button::new("repeat")
        .reachable()
        .ghost()
        .when(frosted, Button::frosted)
        .small()
        .icon(match repeat {
            Repeat::One => "icons/repeat-one.svg",
            _ => "icons/repeat.svg",
        })
        .blending()
        .indicator(repeat != Repeat::Off)
        .tooltip_above(match repeat {
            Repeat::Off => "player-repeat",
            Repeat::All => "player-repeat-all",
            Repeat::One => "player-repeat-one",
        })
        .tint(match repeat {
            Repeat::Off => theme.muted_foreground,
            _ => theme.primary,
        })
        .disabled(live)
        .on_click(move |_, _, cx| {
            playback.update(cx, |playback, cx| playback.cycle_repeat(cx));
        })
}

fn previous(playback: &Entity<Playback>, frosted: bool, cx: &App) -> Button {
    let queue = playback.read(cx).shown_queue(cx);
    let sections = &queue.sections;
    // a lone station has nowhere to go back to, since going back never restarts one
    let live = playback.read(cx).shown_listen_mode(cx).live();
    let enabled = match live {
        true => sections.past > 0 || sections.upcoming > 0,
        false => !queue.editable() || sections.current || sections.past > 0,
    };
    let playback = playback.clone();

    Button::new("previous")
        .reachable()
        .ghost()
        .when(frosted, Button::frosted)
        .small()
        .icon("icons/skip-back.svg")
        .belt(Side::Left)
        .tooltip_above(match live {
            true => "player-previous-station",
            false => "player-previous",
        })
        .disabled(!enabled)
        .on_click(move |_, _, cx| {
            playback.update(cx, |playback, cx| playback.previous(cx));
        })
}

fn next(playback: &Entity<Playback>, frosted: bool, cx: &App) -> Button {
    let enabled = playback.read(cx).can_next(cx);
    let live = playback.read(cx).shown_listen_mode(cx).live();
    let playback = playback.clone();

    Button::new("next")
        .reachable()
        .ghost()
        .when(frosted, Button::frosted)
        .small()
        .icon("icons/skip-forward.svg")
        .belt(Side::Right)
        .tooltip_above(match live {
            true => "player-next-station",
            false => "player-next",
        })
        .disabled(!enabled)
        .on_click(move |_, _, cx| {
            playback.update(cx, |playback, cx| playback.next(cx));
        })
}
