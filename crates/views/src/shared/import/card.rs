//! What the New playlist dialog draws of a list to import: its card, the card's stand-in while
//! the list is looked up, and the notice that says why it cannot be imported.

use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, FontWeight, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::import::{ListKind, SourceKind};
use state::{Found, ImportFileFormat, ImportProblem, Musicat};
use ui::{
    ActiveTheme as _, Artwork, Button, ClippedText, InfoCard, Label, Notice, PinKind, Skeleton,
    Spinner, Text,
};

use crate::shared::format::relative_stamp;

/// What clearing a chosen file calls.
type Clear = Rc<dyn Fn(&mut Window, &mut App)>;

/// The card of a list ready to import, framed as a quiet surface inside the dialog: its artwork,
/// its name on one line, where it comes from and how many songs it holds, with a note when it goes
/// into more than one playlist, leaves some of a file out, was imported before or may have its
/// songs looked up on other catalogs.
#[derive(IntoElement)]
pub(crate) struct ImportCard {
    base: Div,
    found: Found,
    clear: Option<Clear>,
    looks_up: bool,
}

impl ImportCard {
    pub fn new(found: Found) -> Self {
        Self {
            base: div(),
            found,
            clear: None,
            looks_up: false,
        }
    }

    /// Adds a quiet note under the card saying that song titles and artists may be looked up
    /// on Deezer and MusicBrainz, for a list whose songs are searched for.
    pub fn looks_up(mut self) -> Self {
        self.looks_up = true;
        self
    }

    /// Draws a button at the card's end that puts the chosen file away and calls `handler`, for
    /// a card that shows a file rather than a link.
    pub fn on_clear(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.clear = Some(Rc::new(handler));
        self
    }

    /// What a screen reader hears of the card as it appears: the list's name, its kind and
    /// count, and the file it comes from.
    pub fn said(&self) -> SharedString {
        Summary::of(&self.found).said
    }
}

/// The lines a found list's card draws under its name, and the whole of what is said of it.
struct Summary {
    line: SharedString,
    from: Option<SharedString>,
    said: SharedString,
}

impl Summary {
    fn of(found: &Found) -> Self {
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
        let from = found
            .file
            .as_ref()
            .map(|file| t!("playlist-import-file-name", file = file.name.as_str()));
        let said = [
            Some(preview.name.clone().into()),
            Some(line.clone()),
            from.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<SharedString>>()
        .join(", ")
        .into();
        Self { line, from, said }
    }
}

impl Styled for ImportCard {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut base,
            found,
            clear,
            looks_up,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let preview = &found.preview;
        let Summary {
            line,
            from,
            said: _,
        } = Summary::of(&found);
        let parts = (found.parts > 1).then(|| t!("playlist-import-parts", count = found.parts));
        // The note names the playlist Update would touch, as it is called now, with how many songs
        // the library shows in it and when that import ran, which together tell it from other
        // playlists of the same name.
        let songs = found
            .earlier_playlist()
            .and_then(|id| {
                let library = Musicat::global(cx).library.read(cx);
                library.playlist(&id).map(|playlist| playlist.track_count)
            })
            // zero also stands for a count the library does not know
            .filter(|count| *count > 0);
        // a list being imported now is said so in place of any earlier import, by the name its
        // playlist has in the library, or will have once the library lists it
        let running = found.running.as_ref().map(|playlist| {
            let musicat = Musicat::global(cx);
            let listed = musicat
                .library
                .read(cx)
                .playlist(playlist)
                .map(|listed| listed.name.clone());
            let named = listed.clone().or_else(|| {
                musicat
                    .imports
                    .read(cx)
                    .arriving(cx)
                    .into_iter()
                    .find(|arriving| arriving.playlist == *playlist)
                    .map(|arriving| arriving.name)
            });
            match (named, listed.is_some()) {
                (Some(name), true) => t!("playlist-import-running-named", name = name.as_str()),
                (Some(name), false) => {
                    t!("playlist-import-running-arriving", name = name.as_str())
                }
                (None, _) => t!("playlist-import-running"),
            }
        });
        let earlier = found.earlier.filter(|_| running.is_none()).map(|at| {
            let when = relative_stamp(Some(at));
            match (&found.earlier_name, songs) {
                (Some(name), Some(count)) => t!(
                    "playlist-import-earlier-counted",
                    name = name.as_str(),
                    count = count as usize,
                    when = when.as_ref()
                ),
                (Some(name), None) => t!(
                    "playlist-import-earlier-named",
                    name = name.as_str(),
                    when = when.as_ref()
                ),
                (None, _) => t!("playlist-import-earlier", when = when.as_ref()),
            }
        });
        // what of a file cannot come in as it stands is said plainly before anything is
        // imported, each kind on its own line and only when there is some
        let file_notes: Vec<(&'static str, &'static str, SharedString)> = found
            .file
            .as_ref()
            .map(|file| {
                let count = |count: u32| (count > 0).then_some(count as usize);
                [
                    count(file.unreadable).map(|count| {
                        (
                            "import-unreadable",
                            "icons/triangle-alert.svg",
                            t!("playlist-import-unreadable", count = count),
                        )
                    }),
                    count(file.local).map(|count| {
                        (
                            "import-local",
                            "icons/triangle-alert.svg",
                            t!("playlist-import-local", count = count),
                        )
                    }),
                    count(file.repeats).map(|count| {
                        (
                            "import-repeats",
                            "icons/info.svg",
                            t!("playlist-import-repeats", count = count),
                        )
                    }),
                ]
                .into_iter()
                .flatten()
                .collect()
            })
            .unwrap_or_default();
        let small = theme.text(Text::Small);
        let detail = |text: SharedString| {
            div()
                .min_w_0()
                .truncate()
                .text_size(small)
                .text_color(theme.muted_foreground)
                .child(text)
        };
        // each note is read on its own, after the card it belongs to
        let note = |id: &'static str, icon: &'static str, text: SharedString| {
            Label::new(text)
                .icon(icon)
                .text_size(small)
                .text_color(theme.muted_foreground)
                .spoken(id)
        };
        let artwork = match found.file.is_some() {
            true => "icons/file-music.svg",
            false => PinKind::Playlist.icon(),
        };

        // The dialog announces what the card says, so the group holding it and the Clear button
        // carries a short name of its own that does not repeat it.
        let card = div()
            .id("import-preview")
            .role(Role::Group)
            .aria_label(t!("playlist-import-preview-name"))
            .flex()
            .items_center()
            .gap(theme.metrics.pad)
            .min_w_0()
            .child(
                Artwork::new(preview.artwork.clone())
                    .size(theme.metrics.list_row)
                    .corner_radius(theme.radius)
                    .fallback(artwork)
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text(Text::Body))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(ClippedText::new(
                                "import-preview-name",
                                preview.name.clone(),
                            )),
                    )
                    .child(detail(line))
                    .when_some(from, |column, from| column.child(detail(from))),
            )
            .when_some(clear, |row, clear| {
                row.child(
                    Button::new("import-clear-file")
                        .ghost()
                        .small()
                        .reachable()
                        .icon("icons/x.svg")
                        .tooltip("playlist-import-clear-file")
                        .flex_none()
                        .on_click(move |_, window, cx| clear(window, cx)),
                )
            });
        let mut framed = InfoCard::new(SharedString::default())
            .untitled()
            .p(theme.metrics.pad * 1.5)
            .gap_2()
            .child(card)
            .children(
                file_notes
                    .into_iter()
                    .map(|(id, icon, text)| note(id, icon, text)),
            )
            .when_some(parts, |column, parts| {
                column.child(note("import-parts", "icons/info.svg", parts))
            })
            .when_some(running, |column, running| {
                column.child(note("import-running", "icons/info.svg", running))
            })
            .when_some(earlier, |column, earlier| {
                column.child(note("import-earlier", "icons/info.svg", earlier))
            })
            .when(looks_up, |column| {
                column.child(note(
                    "import-lookup",
                    "icons/info.svg",
                    t!("playlist-import-lookup-note"),
                ))
            });
        framed.style().refine(&overrides);
        base.child(framed)
    }
}

/// The card's stand-in while the list is looked up: the same frame with grey blocks where the
/// artwork and the words will be, and the words "Reading the list…" beside a spinner.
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

impl ImportCardLoading {
    /// What a screen reader hears while the list is read.
    pub fn said() -> SharedString {
        t!("playlist-import-reading")
    }
}

impl RenderOnce for ImportCardLoading {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = *cx.theme();
        let line = theme.text(Text::Small);
        let reading = Self::said();
        self.base.child(
            InfoCard::new(SharedString::default())
                .untitled()
                .p(theme.metrics.pad * 1.5)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.pad)
                        .child(
                            Skeleton::new()
                                .size(theme.metrics.list_row)
                                .rounded(theme.radius)
                                .flex_none(),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .child(Skeleton::new().h(line).w_2_3().rounded(theme.radius))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Spinner::new("import-reading-spinner"))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(line)
                                                .text_color(theme.muted_foreground)
                                                .child(reading),
                                        ),
                                ),
                        ),
                ),
        )
    }
}

/// Why the pasted link cannot be imported, and what to do instead.
#[derive(IntoElement)]
pub(crate) struct ImportTrouble {
    problem: ImportProblem,
    clear: Option<Clear>,
}

impl ImportTrouble {
    pub fn new(problem: ImportProblem) -> Self {
        Self {
            problem,
            clear: None,
        }
    }

    /// Draws a button at the notice's end that puts the file that could not be read away and
    /// calls `handler`, for a notice about a chosen file rather than a link.
    pub fn on_clear(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.clear = Some(Rc::new(handler));
        self
    }

    /// What a screen reader hears as the notice appears: what went wrong, then what to do.
    pub fn said(&self) -> SharedString {
        let (title, hint) = problem_text(self.problem);
        t!(
            "playlist-import-problem-said",
            title = title.as_ref(),
            hint = hint.as_ref()
        )
    }
}

/// The title and the hint of the notice for `problem`.
fn problem_text(problem: ImportProblem) -> (SharedString, SharedString) {
    match problem {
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
        ImportProblem::LinkDead => (t!("playlist-import-dead"), t!("playlist-import-dead-hint")),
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
        ImportProblem::Busy => (t!("playlist-import-busy"), t!("playlist-import-busy-hint")),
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
    }
}

impl RenderOnce for ImportTrouble {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (title, message) = problem_text(self.problem);
        // drawn only: the dialog announces it, title and hint together
        let notice = Notice::new(title, message);
        let Some(clear) = self.clear else {
            return notice.into_any_element();
        };
        div()
            .flex()
            .items_start()
            .gap_2()
            .child(notice.flex_1())
            .child(
                Button::new("import-clear-file")
                    .ghost()
                    .small()
                    .reachable()
                    .icon("icons/x.svg")
                    .tooltip("playlist-import-clear-file")
                    .flex_none()
                    .on_click(move |_, window, cx| clear(window, cx)),
            )
            .into_any_element()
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
