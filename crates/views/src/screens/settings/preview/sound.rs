//! The path the sound takes out of Musicat, drawn as a row of small steps from the source to the
//! device. Only what Musicat really does and can report has a step: the track's source and rate,
//! loudness normalization, the equalizer, resampling, and the device it plays on.

use std::cell::RefCell;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, FontWeight, Hsla, Pixels, SharedString, Stateful, Window, div, px,
    relative, svg,
};
use i18n::t;
use music::{Encoding, Normalisation};
use state::{Following, SignalPath};
use ui::InSet as _;
use ui::{ActiveTheme as _, Label, Text, tabular};

use crate::screens::settings::SettingsView;
use crate::shared::equalizer::sound_name;
use crate::shared::marks::ProviderMark;

/// How large a step's icon draws, and the chevron between two steps.
const ICON: Pixels = px(16.);
const CHEVRON: Pixels = px(14.);
/// How strong the chevrons between steps are against the muted text.
const CHEVRON_STRENGTH: f32 = 0.6;

/// What the Sound page's preview keeps between frames.
pub(in crate::screens::settings) struct SoundPreview {
    /// Keeps the signal path read while the preview is on show.
    following: RefCell<Option<Following>>,
    /// The path as last drawn, so the signal's other news redraws nothing.
    path: RefCell<Option<SignalPath>>,
}

/// One step of the path: its icon and its colour, what it is, and a figure under that.
struct Step {
    icon: &'static str,
    tint: Option<Hsla>,
    label: SharedString,
    detail: Option<SharedString>,
}

impl SoundPreview {
    pub(in crate::screens::settings) fn new(cx: &mut Context<SettingsView>) -> Self {
        let signal = state::Musicat::global(cx).signal.clone();
        cx.observe(&signal, |this, signal, cx| {
            let path = signal.read(cx).path().cloned();
            let preview = &this.previews.sound;
            if preview.following.borrow().is_none() {
                return;
            }
            if *preview.path.borrow() != path {
                preview.path.replace(path);
                cx.notify();
            }
        })
        .detach();

        Self {
            following: RefCell::new(None),
            path: RefCell::new(None),
        }
    }

    /// Stops reading the signal path for the preview.
    pub(in crate::screens::settings) fn hide(&mut self) {
        self.following.get_mut().take();
    }
}

/// The Sound page's preview: the source, then each thing Musicat does to the sound on its way,
/// then the device, with a mark when what leaves Musicat is the decoded track bit for bit.
pub(in crate::screens::settings) fn preview(
    state: &SoundPreview,
    view: &SettingsView,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    if state.following.borrow().is_none() {
        let signal = state::Musicat::global(cx).signal.clone();
        let following = signal.update(cx, |signal, cx| signal.follow(cx));
        state.path.replace(signal.read(cx).path().cloned());
        state.following.replace(Some(following));
    }
    let theme = *cx.theme();
    let path = state.path.borrow().clone();
    let track = path.as_ref().and_then(|path| path.track.clone());

    let session = view.session.read(cx);
    let slug = view
        .playback
        .read(cx)
        .track()
        .and_then(|track| track.id.as_ref())
        .and_then(|id| session.track_slug(id))
        .or_else(|| session.provider_slug());
    let name = view
        .playback
        .read(cx)
        .track()
        .and_then(|track| track.id.as_ref())
        .and_then(|id| session.provider_for(id))
        .map(|provider| provider.name())
        .or_else(|| session.provider_name());

    let mut steps = Vec::new();
    steps.push(Step {
        icon: slug.map_or("icons/music.svg", |slug| ProviderMark::of(slug).logo()),
        tint: slug.map(|slug| ProviderMark::of(slug).brand(cx)),
        label: name.map_or_else(|| t!("settings-signal-source"), SharedString::from),
        detail: Some(track.as_ref().map_or_else(
            || t!("settings-output-idle"),
            |track| source(track.rate, track.encoding),
        )),
    });
    let normalised = match track.as_ref().map(|track| track.normalisation) {
        Some(Normalisation::Off) => None,
        Some(Normalisation::Gain(db)) => Some(Some(db)),
        None => view.settings.read(cx).normalisation().then_some(None),
    };
    if let Some(gain) = normalised {
        steps.push(Step {
            icon: "icons/gauge.svg",
            tint: None,
            label: t!("settings-signal-normalized"),
            detail: gain.map(|db| t!("unit-db", value = signed(db))),
        });
    }
    if view.equalizer.read(cx).enabled() {
        steps.push(Step {
            icon: "icons/sliders-horizontal.svg",
            tint: None,
            label: t!("settings-equalizer"),
            detail: Some(sound_name(view.settings.read(cx))),
        });
    }
    if let Some((from, to)) = path.as_ref().and_then(SignalPath::resampled) {
        steps.push(Step {
            icon: "icons/arrow-right-left.svg",
            tint: None,
            label: t!("settings-signal-resampled"),
            detail: Some(t!("equalizer-status-rate", from = khz(from), to = khz(to))),
        });
    }
    let outputs = view.outputs.read(cx);
    let device = outputs.current();
    // the step names the device Musicat's stream is open on, whichever engine plays
    let label = outputs.label(false);
    steps.push(Step {
        icon: "icons/speaker.svg",
        tint: None,
        label: label.map_or_else(|| t!("settings-output-device-system"), SharedString::from),
        detail: device.map(|device| rate(device.format.rate)),
    });
    let perfect = path
        .as_ref()
        .is_some_and(|path| path.track.is_some() && path.changes().is_empty());

    let count = steps.len();
    let mut row = div()
        .id("signal-path")
        .role(Role::List)
        .aria_label(t!("settings-signal-path"))
        .set_size(count)
        .flex()
        // every step stands as tall as the tallest, the one with a figure under its name
        .items_stretch()
        .gap_2()
        .w_full();
    for (index, step) in steps.into_iter().enumerate() {
        row = row.child(node(step, index, cx));
        if index + 1 < count {
            row = row.child(
                div().flex().flex_none().items_center().child(
                    svg()
                        .path(icons::path("icons/chevron-right.svg"))
                        .size(CHEVRON)
                        .flex_none()
                        .text_color(theme.muted_foreground.opacity(CHEVRON_STRENGTH)),
                ),
            );
        }
    }

    Some(
        div()
            .relative()
            .w_full()
            .child(row)
            .when(perfect, |this| {
                this.child(
                    div()
                        .absolute()
                        // under the device step, in the space before the first group
                        .top(relative(1.))
                        .mt(theme.metrics.pad)
                        .right_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(theme.text(Text::Tiny))
                        .text_color(theme.primary)
                        .child(
                            svg()
                                .path(icons::path("icons/circle-check.svg"))
                                .size(theme.text(Text::Tiny))
                                .text_color(theme.primary),
                        )
                        .child(
                            Label::new(t!("equalizer-status-bit-perfect"))
                                .spoken("signal-bit-perfect"),
                        ),
                )
            })
            .into_any_element(),
    )
}

/// One step as a small tile: the icon over what it is, with its figure under that when it has
/// one. The tiles share the row's width equally and what a tile holds sits in its middle, so a
/// step with no figure does not leave a gap at its foot. Screen readers hear it as one item of
/// the path, named by what it is and described by its figure.
fn node(step: Step, index: usize, cx: &gpui::App) -> Stateful<Div> {
    let theme = cx.theme();

    div()
        .id(SharedString::from(format!("signal-step-{}", step.icon)))
        .role(Role::ListItem)
        .aria_label(step.label.clone())
        .when_some(step.detail.clone(), |this, detail| {
            this.aria_description(detail)
        })
        .set_index(index)
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .py_3()
        .px_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            svg()
                .path(icons::path(step.icon))
                .size(ICON)
                .flex_none()
                .text_color(step.tint.unwrap_or(theme.muted_foreground)),
        )
        .child(
            div()
                .max_w_full()
                .truncate()
                .text_size(theme.text(Text::Small))
                .font_weight(FontWeight::MEDIUM)
                .child(step.label),
        )
        .when_some(step.detail, |tile, detail| {
            tile.child(
                div()
                    .max_w_full()
                    .truncate()
                    .text_size(theme.text(Text::Tiny))
                    .text_color(theme.muted_foreground)
                    .font_features(tabular())
                    .child(detail),
            )
        })
}

/// What the source step says of the track playing: its rate, then the bit rate a lossy stream
/// comes at or the bit depth of a lossless one, as "44.1 kHz · 256 kbps". The rate stands alone
/// when nothing says either.
fn source(rate_hz: u32, encoding: Option<Encoding>) -> SharedString {
    let lossy = encoding
        .and_then(Encoding::kbps)
        .map(|kbps| t!("unit-kbps", value = i64::from(kbps)));
    let lossless = encoding
        .and_then(Encoding::depth)
        .map(|depth| t!("settings-signal-bits", depth = i64::from(depth)));
    let quality = lossy.or(lossless);
    match quality {
        Some(quality) => t!(
            "settings-signal-source-detail",
            rate = rate(rate_hz).to_string(),
            quality = quality.to_string()
        ),
        None => rate(rate_hz),
    }
}

/// A rate as the steps show it, 44.1 kHz.
fn rate(rate: u32) -> SharedString {
    t!("unit-khz", value = khz(rate))
}

/// A rate in kilohertz, 44.1 rather than 44.100.
fn khz(rate: u32) -> f64 {
    f64::from(rate) / 1000.
}

/// A gain in decibels with its sign, a true minus rather than a hyphen.
fn signed(db: f32) -> String {
    format!("{db:+.1}").replace('-', "\u{2212}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lossy_source_shows_its_rate_and_bit_rate() {
        for encoding in [
            Encoding::Aac { kbps: 256 },
            Encoding::Vorbis { kbps: 256 },
            Encoding::Mp3 { kbps: 256 },
            Encoding::Opus { kbps: 256 },
        ] {
            assert_eq!(
                source(44_100, Some(encoding)).as_ref(),
                "44.1 kHz · 256 kbps",
                "{encoding:?}"
            );
        }
    }

    #[test]
    fn a_lossless_source_shows_its_rate_and_bit_depth() {
        for encoding in [
            Encoding::Flac {
                depth: 24,
                rate: 96_000,
            },
            Encoding::Alac { depth: 24 },
            Encoding::Pcm { depth: 24 },
        ] {
            assert_eq!(
                source(96_000, Some(encoding)).as_ref(),
                "96 kHz · 24-bit",
                "{encoding:?}"
            );
        }
    }

    #[test]
    fn a_source_nothing_is_known_of_shows_its_rate_alone() {
        assert_eq!(source(48_000, Some(Encoding::Other)).as_ref(), "48 kHz");
        assert_eq!(source(48_000, None).as_ref(), "48 kHz");
    }

    /// A bit rate of zero is a file whose tags could not say it, which is no figure to show.
    #[test]
    fn a_lossy_source_of_unknown_bit_rate_shows_its_rate_alone() {
        assert_eq!(
            source(48_000, Some(Encoding::Opus { kbps: 0 })).as_ref(),
            "48 kHz"
        );
    }
}
