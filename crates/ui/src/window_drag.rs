//! Moving the window by a part of it that is not the system's title bar: the app's own title bar,
//! and the band a modal lays over it.

use std::cell::Cell;

use gpui::prelude::*;
use gpui::{App, ElementId, Global, MouseButton, Pixels, Window, WindowControlArea};

/// Whether the system zooms the window on a double-click of a drag area by itself. Windows does,
/// since a drag area answers its hit test as the caption.
const SYSTEM_ZOOMS: bool = cfg!(target_os = "windows");

/// Where the title bar draws Windows' own caption buttons, so a modal laid over the window can
/// leave them working. The title bar sets it each time it draws; nothing set means no buttons.
#[derive(Clone, Copy, Default)]
pub struct CaptionButtons {
    /// Whether the buttons stand at the start of the bar rather than its end, or `None` when the
    /// bar draws none of Windows' kind.
    pub leading: Option<bool>,
}

impl Global for CaptionButtons {}

impl CaptionButtons {
    /// Records where the title bar draws the caption buttons, or `None` when it draws none.
    pub fn set(leading: Option<bool>, cx: &mut App) {
        cx.set_global(Self { leading });
    }

    /// Whether the buttons lead, and how wide they stand in a bar `height` tall, or `None` when
    /// the bar draws none. Each button is as wide as the bar is tall.
    pub fn room(height: Pixels, window: &Window, cx: &App) -> Option<(bool, Pixels)> {
        let leading = cx.try_global::<Self>()?.leading?;
        let supported = window.window_controls();
        let count = 1 + usize::from(supported.minimize) + usize::from(supported.maximize);
        Some((leading, height * count as f32))
    }
}

/// Makes an element a handle that moves the window, as the title bar is: pressing it and moving
/// moves the window, and a double-click zooms it where the system leaves that to the app. On
/// Windows the system answers the press itself, since the element marks a drag area.
pub trait WindowDrag: InteractiveElement + Sized {
    /// Wires the drag, keeping whether the press is held under `key`, which must stay the same
    /// from frame to frame.
    fn window_drag(self, key: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> Self {
        let grabbed = window.use_keyed_state(key.into(), cx, |_, _| Cell::new(false));
        let (press, release, away, moved) =
            (grabbed.clone(), grabbed.clone(), grabbed.clone(), grabbed);
        self.window_control_area(WindowControlArea::Drag)
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                match event.click_count {
                    1 => press.read(cx).set(true),
                    2 if !SYSTEM_ZOOMS && window.is_resizable() => zoom(window),
                    _ => {}
                }
            })
            .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                release.read(cx).set(false)
            })
            .on_mouse_down_out(move |_, _, cx| away.read(cx).set(false))
            .on_mouse_move(move |_, window, cx| {
                let held = moved.read(cx);
                if held.get() {
                    held.set(false);
                    window.start_window_move();
                }
            })
    }
}

impl<E: InteractiveElement> WindowDrag for E {}

/// Runs the title bar's double-click action. macOS performs the action set in System Settings;
/// the window zooms everywhere else, since there is no such preference.
fn zoom(window: &Window) {
    #[cfg(target_os = "macos")]
    window.titlebar_double_click();
    #[cfg(not(target_os = "macos"))]
    window.zoom_window();
}
