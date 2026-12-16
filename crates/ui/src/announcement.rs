use std::cell::Cell;
use std::rc::Rc;

use gpui::accesskit::{Rect, Role};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Div, ElementId, Live, Pixels, SharedString, StyleRefinement, Window,
    canvas, div,
};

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
    area: Option<AnnouncedArea>,
}

/// The words an [`Announcement`] laid over a larger element speaks for. A screen reader pointing
/// into the element finds the announcement over those words only, and every control beside them
/// as itself. [`Self::mark`] goes inside the words and measures them as they are laid out, and
/// [`Announcement::over`] takes the area. Make a fresh one in each render.
#[derive(Clone, Default)]
pub struct AnnouncedArea(Rc<Cell<Option<Bounds<Pixels>>>>);

impl Announcement {
    /// Announces `said`, resolved by the caller in its render, under `id`.
    pub fn new(id: impl Into<ElementId>, said: impl Into<SharedString>) -> Self {
        Self {
            base: div(),
            id: id.into(),
            said: said.into(),
            detail: None,
            live: Some(Live::Polite),
            area: None,
        }
    }

    /// Points screen readers at `area` rather than at where the announcement is drawn, for one
    /// laid over a larger element whose controls have to stay within their reach. It has to come
    /// after that element, which measures `area` as it is laid out.
    pub fn over(mut self, area: AnnouncedArea) -> Self {
        self.area = Some(area);
        self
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

impl AnnouncedArea {
    pub fn new() -> Self {
        Self::default()
    }

    /// An invisible layer over the element it is placed in, which needs `relative()`, that
    /// measures it as it is laid out.
    pub fn mark(&self) -> impl IntoElement {
        let area = self.0.clone();
        canvas(move |bounds, _, _| area.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .inset_0()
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
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Self {
            base,
            id,
            said,
            detail,
            live,
            area,
        } = self;
        let scale = window.scale_factor();
        // it draws no style of its own, so the caller's styles stay on the base as given
        base.id(id)
            .role(Role::Label)
            .aria_value(said)
            .when_some(live, |text, live| text.aria_live(live))
            .when_some(detail, |announcement, detail| {
                announcement.aria_description(detail)
            })
            // the node's rectangle is the words it speaks for, measured earlier in this frame
            .when_some(area, |announcement, area| {
                announcement.a11y_synthetic_children(move |builder| {
                    let Some(words) = area.0.get() else {
                        return;
                    };
                    builder.parent_node().set_bounds(device_rect(words, scale));
                })
            })
    }
}

/// Where `bounds` stand in device pixels, as AccessKit takes a rectangle.
fn device_rect(bounds: Bounds<Pixels>, scale: f32) -> Rect {
    let (origin, size) = (bounds.origin, bounds.size);
    Rect {
        x0: f64::from(origin.x.as_f32() * scale),
        y0: f64::from(origin.y.as_f32() * scale),
        x1: f64::from((origin.x + size.width).as_f32() * scale),
        y1: f64::from((origin.y + size.height).as_f32() * scale),
    }
}
