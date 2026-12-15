//! What the app draws of a playlist import: the card for a pasted link in the New playlist
//! dialog, the notice that says why a link cannot be imported, and the quiet line an importing
//! playlist carries on its row and its page.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::ItemId;
use music::import::{ListKind, SourceKind};
use state::{Found, ImportProblem, ImportProgress, Musicat};
use ui::{ActiveTheme as _, ArrowRing, Artwork, Button, Label, Notice, PinKind, Skeleton, Text};

/// The card of a list ready to import: its artwork, its name, where it comes from and how many
/// songs it holds, with a line when it goes into more than one playlist or was imported before.
#[derive(IntoElement)]
pub(crate) struct ImportCard {
    base: Div,
    found: Found,
}

impl ImportCard {
    pub fn new(found: Found) -> Self {
        Self { base: div(), found }
    }
}

impl Styled for ImportCard {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { base, found } = self;
        let theme = cx.theme();
        let preview = &found.preview;
        let service = service_name(preview.kind);
        let line = match preview.expected {
            Some(count) => t!(
                "playlist-import-card",
                list = list_key(preview.list),
                service = service.as_ref(),
                count = count
            ),
            None => t!(
                "playlist-import-card-uncounted",
                list = list_key(preview.list),
                service = service.as_ref()
            ),
        };
        let line = match &preview.owner {
            Some(owner) => SharedString::from(format!("{line} · {owner}")),
            None => line,
        };
        let parts = (found.parts > 1).then(|| t!("playlist-import-parts", count = found.parts));
        let earlier = found.earlier.map(|_| t!("playlist-import-earlier"));
        let spoken = [
            Some(preview.name.clone().into()),
            Some(line.clone()),
            parts.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<SharedString>>()
        .join(", ");
        let note = |text: SharedString| {
            Label::new(text)
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
        };

        let card = div()
            .id("import-preview")
            .role(Role::Group)
            .aria_label(SharedString::from(spoken))
            .flex()
            .items_center()
            .gap(theme.metrics.pad)
            .child(
                Artwork::new(preview.artwork.clone())
                    .size(theme.metrics.cover)
                    .corner_radius(theme.radius)
                    .fallback(PinKind::Playlist.icon())
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(Label::new(preview.name.clone()).title())
                    .child(note(line)),
            );
        base.flex()
            .flex_col()
            .gap_2()
            .child(card)
            .when_some(parts, |column, parts| column.child(note(parts)))
            .when_some(earlier, |column, earlier| column.child(note(earlier)))
    }
}

/// The card's stand-in while the list is looked up.
#[derive(IntoElement)]
pub(crate) struct ImportCardLoading {
    base: Div,
}

impl ImportCardLoading {
    pub fn new() -> Self {
        Self { base: div() }
    }
}

impl Styled for ImportCardLoading {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportCardLoading {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let line = theme.text(Text::Small);
        self.base
            .id("import-reading")
            .role(Role::Status)
            .aria_label(t!("playlist-import-reading"))
            .flex()
            .items_center()
            .gap(theme.metrics.pad)
            .child(
                Skeleton::new()
                    .size(theme.metrics.cover)
                    .rounded(theme.radius)
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .gap_2()
                    .child(Skeleton::new().h(line).w_2_3().rounded(theme.radius))
                    .child(Skeleton::new().h(line).w_1_3().rounded(theme.radius)),
            )
    }
}

/// Why the pasted link cannot be imported, and what to do instead.
#[derive(IntoElement)]
pub(crate) struct ImportTrouble {
    problem: ImportProblem,
}

impl ImportTrouble {
    pub fn new(problem: ImportProblem) -> Self {
        Self { problem }
    }
}

impl RenderOnce for ImportTrouble {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (title, message) = match self.problem {
            ImportProblem::Unrecognised => (
                t!("playlist-import-unrecognised"),
                t!("playlist-import-unrecognised-hint"),
            ),
            ImportProblem::Mix => (t!("playlist-import-mix"), t!("playlist-import-mix-hint")),
            ImportProblem::Elsewhere(kind) => {
                let service = service_name(kind);
                (
                    t!("playlist-import-elsewhere", service = service.as_ref()),
                    t!("playlist-import-elsewhere-hint", service = service.as_ref()),
                )
            }
            ImportProblem::Unavailable => (
                t!("playlist-import-unavailable"),
                t!("playlist-import-unavailable-hint"),
            ),
            ImportProblem::LinkDead => {
                (t!("playlist-import-dead"), t!("playlist-import-dead-hint"))
            }
            ImportProblem::Changed => (
                t!("playlist-import-changed"),
                t!("playlist-import-changed-hint"),
            ),
            ImportProblem::Empty => (
                t!("playlist-import-empty"),
                t!("playlist-import-empty-hint"),
            ),
            ImportProblem::Offline => (
                t!("playlist-import-offline"),
                t!("playlist-import-offline-hint"),
            ),
        };
        Notice::new(title, message).spoken("import-trouble")
    }
}

/// The quiet line an importing playlist carries, "Importing · 120 of 250", with Stop import.
/// It draws nothing while no import fills `playlist`.
#[derive(IntoElement)]
pub(crate) struct ImportLine {
    base: Div,
    playlist: ItemId,
    stop: bool,
}

impl ImportLine {
    pub fn new(playlist: ItemId) -> Self {
        Self {
            base: div(),
            playlist,
            stop: false,
        }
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
            stop,
        } = self;
        let imports = Musicat::global(cx).imports.clone();
        let Some(progress) = imports.read(cx).progress(&playlist) else {
            return base.into_any_element();
        };
        let theme = cx.theme();
        let text = progress_text(progress);
        // a row or a page holds one line, so ids of its own are unique among its siblings
        base.id("import-progress")
            .role(Role::Status)
            .aria_label(text.clone())
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(ArrowRing::new("import-ring", None).color(theme.muted_foreground))
            .child(
                Label::new(text)
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground),
            )
            .when(stop, |line| {
                line.child(
                    Button::new("stop-import")
                        .ghost()
                        .small()
                        .label(t!("playlist-import-stop"))
                        .on_click(move |_, _, cx| {
                            imports.update(cx, |imports, cx| imports.stop(&playlist, cx))
                        }),
                )
            })
            .into_any_element()
    }
}

/// What the line says of how far the import has got.
fn progress_text(progress: ImportProgress) -> SharedString {
    match (progress.waiting, progress.total) {
        (true, _) => t!("playlist-importing-paused"),
        (false, 0) => t!("playlist-importing-reading"),
        (false, total) => t!(
            "playlist-importing",
            count = progress.written as usize,
            total = total as usize
        ),
    }
}

/// The name of the service a list comes from.
fn service_name(kind: SourceKind) -> SharedString {
    t!("import-service", service = kind.key())
}

/// The Fluent selector value for the kind of list.
fn list_key(list: ListKind) -> &'static str {
    match list {
        ListKind::Playlist => "playlist",
        ListKind::Album => "album",
        ListKind::Track => "track",
        ListKind::Likes => "likes",
    }
}
