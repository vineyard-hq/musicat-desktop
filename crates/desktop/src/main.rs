#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
#[cfg(windows)]
mod app_icon;
#[macro_use]
mod assets;
mod console;
mod dock;
#[cfg(target_os = "macos")]
mod gestures;
mod http;
mod logging;
mod memory;
mod mini_player;
mod single;
#[cfg(windows)]
mod thumbbar;
mod tray;
#[cfg(windows)]
mod window_title;
#[cfg(target_os = "linux")]
mod x11_icon;

use std::path::PathBuf;
use std::process::{ExitCode, exit};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cli::commands::CommandType;
use gpui::{
    App, AppContext as _, Bounds, Pixels, QuitMode, Size, TitlebarOptions, WindowBounds,
    WindowOptions, px, size,
};
use music::LyricsProvider;
use music::link::Linked;
use router::{Destination, Screen};
use state::{Musicat, Opened, Outcome, Toasts};
use ui::ActiveTheme as _;
use ui::ThemeKind;
use views::Root;

const LEAST_SIZE: Size<Pixels> = size(px(480.), px(400.));
const FIRST_SIZE: Size<Pixels> = size(px(920.), px(640.));
/// Some file managers launch a fresh process per selected file instead of one with every path,
/// so a multi-file "Open With" arrives here as several single-file hand-offs within milliseconds
/// of each other. The first one plays at once and the rest join its queue. This is how long the
/// burst has to stay quiet before it's considered over, so every file lands in one queue
/// instead of racing the others in.
const OPEN_COALESCE: Duration = Duration::from_millis(250);
/// The hidden argument the Nix settings helper checks a settings file with.
const CHECK_SETTINGS: &str = "--check-settings";
/// What a settings check prints when Musicat reads the file, which the helper waits to see.
const SETTINGS_READ: &str = "musicat: settings read";

fn main() -> ExitCode {
    memory::tune();
    // The Nix settings helper asks whether a settings file reads before it writes one. It runs
    // before the instance, the log, the socket and any window, so it never starts a Musicat.
    if let Some(code) = check_settings() {
        return code;
    }
    if let Some(code) = webview::probed() {
        exit(code);
    }
    // A command for the running Musicat is sent and answered here, without a log file, a
    // runtime or a window. Older macOS adds a `-psn_` argument to a Finder launch.
    let args = std::env::args_os()
        .filter(|arg| !arg.to_string_lossy().starts_with("-psn_"))
        .collect();
    let command = cli::parse(args, state::version());
    if !matches!(command, Ok(CommandType::Launch(_))) {
        console::attach();
    }
    // Which instance this is, before any folder or the instance pipe is touched. A name that is
    // not valid stops the process here, so it can never fall back to the person's own data.
    let instance = instance::Instance::current();
    let args = match command {
        Ok(CommandType::Launch(items)) => items,
        Ok(CommandType::Local(local)) => return cli::local(local),
        Ok(CommandType::Remote(request, format)) => match single::connect(request.streams()) {
            Ok(mut stream) => return cli::run(&mut stream, &request, format),
            // `musicat play <files>` with no Musicat running starts one with the files, as
            // `musicat <file>` does, and lets the terminal go.
            Err(_) => match request.launches() {
                Some(items) => {
                    console::detach();
                    items
                }
                None => return cli::not_running(),
            },
        },
        Err(refusal) => return refusal.exit(),
    };
    logging::init();
    log::info!("musicat: running as instance {}", instance.folder());

    let (sender, mut links) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    let (asked, mut commands) = tokio::sync::mpsc::unbounded_channel::<single::Asked>();
    let _socket = match single::claim(&args, sender.clone(), asked) {
        single::Instance::First(socket) => socket,
        single::Instance::Running => {
            return ExitCode::SUCCESS;
        }
        single::Instance::Failed => exit(1),
    };
    // Only the instance that owns the socket may replace Musicat, never a hand-off to one that runs.
    if state::start_staged(!args.is_empty()) {
        return ExitCode::SUCCESS;
    }
    // reqwest is built without a crypto provider, so a client built before this line panics.
    // Every client uses ring from here on. A second install only means another crate got there
    // first.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let io = match state::Io::new() {
        Ok(io) => io,
        Err(error) => {
            eprintln!("musicat: cannot start runtime: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    // Every run signs in to the Musicat account in the browser. An override of the client or API
    // that cannot be used stops the launch rather than quietly signing in elsewhere.
    let browser = match identity::Config::configured() {
        Ok(config) => config,
        Err(error) => {
            log::error!("musicat: cannot configure the musicat sign-in: {error:#}");
            eprintln!("musicat: cannot configure the musicat sign-in: {error:#}");
            return ExitCode::FAILURE;
        }
    };

    let app = gpui_platform::application()
        .with_assets(assets::Assets)
        .with_http_client(Arc::new(http::Client::new(io.handle())));
    let opened_urls_sender = sender.clone();
    app.on_open_urls(move |opened| {
        opened_urls_sender.send(opened).ok();
    });
    app.on_reopen(show_window);

    app.run(move |cx: &mut App| {
        #[cfg(target_os = "macos")]
        dock::install_icon();
        if let Err(error) = assets::Assets.load_fonts(cx) {
            log::error!("musicat: cannot load bundled fonts: {error:#}");
        }

        let database = storage::Database::standard();
        let youtube = Arc::new(youtube::YouTubeProvider::new());
        let catalog = youtube.clone();
        let playback = youtube.clone();
        let linked = music::MusicProvider::linked(youtube.as_ref());
        let soundcloud_search = Arc::new(AtomicBool::new(true));
        let musicat = Arc::new(
            musicat::BrowserProvider::new(
                browser,
                browser_pages,
                Arc::new(move || {
                    let mut session = catalog.public_session();
                    session.features = soundcloud::register(session.features);
                    session
                }),
                Arc::new(move |account, left, online| {
                    playback.scoped_guest_playback(
                        music::MUSICAT_ACCOUNT,
                        account.to_owned(),
                        left,
                        online,
                    )
                }),
            )
            .with_soundcloud_search(soundcloud_search.clone())
            .with_linked(linked),
        );
        let online_lyrics = musicat.online_lyrics();
        let providers: Vec<Arc<dyn music::MusicProvider>> = vec![youtube, musicat];
        let local_provider: Arc<dyn music::MusicProvider> = Arc::new(local::LocalProvider::new(
            dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(instance::Instance::current().folder()),
            database.clone(),
            storage::Cache::standard(),
        ));
        let mut lyrics: Vec<Arc<dyn LyricsProvider>> = vec![
            Arc::new(local::LocalLyrics),
            Arc::new(musicat::MusicatLyrics::new()),
        ];
        // A sign-in override neither receives lyrics traffic nor contacts production
        // on a developer's behalf. Tests inject their loopback service directly.
        if let Some(online) = online_lyrics {
            lyrics.push(Arc::new(online));
        }
        state::init(
            cx,
            io,
            database,
            providers,
            local_provider,
            lyrics,
            import_sources::all(music::tls::client()),
        );
        let settings = Musicat::global(cx).settings.clone();
        soundcloud_search.store(settings.read(cx).include_soundcloud(), Ordering::Relaxed);
        cx.observe(&settings, move |settings, cx| {
            soundcloud_search.store(settings.read(cx).include_soundcloud(), Ordering::Relaxed);
        })
        .detach();
        #[cfg(target_os = "windows")]
        state::install_rounded_window_hook(set_corner_preference, cx);
        #[cfg(target_os = "macos")]
        state::install_rounded_window_hook(set_toolbar_style, cx);
        let startup = Musicat::global(cx).settings.read(cx).startup().to_owned();
        let start = Screen::from_id(&startup)
            .unwrap_or(Screen::Home)
            .destination();
        router::init(start, cx);
        let (look, overrides, language, pack, stillness, pace, remembered) = {
            let settings = Musicat::global(cx).settings.read(cx);
            (
                settings.look(),
                settings.theme_overrides(),
                settings.language().to_owned(),
                settings.icons().to_owned(),
                settings.stillness(),
                settings.pace(),
                settings.system_theme(),
            )
        };
        i18n::set(i18n::resolve(&language));
        icons::set(&pack);
        ui::motion::apply(stillness, pace, cx);
        ui::refresh_primary_paste(cx);
        // linux answers late
        let reported = match cfg!(any(target_os = "linux", target_os = "freebsd")) {
            true => None,
            false => Some(ThemeKind::reported(cx)),
        };
        ThemeKind::assume(reported.unwrap_or(remembered));
        if let Some(reported) = reported.filter(|reported| *reported != remembered) {
            Musicat::global(cx)
                .settings
                .clone()
                .update(cx, |settings, cx| settings.set_system_theme(reported, cx));
        }
        ui::Theme::init(look, &overrides, cx);
        ui::set_artwork_variants(youtube::YouTubeProvider::thumbnail_at, cx);

        let tray_icon = tray::install(show_window, toggle_window, cx);
        // The last-window handler drains pending playlist removals before quitting.
        cx.set_quit_mode(QuitMode::Explicit);
        actions::register(tray_icon, show_window, cx);
        #[cfg(target_os = "macos")]
        gestures::install(cx);
        memory::watch(cx);

        open_window(cx);
        assets::Assets.load_late_fonts(cx);
        let session = Musicat::global(cx).session.clone();
        session.update(cx, |session, cx| session.restore(cx));

        // A cold launch with files or links goes through the same batch a hot hand-off uses, now
        // that state exists to open them into. A link waits there for its provider to sign in.
        cx.subscribe(
            &Musicat::global(cx).links.clone(),
            |_, opened: &Opened, cx| {
                if let Some(destination) = destination(&opened.0) {
                    router::navigate(destination, cx);
                }
            },
        )
        .detach();
        if !args.is_empty() {
            sender.send(args.clone()).ok();
        }

        // Commands skip the open batching, since nothing arrives in bursts there.
        let control = Musicat::global(cx).control.clone();
        cx.spawn(async move |cx| {
            while let Some(asked) = commands.recv().await {
                match asked {
                    single::Asked::Once(request, accepted, reply) => {
                        control.update(cx, |control, cx| {
                            control.answer(request, accepted, reply, cx)
                        });
                    }
                    single::Asked::Watch(watch, sink) => {
                        control.update(cx, |control, cx| control.watch(watch, sink, cx));
                    }
                    // as the Quit action does, so the app saves its state on the way out
                    single::Asked::Quit(reply) => {
                        cx.update(|cx| answer_quit(reply, cx));
                    }
                }
            }
        })
        .detach();

        cx.spawn(async move |cx| {
            let mut pending: Vec<String> = Vec::new();
            while let Some(items) = links.recv().await {
                // The first hand-off acts at once, the rest of the burst joins the queue.
                cx.update(|cx| follow(&items, false, cx));
                loop {
                    cx.background_executor().timer(OPEN_COALESCE).await;
                    let mut more = false;
                    while let Ok(items) = links.try_recv() {
                        pending.extend(items);
                        more = true;
                    }
                    if !more {
                        break;
                    }
                    let batch = std::mem::take(&mut pending);
                    cx.update(|cx| follow(&batch, true, cx));
                }
            }
        })
        .detach();

        cx.activate(true);
    });
    ExitCode::SUCCESS
}

/// Answers an IPC `musicat quit` once shutdown decides whether pending removals allow exiting.
fn answer_quit(reply: single::QuitReply, cx: &mut App) {
    let (reply, flushed) = reply.into_parts();
    state::Musicat::quit_with(
        move |outcome| {
            let _ = reply.send(quit_reply(outcome));
        },
        flushed,
        cx,
    );
}

/// Maps a quit outcome to the CLI wire reply.
fn quit_reply(outcome: state::QuitOutcome) -> cli::wire::Reply {
    match outcome {
        state::QuitOutcome::Proceed => cli::wire::Reply::Done,
        state::QuitOutcome::Cancelled => {
            cli::wire::Reply::Failed(cli::wire::Failure::QuitCancelled)
        }
    }
}

/// Opens what a launch or a hand-off passed: a provider's link opens on that provider, and
/// anything else is read as a file to play. The first batch of an open starts playing at once,
/// later batches of the same open join its queue. An address no provider knows is refused with
/// a toast rather than tried as a file.
fn follow(items: &[String], tail: bool, cx: &mut App) {
    if !tail {
        show_window(cx);
    }
    let links = Musicat::global(cx).links.clone();
    let mut paths: Vec<PathBuf> = Vec::new();
    for item in items {
        if links.update(cx, |links, cx| links.open(item, cx)) {
            continue;
        }
        match cli::item::is_address(item) {
            true => Toasts::show(Outcome::Failed, "toast-link-unreadable", cx),
            false => paths.push(cli::item::local_path(item)),
        }
    }
    if !tail
        && !paths.is_empty()
        && Musicat::global(cx)
            .settings
            .read(cx)
            .now_playing_on_file_open()
    {
        router::navigate(Destination::Fullscreen, cx);
    }
    if !paths.is_empty() {
        let playback = Musicat::global(cx).playback.clone();
        playback.update(cx, |playback, cx| playback.open_paths(paths, tail, cx));
    }
}

/// The text of the pages the browser lands on when a Musicat sign-in comes back, in the app's
/// language at that moment.
fn browser_pages() -> identity::Pages {
    identity::Pages {
        done: i18n::t!("login-browser-confirmed").to_string(),
        failed: i18n::t!("login-browser-unfinished").to_string(),
    }
}

/// The page a link opens on, for the kinds of link that open a page.
fn destination(linked: &Linked) -> Option<Destination> {
    match linked {
        Linked::Track(id) => Some(Destination::Song(id.clone().into())),
        Linked::Album(id) => Some(Destination::Album(id.clone().into())),
        Linked::Artist(id) => Some(Destination::Artist(id.clone().into())),
        Linked::Playlist(id) => Some(Destination::Playlist(id.clone().into())),
        Linked::User(id) => Some(Destination::User(id.clone().into())),
        Linked::Guest(_) | Linked::Short => None,
    }
}

/// The workspace is the only window that owns tray visibility and the quit guard.
struct MainWindow(gpui::AnyWindowHandle);

impl gpui::Global for MainWindow {}

/// Set while the workspace window is being opened, which gpui does on the app's next turn, so
/// a second request in the same turn does not open another.
struct OpeningMainWindow;

impl gpui::Global for OpeningMainWindow {}

/// Answers `musicat --check-settings <file>`, a hidden argument for the Nix settings helper, or
/// `None` for any other launch. It prints [`SETTINGS_READ`] and succeeds only when Musicat reads
/// the whole file, so a package that predates the argument can never pass for one that checked.
fn check_settings() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != CHECK_SETTINGS {
        return None;
    }
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("musicat: {CHECK_SETTINGS} takes one settings file");
        return Some(ExitCode::from(2));
    };
    let path = PathBuf::from(path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("musicat: cannot read {}: {error}", path.display());
            return Some(ExitCode::FAILURE);
        }
    };
    Some(match state::check_settings(&bytes) {
        Ok(()) => {
            println!("{SETTINGS_READ}");
            ExitCode::SUCCESS
        }
        Err(line) => {
            eprintln!("musicat: cannot read {}, line {line}", path.display());
            ExitCode::FAILURE
        }
    })
}

fn main_window(cx: &App) -> Option<gpui::AnyWindowHandle> {
    cx.try_global::<MainWindow>().map(|main| main.0)
}

fn show_window(cx: &mut App) {
    match main_window(cx) {
        Some(window) => {
            window
                .update(cx, |_, window, _| window.activate_window())
                .ok();
        }
        None => {
            dock::show(true);
            open_window(cx);
        }
    }
    cx.activate(true);
}

/// What a tray click does to the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowAction {
    Show,
    Hide,
}

/// Shows the window when it is hidden, minimized or closed, and hides it when it is visible.
fn toggle_window(cx: &mut App) {
    let visible = main_window(cx)
        .and_then(|window| window.update(cx, |_, window, _| window.is_visible()).ok());
    match window_action(visible) {
        WindowAction::Show => reveal_window(visible, cx),
        WindowAction::Hide => hide_window(cx),
    }
}

/// Brings the window back from the tray. Linux reopens a window that is there but hidden, since a
/// Wayland compositor raises a window only for an activation token the tray never hands over.
fn reveal_window(visible: Option<bool>, cx: &mut App) {
    if cfg!(target_os = "linux") && visible == Some(false) {
        hide_window(cx);
    }
    show_window(cx);
}

/// Linux closes the window into the tray, since a Wayland compositor may not minimize at all.
#[cfg(target_os = "linux")]
fn hide_window(cx: &mut App) {
    actions::hide_to_tray(cx);
}

#[cfg(not(target_os = "linux"))]
fn hide_window(cx: &mut App) {
    if let Some(window) = main_window(cx) {
        window
            .update(cx, |_, window, _| window.minimize_window())
            .ok();
    }
}

/// Picks the action from whether the window is visible, `None` when there is no window.
fn window_action(visible: Option<bool>) -> WindowAction {
    match visible {
        Some(true) => WindowAction::Hide,
        Some(false) | None => WindowAction::Show,
    }
}

fn open_window(cx: &mut App) {
    if cx.has_global::<OpeningMainWindow>() {
        return;
    }
    cx.set_global(OpeningMainWindow);
    let Musicat {
        session,
        library,
        playback,
        queue,
        ..
    } = Musicat::global(cx);
    let (session, library, playback, queue) = (
        session.clone(),
        library.clone(),
        playback.clone(),
        queue.clone(),
    );
    let (placement, display_id) = state::window_placement(LEAST_SIZE, cx)
        .map(|(placement, display_id)| (placement, Some(display_id)))
        .unwrap_or_else(|| {
            (
                WindowBounds::Windowed(Bounds::centered(None, FIRST_SIZE, cx)),
                None,
            )
        });

    let settings = Musicat::global(cx).settings.read(cx);
    let battery_saver = settings.battery_saver();
    let frame_cap = settings.frame_cap();
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let decorations = settings.window_decorations();
    let zoom = settings.interface_scale();
    // AppKit places the buttons in screen points before the window takes its zoom.
    #[cfg(target_os = "macos")]
    let traffic_lights =
        views::traffic_lights(settings, cx.theme().metrics.title_bar, zoom).map(|side| side * zoom);
    #[cfg(not(target_os = "macos"))]
    let traffic_lights = gpui::point(px(9.), px(9.));
    let look = settings.look();
    // A background image covers the window, so it opens opaque to the desktop.
    let backed = settings.background_image().is_some();
    let background = ui::backdrop(look.blur_window, look.transparent && !backed);

    let opening = cx.open_window(
        WindowOptions {
            window_bounds: Some(placement),
            display_id,
            window_background: background,
            titlebar: Some(TitlebarOptions {
                title: Some(state::APP_NAME.into()),
                appears_transparent: true,
                traffic_light_position: Some(traffic_lights),
            }),
            frame_interval: frame_cap,
            inactive_frame_interval: battery_saver,
            // Low Power Mode and power-saver profiles would otherwise cap every frame at 30 fps.
            low_power_frame_interval: None,
            is_movable: true,
            is_resizable: true,
            app_owns_titlebar_drag: true,
            app_id: Some(assets::app_id().into()),
            window_min_size: Some(LEAST_SIZE),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            window_decorations: Some(decorations),
            ..Default::default()
        },
        move |window, cx| {
            #[cfg(target_os = "linux")]
            x11_icon::install(window);
            window.set_rem_size(cx.theme().font_size);
            window.set_zoom(zoom, cx);
            #[cfg(target_os = "windows")]
            set_corner_preference(
                window,
                Musicat::global(cx).settings.read(cx).window_rounding(),
            );
            let handle = platform_handle(window);
            state::attach_remote(handle, cx);
            #[cfg(windows)]
            if let Some(handle) = handle {
                app_icon::install(handle);
                thumbbar::install(window.window_handle().window_id(), handle, cx);
            }
            #[cfg(windows)]
            window_title::install(window.window_handle(), cx);
            cx.set_global(MainWindow(window.window_handle()));
            state::remember_window(window, cx);
            actions::guard_window_close(window, cx);
            cx.new(|cx| Root::new(session, library, playback, queue, window, cx))
        },
    );
    // gpui opens the window on the app's next turn, and Musicat cannot run without it.
    cx.spawn(async move |cx| {
        let opened = opening.await;
        cx.update(|cx| cx.remove_global::<OpeningMainWindow>());
        opened.expect("failed to open window");
    })
    .detach();
}

// DWM only offers two rounded presets (no arbitrary radius), so the four `Rounding` choices
// collapse onto them: `Square` turns rounding off, `Subtle` gets the small radius, and
// `Rounded`/`Round` both get the normal one, since DWM has nothing rounder than that.
#[cfg(target_os = "windows")]
fn set_corner_preference(window: &gpui::Window, rounding: ui::Rounding) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
    };

    let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|handle| handle.as_raw())
    else {
        return;
    };
    let handle = handle.hwnd.get() as *mut std::ffi::c_void;
    let preference: DWM_WINDOW_CORNER_PREFERENCE = match rounding {
        ui::Rounding::Square => DWMWCP_DONOTROUND,
        ui::Rounding::Subtle => DWMWCP_ROUNDSMALL,
        ui::Rounding::Rounded | ui::Rounding::Round => DWMWCP_ROUND,
    };
    unsafe {
        DwmSetWindowAttribute(
            handle,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &preference as *const _ as *const std::ffi::c_void,
            size_of_val(&preference) as u32,
        );
    }
}

/// Sizes the window's corners through the toolbar style, the one control AppKit offers over them:
/// a window without a toolbar gets the smallest radius, a compact toolbar a larger one and a
/// unified toolbar the largest. The toolbar stays empty, so only the frame changes. Before
/// macOS 26 every style shares one radius.
#[cfg(target_os = "macos")]
fn set_toolbar_style(window: &gpui::Window, rounding: ui::Rounding) {
    use objc2::{MainThreadMarker, MainThreadOnly as _};
    use objc2_app_kit::{NSToolbar, NSView, NSWindowToolbarStyle};
    use objc2_foundation::NSString;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Some(mtm) = MainThreadMarker::new() else {
        return log::warn!("window: toolbar style changed off the main thread");
    };
    let Ok(RawWindowHandle::AppKit(handle)) =
        HasWindowHandle::window_handle(window).map(|handle| handle.as_raw())
    else {
        return;
    };
    // SAFETY: GPUI hands out its live `NSView` for the window, and this runs on the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    let Some(native) = view.window() else {
        return;
    };

    let style = match rounding {
        ui::Rounding::Square | ui::Rounding::Subtle => None,
        ui::Rounding::Rounded => Some(NSWindowToolbarStyle::UnifiedCompact),
        ui::Rounding::Round => Some(NSWindowToolbarStyle::Unified),
    };
    match style {
        None => native.setToolbar(None),
        Some(style) => {
            if native.toolbar().is_none() {
                let toolbar = NSToolbar::initWithIdentifier(
                    NSToolbar::alloc(mtm),
                    &NSString::from_str("musicat.corners"),
                );
                native.setToolbar(Some(&toolbar));
            }
            native.setToolbarStyle(style);
        }
    }
}

#[cfg(target_os = "windows")]
fn platform_handle(window: &gpui::Window) -> Option<*mut std::ffi::c_void> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    let handle = handle.hwnd.get() as *mut std::ffi::c_void;
    hide_system_caption(handle);
    clamp_maximize(handle);
    Some(handle)
}

// DWM draws the caption buttons behind the client area, where an opaque window hides them
// and a transparent or blurred one shows them beside Musicat's own. They come with
// `WS_SYSMENU`, so that is the style to drop: `WS_CAPTION` has to stay, because DWM only
// animates minimize, restore and close on a window that carries it. Alt+F4 and the taskbar
// still close the window; only the Alt+Space menu goes, and Musicat's title bar has no use
// for it.
#[cfg(target_os = "windows")]
fn hide_system_caption(handle: *mut std::ffi::c_void) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_SYSMENU,
    };

    unsafe {
        let style = GetWindowLongPtrW(handle, GWL_STYLE);
        if style & WS_SYSMENU as isize == 0 {
            return;
        }
        SetWindowLongPtrW(handle, GWL_STYLE, style & !(WS_SYSMENU as isize));
        SetWindowPos(
            handle,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(target_os = "windows")]
const MAXIMIZE_SUBCLASS: usize = 1;

/// Keeps a maximized window off the taskbar, which Windows covers once `hide_system_caption`
/// drops `WS_SYSMENU`. The clamp works on the final rectangle and not in `WM_GETMINMAXINFO`,
/// because Windows only carries that size over to a larger monitor when it is at least the
/// size of the primary one.
#[cfg(target_os = "windows")]
fn clamp_maximize(handle: *mut std::ffi::c_void) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;

    unsafe { SetWindowSubclass(handle, Some(work_area), MAXIMIZE_SUBCLASS, 0) };
}

/// Pulls each edge of a maximized window that covers its whole monitor back to that monitor's
/// work area, keeping the frame overhang Windows adds past the other edges. Fullscreen strips
/// `WS_CAPTION` but keeps `WS_MAXIMIZE`, so a window without a caption is left alone.
#[cfg(target_os = "windows")]
unsafe extern "system" fn work_area(
    handle: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    _subclass: usize,
    _data: usize,
) -> isize {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };
    use windows_sys::Win32::UI::Shell::DefSubclassProc;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, IsZoomed, SWP_NOMOVE, SWP_NOSIZE, WINDOWPOS,
        WM_WINDOWPOSCHANGING, WS_CAPTION,
    };

    unsafe {
        if message == WM_WINDOWPOSCHANGING
            && IsZoomed(handle) != 0
            && GetWindowLongPtrW(handle, GWL_STYLE) & WS_CAPTION as isize == WS_CAPTION as isize
        {
            let position = &mut *(lparam as *mut WINDOWPOS);
            let rect = RECT {
                left: position.x,
                top: position.y,
                right: position.x + position.cx,
                bottom: position.y + position.cy,
            };
            let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
            let mut monitor_info: MONITORINFO = std::mem::zeroed();
            monitor_info.cbSize = size_of::<MONITORINFO>() as u32;
            if position.flags & (SWP_NOMOVE | SWP_NOSIZE) == 0
                && GetMonitorInfoW(monitor, &mut monitor_info) != 0
            {
                let (screen, work) = (monitor_info.rcMonitor, monitor_info.rcWork);
                let covers = rect.left <= screen.left
                    && rect.top <= screen.top
                    && rect.right >= screen.right
                    && rect.bottom >= screen.bottom;
                if covers {
                    position.x += work.left - screen.left;
                    position.y += work.top - screen.top;
                    position.cx -= (screen.right - screen.left) - (work.right - work.left);
                    position.cy -= (screen.bottom - screen.top) - (work.bottom - work.top);
                }
            }
        }
        DefSubclassProc(handle, message, wparam, lparam)
    }
}

#[cfg(not(target_os = "windows"))]
fn platform_handle(_window: &gpui::Window) -> Option<*mut std::ffi::c_void> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visible_window_is_hidden() {
        assert_eq!(window_action(Some(true)), WindowAction::Hide);
    }

    #[test]
    fn a_minimized_or_closed_window_is_shown() {
        assert_eq!(window_action(Some(false)), WindowAction::Show);
        assert_eq!(window_action(None), WindowAction::Show);
    }

    #[test]
    fn quit_reply_maps_proceed_and_cancelled_outcomes() {
        assert_eq!(
            quit_reply(state::QuitOutcome::Proceed),
            cli::wire::Reply::Done
        );
        assert_eq!(
            quit_reply(state::QuitOutcome::Cancelled),
            cli::wire::Reply::Failed(cli::wire::Failure::QuitCancelled)
        );
    }
}
