use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, MouseButton, Pixels, Point, StyleRefinement, Window, anchored, canvas, point, px,
};

use crate::menu::{self, Menu};

const MARGIN: Pixels = px(8.);
/// How far the panel sits from the pointer. Opening it right under the cursor puts an item
/// beneath the button that is still down, so letting go without moving would pick it.
const NUDGE: Pixels = px(4.);
/// How far in from an item's left edge a menu the keyboard opened on it hangs.
const INDENT: Pixels = px(12.);

type Close = Box<dyn Fn(&(), &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Popup {
    at: Point<Pixels>,
    menu: Menu,
    close: Option<Close>,
    above: bool,
    sticky: bool,
    by_keys: bool,
}

impl Popup {
    pub fn new(at: Point<Pixels>, menu: Menu) -> Self {
        Self {
            at,
            menu,
            close: None,
            above: false,
            sticky: false,
            by_keys: false,
        }
    }

    /// Opens the panel right at `at` for a key that asked for it, rather than clear of a
    /// pointer, and with no button held whose release would pick the row under it.
    pub fn by_keys(mut self) -> Self {
        self.by_keys = true;
        self
    }

    /// Opens the panel upward, ending at `at` rather than starting there, for a popup that
    /// belongs to something along the bottom of the window.
    pub fn above(mut self) -> Self {
        self.above = true;
        self
    }

    /// Keeps the panel open after an item is picked, for a menu of toggles the listener may flip
    /// several of in a row. A click outside still closes it.
    pub fn sticky(mut self) -> Self {
        self.sticky = true;
        self
    }

    pub fn on_close(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.close = Some(Box::new(handler));
        self
    }
}

impl Styled for Popup {
    fn style(&mut self) -> &mut StyleRefinement {
        self.menu.style()
    }
}

impl RenderOnce for Popup {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            at,
            menu,
            close,
            above,
            sticky,
            by_keys,
        } = self;
        let (menu, nudge) = match by_keys {
            true => (menu, Pixels::ZERO),
            false => (menu.pressed_at(at), NUDGE),
        };
        let (menu, nudge) = match above {
            true => (menu.above(), point(nudge, -nudge)),
            false => (menu, point(nudge, nudge)),
        };
        let menu = match close {
            None => menu,
            Some(close) => {
                let close = Rc::new(close);
                let outside = close.clone();
                let toggled = close.clone();
                let searches = menu.searches();
                let menu = match sticky {
                    true => menu,
                    false => menu.on_action(move |_, window, cx| close(&(), window, cx)),
                };

                menu.on_dismiss(move |_, window, cx| outside(&(), window, cx))
                    .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                        cx.stop_propagation();
                        menu::release(&searches, window, cx);
                        toggled(&(), window, cx);
                    })
            }
        };

        anchored()
            .position(at + nudge)
            .snap_to_window_with_margin(MARGIN)
            .child(menu)
    }
}

/// Where an item that has a context menu was last drawn, so a key that opens the menu hangs it
/// from the item rather than from the pointer. The item draws `mark` among its children and
/// is itself positioned, as `relative()` makes it.
#[derive(Clone, Default)]
pub struct MenuAnchor(Rc<Cell<Option<Bounds<Pixels>>>>);

impl MenuAnchor {
    /// An element that takes no room and notes the bounds of the item it is drawn in.
    pub fn mark(&self) -> impl IntoElement {
        let drawn = self.0.clone();
        canvas(move |bounds, _, _| drawn.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .inset_0()
    }

    /// The point under the item, a little in from its left edge, that a menu hangs from.
    pub fn below(&self) -> Option<Point<Pixels>> {
        self.0
            .get()
            .map(|bounds| point(bounds.left() + INDENT, bounds.bottom()))
    }

    /// The point over the item, for a menu that grows upward from something along the bottom
    /// of the window.
    pub fn over(&self) -> Option<Point<Pixels>> {
        self.0
            .get()
            .map(|bounds| point(bounds.left() + INDENT, bounds.top()))
    }
}
