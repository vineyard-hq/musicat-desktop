//! One recording that was not added: the original as the source gave it beside the most likely
//! match, with Accept, Find another and Skip.

use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, FocusHandle, StyleRefinement, Window, div, relative};
use i18n::t;
use music::import::SourceKind;
use ui::{ActiveTheme as _, Button, Label, Room, Spinner, Text};

use super::candidate::{CandidateLine, SongLine};
use super::entry::{ReviewEntry, ReviewHandlers};
use super::find::FindAnother;
use super::reveal::KeepsInView as _;
use crate::chrome::Chrome;

/// How much of the row the original takes when the two sides stand side by side.
pub(super) const ORIGINAL: f32 = 0.4;
/// How strongly a row shows while a choice for it is being applied.
const BUSY: f32 = 0.6;

/// A review row. From `Room::Wide` up the original stands on the left and the match on the
/// right, and below that the match stands under the original. Find another opens under both.
#[derive(IntoElement)]
pub struct ReviewRow {
    base: Div,
    entry: ReviewEntry,
    handlers: ReviewHandlers,
    /// The row's place in the section and how many rows there are, from 0.
    place: (usize, usize),
    find_focus: Option<FocusHandle>,
    row_focus: Option<FocusHandle>,
    labelled: bool,
}

impl ReviewRow {
    pub fn new(entry: ReviewEntry) -> Self {
        Self {
            base: div(),
            entry,
            handlers: ReviewHandlers::default(),
            place: (0, 1),
            find_focus: None,
            row_focus: None,
            labelled: true,
        }
    }

    pub fn handlers(mut self, handlers: ReviewHandlers) -> Self {
        self.handlers = handlers;
        self
    }

    /// Where the row stands among `total` rows, from 0, which screen readers announce.
    pub fn place(mut self, place: usize, total: usize) -> Self {
        self.place = (place, total);
        self
    }

    /// The focus of the row's Find another, kept by the section so it can move the focus to it.
    /// Escape in the part Find another opens returns there.
    pub fn find_focus(mut self, focus: FocusHandle) -> Self {
        self.find_focus = Some(focus);
        self
    }

    /// The focus the whole row follows, which tells the section whether a control of the row
    /// holds the focus.
    pub fn row_focus(mut self, focus: FocusHandle) -> Self {
        self.row_focus = Some(focus);
        self
    }

    /// Whether the row names its two sides itself. A section that names them once over its rows
    /// turns this off.
    pub fn labelled(mut self, labelled: bool) -> Self {
        self.labelled = labelled;
        self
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
            place: (place, total),
            find_focus,
            row_focus,
            labelled,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let key = entry.id.get();
        let id = ElementId::from(("import-entry", key));
        let named = |child: &'static str| ElementId::NamedChild(Arc::new(id.clone()), child.into());
        let mut focus = |child: &'static str, given: Option<FocusHandle>, stop: bool| {
            given.unwrap_or_else(|| {
                window
                    .use_keyed_state(named(child), cx, |_, cx| match stop {
                        true => cx.focus_handle().tab_stop(true),
                        false => cx.focus_handle(),
                    })
                    .read(cx)
                    .clone()
            })
        };
        let find_focus = focus("find-focus", find_focus, true);
        let row_focus = focus("row-focus", row_focus, false);
        let pair_focus = focus("pair-focus", None, false);
        let wide = Chrome::room(window, cx).fits(Room::Wide);
        let open = window.use_keyed_state(named("open"), cx, |_, _| false);
        let opened = *open.read(cx);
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
                let opening = !*open.read(cx);
                open.update(cx, |open, cx| {
                    *open = opening;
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
            .when(wide, |this| this.justify_end())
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
        let found = match entry.proposal.clone() {
            Some(proposal) => div()
                .flex()
                .flex_col()
                .gap_1()
                .when(labelled, |side| {
                    side.child(
                        Label::new(t!("import-review-best"))
                            .eyebrow()
                            .px(theme.metrics.pad),
                    )
                })
                .child(
                    CandidateLine::new(("import-proposal", key), proposal)
                        .preview(handlers.preview.clone())
                        .disabled(busy),
                )
                .children(doubt)
                .into_any_element(),
            None => div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(theme.metrics.list_row)
                        .px(theme.metrics.pad)
                        .text_size(theme.text(Text::Label))
                        .text_color(theme.muted_foreground)
                        .child(Label::new(t!("import-review-none")).spoken(named("none"))),
                )
                .children(doubt)
                .into_any_element(),
        };
        let matched = div()
            .flex()
            .flex_col()
            .gap_2()
            .min_w_0()
            .child(found)
            .child(actions);

        let pair = match wide {
            true => div()
                .flex()
                .items_start()
                .gap(theme.metrics.inset)
                .child(original.w(relative(ORIGINAL)).flex_none())
                .child(matched.flex_1()),
            false => div()
                .flex()
                .flex_col()
                .gap(theme.metrics.pad)
                .child(original)
                .child(matched),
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
            FindAnother::new(named("find-another"), entry.clone())
                .handlers(handlers.clone())
                .on_close(move |window, cx| {
                    open.update(cx, |open, cx| {
                        *open = false;
                        cx.notify();
                    });
                    find_focus.focus(window, cx);
                })
        });

        let mut row = base
            .keeps_in_view(named("row-spot"), &row_focus, None, window, cx)
            .id(id.clone())
            .role(Role::ListItem)
            .aria_label(t!("import-review-entry", song = spoken.as_ref()))
            .aria_position_in_set(place + 1)
            .aria_size_of_set(total)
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
