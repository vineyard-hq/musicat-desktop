use gpui::{App, Context, Global, Menu, MenuItem, OsAction, Window};
use i18n::t;
use input::{
    CloseWindow, CycleRepeat, DecreaseFontSize, Hide, HideOthers, IncreaseFontSize, MinimizeWindow,
    OpenSettings, Quit, Redo, Refresh, ResetFontSize, SeekBack, SeekForward, ShowAll, SignOut,
    SongNext, SongPrevious, TogglePlayback, ToggleRepeat, ToggleShuffle, Undo, VolumeDown,
    VolumeUp, ZoomWindow,
};
use music::ItemId;
use router::Destination;
use state::{AppSettings, Equalizer, Musicat, Shelf};
use ui::{ActiveTheme as _, Copy, Cut, Look, Paste, SelectAll, Theme};

/// How far one font size shortcut moves the size, the same step as the buttons in Settings.
const FONT_STEP: f32 = 1.;

/// Present while a tray click closes the window, so Musicat stays in the tray even with close to
/// tray turned off.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct HidingToTray;

impl Global for HidingToTray {}

/// Whether the desktop hosts a tray that can bring a windowless process back. It is `None` until
/// a close gets a finished answer from the tray, which may still be asking the session bus.
struct TrayHosted(Option<bool>);

impl Global for TrayHosted {}

/// What a window close request does before the platform removes the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowClose {
    Allow,
    DrainQuit,
}

/// What happens once the last window has closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastWindow {
    HideToTray,
    Quit,
}

/// The state inspected when a window close request arrives.
#[derive(Clone, Copy)]
struct CloseCheck {
    last_window: bool,
    lingers: bool,
    hiding: bool,
    close_to_tray: bool,
    pending_quit: bool,
}

impl CloseCheck {
    /// Whether the close request may remove the window or must keep it open while draining
    /// pending playlist removals at quit.
    fn action(self) -> WindowClose {
        let quits = self.last_window
            && last_window_action(self.lingers, self.hiding, self.close_to_tray)
                == LastWindow::Quit;
        match quits && self.pending_quit {
            true => WindowClose::DrainQuit,
            false => WindowClose::Allow,
        }
    }
}

/// Keeps the last window open while a shutdown drains pending playlist removals, so a failed or
/// slow write never strands the app without a window or tray.
pub fn guard_window_close(window: &Window, cx: &App) {
    window.on_window_should_close(cx, |_, cx| should_close_window(cx));
}

/// Closes the window into the tray. Musicat keeps running whatever the close to tray setting says,
/// since the tray it was hidden from brings it back.
#[cfg(target_os = "linux")]
pub fn hide_to_tray(cx: &mut App) {
    let Some(window) = crate::main_window(cx) else {
        return;
    };
    cx.set_global(HidingToTray);
    window
        .update(cx, |_, window, _| window.remove_window())
        .ok();
}

/// Registers the app's actions and what happens when windows close. `tray` says whether a tray
/// icon was made, without which Musicat never lingers windowless.
pub fn register(tray: bool, show: impl Fn(&mut App) + 'static, cx: &mut App) {
    bind_keys(cx);
    cx.set_global(TrayHosted(match tray {
        true => None,
        false => Some(false),
    }));
    ui::set_window_close_guard(should_close_window, cx);
    Musicat::on_quit_cancelled(show, cx);

    cx.on_action(|_: &Quit, cx: &mut App| state::Musicat::quit(cx));
    cx.on_action(|_: &Hide, cx: &mut App| cx.hide());
    cx.on_action(|_: &HideOthers, cx: &mut App| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx: &mut App| cx.unhide_other_apps());

    cx.on_action(|_: &input::ToggleMiniPlayer, cx| cx.defer(crate::mini_player::toggle));
    cx.on_action(|_: &input::RestorePlayer, cx| cx.defer(crate::mini_player::restore));

    cx.on_window_closed(move |cx, closed| {
        if crate::main_window(cx).is_none_or(|main| main.window_id() != closed) {
            if cx.windows().is_empty() {
                ui::clear_artwork_cache(cx);
            }
            return;
        }
        cx.remove_global::<crate::MainWindow>();
        // A companion can stay open after the workspace closes into the tray.
        // The workspace alone owns fullscreen and the display wake lock.
        Musicat::global(cx).wake.clone().update(cx, |wake, cx| {
            wake.set_focused(false, cx);
            wake.set_fullscreen(false, cx);
        });
        let hiding = cx.has_global::<HidingToTray>();
        if hiding {
            cx.remove_global::<HidingToTray>();
        }
        let close_to_tray = Musicat::global(cx).settings.read(cx).close_to_tray();
        // the tray is asked only when the window is to hide into it
        let lingers = (hiding || close_to_tray) && lingers(hiding, cx);
        match last_window_action(lingers, hiding, close_to_tray) {
            LastWindow::HideToTray => {
                if cx.windows().is_empty() {
                    ui::clear_artwork_cache(cx);
                }
                crate::dock::show(false);
            }
            LastWindow::Quit => state::Musicat::quit(cx),
        }
    })
    .detach();

    cx.on_action(|_: &SignOut, cx: &mut App| {
        let session = Musicat::global(cx).session.clone();
        session.update(cx, |session, cx| session.sign_out(cx));
    });

    // Root handles Refresh whenever a window is open; this runs only without one (the macOS menu).
    cx.on_action(
        |_: &Refresh, cx: &mut App| match router::trail(cx).read(cx).current() {
            Destination::History => {
                let history = Musicat::global(cx).history.clone();
                history.update(cx, |history, cx| history.refresh(cx));
            }
            Destination::Releases => {
                let releases = Musicat::global(cx).releases.clone();
                releases.update(cx, |releases, cx| {
                    if !releases.is_loading() {
                        releases.reload(cx);
                    }
                });
            }
            at if !at.refreshes() => {}
            at => {
                let library = Musicat::global(cx).library.clone();
                library.update(cx, |library, cx| match at {
                    // a route keeps its id as text, read back here
                    Destination::Album(id) | Destination::Playlist(id) => {
                        library.refresh(Shelf::of(&ItemId::read(id.as_ref())), cx)
                    }
                    Destination::Library(_) => {
                        library.refresh(Shelf::Streaming, cx);
                        library.refresh(Shelf::Local, cx);
                    }
                    _ => library.refresh(Shelf::Streaming, cx),
                });
            }
        },
    );

    cx.on_action(|_: &TogglePlayback, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.toggle_play(cx));
    });

    cx.on_action(|_: &SongPrevious, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.previous(cx));
    });

    cx.on_action(|_: &SongNext, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.next(cx));
    });

    cx.on_action(|_: &VolumeUp, cx: &mut App| nudge_volume(cx, 1));
    cx.on_action(|_: &VolumeDown, cx: &mut App| nudge_volume(cx, -1));
    cx.on_action(|_: &SeekBack, cx: &mut App| skip(cx, false));
    cx.on_action(|_: &SeekForward, cx: &mut App| skip(cx, true));

    cx.on_action(|_: &ToggleShuffle, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.toggle_shuffle(cx));
    });

    cx.on_action(|_: &ToggleRepeat, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.toggle_repeat(cx));
    });

    cx.on_action(|_: &CycleRepeat, cx: &mut App| {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.cycle_repeat(cx));
    });

    cx.on_action(|_: &Undo, cx: &mut App| edit_equalizer(cx, Equalizer::undo));
    cx.on_action(|_: &Redo, cx: &mut App| edit_equalizer(cx, Equalizer::redo));

    cx.on_action(|_: &IncreaseFontSize, cx: &mut App| {
        change_font_size(cx, |settings, cx| {
            settings.set_font_size(settings.font_size() + FONT_STEP, cx)
        });
    });

    cx.on_action(|_: &DecreaseFontSize, cx: &mut App| {
        change_font_size(cx, |settings, cx| {
            settings.set_font_size(settings.font_size() - FONT_STEP, cx)
        });
    });

    cx.on_action(|_: &ResetFontSize, cx: &mut App| {
        change_font_size(cx, |settings, cx| settings.reset_font_size(cx));
    });

    cx.set_menus(menus());
}

/// Binds every key, with the shortcuts the user chose in settings, and binds them again whenever
/// those choices change, from settings or from a hand edit of `settings.toml`. The observer
/// clears every binding first, so it rebuilds the fixed ones too.
fn bind_keys(cx: &mut App) {
    let settings = Musicat::global(cx).settings.clone();
    let mut bound = settings.read(cx).keybinds().clone();
    cx.bind_keys(input::bindings(&bound, cx));
    cx.observe(&settings, move |settings, cx| {
        let chosen = settings.read(cx).keybinds();
        if *chosen == bound {
            return;
        }
        bound = chosen.clone();
        cx.clear_key_bindings();
        cx.bind_keys(input::bindings(&bound, cx));
        // the macOS menu bar reads its key equivalents when the menus are set
        cx.set_menus(menus());
    })
    .detach();
}

/// The menu bar. Only macOS draws one, so only macOS gets the Edit and Window menus and the
/// application-menu items Cocoa users expect; the other platforms keep the one Musicat menu.
fn menus() -> Vec<Menu> {
    let app = match cfg!(target_os = "macos") {
        true => vec![
            MenuItem::action(t!("app-settings"), OpenSettings),
            MenuItem::separator(),
            MenuItem::action(t!("app-refresh"), Refresh),
            MenuItem::action(t!("app-sign-out"), SignOut),
            MenuItem::separator(),
            MenuItem::action(t!("app-hide"), Hide),
            MenuItem::action(t!("app-hide-others"), HideOthers),
            MenuItem::action(t!("app-show-all"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(t!("app-quit"), Quit),
        ],
        false => vec![
            MenuItem::action(t!("app-refresh"), Refresh),
            MenuItem::action(t!("app-sign-out"), SignOut),
            MenuItem::separator(),
            MenuItem::action(t!("app-quit"), Quit),
        ],
    };
    let mut menus = vec![Menu {
        name: state::APP_NAME.into(),
        disabled: false,
        items: app,
    }];
    if cfg!(target_os = "macos") {
        menus.push(Menu {
            name: t!("app-edit"),
            disabled: false,
            items: vec![
                MenuItem::os_action(t!("common-cut"), Cut, OsAction::Cut),
                MenuItem::os_action(t!("common-copy"), Copy, OsAction::Copy),
                MenuItem::os_action(t!("common-paste"), Paste, OsAction::Paste),
                MenuItem::os_action(t!("app-select-all"), SelectAll, OsAction::SelectAll),
            ],
        });
        menus.push(Menu {
            name: t!("app-window"),
            disabled: false,
            items: vec![
                MenuItem::action(t!("app-close-window"), CloseWindow),
                MenuItem::action(t!("mini-player-toggle"), input::ToggleMiniPlayer),
                MenuItem::action(t!("app-minimize"), MinimizeWindow),
                MenuItem::action(t!("app-zoom"), ZoomWindow),
            ],
        });
    }
    menus
}

/// Turns the volume by `steps` notches, the same step the volume wheel takes.
fn nudge_volume(cx: &mut App, steps: i8) {
    let playback = Musicat::global(cx).playback.clone();
    playback.update(cx, |playback, cx| playback.nudge_volume(steps, cx));
}

/// Moves 5 seconds forward or back through the track, the same step as the media keys.
fn skip(cx: &mut App, forward: bool) {
    let playback = Musicat::global(cx).playback.clone();
    playback.update(cx, |playback, cx| playback.skip(forward, cx));
}

/// Runs `edit` on the equalizer while its screen is the one shown, the only place undo applies.
fn edit_equalizer(cx: &mut App, edit: fn(&mut Equalizer, &mut Context<Equalizer>)) {
    if router::trail(cx).read(cx).current() == Destination::Equalizer {
        let equalizer = Musicat::global(cx).equalizer.clone();
        equalizer.update(cx, edit);
    }
}

/// Applies `change` to the saved font size and redraws with it, keeping the cover tint the
/// theme already wears so a shortcut does not undo the adaptive palette.
fn change_font_size(
    cx: &mut App,
    change: impl FnOnce(&mut AppSettings, &mut Context<AppSettings>),
) {
    let settings = Musicat::global(cx).settings.clone();
    settings.update(cx, change);
    let (tint, tint_secondary) = (cx.theme().tint, cx.theme().tint_secondary);
    let (look, overrides) = {
        let settings = settings.read(cx);
        (
            Look {
                tint,
                tint_secondary,
                ..settings.look()
            },
            settings.theme_overrides(),
        )
    };
    Theme::set(look, &overrides, cx);
}

/// Evaluates an OS close request on a live window, starting the quit drain without removing the
/// final window when pending playlist removals must finish first.
fn should_close_window(cx: &mut App) -> bool {
    // Only the workspace installs the close guard. The mini player never keeps a quit pending.
    let last_window = cx
        .windows()
        .iter()
        .filter(|window| window.downcast::<views::MiniPlayer>().is_none())
        .count()
        <= 1;
    let hiding = cx.has_global::<HidingToTray>();
    let close_to_tray = Musicat::global(cx).settings.read(cx).close_to_tray();
    // The icon is meant to be in the tray but the shell does not hold it, as while Explorer
    // restarts: closing would either quit what is playing or leave nothing to come back from,
    // so the window goes down to the taskbar instead and the icon is put back for the next
    // close.
    if minimizes(
        last_window,
        close_to_tray,
        hiding,
        crate::tray::presence(cx),
    ) {
        crate::tray::renew(cx);
        cx.defer(|cx| {
            if let Some(window) = crate::main_window(cx) {
                window
                    .update(cx, |_, window, _| window.minimize_window())
                    .ok();
            }
        });
        return false;
    }
    let check = CloseCheck {
        last_window,
        // only a last window that is to hide asks, so no other close waits on the tray
        lingers: last_window && (hiding || close_to_tray) && lingers(hiding, cx),
        hiding,
        close_to_tray,
        pending_quit: Musicat::has_pending_quit(cx),
    };
    match check.action() {
        WindowClose::Allow => true,
        WindowClose::DrainQuit => {
            Musicat::quit(cx);
            false
        }
    }
}

/// Whether Musicat may keep running once its last window closes, which it only does when the
/// desktop has a tray to bring it back from and the shell holds Musicat's icon in it. A close
/// from a tray click (`hiding`) proves there is one. Otherwise an icon the tray icon setting
/// took out, or one the shell does not hold, means no, and then the tray is asked, a pending
/// answer counts as no for this close, and only a finished answer is kept.
fn lingers(hiding: bool, cx: &mut App) -> bool {
    let Some(TrayHosted(hosted)) = cx.try_global::<TrayHosted>() else {
        return false;
    };
    if hiding {
        return true;
    }
    if crate::tray::presence(cx) != crate::tray::Presence::Shown {
        return false;
    }
    if let Some(hosted) = *hosted {
        return hosted;
    }
    let Some(hosted) = crate::tray::hosted() else {
        return false;
    };
    cx.set_global(TrayHosted(Some(hosted)));
    hosted
}

/// Whether a close request turns into a minimize: the last window closing into a tray whose
/// icon the shell does not hold just now (`Unsure`). A held icon lets it hide into the tray, and
/// an icon turned off lets it quit.
fn minimizes(
    last_window: bool,
    close_to_tray: bool,
    hiding: bool,
    presence: crate::tray::Presence,
) -> bool {
    last_window && close_to_tray && !hiding && presence == crate::tray::Presence::Unsure
}

/// Decides what runs once the last window has closed.
fn last_window_action(lingers: bool, hiding: bool, close_to_tray: bool) -> LastWindow {
    match lingers && (hiding || close_to_tray) {
        true => LastWindow::HideToTray,
        false => LastWindow::Quit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::Presence;

    #[test]
    fn a_close_into_a_tray_that_lost_the_icon_minimizes_instead() {
        // Explorer restarting, or the icon refused at launch: neither quit nor vanish
        assert!(minimizes(true, true, false, Presence::Unsure));
        // the icon is there: hide into the tray as always
        assert!(!minimizes(true, true, false, Presence::Shown));
        // the icon or the background option is off: the close quits
        assert!(!minimizes(true, true, false, Presence::Off));
        assert!(!minimizes(true, false, false, Presence::Unsure));
        // another window stays, or a tray click hid the window
        assert!(!minimizes(false, true, false, Presence::Unsure));
        assert!(!minimizes(true, true, true, Presence::Unsure));
    }

    #[test]
    fn closing_last_window_without_tray_keeps_window_while_draining_quit() {
        let check = CloseCheck {
            last_window: true,
            lingers: false,
            hiding: false,
            close_to_tray: true,
            pending_quit: true,
        };
        assert_eq!(check.action(), WindowClose::DrainQuit);
        assert_eq!(last_window_action(false, false, true), LastWindow::Quit);
    }

    #[test]
    fn normal_quit_without_pending_writes_allows_window_close() {
        let check = CloseCheck {
            last_window: true,
            lingers: false,
            hiding: false,
            close_to_tray: false,
            pending_quit: false,
        };
        assert_eq!(check.action(), WindowClose::Allow);
        assert_eq!(last_window_action(false, false, false), LastWindow::Quit);
    }

    #[test]
    fn hide_to_tray_allows_closing_even_with_pending_writes() {
        let setting = CloseCheck {
            last_window: true,
            lingers: true,
            hiding: false,
            close_to_tray: true,
            pending_quit: true,
        };
        assert_eq!(setting.action(), WindowClose::Allow);
        assert_eq!(
            last_window_action(true, false, true),
            LastWindow::HideToTray
        );

        let tray_click = CloseCheck {
            last_window: true,
            lingers: true,
            hiding: true,
            close_to_tray: false,
            pending_quit: true,
        };
        assert_eq!(tray_click.action(), WindowClose::Allow);
        assert_eq!(
            last_window_action(true, true, false),
            LastWindow::HideToTray
        );
    }

    #[test]
    fn closing_with_close_to_tray_off_keeps_last_window_while_draining_quit() {
        let check = CloseCheck {
            last_window: true,
            lingers: true,
            hiding: false,
            close_to_tray: false,
            pending_quit: true,
        };
        assert_eq!(check.action(), WindowClose::DrainQuit);
        assert_eq!(last_window_action(true, false, false), LastWindow::Quit);
    }

    #[test]
    fn closing_non_last_window_is_never_blocked() {
        let check = CloseCheck {
            last_window: false,
            lingers: false,
            hiding: false,
            close_to_tray: false,
            pending_quit: true,
        };
        assert_eq!(check.action(), WindowClose::Allow);
    }
}
