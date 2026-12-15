//! The Not added yet section at the foot of an imported playlist's page.

use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, KeyDownEvent, StyleRefinement, Window, div};
use i18n::t;
use ui::{ActiveTheme as _, Button, Label, Separator, Text};

use super::entry::{ReviewEntry, ReviewHandlers};
use super::row::ReviewRow;

/// The recordings of an import that were not added, under a heading with their count and one
/// quiet line saying why, each as a [`ReviewRow`] with a rule between them. With no entries it
/// draws nothing at all. Tab and Shift-Tab walk its controls in reading order. With a retry
/// handler the heading offers Try again for the whole section.
#[derive(IntoElement)]
pub struct ImportReview {
    id: ElementId,
    base: Div,
    entries: Rc<Vec<ReviewEntry>>,
    handlers: ReviewHandlers,
    retrying: bool,
    choosing: bool,
}

impl ImportReview {
    pub fn new(id: impl Into<ElementId>, entries: Rc<Vec<ReviewEntry>>) -> Self {
        Self {
            id: id.into(),
            base: div(),
            entries,
            handlers: ReviewHandlers::default(),
            retrying: false,
            choosing: false,
        }
    }

    pub fn handlers(mut self, handlers: ReviewHandlers) -> Self {
        self.handlers = handlers;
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
}

impl Styled for ImportReview {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for ImportReview {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            entries,
            handlers,
            retrying,
            choosing,
        } = self;
        if entries.is_empty() {
            return div().into_any_element();
        }
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let total = entries.len();
        let title = t!("import-review-title");

        let heading = div()
            .flex()
            .items_center()
            .gap_2()
            .min_h(theme.metrics.control_small)
            .child(
                Label::new(title.clone())
                    .title()
                    .heading("import-review-heading", 2),
            )
            .child(
                Label::new(t!("import-review-count", count = total))
                    .text_size(theme.text(Text::Title))
                    .text_color(theme.muted_foreground),
            )
            .when_some(handlers.retry.clone(), |this, retry| {
                this.child(div().flex_1()).child(
                    Button::new("import-review-retry")
                        .ghost()
                        .small()
                        .reachable()
                        .label(match retrying {
                            true => t!("import-review-retrying"),
                            false => t!("import-review-retry"),
                        })
                        .name(t!("import-review-retry-named"))
                        .disabled(retrying || choosing)
                        .on_click(move |_, window, cx| retry(window, cx)),
                )
            });
        let explain = Label::new(t!("import-review-explain", count = total))
            .text_size(theme.text(Text::Label))
            .text_color(theme.muted_foreground);

        let mut rows = Vec::with_capacity(total * 2);
        for (place, entry) in entries.iter().enumerate() {
            if place > 0 {
                rows.push(Separator::horizontal().into_any_element());
            }
            rows.push(
                ReviewRow::new(entry.clone())
                    .handlers(handlers.clone())
                    .place(place, total)
                    .into_any_element(),
            );
        }

        let mut section = base
            .id(id)
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .on_key_down(|event: &KeyDownEvent, window, cx| {
                let stroke = &event.keystroke;
                if stroke.key != "tab" || stroke.modifiers.control || stroke.modifiers.alt {
                    return;
                }
                cx.stop_propagation();
                match stroke.modifiers.shift {
                    true => window.focus_prev(cx),
                    false => window.focus_next(cx),
                }
            })
            .child(heading)
            .child(explain)
            .child(
                div()
                    .id("import-review-list")
                    .role(Role::List)
                    .aria_label(title)
                    .flex()
                    .flex_col()
                    .pt_3()
                    .children(rows),
            );
        section.style().refine(&overrides);
        section.into_any_element()
    }
}
