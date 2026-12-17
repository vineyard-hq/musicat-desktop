//! The Not added yet section at the foot of an imported playlist's page.

use std::rc::Rc;
use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, FocusHandle, FontWeight, StyleRefinement, Window, div, relative};
use i18n::t;
use ui::{
    ActiveTheme as _, Button, InSet as _, Label, Room, SelectNext, SelectPrevious, Separator, Text,
};

use super::entry::{EntryId, ReviewEntry, ReviewHandlers};
use super::reveal::KeepsInView as _;
use super::row::{ORIGINAL, ReviewRow, RowFocus, first_enabled, from};
use super::stopped::{NoticePress, StoppedNotice};
use crate::chrome::Chrome;

/// The recordings of an import that were not added, under a heading with their count and one
/// quiet line saying why, each as a [`ReviewRow`] with a rule between them, one plain line
/// counting the songs no longer available that cannot be looked for and one counting the songs
/// the list repeats, which went in once. A notice that the import was stopped, when it was, goes
/// under the heading. With no rows the heading reads as a note about the import rather than a
/// list to work through, and with nothing to say it draws nothing at all. Tab and Shift-Tab walk its controls in reading order,
/// as one stretch of the page's own order, and go on past its last control or before its first
/// to the page's stops after and before it, so the keyboard is never held inside it. Once the
/// row holding the focus leaves with no row to take its place, the focus goes to the `exit` the
/// page gives, such as its song list. From `Room::Wide` up the two sides are named once, over the rows. With a retry handler
/// the heading offers Try again for the whole section.
#[derive(IntoElement)]
pub struct ImportReview {
    id: ElementId,
    base: Div,
    entries: Rc<Vec<ReviewEntry>>,
    unavailable: usize,
    repeats: usize,
    handlers: ReviewHandlers,
    retrying: bool,
    choosing: bool,
    exit: Option<FocusHandle>,
    stopped: Option<StoppedNotice>,
}

/// The row that held the focus last frame and where it stood, so the focus can move on to the
/// row that takes its place once it is accepted or skipped.
#[derive(Clone, Copy, Default)]
struct Held(Option<(EntryId, usize)>);

/// Where the focus goes once the row holding it left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heir {
    /// The control, by its place in its row, of the row that took the place of the one that left.
    Control { row: usize, control: usize },
    /// That row itself, while none of its controls can be pressed.
    Row(usize),
    /// Out of the section, with no row left.
    Exit,
}

/// What takes the keyboard from the stopped import's notice as one of its buttons is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterNotice {
    /// The heading's Try again.
    Retry,
    /// A control, by its place in its row, of a row of the section.
    Control { row: usize, control: usize },
    /// A row itself, while none of its controls can be pressed.
    Row(usize),
    /// The page's exit, its song list.
    Exit,
}

impl ImportReview {
    pub fn new(id: impl Into<ElementId>, entries: Rc<Vec<ReviewEntry>>) -> Self {
        Self {
            id: id.into(),
            base: div(),
            entries,
            unavailable: 0,
            repeats: 0,
            handlers: ReviewHandlers::default(),
            retrying: false,
            choosing: false,
            exit: None,
            stopped: None,
        }
    }

    /// The notice that the import was stopped, under the heading, with its buttons in the
    /// section's Tab order. With it the section is drawn even with nothing else to say.
    pub fn stopped(mut self, notice: StoppedNotice) -> Self {
        self.stopped = Some(notice);
        self
    }

    pub fn handlers(mut self, handlers: ReviewHandlers) -> Self {
        self.handlers = handlers;
        self
    }

    /// How many songs are no longer available and named in no way a search could use, which
    /// the section counts in one line rather than a row each.
    pub fn unavailable(mut self, count: usize) -> Self {
        self.unavailable = count;
        self
    }

    /// How many songs the list names more than once, which went into the playlist once and the
    /// section says in one quiet line, so a playlist shorter than its list is never unexplained.
    pub fn repeats(mut self, count: usize) -> Self {
        self.repeats = count;
        self
    }

    /// Holds Try again still while the songs are being looked for again.
    pub fn retrying(mut self, retrying: bool) -> Self {
        self.retrying = retrying;
        self
    }

    /// Holds Try again still while a choice for one of the songs is being applied, which a new
    /// look would otherwise undo.
    pub fn choosing(mut self, choosing: bool) -> Self {
        self.choosing = choosing;
        self
    }

    /// Where the focus goes once the row holding it leaves with no row left to take its place,
    /// and from the stopped import's notice once it has nothing left to offer.
    pub fn exit(mut self, exit: FocusHandle) -> Self {
        self.exit = Some(exit);
        self
    }
}

impl Styled for ImportReview {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportReview {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            entries,
            unavailable,
            repeats,
            handlers,
            retrying,
            choosing,
            exit,
            stopped,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let named = |child: &'static str| ElementId::NamedChild(Arc::new(id.clone()), child.into());
        let total = entries.len();
        let listed = total > 0;
        // the heading counts every song not in the playlist, the counted ones included
        let counted = total + unavailable;
        // with no song to pick a match for, the section only tells what became of the list
        let title = match listed {
            true => t!("import-review-title"),
            false => t!("import-review-title-notes"),
        };
        let wide = Chrome::room(window, cx).fits(Room::Wide);

        // each row's focus and its controls' stay here, so the section can hand the focus on
        let focuses: Vec<RowFocus> = entries
            .iter()
            .map(|entry| {
                let mut keep = |child: &'static str, stop: bool| {
                    window
                        .use_keyed_state(
                            ElementId::NamedChild(
                                Arc::new(named(child)),
                                entry.id.get().to_string().into(),
                            ),
                            cx,
                            |_, cx| match stop {
                                true => cx.focus_handle().tab_stop(true),
                                false => cx.focus_handle(),
                            },
                        )
                        .read(cx)
                        .clone()
                };
                RowFocus {
                    row: keep("row-focus", false),
                    accept: keep("accept-focus", true),
                    find: keep("find-focus", true),
                    skip: keep("skip-focus", true),
                }
            })
            .collect();
        // a choice being applied takes the row's controls away, so the focus waits on the row
        // itself until the row leaves, rather than falling out of the page
        for (entry, focus) in entries.iter().zip(&focuses) {
            if entry.busy && focus.holds_control(window) {
                window.focus(&focus.row, cx);
            }
        }
        let rows_held: Vec<FocusHandle> = focuses.iter().map(|focus| focus.row.clone()).collect();
        hand_on(
            &named("held"),
            &entries,
            &focuses,
            &handlers,
            exit.as_ref(),
            window,
            cx,
        );
        // the notice's buttons move the focus on as they are pressed, before Continue turns
        // disabled and lets go of it, so it never rests on the window while the notice goes, and
        // only ever onto a control that can hold it, as `after_notice` chooses
        let notice_focus = window
            .use_keyed_state(named("notice-focus"), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let heading_focus = window
            .use_keyed_state(named("heading-focus"), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let retry_focus = window
            .use_keyed_state(named("retry-focus"), cx, |_, cx| {
                cx.focus_handle().tab_stop(true)
            })
            .read(cx)
            .clone();
        let retry_shown = handlers.retry.is_some() && listed;
        let controls: Vec<_> = entries
            .iter()
            .zip(&focuses)
            .map(|(entry, focus)| focus.controls(entry, &handlers))
            .collect();
        let pressable: Vec<[bool; 3]> = controls
            .iter()
            .map(|controls| controls.each_ref().map(|(_, can)| *can))
            .collect();
        let retry_free = retry_shown && !(retrying || choosing);
        let successor = |press| match after_notice(press, retry_free, &pressable) {
            AfterNotice::Retry => Some(retry_focus.clone()),
            AfterNotice::Control { row, control } => Some(controls[row][control].0.clone()),
            AfterNotice::Row(row) => Some(focuses[row].row.clone()),
            AfterNotice::Exit => exit.clone(),
        };
        let (after_continue, after_dismiss) = (
            successor(NoticePress::Continue),
            successor(NoticePress::Dismiss),
        );
        let rest = !entries.is_empty() || unavailable > 0 || repeats > 0;
        let stopped = stopped.map(|notice| {
            notice.on_press(move |press, window, cx| {
                let next = match press {
                    NoticePress::Continue => &after_continue,
                    NoticePress::Dismiss => &after_dismiss,
                };
                if let Some(next) = next {
                    window.focus(next, cx);
                }
            })
        });
        // with nothing to say the section draws nothing, once it has handed the focus on
        if !rest && stopped.is_none() {
            return div().into_any_element();
        }
        let notice = stopped.map(|notice| div().track_focus(&notice_focus).child(notice));

        let heading = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .min_h(theme.metrics.control_small)
            .child(
                Label::new(title.clone())
                    .text_size(theme.text(Text::Large))
                    .font_weight(FontWeight::SEMIBOLD)
                    .heading("import-review-heading", 2)
                    .when(listed, |label| {
                        label.said(t!("import-review-heading-named", count = counted))
                    }),
            )
            .when(listed, |this| {
                this.child(
                    Label::new(t!("import-review-count", count = counted))
                        .text_size(theme.text(Text::Large))
                        .text_color(theme.muted_foreground),
                )
            })
            .when_some(
                handlers.retry.clone().filter(|_| retry_shown),
                |this, retry| {
                    this.child(div().flex_1()).child(
                        Button::new("import-review-retry")
                            .outline()
                            .small()
                            .reachable()
                            .focus(&retry_focus)
                            .icon("icons/refresh-cw.svg")
                            .label(match retrying {
                                true => t!("import-review-retrying"),
                                false => t!("import-review-retry"),
                            })
                            .name(t!("import-review-retry-named"))
                            .disabled(retrying || choosing)
                            .on_click(move |_, window, cx| retry(window, cx)),
                    )
                },
            )
            .keeps_in_view(
                named("heading-spot"),
                &heading_focus,
                handlers.reveal.as_ref(),
                window,
                cx,
            );
        let explain = listed.then(|| {
            Label::new(t!("import-review-explain", count = total))
                .text_size(theme.text(Text::Label))
                .text_color(theme.muted_foreground)
                .spoken("import-review-explain")
        });
        // songs gone from the source that it named in no way a search could use, said once
        let gone = (unavailable > 0).then(|| {
            Label::new(t!("import-review-unavailable", count = unavailable))
                .icon("icons/info.svg")
                .text_size(theme.text(Text::Label))
                .text_color(theme.muted_foreground)
                .spoken("import-review-unavailable")
        });
        // songs the list names more than once, which the playlist holds once
        let repeated = (repeats > 0).then(|| {
            Label::new(t!("import-review-repeats", count = repeats))
                .icon("icons/info.svg")
                .text_size(theme.text(Text::Label))
                .text_color(theme.muted_foreground)
                .spoken("import-review-repeats")
        });
        // the two sides are named once over the rows when they stand side by side
        let columns = (wide && listed).then(|| {
            div()
                .flex()
                .items_end()
                .gap(theme.metrics.inset)
                .pt_3()
                .child(
                    div()
                        .w(relative(ORIGINAL))
                        .flex_none()
                        .child(Label::new(from(entries[0].source)).eyebrow())
                        .px(theme.metrics.pad),
                )
                .child(
                    div()
                        .flex_1()
                        .px(theme.metrics.pad)
                        .child(Label::new(t!("import-review-best")).eyebrow()),
                )
        });

        let mut rows = Vec::with_capacity(total * 2);
        for (place, (entry, focus)) in entries.iter().zip(focuses).enumerate() {
            if place > 0 {
                rows.push(Separator::horizontal().into_any_element());
            }
            rows.push(
                ReviewRow::new(entry.clone())
                    .handlers(handlers.clone())
                    .place(place)
                    .focuses(focus)
                    .labelled(!wide)
                    .into_any_element(),
            );
        }

        // Up and Down on a row holding the focus itself go to the row above or below, and past
        // either end on to whatever the page does with them. A text field or a button in a row
        // never sees them, since the row's keys leave those alone.
        let step_row = |down: bool, rows: Vec<FocusHandle>| {
            move |window: &mut Window, cx: &mut App| {
                let at = rows.iter().position(|row| row.is_focused(window));
                match (at, neighbour(at, rows.len(), down)) {
                    (_, Some(next)) => window.focus(&rows[next], cx),
                    // past either end the keys go on to the page
                    (Some(_), None) => cx.propagate(),
                    // the focus is on something inside a row, which keeps the keys from the
                    // song list above
                    (None, None) => {}
                }
            }
        };
        let (row_down, row_up) = (
            step_row(true, rows_held.clone()),
            step_row(false, rows_held),
        );

        let mut section = base
            .id(id.clone())
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(heading)
            .children(notice)
            .children(explain)
            .children(gone)
            .children(repeated)
            .children(columns)
            .when(listed, |section| {
                section.child(
                    div()
                        .id(named("list"))
                        .role(Role::List)
                        .aria_label(title)
                        .set_size(total)
                        .on_action(move |_: &SelectNext, window, cx| row_down(window, cx))
                        .on_action(move |_: &SelectPrevious, window, cx| row_up(window, cx))
                        .flex()
                        .flex_col()
                        .when(!wide, |list| list.pt_3())
                        .children(rows),
                )
            });
        section.style().refine(&overrides);
        section.into_any_element()
    }
}

/// Moves the focus on to the row that took the place of the row holding it, once that row was
/// accepted or skipped and left, so the keyboard carries on from where it was: to the first of
/// its controls that can be pressed, or to the row itself while none can. With no row left to
/// take its place, only notes, the focus goes to the page's `exit`, its song list. A review left
/// with no notes either is not drawn at all, so the page around it hands the focus on. Notes
/// which row holds the focus now for the next frame.
///
/// The focus moves in the same frame the row leaves, never a frame later, since a frame can
/// wait while the window is idle and nothing would hold the focus until it came.
fn hand_on(
    key: &ElementId,
    entries: &[ReviewEntry],
    focuses: &[RowFocus],
    handlers: &ReviewHandlers,
    exit: Option<&FocusHandle>,
    window: &mut Window,
    cx: &mut App,
) {
    let held = window.use_keyed_state(key.clone(), cx, |_, _| Held::default());
    let was = held.read(cx).0;
    let now = focuses
        .iter()
        .position(|focus| focus.row.contains_focused(window, cx))
        .map(|place| (entries[place].id, place));
    if let Some((gone, place)) = was
        && entries.iter().all(|entry| entry.id != gone)
    {
        let controls: Vec<_> = entries
            .iter()
            .zip(focuses)
            .map(|(entry, focus)| focus.controls(entry, handlers))
            .collect();
        let pressable: Vec<[bool; 3]> = controls
            .iter()
            .map(|controls| controls.each_ref().map(|(_, can)| *can))
            .collect();
        let next = match heir(place, &pressable) {
            Heir::Control { row, control } => Some(controls[row][control].0.clone()),
            Heir::Row(row) => Some(focuses[row].row.clone()),
            Heir::Exit => exit.cloned(),
        };
        // At once, in the frame that draws the rows without it: the row that held the focus
        // is gone, so until the focus moves nothing holds it, and a Tab or Shift-Tab pressed
        // meanwhile would walk the whole window from its end rather than the section.
        if let Some(next) = next {
            window.focus(&next, cx);
        }
    }
    held.update(cx, |held, _| held.0 = now);
}

/// What takes the keyboard from the notice as `press` goes, given whether Try again can be
/// pressed and which controls of each row can: Continue leaves for the page's exit, since the
/// section goes once the import runs; Dismiss goes to the next control below the notice, Try
/// again or else the first row's first control that can be pressed, and to the exit when the
/// section has none. Never the heading, which holds no keyboard stop.
fn after_notice(press: NoticePress, retry: bool, pressable: &[[bool; 3]]) -> AfterNotice {
    match (press, retry) {
        (NoticePress::Continue, _) => AfterNotice::Exit,
        (NoticePress::Dismiss, true) => AfterNotice::Retry,
        (NoticePress::Dismiss, false) => match heir(0, pressable) {
            Heir::Control { row, control } => AfterNotice::Control { row, control },
            Heir::Row(row) => AfterNotice::Row(row),
            Heir::Exit => AfterNotice::Exit,
        },
    }
}

/// Where the focus goes once the row at `place` left, given which controls of each row still
/// there can be pressed.
fn heir(place: usize, pressable: &[[bool; 3]]) -> Heir {
    let Some(row) = successor(place, pressable.len()) else {
        return Heir::Exit;
    };
    match first_enabled(&[0, 1, 2].map(|control| (control, pressable[row][control]))) {
        Some(&control) => Heir::Control { row, control },
        None => Heir::Row(row),
    }
}

/// The row a step up or `down` from the row at `at` among `count` rows, or None when no row has
/// the focus or the step leaves the list.
fn neighbour(at: Option<usize>, count: usize, down: bool) -> Option<usize> {
    let at = at?;
    match down {
        true => (at + 1 < count).then_some(at + 1),
        false => at.checked_sub(1),
    }
}

/// The row, by its place among the `left` rows still there, that takes the focus from the row at
/// `place` once that one left: the row now standing there, or the last row when it was the last.
/// None once no row is left.
fn successor(place: usize, left: usize) -> Option<usize> {
    left.checked_sub(1).map(|last| place.min(last))
}

#[cfg(test)]
mod tests {
    use ui::PreviousField;

    use super::*;

    #[test]
    fn the_focus_moves_to_the_row_taking_the_place_of_the_one_that_left() {
        assert_eq!(successor(0, 2), Some(0));
        assert_eq!(successor(2, 2), Some(1));
    }

    #[test]
    fn up_and_down_walk_the_rows_and_leave_them_past_either_end() {
        // Down from the first row goes to the second, not to the song list above
        assert_eq!(neighbour(Some(0), 3, true), Some(1));
        assert_eq!(neighbour(Some(1), 3, false), Some(0));
        // past either end the keys go on to the page
        assert_eq!(neighbour(Some(0), 3, false), None);
        assert_eq!(neighbour(Some(2), 3, true), None);
        // with no row itself focused there is no row to step from
        assert_eq!(neighbour(None, 3, true), None);
    }

    #[test]
    fn with_no_row_left_the_focus_leaves_the_section() {
        assert_eq!(successor(0, 0), None);
        assert_eq!(heir(0, &[]), Heir::Exit);
    }

    #[test]
    fn the_focus_lands_on_the_first_control_of_the_row_taking_the_place() {
        // Accept, Find another and Skip of the two rows left
        let left = [[true, true, true], [false, true, true]];
        // the first row left: the row now first takes it, on its Accept
        assert_eq!(heir(0, &left), Heir::Control { row: 0, control: 0 });
        // the row in the middle left: the one after it, with nothing to accept, on Find another
        assert_eq!(heir(1, &left), Heir::Control { row: 1, control: 1 });
        // the last row left: the row before it
        assert_eq!(heir(2, &left), Heir::Control { row: 1, control: 1 });
        // a row whose choice is being applied has nothing to press, so the row itself
        assert_eq!(heir(0, &[[false, false, false]]), Heir::Row(0));
    }

    /// A stop before a review of three rows, which is also the review's exit, as the page's song
    /// list is, and a stop after it.
    struct Review {
        entries: Vec<ReviewEntry>,
        before: FocusHandle,
        after: FocusHandle,
    }

    impl Render for Review {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            use ui::TabThroughWindow as _;
            let handlers = ReviewHandlers::default()
                .on_accept(|_, _, _, _| {})
                .on_skip(|_, _, _| {})
                .on_retry(|_, _| {})
                .on_reveal(|_, _, _| {});
            let choosing = self.entries.iter().any(|entry| entry.busy);
            div()
                .id("page")
                .tabs_through_window()
                .size_full()
                .child(div().id("before").track_focus(&self.before).h_4())
                .child(
                    ImportReview::new("review", Rc::new(self.entries.clone()))
                        .handlers(handlers)
                        .choosing(choosing)
                        .exit(self.before.clone()),
                )
                .child(div().id("after").track_focus(&self.after).h_4())
        }
    }

    fn entry(id: u64) -> ReviewEntry {
        let song = super::super::entry::Song {
            title: format!("Song {id}").into(),
            ..Default::default()
        };
        ReviewEntry {
            id: EntryId::new(id),
            source: music::import::SourceKind::Spotify,
            original: song.clone(),
            query: song.title.clone(),
            proposal: Some(super::super::entry::Candidate {
                track: music::TrackId::from(format!("t{id}").as_str()),
                song,
                previewing: false,
            }),
            doubt: None,
            alternatives: Vec::new(),
            search: super::super::entry::Search::Idle,
            busy: false,
        }
    }

    /// Where Shift-Tab goes from the Accept of the row at `busy` once that row's choice is
    /// being applied: the stop before the row, as if it were not busy.
    async fn shift_tab_from_a_busy_row(busy: usize, cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(ui::Theme::dark()));
        let (view, cx) = cx.add_window_view(|_, cx| Review {
            entries: (0..3).map(entry).collect(),
            before: cx.focus_handle().tab_stop(true),
            after: cx.focus_handle().tab_stop(true),
        });
        cx.run_until_parked();
        let before = view.read_with(cx, |view, _| view.before.clone());
        cx.update(|window, cx| window.focus(&before, cx));
        cx.run_until_parked();
        // every stop in order: the one before, then Try again, then Accept, Find another and Skip
        // of each row
        let mut stops = vec![before.clone()];
        for _ in 0..10 {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            stops.push(cx.update(|window, cx| window.focused(cx)).expect("a stop"));
        }
        let accept = stops[2 + busy * 3].clone();
        cx.update(|window, cx| window.focus(&accept, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.entries[busy].busy = true;
            cx.notify();
        });
        cx.run_until_parked();
        cx.dispatch_action(PreviousField);
        cx.run_until_parked();
        // the row before's Skip, or from the first row, past Try again held still while the
        // choice is applied, the stop before the section
        let expected = match busy {
            0 => &stops[0],
            _ => &stops[1 + busy * 3],
        };
        let focused = cx.update(|window, cx| window.focused(cx));
        assert_eq!(
            focused.as_ref(),
            Some(expected),
            "Shift-Tab from busy row {busy}"
        );
    }

    #[gpui::test]
    async fn the_focus_moves_on_in_the_frame_the_accepted_row_leaves(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(ui::Theme::dark()));
        let (view, cx) = cx.add_window_view(|_, cx| Review {
            entries: (0..3).map(entry).collect(),
            before: cx.focus_handle().tab_stop(true),
            after: cx.focus_handle().tab_stop(true),
        });
        cx.run_until_parked();
        let before = view.read_with(cx, |view, _| view.before.clone());
        cx.update(|window, cx| window.focus(&before, cx));
        cx.run_until_parked();
        let mut stops = vec![before.clone()];
        for _ in 0..10 {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            stops.push(cx.update(|window, cx| window.focused(cx)).expect("a stop"));
        }
        cx.update(|window, cx| window.focus(&stops[5], cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.entries[1].busy = true;
            cx.notify();
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.entries.remove(1);
            cx.notify();
        });
        cx.run_until_parked();
        // no frame after it is needed: the row now second, until then the third, holds it
        let at = cx.update(|window, cx| window.focused(cx));
        assert_eq!(at.as_ref(), Some(&stops[8]), "the next row's Accept");
        // and Shift-Tab goes back to the Skip of the row before, inside the section
        cx.dispatch_action(PreviousField);
        cx.run_until_parked();
        let after = cx.update(|window, cx| window.focused(cx));
        assert_eq!(after.as_ref(), Some(&stops[4]), "the first row's Skip");
    }

    #[gpui::test]
    async fn shift_tab_from_the_first_row_while_busy_leaves_the_section(
        cx: &mut gpui::TestAppContext,
    ) {
        shift_tab_from_a_busy_row(0, cx).await;
    }

    #[gpui::test]
    async fn shift_tab_from_a_middle_row_while_busy_goes_to_the_row_before(
        cx: &mut gpui::TestAppContext,
    ) {
        shift_tab_from_a_busy_row(1, cx).await;
    }

    #[gpui::test]
    async fn shift_tab_from_the_last_row_while_busy_goes_to_the_row_before(
        cx: &mut gpui::TestAppContext,
    ) {
        shift_tab_from_a_busy_row(2, cx).await;
    }

    #[test]
    fn a_pressed_notice_hands_the_keyboard_to_a_control_that_can_hold_it() {
        let rows = [[false, true, true], [true, true, true]];
        // Continue: the section goes once the import runs, so the song list
        assert_eq!(
            after_notice(NoticePress::Continue, true, &rows),
            AfterNotice::Exit
        );
        assert_eq!(
            after_notice(NoticePress::Continue, false, &[]),
            AfterNotice::Exit
        );
        // Dismiss with Try again offered: Try again, the next control below the notice
        assert_eq!(
            after_notice(NoticePress::Dismiss, true, &rows),
            AfterNotice::Retry
        );
        // without Try again: the first row's first control that can be pressed
        assert_eq!(
            after_notice(NoticePress::Dismiss, false, &rows),
            AfterNotice::Control { row: 0, control: 1 }
        );
        // a row whose choice is being applied holds it itself
        assert_eq!(
            after_notice(NoticePress::Dismiss, false, &[[false, false, false]]),
            AfterNotice::Row(0)
        );
        // no rows, only notes: the song list
        assert_eq!(
            after_notice(NoticePress::Dismiss, false, &[]),
            AfterNotice::Exit
        );
    }

    /// A playlist page as the window lays it out: a header button, the song list and the review
    /// under it on the page, a rail after them, and the player bar after the page.
    struct Shell {
        main: FocusHandle,
        header: FocusHandle,
        list: FocusHandle,
        rail: FocusHandle,
        play: FocusHandle,
        entries: Vec<ReviewEntry>,
    }

    impl Render for Shell {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            use ui::{Regioned as _, TabThroughWindow as _};
            let handlers = ReviewHandlers::default()
                .on_accept(|_, _, _, _| {})
                .on_skip(|_, _, _| {})
                .on_retry(|_, _| {})
                .on_reveal(|_, _, _| {});
            div()
                .key_context(input::WORKSPACE_CONTEXT)
                .track_focus(&self.main)
                .tabs_through_window()
                .size_full()
                .child(
                    div()
                        .region(ui::Region::Page)
                        .child(div().id("header").track_focus(&self.header).h_4())
                        .child(
                            div()
                                .key_context(input::REVIEW_PAGE_CONTEXT)
                                .child(
                                    div()
                                        .id("list")
                                        .key_context(ui::TABLE_CONTEXT)
                                        .track_focus(&self.list)
                                        .h_4(),
                                )
                                .child(
                                    div().key_context(input::REVIEW_CONTEXT).child(
                                        ImportReview::new("review", Rc::new(self.entries.clone()))
                                            .handlers(handlers)
                                            .exit(self.list.clone()),
                                    ),
                                )
                                .child(div().id("rail").track_focus(&self.rail).h_4()),
                        ),
                )
                .child(
                    div()
                        .region(ui::Region::PlayerBar)
                        .child(div().id("play").track_focus(&self.play).h_4()),
                )
        }
    }

    #[gpui::test]
    async fn tab_walks_the_song_list_then_the_review_and_leaves_at_either_end(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::KeyBinding;
        use ui::NextField;
        cx.update(|cx| {
            cx.set_global(ui::Theme::dark());
            // as the app binds Tab: in every region, in the review, and from a page's song list
            let hand_off = format!("{} > {}", input::REVIEW_PAGE_CONTEXT, ui::TABLE_CONTEXT);
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some(ui::REGION_CONTEXT)),
                KeyBinding::new("shift-tab", PreviousField, Some(ui::REGION_CONTEXT)),
                KeyBinding::new("tab", NextField, Some(input::REVIEW_CONTEXT)),
                KeyBinding::new("shift-tab", PreviousField, Some(input::REVIEW_CONTEXT)),
                KeyBinding::new("tab", NextField, Some(hand_off.as_str())),
                KeyBinding::new("shift-tab", PreviousField, Some(hand_off.as_str())),
            ]);
        });
        let (view, cx) = cx.add_window_view(|_, cx| Shell {
            main: cx.focus_handle(),
            header: cx.focus_handle().tab_stop(true),
            list: cx.focus_handle().tab_stop(true),
            rail: cx.focus_handle().tab_stop(true),
            play: cx.focus_handle().tab_stop(true),
            entries: (0..3).map(entry).collect(),
        });
        let handles = view.read_with(cx, |view, _| {
            [
                view.header.clone(),
                view.list.clone(),
                view.rail.clone(),
                view.play.clone(),
            ]
        });
        let [header, list, rail, play] = handles;
        cx.update(|window, cx| window.focus(&header, cx));
        cx.run_until_parked();
        let on = |cx: &mut gpui::VisualTestContext, handle: &FocusHandle| {
            cx.update(|window, _| handle.is_focused(window))
        };

        // forward: the header, the song list, then Try again and the three controls of each of
        // the three rows, then on past the review to the rail and out of the page
        cx.simulate_keystrokes("tab");
        assert!(on(cx, &list), "the song list after the header");
        let mut review = Vec::new();
        for _ in 0..10 {
            cx.simulate_keystrokes("tab");
            let focused = cx.update(|window, cx| window.focused(cx)).expect("a stop");
            assert!(![&header, &list, &rail, &play].contains(&&focused));
            review.push(focused);
        }
        cx.simulate_keystrokes("tab");
        assert!(
            on(cx, &rail),
            "past the review's last control Tab leaves it"
        );
        cx.simulate_keystrokes("tab");
        assert!(on(cx, &play), "and goes on out of the page");

        // back: into the review from its end, through it, to the song list and before it
        cx.simulate_keystrokes("shift-tab shift-tab");
        assert!(
            on(cx, &review[9]),
            "Shift-Tab from the rail enters the review at its end"
        );
        for at in (0..9).rev() {
            cx.simulate_keystrokes("shift-tab");
            assert!(on(cx, &review[at]));
        }
        cx.simulate_keystrokes("shift-tab");
        assert!(
            on(cx, &list),
            "before the review's first control comes the song list"
        );
        cx.simulate_keystrokes("shift-tab");
        assert!(
            on(cx, &header),
            "and Shift-Tab leaves the song list for the header"
        );
    }
}
