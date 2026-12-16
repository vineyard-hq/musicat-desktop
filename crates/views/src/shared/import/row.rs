//! One recording that was not added: the original as the source gave it beside the most likely
//! match, with Accept, Find another and Skip.

use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, FocusHandle, StyleRefinement, Window, div, relative};
use i18n::t;
use music::import::SourceKind;
use ui::InSet as _;
use ui::{Activate, ActiveTheme as _, Button, Label, Room, Spinner, Text};

use super::candidate::{CandidateLine, SongLine};
use super::entry::{ReviewEntry, ReviewHandlers};
use super::find::FindAnother;
use super::reveal::KeepsInView as _;
use crate::chrome::Chrome;

/// How much of the row the original takes when the two sides stand side by side.
pub(super) const ORIGINAL: f32 = 0.4;
/// How strongly a row shows while a choice for it is being applied.
const BUSY: f32 = 0.6;

/// A review row. From `Room::Wide` up the original, the match and the controls share one line,
/// from `Room::Roomy` the two sides stand as columns over the controls, and below that
/// everything stands in one column. Find another opens under all of it.
#[derive(IntoElement)]
pub struct ReviewRow {
    base: Div,
    entry: ReviewEntry,
    handlers: ReviewHandlers,
    /// The row's place in the section, from 0. The section's list carries the count.
    place: usize,
    focuses: Option<RowFocus>,
    labelled: bool,
}

/// The focus of a row and of its Accept, Find another and Skip, which the section keeps so it can
/// tell whether the row holds the focus and hand the focus on to the row taking its place.
#[derive(Clone)]
pub struct RowFocus {
    /// The focus the whole row follows, which Up and Down move onto.
    pub row: FocusHandle,
    pub accept: FocusHandle,
    /// Escape in the part Find another opens returns here.
    pub find: FocusHandle,
    pub skip: FocusHandle,
}

/// How a row lays out its two sides and its controls for the room the page has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// From `Room::Wide` up: the original, the match and the controls on one line.
    Line,
    /// From `Room::Roomy`: the two sides as columns, the controls under them.
    Columns,
    /// Below that: the original, the match and the controls one under the other.
    Stacked,
}

impl Layout {
    fn of(room: Room) -> Self {
        match room {
            room if room.fits(Room::Wide) => Self::Line,
            room if room.fits(Room::Roomy) => Self::Columns,
            _ => Self::Stacked,
        }
    }
}

/// Whether a row's Find another is open, and how many times it has been opened.
#[derive(Clone, Copy, Default)]
struct Opening {
    open: bool,
    times: u64,
}

impl ReviewRow {
    pub fn new(entry: ReviewEntry) -> Self {
        Self {
            base: div(),
            entry,
            handlers: ReviewHandlers::default(),
            place: 0,
            focuses: None,
            labelled: true,
        }
    }

    pub fn handlers(mut self, handlers: ReviewHandlers) -> Self {
        self.handlers = handlers;
        self
    }

    /// Where the row stands among the section's rows, from 0, which screen readers announce.
    pub fn place(mut self, place: usize) -> Self {
        self.place = place;
        self
    }

    /// The focus of the row and its controls, kept by the section so it can move the focus
    /// between rows. A row given none keeps its own.
    pub fn focuses(mut self, focuses: RowFocus) -> Self {
        self.focuses = Some(focuses);
        self
    }

    /// Whether the row names its two sides itself. A section that names them once over its rows
    /// turns this off.
    pub fn labelled(mut self, labelled: bool) -> Self {
        self.labelled = labelled;
        self
    }
}

impl RowFocus {
    /// The row's controls in order, Accept, Find another and Skip, each with whether it can be
    /// pressed now. A row whose choice is being applied has none to press.
    pub(super) fn controls(
        &self,
        entry: &ReviewEntry,
        handlers: &ReviewHandlers,
    ) -> [(FocusHandle, bool); 3] {
        let free = !entry.busy;
        [
            (
                self.accept.clone(),
                free && entry.proposal.is_some() && handlers.accept.is_some(),
            ),
            (self.find.clone(), free),
            (self.skip.clone(), free && handlers.skip.is_some()),
        ]
    }

    /// Whether one of the row's controls holds the focus, even one no longer drawn.
    pub(super) fn holds_control(&self, window: &Window) -> bool {
        [&self.accept, &self.find, &self.skip]
            .iter()
            .any(|control| control.is_focused(window))
    }
}

impl Styled for ReviewRow {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ReviewRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut base,
            entry,
            handlers,
            place,
            focuses,
            labelled,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let key = entry.id.get();
        let id = ElementId::from(("import-entry", key));
        let named = |child: &'static str| ElementId::NamedChild(Arc::new(id.clone()), child.into());
        let mut focus = |child: &'static str, stop: bool| {
            window
                .use_keyed_state(named(child), cx, |_, cx| match stop {
                    true => cx.focus_handle().tab_stop(true),
                    false => cx.focus_handle(),
                })
                .read(cx)
                .clone()
        };
        let focuses = match focuses {
            Some(focuses) => focuses,
            None => RowFocus {
                row: focus("row-focus", false),
                accept: focus("accept-focus", true),
                find: focus("find-focus", true),
                skip: focus("skip-focus", true),
            },
        };
        let pair_focus = focus("pair-focus", false);
        // the row's controls in order, each with whether it can be pressed now
        let controls = focuses.controls(&entry, &handlers);
        let RowFocus {
            row: row_focus,
            accept: accept_focus,
            find: find_focus,
            skip: skip_focus,
        } = focuses;
        let layout = Layout::of(Chrome::room(window, cx));
        // whether Find another is open, and how many times it has opened, which names each
        // opening afresh so it starts again from the matcher's songs and the first words
        let open = window.use_keyed_state(named("open"), cx, |_, _| Opening::default());
        let Opening {
            open: opened,
            times,
        } = *open.read(cx);
        let spoken = entry.original.spoken();
        let busy = entry.busy;
        let proposed = entry.proposal.is_some();

        let original = div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .when(labelled, |side| {
                side.child(
                    Label::new(from(entry.source))
                        .eyebrow()
                        .px(theme.metrics.pad),
                )
            })
            .child(SongLine::new(
                ("import-original", key),
                entry.original.clone(),
            ));

        let toggle = {
            let open = open.clone();
            let find_another = handlers.find_another.clone();
            let entry = entry.id;
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let opening = !open.read(cx).open;
                open.update(cx, |open, cx| {
                    open.open = opening;
                    if opening {
                        open.times += 1;
                    }
                    cx.notify();
                });
                if opening && let Some(find_another) = &find_another {
                    find_another(entry, window, cx);
                }
            }
        };
        let accept = entry.proposal.as_ref().map(|proposal| {
            let accept = handlers.accept.clone();
            let track = proposal.track.clone();
            let name = proposal.song.spoken();
            let entry = entry.id;
            Button::new(named("accept"))
                .primary()
                .small()
                .reachable()
                .label(t!("import-review-accept"))
                .name(t!("import-review-accept-named", song = name.as_ref()))
                .focus(&accept_focus)
                .disabled(busy || accept.is_none())
                .on_click(move |_, window, cx| {
                    if let Some(accept) = &accept {
                        accept(entry, &track, window, cx);
                    }
                })
        });
        // with a match proposed, looking further is the quiet way on; with none, it is the way
        let (find_label, find_name) = match proposed {
            true => (
                t!("import-review-find"),
                t!("import-review-find-named", song = spoken.as_ref()),
            ),
            false => (
                t!("import-review-find-none"),
                t!("import-review-find-none-named", song = spoken.as_ref()),
            ),
        };
        let find = Button::new(named("find"))
            .map(|button| match proposed {
                true => button.ghost(),
                false => button.outline(),
            })
            .small()
            .reachable()
            .label(find_label)
            .name(find_name)
            .trailing(match opened {
                true => "icons/chevron-up.svg",
                false => "icons/chevron-down.svg",
            })
            .selected(opened)
            .focus(&find_focus)
            .expanded(opened)
            .disabled(busy)
            .on_click(toggle);
        let skip = {
            let skip = handlers.skip.clone();
            let entry = entry.id;
            Button::new(named("skip"))
                .ghost()
                .small()
                .reachable()
                .label(t!("import-review-skip"))
                .name(t!("import-review-skip-named", song = spoken.as_ref()))
                .focus(&skip_focus)
                .disabled(busy || skip.is_none())
                .on_click(move |_, window, cx| {
                    if let Some(skip) = &skip {
                        skip(entry, window, cx);
                    }
                })
        };
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.pad)
            .px(theme.metrics.pad)
            .when(busy, |this| this.child(Spinner::new(named("busy"))))
            .children(accept)
            .child(find)
            .child(skip);

        // the reason shows for a proposal and for a song with none, such as one gone from the
        // service, and screen readers hear it after the song
        let doubt = entry.doubt.map(|doubt| {
            Label::new(doubt.words())
                .icon("icons/info.svg")
                .px(theme.metrics.pad)
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .spoken(named("doubt"))
        });
        // a row that names its sides names this one too when nothing was found, so the original
        // always stands beside a "Suggested match"
        let found = div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .when(labelled, |side| {
                side.child(
                    Label::new(t!("import-review-best"))
                        .eyebrow()
                        .px(theme.metrics.pad),
                )
            })
            .child(match entry.proposal.clone() {
                Some(proposal) => CandidateLine::new(("import-proposal", key), proposal)
                    .preview(handlers.preview.clone())
                    .previews_off(handlers.previews_off)
                    .disabled(busy)
                    .into_any_element(),
                None => div()
                    .flex()
                    .items_center()
                    .h(theme.metrics.list_row)
                    .px(theme.metrics.pad)
                    .text_size(theme.text(Text::Label))
                    .text_color(theme.muted_foreground)
                    .child(Label::new(t!("import-review-none")).spoken(named("none")))
                    .into_any_element(),
            })
            .children(doubt);

        let pair = match layout {
            // one line: the original, the match and its reason, then the controls, centred on
            // the songs' line
            Layout::Line => div()
                .flex()
                .items_start()
                .gap(theme.metrics.inset)
                .child(original.w(relative(ORIGINAL)).flex_none())
                .child(found.flex_1())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .h(theme.metrics.list_row)
                        .child(actions),
                ),
            // the two sides as equal columns, each under its own name, with the controls below
            Layout::Columns => div()
                .flex()
                .flex_col()
                .gap(theme.metrics.pad)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(theme.metrics.inset)
                        .child(original.flex_1())
                        .child(found.flex_1()),
                )
                .child(actions),
            Layout::Stacked => div()
                .flex()
                .flex_col()
                .gap(theme.metrics.pad)
                .child(original)
                .child(found)
                .child(actions),
        }
        .when(busy, |pair| pair.opacity(BUSY))
        .keeps_in_view(
            named("pair-spot"),
            &pair_focus,
            handlers.reveal.as_ref(),
            window,
            cx,
        );

        let finder = opened.then(|| {
            let open = open.clone();
            let part =
                ElementId::NamedChild(Arc::new(named("find-another")), times.to_string().into());
            FindAnother::new(part, entry.clone())
                .handlers(handlers.clone())
                .on_close(move |window, cx| {
                    open.update(cx, |open, cx| {
                        open.open = false;
                        cx.notify();
                    });
                    find_focus.focus(window, cx);
                })
        });

        let mut row = base
            // Up and Down move the focus onto the row itself, which then scrolls into view
            .keeps_self_in_view(
                named("row-spot"),
                &row_focus,
                handlers.reveal.as_ref(),
                window,
                cx,
            )
            .id(id.clone())
            .role(Role::ListItem)
            .aria_label(t!("import-review-entry", song = spoken.as_ref()))
            .set_index(place)
            .key_context(input::REVIEW_ROW_CONTEXT)
            // Enter on the row itself steps into its first control that can be pressed, and
            // leaves the focus on the row while none can
            .on_action({
                let row_focus = row_focus.clone();
                move |_: &Activate, window, cx| {
                    if !row_focus.is_focused(window) {
                        cx.propagate();
                        return;
                    }
                    if let Some(control) = first_enabled(&controls) {
                        window.focus(control, cx);
                    }
                }
            })
            .flex()
            .flex_col()
            .gap(theme.metrics.pad)
            .py(theme.metrics.pad)
            .child(pair)
            .children(finder);
        row.style().refine(&overrides);
        row
    }
}

/// Where the original came from, as the line over it says it.
pub(super) fn from(source: SourceKind) -> gpui::SharedString {
    let source = match source {
        SourceKind::YouTubeMusic => "youtube-music",
        SourceKind::YouTube => "youtube",
        SourceKind::SoundCloud => "soundcloud",
        SourceKind::Spotify => "spotify",
        SourceKind::AppleMusic => "apple-music",
        SourceKind::Deezer => "deezer",
        SourceKind::Tidal => "tidal",
        SourceKind::Csv | SourceKind::M3u => "file",
    };
    t!("import-review-from", source = source)
}

/// The first of a row's `controls` that can be pressed now, each given with whether it can.
pub(super) fn first_enabled<T>(controls: &[(T, bool)]) -> Option<&T> {
    controls
        .iter()
        .find(|(_, enabled)| *enabled)
        .map(|(focus, _)| focus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_on_a_row_steps_into_its_first_control_that_can_be_pressed() {
        // Accept, Find another and Skip, with nothing proposed to accept
        assert_eq!(
            first_enabled(&[("accept", false), ("find", true), ("skip", true)]),
            Some(&"find")
        );
        // a busy row has nothing to press, so the focus stays on the row
        assert_eq!(
            first_enabled(&[("accept", false), ("find", false), ("skip", false)]),
            None
        );
    }
}
