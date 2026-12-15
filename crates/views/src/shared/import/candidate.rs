//! One song a listener could pick for an entry, drawn as a compact track row with its preview
//! button ahead of it.

use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, App, Div, ElementId, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::TrackId;
use ui::{ActiveTheme as _, Button, Card, Text, clock, tabular};

use super::entry::{Candidate, Song};

/// What the preview button calls with the song to preview or stop.
type Listen = Rc<dyn Fn(&TrackId, &mut Window, &mut App)>;

/// A candidate song as one line: a play or stop button for its preview, then its artwork,
/// title, artists and length, then an optional action such as Use this.
#[derive(IntoElement)]
pub struct CandidateLine {
    id: ElementId,
    base: Div,
    candidate: Candidate,
    preview: Option<Listen>,
    action: Option<AnyElement>,
    disabled: bool,
    previews_off: bool,
}

/// The original recording as the source gave it, drawn like a candidate but with nothing to
/// play, so its artwork lines up with the candidate beside or under it.
#[derive(IntoElement)]
pub struct SongLine {
    id: ElementId,
    base: Div,
    song: Song,
}

impl CandidateLine {
    pub fn new(id: impl Into<ElementId>, candidate: Candidate) -> Self {
        Self {
            id: id.into(),
            base: div(),
            candidate,
            preview: None,
            action: None,
            disabled: false,
            previews_off: false,
        }
    }

    /// Shows the preview button, which calls `handler` with the candidate's track. `None` draws
    /// the line without one.
    pub fn preview(mut self, handler: Option<Listen>) -> Self {
        self.preview = handler;
        self
    }

    /// An element at the end of the line, always shown, such as a Use this button.
    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }

    /// Holds the preview button still while a choice is applied.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Turns the preview button off and says why, for while a listen together session drives
    /// playback and everything played here would be the room's.
    pub fn previews_off(mut self, off: bool) -> Self {
        self.previews_off = off;
        self
    }
}

impl SongLine {
    pub fn new(id: impl Into<ElementId>, song: Song) -> Self {
        Self {
            id: id.into(),
            base: div(),
            song,
        }
    }
}

impl Styled for CandidateLine {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl Styled for SongLine {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for CandidateLine {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            candidate,
            preview,
            action,
            disabled,
            previews_off,
        } = self;
        let overrides = std::mem::take(base.style());
        let spoken = candidate.song.spoken();
        let (glyph, tip, name) = match candidate.previewing {
            true => (
                "icons/stop-filled.svg",
                "import-review-stop-preview",
                t!("import-review-stop-preview-named", song = spoken.as_ref()),
            ),
            false => (
                "icons/play-filled.svg",
                "import-review-preview",
                t!("import-review-preview-named", song = spoken.as_ref()),
            ),
        };
        let button = preview.map(|preview| {
            let track = candidate.track.clone();
            Button::new(ElementId::NamedChild(
                Arc::new(id.clone()),
                "preview".into(),
            ))
            .ghost()
            .small()
            .reachable()
            .icon(glyph)
            .tooltip(tip)
            .name(name)
            .toggled(candidate.previewing)
            // the song the preview holds stands out from the rest
            .tint(match candidate.previewing {
                true => cx.theme().primary,
                false => cx.theme().muted_foreground,
            })
            .disabled(disabled || previews_off)
            .when(previews_off, |button| {
                button.reason(t!("import-review-preview-together"))
            })
            .on_click(move |_, window, cx| preview(&track, window, cx))
        });

        let mut line = base
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .children(button)
            .child(song_card(id, &candidate.song, cx).flex_1())
            .children(action.map(|action| div().flex_none().child(action)));
        line.style().refine(&overrides);
        line
    }
}

impl RenderOnce for SongLine {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { id, mut base, song } = self;
        let overrides = std::mem::take(base.style());
        let mut line = base
            .flex()
            .min_w_0()
            .child(song_card(id, &song, cx).flex_1());
        line.style().refine(&overrides);
        line
    }
}

/// The song as a still track row: its artwork, its title over its artists, and its length at the
/// end. Screen readers hear the title, then the artists and the length.
fn song_card(id: ElementId, song: &Song, cx: &App) -> Card {
    let theme = cx.theme();
    let about = [
        Some(song.artists.clone()).filter(|artists| !artists.trim().is_empty()),
        song.length.map(clock),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<SharedString>>()
    .join(", ");
    let length = song.length.map(|length| {
        div()
            .text_size(theme.text(Text::Small))
            .text_color(theme.muted_foreground)
            .font_features(tabular())
            .child(clock(length))
    });

    Card::new(id, song.title.clone())
        .flat()
        .hint()
        .min_w_0()
        .cover(song.artwork.clone())
        .when(song.explicit, Card::explicit)
        .when(!song.artists.trim().is_empty(), |card| {
            card.meta(song.artists.clone())
        })
        .when(!about.is_empty(), |card| card.aria_description(about))
        .when_some(length, Card::trailing)
}
