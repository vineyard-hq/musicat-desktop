//! The notice at the head of an imported playlist's Not added yet section while the latest
//! import into it is one the listener stopped.

use std::rc::Rc;
use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, Div, ElementId, FontWeight, StyleRefinement, Window, div};
use i18n::t;
use ui::{ActiveTheme as _, Button, Label, Text};

/// What Continue import and the dismiss button call.
type Press = Rc<dyn Fn(&mut Window, &mut App)>;
/// What either button calls first, with which of them was pressed.
type Pressed = Rc<dyn Fn(NoticePress, &mut Window, &mut App)>;

/// Which button of the notice was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticePress {
    Continue,
    Dismiss,
}

/// How far a stopped import got: the songs of its list that went in, and those still to go in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoppedImport {
    pub added: u32,
    pub left: u32,
}

/// Says that the import into the page's playlist was stopped and how far it got, as a group
/// named by its title: the title, one quiet line with the counts, Continue import and a dismiss
/// button. Both buttons are tab stops in the order of the section that places it. A button whose
/// handler is missing is not drawn.
#[derive(IntoElement)]
pub struct StoppedNotice {
    id: ElementId,
    base: Div,
    stopped: StoppedImport,
    continuing: bool,
    on_continue: Option<Press>,
    on_dismiss: Option<Press>,
    on_press: Option<Pressed>,
}

impl StoppedNotice {
    pub fn new(id: impl Into<ElementId>, stopped: StoppedImport) -> Self {
        Self {
            id: id.into(),
            base: div(),
            stopped,
            continuing: false,
            on_continue: None,
            on_dismiss: None,
            on_press: None,
        }
    }

    /// Called before Continue import's or the dismiss button's own handler, while the button
    /// still holds the focus, for the section placing the notice to move the focus on.
    pub(super) fn on_press(
        mut self,
        handler: impl Fn(NoticePress, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_press = Some(Rc::new(handler));
        self
    }

    /// Holds Continue import still, reading Continuing…, while the import is being carried on.
    pub fn continuing(mut self, continuing: bool) -> Self {
        self.continuing = continuing;
        self
    }

    /// Continue import: carry the import on from where it stopped.
    pub fn on_continue(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_continue = Some(Rc::new(handler));
        self
    }

    /// The dismiss button: the notice goes until the import is stopped again.
    pub fn on_dismiss(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(handler));
        self
    }
}

impl Styled for StoppedNotice {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for StoppedNotice {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            stopped,
            continuing,
            on_continue,
            on_dismiss,
            on_press,
        } = self;
        let theme = *cx.theme();
        let overrides = std::mem::take(base.style());
        let named = |child: &'static str| ElementId::NamedChild(Arc::new(id.clone()), child.into());
        let title = t!("import-stopped-title");
        let counts = format!(
            "{} {}",
            t!("import-stopped-added", added = stopped.added),
            t!("import-stopped-left", left = stopped.left)
        );

        let mut notice = base
            .id(id.clone())
            .role(Role::Group)
            .aria_label(title.clone())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(title)
                            .icon("icons/info.svg")
                            .text_size(theme.text(Text::Label))
                            .font_weight(FontWeight::SEMIBOLD)
                            .spoken(named("title")),
                    )
                    .child(
                        Label::new(counts)
                            .text_size(theme.text(Text::Label))
                            .text_color(theme.muted_foreground)
                            .spoken(named("counts")),
                    ),
            )
            .when_some(on_continue, |this, resume| {
                this.child(
                    Button::new(named("continue"))
                        .outline()
                        .small()
                        .reachable()
                        .icon("icons/play.svg")
                        .label(match continuing {
                            true => t!("import-stopped-continuing"),
                            false => t!("import-stopped-continue"),
                        })
                        .disabled(continuing)
                        .on_click({
                            let on_press = on_press.clone();
                            move |_, window, cx| {
                                if let Some(pressed) = &on_press {
                                    pressed(NoticePress::Continue, window, cx);
                                }
                                resume(window, cx)
                            }
                        }),
                )
            })
            .when_some(on_dismiss, |this, dismiss| {
                this.child(
                    Button::new(named("dismiss"))
                        .ghost()
                        .small()
                        .reachable()
                        .icon("icons/x.svg")
                        .tint(theme.muted_foreground)
                        .tooltip("common-dismiss")
                        .name(t!("import-stopped-dismiss-named"))
                        .disabled(continuing)
                        .on_click(move |_, window, cx| {
                            if let Some(pressed) = &on_press {
                                pressed(NoticePress::Dismiss, window, cx);
                            }
                            dismiss(window, cx)
                        }),
                )
            });
        notice.style().refine(&overrides);
        notice
    }
}
