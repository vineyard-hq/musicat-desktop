use gpui::prelude::*;
use gpui::{App, Div, ElementId, Interactivity, Stateful, StyleRefinement, Window, div};

/// A layer that keeps the pointer from whatever it covers: no hover, no tooltip and no press
/// reaches what lies under it.
#[derive(IntoElement)]
pub struct Shield {
    base: Stateful<Div>,
    right_press: bool,
}

impl Shield {
    #[track_caller]
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            base: div().id(id),
            right_press: false,
        }
    }

    /// Lets a right press through to what lies under the shield, after the shield's own
    /// handlers, so a right click there can both put away what the shield guards and open the
    /// context menu under the pointer.
    pub fn right_press_through(mut self) -> Self {
        self.right_press = true;
        self
    }
}

impl Styled for Shield {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for Shield {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl StatefulInteractiveElement for Shield {}

impl RenderOnce for Shield {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut base = self.base;
        let overrides = std::mem::take(base.style());

        let mut shield = match self.right_press {
            true => base.occlude_except_right_press(),
            false => base.occlude(),
        };
        shield.style().refine(&overrides);
        shield
    }
}
