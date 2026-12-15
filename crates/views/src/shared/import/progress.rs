//! The quiet line an importing playlist carries on its row and its page.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::ItemId;
use state::{ImportProgress, Musicat};
use ui::{ActiveTheme as _, ArrowRing, Button, Text};

/// The quiet line an importing playlist carries, "Importing · 120 of 250 songs added", with Stop import.
/// It draws nothing while no import fills `playlist`.
#[derive(IntoElement)]
pub(crate) struct ImportLine {
    base: Div,
    playlist: ItemId,
    given: Option<ImportProgress>,
    stop: bool,
    compact: bool,
}

impl ImportLine {
    pub fn new(playlist: ItemId) -> Self {
        Self {
            base: div(),
            playlist,
            given: None,
            stop: false,
            compact: false,
        }
    }

    /// Draws `progress` rather than asking the import for it, for a playlist arriving from an
    /// import that has not begun to fill it yet.
    pub fn at(mut self, progress: ImportProgress) -> Self {
        self.given = Some(progress);
        self
    }

    /// Leaves the turning ring out and says how far the import has got in its shortest words,
    /// "Importing · 45 of 150", so the line fits a tile's width. Screen readers still hear the
    /// long form.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Adds the Stop import button, for the playlist's page.
    pub fn stoppable(mut self) -> Self {
        self.stop = true;
        self
    }
}

impl Styled for ImportLine {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportLine {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            base,
            playlist,
            given,
            stop,
            compact,
        } = self;
        let imports = Musicat::global(cx).imports.clone();
        let Some(progress) = given.or_else(|| imports.read(cx).progress(&playlist)) else {
            return base.into_any_element();
        };
        let theme = cx.theme();
        let spoken = progress_text(progress, false);
        let text = progress_text(progress, compact);
        // a row or a page holds one line, so ids of its own are unique among its siblings
        base.id("import-progress")
            .role(Role::Status)
            .aria_label(spoken)
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .when(!compact, |line| {
                line.child(
                    div()
                        .flex_none()
                        .child(ArrowRing::new("import-ring", None).color(theme.muted_foreground)),
                )
            })
            // a narrow row cuts the line short with an ellipsis rather than wrapping it
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground)
                    .child(ui::ClippedText::new("import-progress-text", text)),
            )
            .when(stop, |line| {
                line.child(
                    // drawn like the page's other quiet buttons beside it, so it reads as one
                    Button::new("stop-import")
                        .outline()
                        .reachable()
                        .flex_none()
                        .label(t!("playlist-import-stop"))
                        .on_click(move |_, _, cx| {
                            imports.update(cx, |imports, cx| imports.stop(&playlist, cx))
                        }),
                )
            })
            .into_any_element()
    }
}

/// What the line says of how far the import has got, in the short form a tile has room for
/// when `short` is set.
fn progress_text(progress: ImportProgress, short: bool) -> SharedString {
    match (progress.waiting, progress.total, short) {
        (true, _, false) => t!("playlist-importing-paused"),
        (true, _, true) => t!("playlist-importing-paused-short"),
        (false, 0, false) => t!("playlist-importing-reading"),
        (false, 0, true) => t!("playlist-importing-reading-short"),
        (false, total, false) => t!(
            "playlist-importing",
            count = progress.written as usize,
            total = total as usize
        ),
        (false, total, true) => t!(
            "playlist-importing-short",
            count = progress.written as usize,
            total = total as usize
        ),
    }
}
