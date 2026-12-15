//! Find another: the part of a review row that opens under it, with the other likely songs and a
//! search for one the matcher did not find.

use std::rc::Rc;
use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, Focusable as _, SharedString, StyleRefinement, Window, div};
use i18n::t;
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Button, Dismiss, FORM_CONTEXT, InfoCard, Input, Label, Spinner, Submit, Text,
    single_line,
};

use super::candidate::CandidateLine;
use super::entry::{Candidate, ReviewEntry, ReviewHandlers, Search};
use super::reveal::KeepsInView as _;

/// The most songs the part lists at once, of the matcher's or of a search.
const SHOWN: usize = 5;

/// What closing the part calls, as Escape does.
type Close = Rc<dyn Fn(&mut Window, &mut App)>;

/// The open Find another of one entry, framed as a quiet surface across the row: a search field
/// that starts from the original's title and artists, then up to five songs, the matcher's
/// ranked alternatives or, once a search answers, its results in their place, each with a
/// preview button and Use. The field takes the focus as it opens. Escape anywhere inside closes
/// it.
#[derive(IntoElement)]
pub struct FindAnother {
    id: ElementId,
    base: Div,
    entry: ReviewEntry,
    handlers: ReviewHandlers,
    close: Option<Close>,
}

impl FindAnother {
    pub fn new(id: impl Into<ElementId>, entry: ReviewEntry) -> Self {
        Self {
            id: id.into(),
            base: div(),
            entry,
            handlers: ReviewHandlers::default(),
            close: None,
        }
    }

    pub fn handlers(mut self, handlers: ReviewHandlers) -> Self {
        self.handlers = handlers;
        self
    }

    /// Runs `handler` when Escape is pressed while the focus is inside.
    pub fn on_close(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.close = Some(Rc::new(handler));
        self
    }
}

impl Styled for FindAnother {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for FindAnother {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            entry,
            handlers,
            close,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let named = |child: &'static str| ElementId::NamedChild(Arc::new(id.clone()), child.into());
        let spoken = entry.original.spoken();
        let query = entry.query.to_string();

        let field = window.use_keyed_state(named("search"), cx, |_, cx| {
            let mut input = Input::new("import-review-search-hint", cx)
                .compact()
                .icon("icons/search.svg");
            input.set_text(query, cx);
            // Tab passes through the field like any other control of the section.
            let _ = input.focus_handle(cx).tab_stop(true);
            input
        });
        // The entry keeps the answer of its last search after the part closes, so the part shows
        // it only once a search was sent since it opened. Until then it offers the matcher's own
        // songs again, under the words it started from.
        let asked = window.use_keyed_state(named("asked"), cx, |_, _| false);
        let searched = *asked.read(cx);
        let ask = {
            let field = field.clone();
            let search = handlers.search.clone();
            let entry = entry.id;
            Rc::new(move |window: &mut Window, cx: &mut App| {
                let text = single_line(field.read(cx).text().trim());
                if text.is_empty() {
                    return;
                }
                asked.update(cx, |asked, cx| {
                    *asked = true;
                    cx.notify();
                });
                if let Some(search) = &search {
                    search(entry, &text, window, cx);
                }
            })
        };
        let submit = ask.clone();

        // a search's answer takes the place of what the matcher kept, a few at a time
        let search_state = match searched {
            true => entry.search.clone(),
            false => Search::Idle,
        };
        let (picks, eyebrow): (Vec<Candidate>, SharedString) = match &search_state {
            Search::Found(found) if !found.is_empty() => (
                found.iter().take(SHOWN).cloned().collect(),
                t!("import-review-results"),
            ),
            _ => (
                entry.alternatives.iter().take(SHOWN).cloned().collect(),
                match entry.proposal.is_some() {
                    true => t!("import-review-others"),
                    false => t!("import-review-possible"),
                },
            ),
        };
        let total = picks.len();
        let list_id = Arc::new(named("list"));
        let mut rows = Vec::with_capacity(total);
        for (place, candidate) in picks.into_iter().enumerate() {
            let name = candidate.song.spoken();
            let track = candidate.track.clone();
            let choose = handlers.use_alternative.clone();
            let entry_id = entry.id;
            let item = ElementId::NamedChild(list_id.clone(), candidate.track.to_string().into());
            let line = ElementId::NamedChild(Arc::new(item.clone()), "song".into());
            let use_id = ElementId::NamedChild(Arc::new(item.clone()), "use".into());
            // a match the keyboard reaches comes into view, however far down the list it is
            let spot = ElementId::NamedChild(Arc::new(item.clone()), "spot".into());
            let held = window
                .use_keyed_state(
                    ElementId::NamedChild(Arc::new(item.clone()), "focus".into()),
                    cx,
                    |_, cx| cx.focus_handle(),
                )
                .read(cx)
                .clone();
            let row = div()
                .keeps_in_view(spot, &held, handlers.reveal.as_ref(), window, cx)
                .id(item)
                .role(Role::ListItem)
                .aria_label(name.clone())
                .set_index(place)
                .child(
                    CandidateLine::new(line, candidate)
                        .preview(handlers.preview.clone())
                        .previews_off(handlers.previews_off)
                        .disabled(entry.busy)
                        .action(
                            Button::new(use_id)
                                .outline()
                                .small()
                                .reachable()
                                .label(t!("import-review-use"))
                                .name(t!("import-review-use-named", song = name.as_ref()))
                                .disabled(entry.busy || choose.is_none())
                                .on_click(move |_, window, cx| {
                                    if let Some(choose) = &choose {
                                        choose(entry_id, &track, window, cx);
                                    }
                                }),
                        ),
                );
            rows.push(row);
        }
        let list = (total > 0).then(|| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(Label::new(eyebrow.clone()).eyebrow().px(theme.metrics.pad))
                .child(
                    div()
                        .id(named("list"))
                        .role(Role::List)
                        .set_size(total)
                        .aria_label(eyebrow)
                        .flex()
                        .flex_col()
                        .children(rows),
                )
        });

        let status = match &search_state {
            Search::Searching => Some(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(theme.metrics.pad)
                    .child(Spinner::new(named("spinner")))
                    .child(
                        Label::new(t!("import-review-searching"))
                            .status(named("searching"))
                            .text_size(theme.text(Text::Label))
                            .text_color(theme.muted_foreground),
                    )
                    .into_any_element(),
            ),
            Search::Found(found) if found.is_empty() => Some(
                Label::new(t!("import-review-search-empty"))
                    .status(named("empty"))
                    .px(theme.metrics.pad)
                    .text_size(theme.text(Text::Label))
                    .text_color(theme.muted_foreground)
                    .into_any_element(),
            ),
            Search::Idle | Search::Found(_) => None,
        };

        let search = div()
            .key_context(FORM_CONTEXT)
            .on_action(move |_: &Submit, window, cx| {
                cx.stop_propagation();
                submit(window, cx);
            })
            .flex()
            .items_center()
            .gap(theme.metrics.pad)
            .px(theme.metrics.pad)
            .child(div().flex_1().min_w_0().child(field.clone()))
            .child(
                Button::new(named("search-button"))
                    .outline()
                    .small()
                    .reachable()
                    .label(t!("import-review-search"))
                    .name(t!("import-review-search-named", song = spoken.as_ref()))
                    .disabled(handlers.search.is_none())
                    .on_click(move |_, window, cx| ask(window, cx)),
            );

        // the search field takes the focus as the part opens, and the part comes into view
        let opened = window.use_keyed_state(named("opened"), cx, |_, _| false);
        if !*opened.read(cx) {
            opened.update(cx, |opened, _| *opened = true);
            let target = field.read(cx).focus_handle(cx);
            window.on_next_frame(move |window, cx| window.focus(&target, cx));
        }
        let focus = window
            .use_keyed_state(named("focus"), cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let mut part = base
            .keeps_in_view(named("spot"), &focus, handlers.reveal.as_ref(), window, cx)
            .id(id.clone())
            .role(Role::Group)
            .aria_label(t!("import-review-find-named", song = spoken.as_ref()))
            .when_some(close, |this, close| {
                this.on_action(move |_: &Dismiss, window, cx| {
                    cx.stop_propagation();
                    close(window, cx);
                })
            })
            .child(
                InfoCard::new(SharedString::default())
                    .untitled()
                    .p(theme.metrics.pad * 1.5)
                    .gap(theme.metrics.pad)
                    .child(search)
                    .children(status)
                    .children(list),
            );
        part.style().refine(&overrides);
        part
    }
}
