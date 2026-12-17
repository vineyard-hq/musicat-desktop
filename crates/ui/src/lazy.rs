use std::panic::Location;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ElementId, GlobalElementId, InspectorElementId,
    LayoutId, Pixels, Style, StyleRefinement, Window, div, relative, size,
};

type Build = Box<dyn FnOnce(&mut Window, &mut App) -> AnyElement>;
type Visibility = Box<dyn Fn(bool, &mut Window, &mut App)>;

/// A block inside a scrolling region that builds its content only while the content is on
/// screen. Off screen it holds the height the content had when it was last built, so the region
/// keeps its extent. Content that changed height while away is corrected with one redraw on the
/// frame it scrolls back into view.
pub struct Lazy {
    id: ElementId,
    style: StyleRefinement,
    build: Option<Build>,
    revision: u64,
    estimate: Option<Pixels>,
    visibility: Option<Visibility>,
}

/// What a lazy block remembers between frames: how tall its content stood and whether it was
/// on screen, which decides whether the next frame lays the content out in place.
#[derive(Clone, Copy)]
struct Seen {
    height: Pixels,
    shown: bool,
    revision: u64,
}

impl Lazy {
    #[track_caller]
    pub fn new(
        id: impl Into<ElementId>,
        build: impl FnOnce(&mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            style: StyleRefinement::default(),
            build: Some(Box::new(build)),
            revision: 0,
            estimate: None,
            visibility: None,
        }
    }

    /// Remeasures even an off-screen block when its content or layout changes. Keep the
    /// revision stable during scrolling and animation so the cached height can be reused.
    pub fn revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }

    /// Holds `height` for a block never built yet instead of building it once to measure it,
    /// and keeps the last height of a block that changed while off screen, so a long column of
    /// blocks builds only the ones on screen. Each is measured when it first shows, and the
    /// column corrects with one redraw.
    pub fn estimated(mut self, height: Pixels) -> Self {
        self.estimate = Some(height);
        self
    }

    /// Reports whether the block is visible after layout, including off-screen measurements.
    /// A block with background work can stop it when outside the scrolling region.
    pub fn on_visibility(
        mut self,
        visibility: impl Fn(bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.visibility = Some(Box::new(visibility));
        self
    }
}

impl Styled for Lazy {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Element for Lazy {
    type RequestLayoutState = Option<AnyElement>;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let seen = id.and_then(|id| seen(id, window));
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.flex_shrink = 0.;
        style.refine(&self.style);

        let held = match seen {
            Some(Seen {
                height,
                shown,
                revision,
            }) if !shown
                && height > Pixels::ZERO
                && (revision == self.revision || self.estimate.is_some()) =>
            {
                Some(height)
            }
            None => self.estimate,
            _ => None,
        };
        match held {
            Some(height) => {
                style.size.height = height.into();
                (window.request_layout(style, [], cx), None)
            }
            None => {
                let Some(build) = self.build.take() else {
                    return (window.request_layout(style, [], cx), None);
                };
                let mut content = build(window, cx);
                let child = content.request_layout(window, cx);
                (window.request_layout(style, [child], cx), Some(content))
            }
        }
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        laid: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let shown = window.content_mask().bounds.intersects(&bounds);
        if let Some(visibility) = &self.visibility {
            visibility(shown, window, cx);
        }

        if let Some(mut content) = laid.take() {
            remember(id, bounds.size.height, shown, self.revision, window);
            if !shown {
                return None;
            }
            content.prepaint(window, cx);
            return Some(content);
        }
        if !shown {
            remember(id, bounds.size.height, false, self.revision, window);
            return None;
        }
        let build = self.build.take()?;

        // Laid out on its own here, the content is held to the block's width, as the block
        // holds it when it lays out in place. Left to itself it would shrink to fit its widest
        // line, pulling every control at a row's end in next to its label.
        let mut content = div()
            .w(bounds.size.width)
            .child(build(window, cx))
            .into_any_element();
        let measured = content.layout_as_root(
            size(
                AvailableSpace::Definite(bounds.size.width),
                AvailableSpace::MinContent,
            ),
            window,
            cx,
        );
        content.prepaint_at(bounds.origin, window, cx);
        remember(id, measured.height, true, self.revision, window);
        if measured.height != bounds.size.height {
            window.refresh();
        }
        Some(content)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _laid: &mut Self::RequestLayoutState,
        content: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(content) = content {
            content.paint(window, cx);
        }
    }
}

fn seen(id: &GlobalElementId, window: &mut Window) -> Option<Seen> {
    window.with_element_state::<Option<Seen>, _>(id, |seen, _| {
        let seen = seen.flatten();
        (seen, seen)
    })
}

fn remember(
    id: Option<&GlobalElementId>,
    height: Pixels,
    shown: bool,
    revision: u64,
    window: &mut Window,
) {
    let Some(id) = id else {
        return;
    };
    window.with_element_state::<Option<Seen>, _>(id, |_, _| {
        (
            (),
            Some(Seen {
                height,
                shown,
                revision,
            }),
        )
    });
}

#[cfg(test)]
mod tests {
    use gpui::{Context, FocusHandle, KeyBinding, TestAppContext};

    use super::*;
    use crate::{Button, NextField, TabThroughWindow as _};

    /// A reachable button that keeps its own focus, built in a lazy block or, once `built`,
    /// in place under the block's id.
    struct Block {
        main: FocusHandle,
        built: bool,
        /// How often the focus went with an element that left.
        lost: usize,
    }

    impl Render for Block {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let key = ElementId::from(("group", 3_usize));
            let button = || {
                Button::new("inside")
                    .label("Inside")
                    .reachable()
                    .on_click(|_, _, _| {})
            };
            div()
                .size_full()
                .track_focus(&self.main)
                .key_context("Block")
                .tabs_through_window()
                .child(match self.built {
                    true => div().id(key).w_full().child(button()).into_any_element(),
                    false => {
                        Lazy::new(key, move |_, _| button().into_any_element()).into_any_element()
                    }
                })
        }
    }

    #[gpui::test]
    fn a_block_built_in_place_under_its_id_keeps_the_focus_inside(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::Theme::dark());
            cx.bind_keys([KeyBinding::new("tab", NextField, Some("Block"))]);
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            cx.on_focus_lost(window, |this: &mut Block, _, _| this.lost += 1)
                .detach();
            Block {
                main: cx.focus_handle(),
                built: false,
                lost: 0,
            }
        });
        let main = view.read_with(cx, |view, _| view.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        let held = cx.update(|window, cx| window.focused(cx));
        assert!(held.as_ref().is_some_and(|held| *held != main));

        view.update(cx, |view, cx| {
            view.built = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|window, cx| window.focused(cx)), held);
        assert_eq!(view.read_with(cx, |view, _| view.lost), 0);
    }
}
