//! What the New playlist dialog draws of a list to import: its card, the card's stand-in while
//! the list is looked up, and the notice that says why it cannot be imported.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::import::{ListKind, SourceKind};
use state::{Found, ImportFileFormat, ImportProblem};
use ui::{ActiveTheme as _, Artwork, Label, Notice, PinKind, Skeleton, Text};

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
        let line = match (&found.file, preview.expected) {
            (Some(file), count) => t!(
                "playlist-import-file-card",
                format = format_key(file.format),
                count = count.unwrap_or_default()
            ),
            (None, Some(count)) => t!(
                "playlist-import-card",
                list = list_key(preview.list),
                service = service.as_ref(),
                count = count
            ),
            (None, None) => t!(
                "playlist-import-card-uncounted",
                list = list_key(preview.list),
                service = service.as_ref()
            ),
        };
        let line = match &preview.owner {
            Some(owner) => t!(
                "playlist-import-card-owner",
                line = line.as_ref(),
                owner = owner.as_str()
            ),
            None => line,
        };
        let parts = (found.parts > 1).then(|| t!("playlist-import-parts", count = found.parts));
        let earlier = found.earlier.map(|_| t!("playlist-import-earlier"));
        let from = found
            .file
            .as_ref()
            .map(|file| t!("playlist-import-file-name", file = file.name.as_str()));
        // a file's rows that cannot come in are said plainly before anything is imported
        let left_out = found
            .file
            .as_ref()
            .filter(|file| file.left_out > 0)
            .map(|file| t!("playlist-import-left-out", count = file.left_out));
        let spoken = [
            Some(preview.name.clone().into()),
            Some(line.clone()),
            from.clone(),
            parts.clone(),
            left_out.clone(),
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
                    .child(note(line))
                    .when_some(from, |column, from| column.child(note(from))),
            );
        base.flex()
            .flex_col()
            .gap_2()
            .child(card)
            .when_some(left_out, |column, left_out| column.child(note(left_out)))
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
            ImportProblem::FileKind => (
                t!("playlist-import-file-kind"),
                t!("playlist-import-file-kind-hint"),
            ),
            ImportProblem::FileTooLarge => (
                t!("playlist-import-file-large"),
                t!("playlist-import-file-large-hint"),
            ),
            ImportProblem::FileUnreadable => (
                t!("playlist-import-file-unreadable"),
                t!("playlist-import-file-unreadable-hint"),
            ),
            ImportProblem::NoTitles => (
                t!("playlist-import-no-titles"),
                t!("playlist-import-no-titles-hint"),
            ),
            ImportProblem::LocalOnly => (
                t!("playlist-import-local-only"),
                t!("playlist-import-local-only-hint"),
            ),
        };
        Notice::new(title, message).spoken("import-trouble")
    }
}

/// The name of the service a list comes from.
fn service_name(kind: SourceKind) -> SharedString {
    t!("import-service", service = kind.key())
}

/// The Fluent selector value for the kind of file.
fn format_key(format: ImportFileFormat) -> &'static str {
    match format {
        ImportFileFormat::Exportify => "exportify",
        ImportFileFormat::Soundiiz => "soundiiz",
        ImportFileFormat::TuneMyMusic => "tunemymusic",
        ImportFileFormat::Takeout => "takeout",
        ImportFileFormat::AppleText => "apple",
        ImportFileFormat::M3u => "m3u",
        ImportFileFormat::Spreadsheet => "sheet",
    }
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
