use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, Div, ElementId, Live, SharedString, StyleRefinement, Window, div};

/// Text that screen readers announce when it appears and whenever what it says changes, such
/// as a notification or the stage a long task has reached, without the listener moving to it.
///
/// AccessKit announces a live region from its value on macOS and from its name on Windows and
/// Linux, and names only a `Role::Label` by its value, so this is static text whose value is
/// what it says, with no value pattern of its own on Windows. Its children are what it draws.
/// Buttons go beside it, not in it, since VoiceOver does not move into static text.
#[derive(IntoElement)]
pub struct Announcement {
    base: Div,
    id: ElementId,
    said: SharedString,
    detail: Option<SharedString>,
    live: Option<Live>,
}

/// Makes an element announce itself the way [`Announcement`] does, for one that draws more than
/// a line of text, such as a notice or a card.
pub trait Announced: StatefulInteractiveElement + Sized {
    /// Has screen readers announce `said` when the element appears and whenever `said` changes,
    /// at once when `urgent`. The element becomes static text, so it holds no buttons.
    fn announced(self, said: impl Into<SharedString>, urgent: bool) -> Self {
        self.role(Role::Label)
            .aria_value(said)
            .aria_live(match urgent {
                true => Live::Assertive,
                false => Live::Polite,
            })
    }
}

impl<E: StatefulInteractiveElement> Announced for E {}

impl Announcement {
    /// Announces `said`, resolved by the caller in its render, under `id`.
    pub fn new(id: impl Into<ElementId>, said: impl Into<SharedString>) -> Self {
        Self {
            base: div(),
            id: id.into(),
            said: said.into(),
            detail: None,
            live: Some(Live::Polite),
        }
    }

    /// Gives screen readers `detail` when they read the text out, without announcing it as it
    /// changes, for numbers that move often such as a percentage or a count of songs.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Has a screen reader announce the text at once, interrupting what it is saying, rather
    /// than once the listener pauses. Only for a failure the listener has to hear about.
    pub fn urgent(mut self) -> Self {
        self.live = Some(Live::Assertive);
        self
    }

    /// Lets screen readers read the text without announcing it, for a copy of something
    /// announced elsewhere, which would otherwise be heard once for every copy drawn.
    pub fn quiet(mut self) -> Self {
        self.live = None;
        self
    }
}

impl Styled for Announcement {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl ParentElement for Announcement {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(elements);
    }
}

impl RenderOnce for Announcement {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Self {
            base,
            id,
            said,
            detail,
            live,
        } = self;
        // it draws no style of its own, so the caller's styles stay on the base as given
        let text = base.id(id);
        match live {
            Some(Live::Assertive) => text.announced(said, true),
            Some(_) => text.announced(said, false),
            None => text.role(Role::Label).aria_value(said),
        }
        .when_some(detail, |announcement, detail| {
            announcement.aria_description(detail)
        })
    }
}
