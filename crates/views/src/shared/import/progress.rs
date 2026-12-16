//! The quiet line an importing playlist carries on its tile, its row and its page.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, SharedString, StyleRefinement, Window, div};
use i18n::t;
use music::ItemId;
use state::{ImportProgress, ImportSaid, Musicat};
use ui::{ActiveTheme as _, Announcement, ArrowRing, Button, Text};

/// The quiet line an importing playlist carries, "Importing · 120 of 250 songs added", with Stop import.
/// It draws nothing while no import fills `playlist`.
#[derive(IntoElement)]
pub(crate) struct ImportLine {
    base: Div,
    playlist: ItemId,
    given: Option<ImportProgress>,
    stop: bool,
    compact: bool,
    quiet: bool,
}

impl ImportLine {
    pub fn new(playlist: ItemId) -> Self {
        Self {
            base: div(),
            playlist,
            given: None,
            stop: false,
            compact: false,
            quiet: false,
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

    /// Lets screen readers read the line without announcing that the import is reading or
    /// adding songs, for a stand-in the playlist's own line soon replaces and announces. A
    /// stand-in still announces an import that waits, is paused or is stopping, since that may go
    /// on before the playlist's own line is drawn. Any line, quiet or not, announces a stage only
    /// when no other line has said it, through `state::ImportSaid`.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Adds the Stop import button, for the playlist's page.
    pub fn stoppable(mut self) -> Self {
        self.stop = true;
        self
    }

    /// What the line says to a screen reader for `playlist`, from `given` or else from the
    /// import, for a tile to carry in its own description. `None` while no import fills it.
    pub fn spoken(
        playlist: &ItemId,
        given: Option<ImportProgress>,
        cx: &App,
    ) -> Option<SharedString> {
        let imports = Musicat::global(cx).imports.read(cx);
        let progress = given.or_else(|| imports.progress(playlist))?;
        Some(Stage::of(progress, imports.queued(playlist)).text(false))
    }

    /// What a screen reader calls a row or tile of `playlist` named `name`: the name, followed
    /// by how far an import filling it has got while one does.
    pub fn named(
        name: &str,
        playlist: &ItemId,
        given: Option<ImportProgress>,
        cx: &App,
    ) -> SharedString {
        match Self::spoken(playlist, given, cx) {
            Some(spoken) => t!(
                "common-name-with-fact",
                title = name,
                fact = spoken.as_ref()
            ),
            None => SharedString::from(name.to_owned()),
        }
    }
}

impl Styled for ImportLine {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportLine {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            base,
            playlist,
            given,
            stop,
            compact,
            quiet,
        } = self;
        let imports = Musicat::global(cx).imports.clone();
        let Some(progress) = given.or_else(|| imports.read(cx).progress(&playlist)) else {
            return base.into_any_element();
        };
        let stage = Stage::of(progress, imports.read(cx).queued(&playlist));
        let announced = stage.announced();
        // A stand-in keeps quiet about an ordinary start, which the playlist's own line says.
        // Any other line announces a stage only when no line has said it yet, so drawing the
        // line anew, in the other library view or on the playlist's page, says nothing.
        let quiet = match quiet && stage.running() {
            true => true,
            false => {
                // which line this is, for as long as it stays drawn
                let line = window
                    .use_keyed_state("import-progress-line", cx, |_, _| ())
                    .entity_id();
                let said = ImportSaid::global(cx);
                !said.update(cx, |said, _| said.speaks(&playlist, &announced, line))
            }
        };
        let theme = cx.theme();
        let text = stage.text(compact);
        // a row or a page holds one line, so ids of its own are unique among its siblings
        base.id("import-progress")
            .role(Role::Status)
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
            // A screen reader announces the line as it appears and whenever where the import
            // stands changes. The counts are read out with it but not announced, so a song added
            // says nothing, and a line drawn anew for a stage already said reads it quietly.
            .child(
                Announcement::new("import-progress-said", announced)
                    .when(stage.counts(), |said| said.detail(stage.text(false)))
                    .when(quiet, Announcement::quiet)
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
                        // a stop already asked for is finishing the request it had out
                        .disabled(stage == Stage::Stopping)
                        .on_click(move |_, _, cx| {
                            imports.update(cx, |imports, cx| imports.stop(&playlist, cx))
                        }),
                )
            })
            .into_any_element()
    }
}

/// Where an import stands, as its line tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Stopped by the listener and finishing the one request it had out before it ends.
    Stopping,
    /// Waiting for another import to finish before it starts.
    Queued,
    /// Waiting for a connection or a retry of its own.
    Paused,
    /// The list is still being read, so there is no count to give yet.
    Reading,
    /// `added` songs of the list's `total` are in the playlist.
    Adding { added: u32, total: u32 },
}

impl Stage {
    /// Where an import that has got as far as `progress` stands, `queued` behind another one.
    fn of(progress: ImportProgress, queued: bool) -> Self {
        if progress.stopping {
            return Self::Stopping;
        }
        match (queued, progress.waiting, progress.total) {
            (true, _, _) => Self::Queued,
            (false, true, _) => Self::Paused,
            (false, false, 0) => Self::Reading,
            (false, false, total) => Self::Adding {
                added: progress.written,
                total,
            },
        }
    }

    /// What a screen reader announces as the line changes: where the import stands, with no
    /// counts, so a song added says nothing new and only a change of stage is heard.
    fn announced(self) -> SharedString {
        match self {
            Self::Adding { .. } => t!("playlist-importing-adding"),
            stage => stage.text(false),
        }
    }

    /// Whether the import is going on as it ordinarily does, reading the list or adding songs,
    /// rather than waiting, paused or stopping.
    fn running(self) -> bool {
        matches!(self, Self::Reading | Self::Adding { .. })
    }

    /// Whether the line gives numbers that `announced` leaves out.
    fn counts(self) -> bool {
        matches!(self, Self::Adding { .. })
    }

    /// What the line says, in the short form a tile has room for when `short` is set.
    fn text(self, short: bool) -> SharedString {
        match (self, short) {
            (Self::Stopping, false) => t!("playlist-importing-stopping"),
            (Self::Stopping, true) => t!("playlist-importing-stopping-short"),
            (Self::Queued, false) => t!("playlist-importing-queued"),
            (Self::Queued, true) => t!("playlist-importing-queued-short"),
            (Self::Paused, false) => t!("playlist-importing-paused"),
            (Self::Paused, true) => t!("playlist-importing-paused-short"),
            (Self::Reading, false) => t!("playlist-importing-reading"),
            (Self::Reading, true) => t!("playlist-importing-reading-short"),
            (Self::Adding { added, total }, false) => t!(
                "playlist-importing",
                count = added as usize,
                total = total as usize
            ),
            (Self::Adding { added, total }, true) => t!(
                "playlist-importing-short",
                count = added as usize,
                total = total as usize
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(written: u32, total: u32, waiting: bool) -> ImportProgress {
        ImportProgress {
            written,
            total,
            waiting,
            stopping: false,
        }
    }

    #[test]
    fn a_stopped_import_says_it_is_stopping_whatever_it_was_doing() {
        let stopping = |written, total, waiting| ImportProgress {
            stopping: true,
            ..progress(written, total, waiting)
        };
        assert_eq!(Stage::of(stopping(45, 150, false), false), Stage::Stopping);
        assert_eq!(Stage::of(stopping(0, 0, false), false), Stage::Stopping);
        assert_eq!(Stage::of(stopping(3, 120, true), false), Stage::Stopping);
    }

    #[test]
    fn an_import_behind_another_says_it_waits_for_it_rather_than_that_it_paused() {
        assert_eq!(Stage::of(progress(0, 0, true), true), Stage::Queued);
        assert_eq!(Stage::of(progress(0, 120, true), true), Stage::Queued);
        assert_eq!(Stage::of(progress(3, 120, true), false), Stage::Paused);
    }

    #[test]
    fn a_list_still_being_read_gives_no_numbers() {
        assert_eq!(Stage::of(progress(0, 0, false), false), Stage::Reading);
    }

    #[test]
    fn only_the_ordinary_start_is_left_to_the_playlists_own_line() {
        assert!(Stage::Reading.running());
        assert!(Stage::Adding { added: 3, total: 9 }.running());
        assert!(!Stage::Queued.running() && !Stage::Paused.running());
        assert!(!Stage::Stopping.running());
    }

    /// What a quiet stand-in announces as its import goes through `frames`, each the progress
    /// and queue place `Imports::arriving` gives: the stages it is not quiet about, each once
    /// as it changes to it.
    fn stand_in_announces(frames: &[(ImportProgress, bool)]) -> Vec<SharedString> {
        let mut said = Vec::new();
        let mut last = None;
        for &(progress, queued) in frames {
            let stage = Stage::of(progress, queued);
            let words = stage.announced();
            if !stage.running() && last.as_ref() != Some(&words) {
                said.push(words.clone());
            }
            last = Some(words);
        }
        said
    }

    #[test]
    fn a_stand_in_says_nothing_of_an_import_starting_at_once_and_once_that_one_waits() {
        // being saved with nothing under way, then taken on and run, then reading and adding
        let fresh = [
            (progress(0, 0, false), false),
            (progress(0, 0, false), false),
            (progress(0, 120, false), false),
            (progress(4, 120, false), false),
        ];
        assert!(stand_in_announces(&fresh).is_empty());
        // being saved behind a running import, then taken on behind it, then run
        let behind = [
            (progress(0, 0, true), true),
            (progress(0, 0, true), true),
            (progress(0, 0, false), false),
            (progress(2, 120, false), false),
        ];
        assert_eq!(
            stand_in_announces(&behind),
            [t!("playlist-importing-queued")]
        );
    }

    #[test]
    fn a_song_added_announces_nothing_new_while_a_change_of_stage_does() {
        let adding = |added| Stage::Adding { added, total: 150 };
        assert_eq!(adding(45).announced(), adding(46).announced());
        assert_ne!(adding(45).announced(), Stage::Paused.announced());
        assert_ne!(Stage::Reading.announced(), adding(0).announced());
        assert!(adding(45).counts() && !Stage::Reading.counts());
    }

    #[test]
    fn a_running_import_counts_songs_added_of_the_whole_list() {
        assert_eq!(
            Stage::of(progress(45, 150, false), false),
            Stage::Adding {
                added: 45,
                total: 150
            }
        );
    }
}
