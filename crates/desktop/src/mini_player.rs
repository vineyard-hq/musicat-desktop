//! The mini player is a companion to the workspace. It never takes ownership of
//! the media session, saved window bounds, tray restore target or quit guard.

use gpui::{
    App, AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions,
};
use ui::ActiveTheme as _;
use views::MiniPlayer;

/// Set while the mini player is being opened, which gpui does on the app's next turn, so a
/// second toggle in the same turn does not open another.
struct Opening;

impl gpui::Global for Opening {}

/// Dismiss only the companion, leaving the workspace and playback untouched.
pub(crate) fn close(cx: &mut App) -> bool {
    let Some(handle) = cx
        .windows()
        .into_iter()
        .find(|w| w.downcast::<MiniPlayer>().is_some())
    else {
        return false;
    };
    handle
        .update(cx, |_, window, _| window.remove_window())
        .is_ok()
}

/// Return to the workspace even if it was closed into the tray.
pub(crate) fn restore(cx: &mut App) {
    close(cx);
    crate::show_window(cx);
}

/// Open without activating the window. On Windows only PopUp carries the
/// topmost tool-window styles. On other platforms use a managed floating panel.
pub(crate) fn toggle(cx: &mut App) {
    if close(cx) || cx.has_global::<Opening>() {
        return;
    }
    cx.set_global(Opening);
    let display = crate::main_window(cx)
        .and_then(|main| {
            main.update(cx, |_, window, cx| window.display(cx))
                .ok()
                .flatten()
        })
        .or_else(|| cx.active_display())
        .or_else(|| cx.primary_display());
    let display_id = display.as_ref().map(|display| display.id());
    let settings = state::Musicat::global(cx).settings.read(cx);
    // The platform places the window in its own points, which the interface scale enlarges.
    let zoom = settings.interface_scale();
    let size = MiniPlayer::size(cx).map(|side| side * zoom);
    let mut bounds = Bounds::centered(display_id, size, cx);
    if let Some(display) = display {
        let area = display.visible_bounds();
        bounds.origin.x =
            area.origin.x + (area.size.width - size.width).max(gpui::Pixels::ZERO) / 2.;
        bounds.origin.y = area.origin.y + cx.theme().metrics.pad * 2. * zoom;
    }
    let options = WindowOptions {
        frame_interval: settings.frame_cap(),
        inactive_frame_interval: settings.battery_saver(),
        low_power_frame_interval: None,
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        focus: false,
        titlebar: None,
        kind: match cfg!(windows) {
            true => WindowKind::PopUp,
            false => WindowKind::Floating,
        },
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        window_decorations: Some(gpui::WindowDecorations::Client),
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(crate::assets::app_id().into()),
        ..Default::default()
    };
    let opening = cx.open_window(options, move |window, cx| {
        #[cfg(target_os = "macos")]
        keep_panel_visible(window);
        window.set_rem_size(cx.theme().font_size);
        window.set_zoom(zoom, cx);
        cx.new(|cx| MiniPlayer::new(resize, cx))
    });
    cx.spawn(async move |cx| {
        let opened = opening.await;
        cx.update(|cx| cx.remove_global::<Opening>());
        if let Err(error) = opened {
            log::warn!("mini player: cannot open window: {error:#}");
        }
    })
    .detach();
}

/// Change the tray height without raising or activating the player over another app.
#[cfg(windows)]
fn resize(
    window: &mut gpui::Window,
    size: gpui::Size<gpui::Pixels>,
    cx: &mut App,
) -> gpui::Task<bool> {
    use raw_window_handle::RawWindowHandle;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
    };
    let popup = window.window_handle();
    // SetWindowPos synchronously sends WM_SIZE. Release GPUI's app borrow before
    // calling it, and read the live handle only after the foreground task starts.
    cx.spawn(async move |cx| {
        let Ok(Some((handle, scale))) = popup.update(cx, |_, window, _| {
            let RawWindowHandle::Win32(handle) =
                raw_window_handle::HasWindowHandle::window_handle(window)
                    .ok()?
                    .as_raw()
            else {
                return None;
            };
            Some((handle.hwnd, window.scale_factor()))
        }) else {
            return false;
        };
        let hwnd = handle.get() as *mut _;
        let mut frame = RECT::default();
        let mut client = RECT::default();
        let pixels = |length: gpui::Pixels| (f32::from(length) * scale).round() as i32;
        // SAFETY: the HWND was obtained on this UI thread with no yield before
        // use. Both RECTs remain writable throughout their respective calls.
        let ok = unsafe {
            if GetWindowRect(hwnd, &mut frame) == 0 || GetClientRect(hwnd, &mut client) == 0 {
                log::warn!(
                    "mini player: cannot measure window: {}",
                    std::io::Error::last_os_error()
                );
                return false;
            }
            let width =
                pixels(size.width) + (frame.right - frame.left) - (client.right - client.left);
            let height =
                pixels(size.height) + (frame.bottom - frame.top) - (client.bottom - client.top);
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mut top = frame.top;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                top = top.min(info.rcWork.bottom - height).max(info.rcWork.top);
            }
            let flags = match top == frame.top {
                true => SWP_NOMOVE,
                false => 0,
            };
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                frame.left,
                top,
                width,
                height,
                flags | SWP_NOACTIVATE | SWP_NOZORDER,
            ) != 0
        };
        if !ok {
            log::warn!(
                "mini player: cannot resize tray: {}",
                std::io::Error::last_os_error()
            );
        }
        ok
    })
}

#[cfg(not(windows))]
fn resize(
    window: &mut gpui::Window,
    size: gpui::Size<gpui::Pixels>,
    cx: &mut App,
) -> gpui::Task<bool> {
    window.defer(cx, move |window, _| window.resize(size));
    gpui::Task::ready(true)
}

/// Floating panels should remain visible while another application has focus.
#[cfg(target_os = "macos")]
fn keep_panel_visible(window: &gpui::Window) {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(RawWindowHandle::AppKit(handle)) =
        HasWindowHandle::window_handle(window).map(|handle| handle.as_raw())
    else {
        return;
    };
    // SAFETY: GPUI owns this live view and creates the panel on the main thread.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    if let Some(panel) = view.window() {
        panel.setHidesOnDeactivate(false);
    }
}
