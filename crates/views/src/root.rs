use gpui::{AnyView, Context, Entity, MouseButton, NavigationDirection, Render, Task};
use gpui::{App, Font, FontFallbacks, SharedString, StyleRefinement, font, prelude::*};
use gpui::{Div, FocusHandle, KeyContext, Pixels, Window, deferred, div};
use input::{
    COVER_VIEWER_CONTEXT, CloseWindow, MinimizeWindow, NavigateBack, NavigateForward, OpenAlbums,
    OpenArtists, OpenFilter, OpenHistory, OpenHome, OpenPlaylists, OpenSearch, OpenSettings,
    OpenSongs, POWERBAR_CONTEXT, Refresh, SETTINGS_CONTEXT, ShowComments, ShowMembers,
    Throttle as _, ToggleComments, ToggleFullscreen, ToggleLyrics, ToggleMembers, TogglePowerbar,
    ToggleQueue, ToggleSidebar, ToggleWindowFullscreen, ZoomWindow,
};
use music::TrackId;
use music::features::Playcounts;
use router::{Destination, LibraryTab, NavigationEvent, SettingsPage, back, navigate};
use state::{
    ArtistDetail, BrowsePage, Detail, FolderShuffle, GenreDetails, Genres, HistoryState, Home, Io,
    Library, LibraryPart, LibraryState, Musicat, Network, Playback, Profile, Queue, Reconnected,
    SYSTEM_FONT, Scan, Search, Session, SessionState, Shelf, SideTab, SongDetail,
};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use ui::WindowFrame;
use ui::{
    ActiveTheme as _, Dismiss, Entrance, FORM_CONTEXT, FocusAfterFrame as _, INPUT_CONTEXT,
    JumpsRegions as _, Look, Modal, Regioned as _, Springs, Sprung, Stillness,
    TabThroughWindow as _, Theme, ThemeKind, Themed, clear_listing,
};

use crate::chrome::{
    Busy, Chrome, PlayerBar, SessionCode, SessionJoin, ThemeInvite, TitleBar, TitleBarEvent,
    TitleBarOptions, ToastStack, Toolbar, Tooled, Wallpaper,
};
use crate::page_spots::PageSpots;
use crate::screens::customize::{self, CustomizeView};
use crate::screens::search::SearchView;
use crate::screens::settings::SettingsModal;
use crate::shared::ambient::{self, Ambient};
use crate::shared::confirm::Confirm;
use crate::shared::menus::CardMenu;
use crate::shared::overlay::Overlays;
use crate::shared::playlist_editor::PlaylistEditor;
use crate::shared::powerbar::{Powerbar, PowerbarEvent};
use crate::shared::shell_swap::{Phase, ShellSwap};
use crate::shared::shelved::routed;
use crate::shared::smart_playlist::SmartPlaylistEditor;
use crate::shared::tag_editor::TagEditor;
use crate::shared::tracks::{LIBRARY_COLUMNS, album_columns};
use crate::shells::Shell;
use crate::shells::workspace::Workspace;
use crate::{
    Adaptive, ArtistView, DetailView, EqualizerView, FolderView, FullscreenView, GenreView,
    HistoryView, HomeView, LibraryView, ProfileView, ReleasesView, SettingsView, SongView,
    UserView, WelcomeView,
};

/// How much smaller than its size the fullscreen player starts as it opens, zooming up to fill
/// the window.
const SHELL_ZOOM: f32 = 0.03;
/// How close the opening zoom comes to its end before it counts as landed.
const SHELL_ZOOM_REST: f32 = 1e-3;
/// The most a fading layer shows of itself. It still lands every pixel whole yet keeps the layer
/// a backdrop root, which a layer at full opacity is not.
const NEARLY_WHOLE: f32 = 0.9999;
/// Whether the renderer is sure to composite a layer. GPUI's OpenGL fallback on Linux draws a
/// layer's contents straight into the frame and ignores the layer's opacity, and GPUI does not
/// say which renderer a window got, so there nothing may depend on a layer to be seen right.
const LAYERED: bool = cfg!(not(any(target_os = "linux", target_os = "freebsd")));
/// The paint layer toasts take. Dialogs paint at 0 and menus at 1, so a toast shows over an
/// open dialog and a menu opened after it still shows over the toast.
const TOAST_LAYER: usize = 1;

struct Screens {
    home: Entity<HomeView>,
    history: Entity<HistoryView>,
    releases: Entity<ReleasesView>,
    customize: Entity<CustomizeView>,
    library: Entity<LibraryView>,
    artist: Option<Entity<ArtistView>>,
    artist_detail: Option<Entity<ArtistDetail>>,
    album: Option<Entity<DetailView>>,
    album_detail: Option<Entity<Detail>>,
    song: Entity<SongView>,
    song_detail: Entity<SongDetail>,
    user: Entity<UserView>,
    user_profile: Entity<Profile>,
    /// The listener's own profile page.
    profile: Entity<ProfileView>,
    playlist: Option<Entity<DetailView>>,
    playlist_detail: Option<Entity<Detail>>,
    folder: Option<Entity<FolderView>>,
    search: Entity<SearchView>,
    genres: Entity<Genres>,
    genre: Option<Entity<GenreView>>,
    genre_detail: Option<Entity<GenreDetails>>,
    /// The settings pages' view, whose search the settings dialog draws.
    settings: Entity<SettingsView>,
    /// The dialog settings open in over the page, with its categories and the search.
    settings_modal: Entity<SettingsModal>,
    equalizer: Entity<EqualizerView>,
    /// Whether a settings destination was on show after the last move, so the settings view
    /// hears when settings open and close.
    settings_open: bool,
    /// The page last laid out in the workspace, which stays beneath settings while they are open.
    beneath: Option<Destination>,
}

struct Shells {
    workspace: Entity<Workspace>,
    fullscreen: Entity<FullscreenView>,
}

/// The dialogs a track, playback or account action raises. The root draws them over whichever
/// shell is up, so one raised from the fullscreen player opens there.
struct Dialogs {
    playlist_editor: Entity<PlaylistEditor>,
    smart_playlist_editor: Entity<SmartPlaylistEditor>,
    tag_editor: Entity<TagEditor>,
    confirm: Entity<Confirm>,
    session_join: Entity<SessionJoin>,
    session_code: Entity<SessionCode>,
}

impl Dialogs {
    fn new(cx: &mut App) -> Self {
        Self {
            playlist_editor: PlaylistEditor::entity(cx),
            smart_playlist_editor: SmartPlaylistEditor::entity(cx),
            tag_editor: TagEditor::entity(cx),
            confirm: Confirm::entity(cx),
            session_join: cx.new(SessionJoin::new),
            session_code: cx.new(SessionCode::new),
        }
    }

    /// The dialogs open now, in the order they stack. See [`Overlays`].
    fn mount(&self, overlays: &mut Overlays, window: &Window, cx: &App) -> Vec<AnyView> {
        [
            overlays.mount(&self.playlist_editor, window, cx),
            overlays.mount(&self.smart_playlist_editor, window, cx),
            overlays.mount(&self.tag_editor, window, cx),
            overlays.mount(&self.confirm, window, cx),
            overlays.mount(&self.session_join, window, cx),
            overlays.mount(&self.session_code, window, cx),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// Which shell fills the window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RootView {
    Workspace,
    Fullscreen,
}

impl RootView {
    /// The shell that draws `destination`.
    fn of(destination: &Destination) -> Self {
        match destination {
            Destination::Fullscreen => Self::Fullscreen,
            _ => Self::Workspace,
        }
    }
}

#[derive(Clone, Copy)]
enum Focus {
    Search,
    Results,
    Workspace,
    Fullscreen,
    /// The settings dialog, so keys and Tab stay inside it rather than on the page beneath.
    Settings,
    /// What held the focus as the fullscreen player opened, for leaving it.
    Unfold,
    /// The search page reached through history: its results with the mark where it was, or the
    /// page's first stop while it browses.
    Returned,
    /// Another page reached through history: the stop the keyboard left it from, or the page's
    /// first stop once that is gone.
    Recall,
    /// Whatever held focus before settings opened, for settings closing onto the page they
    /// stood over.
    Restore,
}

/// What a shell on its way out stands on, since neither shell paints a background of its own.
enum Ground {
    /// The page colour of the theme it wore.
    Page,
    /// The chrome's colour along the title bar's strip, for a workspace on a see-through window,
    /// which paints the rest of its ground itself.
    Bar,
    /// The ambient field fullscreen was drawn over.
    Field(Entity<Ambient>),
}

pub struct Root {
    session: Entity<Session>,
    playback: Entity<Playback>,
    io: Io,
    /// Musicat's welcome, which stands in for the app while no account is signed in.
    welcome: Entity<WelcomeView>,
    title_bar: Entity<TitleBar>,
    ambient: Entity<Ambient>,
    /// The question before a linked theme is installed, drawn over whichever shell is up.
    theme_invite: Entity<ThemeInvite>,
    /// Quick search floats over either shell.
    powerbar: Entity<Powerbar>,
    dialogs: Dialogs,
    /// Which of the dialogs, prompts and menus over the shells are mounted.
    overlays: Overlays,
    /// The toasts, hung above the player bar or the fullscreen dock, whichever shell is up.
    toasts: Entity<ToastStack>,
    shells: Shells,
    view: RootView,
    signing_in: bool,
    toolbar: Option<Entity<Toolbar>>,
    /// Only opening or closing the page filter changes the space its toolbar needs.
    toolbar_watch: Option<gpui::Subscription>,
    pending: Option<Focus>,
    /// Where the keyboard stood when settings opened, handed back when they close onto the same
    /// page. `Some(None)` once settings opened with nothing focused.
    before_settings: Option<Option<ui::KeyboardSpot>>,
    /// What last held focus while no menu or dialog stood over the window, such as the button a
    /// menu opened from, handed back when what settings opened from went with its menu.
    held_outside: Option<FocusHandle>,
    /// What held the focus as the fullscreen player opened, given back as it closes.
    before_fullscreen: Option<FocusHandle>,
    /// Where the keyboard stood on the pages last left, given back when history comes back to
    /// one of them.
    page_spots: PageSpots,
    navigation_transition: Option<Task<()>>,
    /// The entrance the shell plays as the window moves from one shell to another.
    shell_entrance: Option<Entrance>,
    /// How much of the fullscreen player its opening still hides, springing from 1 as it opens
    /// to 0, where it lets go. The player fades in as it zooms up from a little smaller.
    shell_zoom: Option<Sprung>,
    /// How much of the fullscreen player is still showing over the workspace it gave way to,
    /// springing from 1 as it closes to 0.
    shell_leave: Option<Sprung>,
    /// Whether the closing player has faded out and draws one last frame, in which the player
    /// bar takes its cover back under the one that just landed on it.
    shell_left: bool,
    /// The OS fullscreen move the next render owes the fullscreen view, true as it opens and
    /// false as it closes.
    os_follow: Option<bool>,
    /// Whether the window is in OS fullscreen because opening the fullscreen view put it there.
    os_entered: bool,
    /// The theme the shell wore when the window last moved off it. Fullscreen wears its own
    /// over the ambient field, so the shell fading out keeps this one while the shell coming in
    /// already wears the window's.
    parted: Option<Theme>,
    screens: Screens,
    adaptive: Entity<Adaptive>,
    background: Option<gpui::WindowBackgroundAppearance>,
    /// The image laid behind the window, when the settings name one.
    pub(crate) wallpaper: Wallpaper,
    /// The font the window is set in and the name it was built from, rebuilt only when the
    /// chosen font changes since the root renders every frame anything below it animates.
    font: Option<(String, Font)>,
    #[cfg(target_os = "windows")]
    rounded: Option<ui::Rounding>,
    /// The corners and traffic-light position last handed to AppKit, with the zoom gpui scaled
    /// that position by.
    #[cfg(target_os = "macos")]
    framed: Option<(ui::Rounding, gpui::Point<gpui::Pixels>, f32)>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    decorations: gpui::WindowDecorations,
}

impl Root {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        playback: Entity<Playback>,
        queue: Entity<Queue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe(&session, |this, session, cx| {
            if matches!(session.read(cx).state(), SessionState::SignedOut) {
                this.navigation_transition = None;
                this.shell_entrance = None;
                this.shell_zoom = None;
                this.shell_leave = None;
                this.shell_left = false;
                this.shells
                    .workspace
                    .update(cx, |workspace, cx| workspace.finish_transition(cx));
                this.screens.artist = None;
                this.screens.artist_detail = None;
                this.screens.album = None;
                this.screens.album_detail = None;
                this.screens.playlist = None;
                this.screens.playlist_detail = None;
            }
            cx.notify();
        })
        .detach();

        let welcome = cx.new(|cx| WelcomeView::new(session.clone(), cx));

        let navigation = router::trail(cx);

        cx.subscribe(&navigation, |this, _, event, cx| {
            let NavigationEvent::Moved(destination) = event;
            // the screen left takes its links with it, and no link hears the pointer leave
            state::Ahead::global(cx).update(cx, |ahead, _| ahead.release());
            this.transition_to(destination.clone(), cx);
        })
        .detach();

        cx.subscribe(&Network::global(cx), |this, _, _: &Reconnected, cx| {
            this.reload(cx)
        })
        .detach();

        let library_view =
            cx.new(|cx| LibraryView::new(library.clone(), playback.clone(), window, cx));

        let io = Io::global(cx);
        let newest = Musicat::global(cx).releases.clone();
        let plays = Musicat::global(cx).history.clone();
        let home_state = cx.new(|cx| {
            Home::new(
                library.clone(),
                session.clone(),
                newest,
                plays,
                io.clone(),
                cx,
            )
        });
        let home = cx.new(|cx| HomeView::new(home_state, playback.clone(), cx));
        let history = Musicat::global(cx).history.clone();
        let history = cx.new(|cx| HistoryView::new(history, playback.clone(), window, cx));
        let releases = Musicat::global(cx).releases.clone();
        let releases = cx.new(|cx| ReleasesView::new(releases, playback.clone(), cx));
        let customize = cx.new(CustomizeView::new);

        let searcher = |cx: &mut Context<Search>| {
            Search::new(session.clone(), library.clone(), io.clone(), cx)
        };
        let queries = cx.new(|cx| searcher(cx).with_outside_sources());
        // The quick search asks on its own, so typing in it leaves the search screen as it was.
        let quick = cx.new(searcher);
        let powerbar = Powerbar::entity(quick, window, playback.clone(), cx);
        let field = Powerbar::page(cx.new(searcher), &queries, window, playback.clone(), cx);
        for (entry, focus) in [(&powerbar, Focus::Results), (&field, Focus::Search)] {
            cx.subscribe_in(
                entry,
                window,
                move |this, _, event, window, cx| match event {
                    PowerbarEvent::Search(query) => {
                        this.search_for(query, None, Focus::Results, cx)
                    }
                    PowerbarEvent::Submit { query, quick } => {
                        this.search_for(query, Some(quick), focus, cx)
                    }
                    PowerbarEvent::LeaveField => {
                        if router::trail(cx).read(cx).current() == Destination::Search {
                            this.screens
                                .search
                                .update(cx, |search, cx| search.take_from_field(window, cx));
                        } else if !ui::enter_region(ui::Region::Page, false, window, cx) {
                            // the page's first stop, or the page itself when it has none
                            ui::FocusFallback::release(window, cx);
                        }
                    }
                },
            )
            .detach();
        }
        let genres = cx.new(|cx| Genres::new(session.clone(), io.clone(), cx));
        let search = cx.new(|cx| {
            SearchView::new(queries, field.clone(), genres.clone(), playback.clone(), cx)
        });

        let settings = cx.new(|cx| SettingsView::new(session.clone(), playback.clone(), cx));
        let equalizer = Musicat::global(cx).equalizer.clone();
        let equalizer = cx.new(|cx| EqualizerView::new(equalizer, window, cx));
        let settings_modal =
            cx.new(|cx| SettingsModal::new(settings.clone(), equalizer.clone(), cx));

        let song_detail = cx.new(|cx| SongDetail::new(session.clone(), io.clone(), cx));
        let song = cx.new(|cx| SongView::new(song_detail.clone(), playback.clone(), cx));

        let user_profile = cx.new(|cx| Profile::new(session.clone(), io.clone(), cx));
        let user = cx.new(|cx| UserView::new(user_profile.clone(), playback.clone(), cx));
        let profile = cx.new(ProfileView::new);

        let start = navigation.read(cx).current();
        let workspace = cx.new(|cx| {
            Workspace::new(
                playback.clone(),
                queue.clone(),
                library_view.clone().into(),
                cx,
            )
        });
        let fullscreen = cx.new(|cx| FullscreenView::new(playback.clone(), queue.clone(), cx));
        let ambient = cx.new(Ambient::new);

        let title_bar = cx.new(|cx| TitleBar::new(field, cx));
        // A click goes straight to the sidebar rather than through the toggle throttle, which is
        // there for held keys, so an accessibility client pressing twice in a row is heard.
        cx.subscribe(&title_bar, |this, _, event, cx| match event {
            TitleBarEvent::ToggleSidebar => this.toggle_sidebar(cx),
            TitleBarEvent::ToggleSidebarRight => this
                .shells
                .workspace
                .update(cx, |workspace, cx| workspace.toggle_sidebar_right(cx)),
        })
        .detach();

        // Re-read the system preference when the window becomes active instead of keeping a
        // long-lived portal listener alive. This picks up changes after the user returns from
        // the desktop accessibility settings.
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                return;
            }
            this.screens
                .settings
                .update(cx, |view, cx| view.refresh_retired_player(cx));
            // Pick up plays made on other devices while Musicat was in the background, off the
            // window coming back to the foreground rather than a poll.
            Musicat::global(cx)
                .history
                .clone()
                .update(cx, |history, cx| history.refresh(cx));
            ui::refresh_primary_paste(cx);
            let settings = Musicat::global(cx).settings.clone();
            let (stillness, pace) = {
                let settings = settings.read(cx);
                (settings.stillness(), settings.pace())
            };
            if stillness != Stillness::System {
                return;
            }
            ui::motion::apply(stillness, pace, cx);
        })
        .detach();

        cx.observe_window_activation(window, |_, window, cx| update_focus_for_wake(window, cx))
            .detach();
        update_focus_for_wake(window, cx);

        // A focused element that leaves the page takes the focus with it, and the shell takes it
        // up again. A menu that went away hands it back to what had it, and one that leaves an
        // open dialog hands it to another control of the dialog, or in settings to the category
        // on show, since the page behind never hears a key while the dialog is up.
        cx.on_focus_lost(window, |this, window, cx| {
            // whatever takes the focus here, the window draws again for it, see
            // `ui::redraw_for_focus`
            ui::redraw_for_focus(window, cx);
            // a menu that went away while it held the keyboard hands it back to what had it
            if ui::Menu::recover_focus(window, cx) {
                log::debug!(target: "focus", "focus: lost, a menu took it back: {:?}", window.focused(cx));
                return;
            }
            if ui::Modal::recover_focus(window, cx) {
                log::debug!(
                    target: "focus",
                    "focus: lost, a dialog took it back: {:?}",
                    window.focused(cx)
                );
                return;
            }
            // settings lay out their own controls, so the category on show takes the focus up
            if this.screens.settings_open {
                let entry = this
                    .screens
                    .settings_modal
                    .update(cx, |modal, cx| modal.entry_focus(cx));
                log::debug!(target: "focus", "focus: lost in settings, to the category on show");
                window.focus(&entry, cx);
                return;
            }
            if let Some(fallback) = ui::FocusFallback::get(cx) {
                log::debug!(target: "focus", "focus: lost, to the fallback {fallback:?}");
                window.focus(&fallback, cx);
            }
        })
        .detach();

        ui::WindowBlur::update(window, cx);
        window
            .observe_window_appearance(|window, cx| {
                ui::WindowBlur::update(window, cx);
                let settings = Musicat::global(cx).settings.clone();
                let reported = ThemeKind::reported(cx);
                let changed = ThemeKind::assumed() != Some(reported);
                if changed {
                    ThemeKind::assume(reported);
                    settings.update(cx, |settings, cx| settings.set_system_theme(reported, cx));
                }
                if ThemeKind::from_id(settings.read(cx).theme()) != ThemeKind::System || !changed {
                    return;
                }
                let settings = settings.read(cx);
                let look = Look {
                    tint: cx.theme().tint,
                    ..settings.look()
                };
                let overrides = settings.theme_overrides();
                Theme::fade(look, &overrides, cx);
            })
            .detach();

        let adaptive = cx.new(|cx| Adaptive::new(playback.clone(), cx));

        let mut root = Self {
            session,
            playback,
            io,
            welcome,
            title_bar,
            shells: Shells {
                workspace,
                fullscreen,
            },
            view: RootView::Workspace,
            signing_in: false,
            toolbar: None,
            toolbar_watch: None,
            pending: None,
            before_settings: None,
            before_fullscreen: None,
            page_spots: PageSpots::default(),
            held_outside: None,
            navigation_transition: None,
            shell_entrance: None,
            shell_zoom: None,
            shell_leave: None,
            shell_left: false,
            os_follow: None,
            os_entered: false,
            parted: None,
            screens: Screens {
                home,
                history,
                releases,
                customize,
                library: library_view,
                artist: None,
                artist_detail: None,
                album: None,
                album_detail: None,
                song,
                song_detail,
                user,
                user_profile,
                profile,
                playlist: None,
                playlist_detail: None,
                search,
                genres,
                genre: None,
                folder: None,
                genre_detail: None,
                settings,
                settings_modal,
                equalizer,
                settings_open: false,
                beneath: None,
            },
            adaptive,
            ambient,
            theme_invite: cx.new(ThemeInvite::new),
            powerbar,
            dialogs: Dialogs::new(cx),
            overlays: Overlays::default(),
            toasts: cx.new(ToastStack::new),
            background: None,
            wallpaper: Wallpaper::default(),
            font: None,
            #[cfg(target_os = "windows")]
            rounded: None,
            #[cfg(target_os = "macos")]
            framed: None,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            decorations: Musicat::global(cx).settings.read(cx).window_decorations(),
        };
        root.show(start, true, cx);
        root
    }

    fn artist(&mut self, cx: &mut Context<Self>) -> (Entity<ArtistView>, Entity<ArtistDetail>) {
        if let (Some(view), Some(detail)) = (&self.screens.artist, &self.screens.artist_detail) {
            return (view.clone(), detail.clone());
        }

        let detail = cx.new(|cx| {
            ArtistDetail::new(
                self.session.clone(),
                Musicat::global(cx).library.clone(),
                self.io.clone(),
                cx,
            )
        });
        let view = cx.new(|cx| ArtistView::new(detail.clone(), self.playback.clone(), cx));
        self.screens.artist = Some(view.clone());
        self.screens.artist_detail = Some(detail.clone());
        (view, detail)
    }

    fn folder(&mut self, cx: &mut Context<Self>) -> Entity<FolderView> {
        if let Some(view) = &self.screens.folder {
            return view.clone();
        }
        let shuffle = cx.new(|cx| {
            FolderShuffle::new(
                self.session.clone(),
                self.playback.clone(),
                self.io.clone(),
                cx,
            )
        });
        let view = cx.new(|cx| {
            FolderView::new(
                Musicat::global(cx).library.clone(),
                self.playback.clone(),
                shuffle,
                cx,
            )
        });
        self.screens.folder = Some(view.clone());
        view
    }

    fn genre(&mut self, cx: &mut Context<Self>) -> (Entity<GenreView>, Entity<GenreDetails>) {
        if let (Some(view), Some(detail)) = (&self.screens.genre, &self.screens.genre_detail) {
            return (view.clone(), detail.clone());
        }

        let genres = self.screens.genres.clone();
        let detail =
            cx.new(|cx| GenreDetails::new(self.session.clone(), genres, self.io.clone(), cx));
        let view = cx.new(|cx| GenreView::new(detail.clone(), self.playback.clone(), cx));
        self.screens.genre = Some(view.clone());
        self.screens.genre_detail = Some(detail.clone());
        (view, detail)
    }

    fn album(&mut self, cx: &mut Context<Self>) -> (Entity<DetailView>, Entity<Detail>) {
        if let (Some(view), Some(detail)) = (&self.screens.album, &self.screens.album_detail) {
            return (view.clone(), detail.clone());
        }
        let playcounts = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .has::<Playcounts>();
        let detail = cx.new(|cx| {
            Detail::new(
                self.session.clone(),
                Musicat::global(cx).library.clone(),
                self.io.clone(),
                cx,
            )
        });
        let view = cx.new(|cx| {
            DetailView::new(
                detail.clone(),
                self.playback.clone(),
                album_columns(playcounts),
                true,
                "album",
                cx,
            )
        });
        self.screens.album = Some(view.clone());
        self.screens.album_detail = Some(detail.clone());
        (view, detail)
    }

    fn playlist(&mut self, cx: &mut Context<Self>) -> (Entity<DetailView>, Entity<Detail>) {
        if let (Some(view), Some(detail)) = (&self.screens.playlist, &self.screens.playlist_detail)
        {
            return (view.clone(), detail.clone());
        }
        let detail = cx.new(|cx| {
            Detail::new(
                self.session.clone(),
                Musicat::global(cx).library.clone(),
                self.io.clone(),
                cx,
            )
        });
        let view = cx.new(|cx| {
            DetailView::new(
                detail.clone(),
                self.playback.clone(),
                LIBRARY_COLUMNS,
                true,
                "playlist",
                cx,
            )
        });
        self.screens.playlist = Some(view.clone());
        self.screens.playlist_detail = Some(detail.clone());
        (view, detail)
    }

    /// Opens the search page with the keyboard in the title bar field.
    fn open_search(&mut self, cx: &mut Context<Self>) {
        if self.signing_in {
            return;
        }
        navigate(Destination::Search, cx);
        self.pending = Some(Focus::Search);
        cx.notify();
    }

    /// Navigates to a top-level page from a keyboard shortcut, unless sign-in or a modal has
    /// the window.
    fn open_page(&self, destination: Destination, window: &Window, cx: &mut Context<Self>) {
        if !can_open_page(
            self.signing_in,
            self.screens.settings_open,
            Modal::any_open(window, cx),
            &window.context_stack(),
        ) {
            return;
        }
        navigate(destination, cx);
    }

    /// Empty title bar submissions open Browse. Empty quick searches from other pages
    /// return to the last results.
    /// Moves back, or forward when `forward`, through history, noting the move so the page it
    /// comes to gives the keyboard back to the stop it was left from.
    fn through_history(&mut self, forward: bool, cx: &mut Context<Self>) {
        let navigation = router::trail(cx).read(cx);
        let moves = match forward {
            true => navigation.can_go_forward(),
            false => navigation.can_go_back(),
        };
        // the router reports the move once this returns, so the arrival takes the note, and a
        // move that goes nowhere makes none
        if !moves {
            return;
        }
        self.page_spots.through_history();
        match forward {
            true => router::forward(cx),
            false => router::back(cx),
        }
    }

    fn search_for(
        &mut self,
        query: &str,
        quick: Option<&Entity<Search>>,
        focus: Focus,
        cx: &mut Context<Self>,
    ) {
        if matches!(focus, Focus::Search)
            || !query.is_empty()
            || matches!(router::trail(cx).read(cx).current(), Destination::Search)
        {
            self.screens
                .search
                .update(cx, |search, cx| search.search_for(query, quick, cx));
        }
        navigate(Destination::Search, cx);
        self.pending = Some(focus);
        cx.notify();
    }

    /// Focuses the filter of the page on show. In settings that is the settings search.
    fn open_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = router::trail(cx).read(cx).current();
        if current.in_settings() {
            let search = self.screens.settings.read(cx).search();
            search.update(cx, |search, cx| search.focus(window, cx));
            return;
        }
        let Some(toolbar) = self.toolbar.clone() else {
            return;
        };
        toolbar.update(cx, |toolbar, cx| toolbar.focus(window, cx));
    }

    /// Shows or hides the left sidebar, from the shortcut or the title bar. Only the workspace
    /// has one, so fullscreen and the sign-in screen leave it as it is, and Settings covers it.
    fn toggle_sidebar(&self, cx: &mut Context<Self>) {
        if self.signing_in
            || self.screens.settings_open
            || !matches!(self.view, RootView::Workspace)
        {
            return;
        }
        self.shells
            .workspace
            .update(cx, |workspace, cx| workspace.toggle_sidebar(cx));
    }

    fn show_side(&self, tab: SideTab, cx: &mut Context<Self>) {
        self.shells
            .workspace
            .update(cx, |workspace, cx| workspace.show_side(tab, cx));
    }

    /// Opens the right sidebar on `tab`, leaving it be when it already shows there.
    fn reveal_side(&self, tab: SideTab, cx: &mut Context<Self>) {
        self.shells
            .workspace
            .update(cx, |workspace, cx| workspace.reveal_side(tab, cx));
    }

    /// Tells the adaptive theme and the wake lock whether fullscreen is up. The ambient
    /// background is painted out of the cover's hues, so fullscreen samples the cover even with
    /// the adaptive theme off, and leaving drops the tint again.
    fn announce_fullscreen(&self, fullscreen: bool, cx: &mut Context<Self>) {
        self.adaptive
            .update(cx, |adaptive, cx| adaptive.set_fullscreen(fullscreen, cx));
        let wake = Musicat::global(cx).wake.clone();
        wake.update(cx, |wake, cx| wake.set_fullscreen(fullscreen, cx));
    }

    /// Carries the window into or out of OS fullscreen with the fullscreen view when the setting
    /// asks for it. Closing the view leaves OS fullscreen only if opening it went there, so a
    /// window put there with F11 stays.
    fn follow_os_fullscreen(&mut self, window: &mut Window, cx: &App) {
        let Some(opening) = self.os_follow.take() else {
            return;
        };
        match opening {
            true => {
                if Musicat::global(cx).settings.read(cx).os_fullscreen() && !window.is_fullscreen()
                {
                    window.toggle_fullscreen();
                    self.os_entered = true;
                }
            }
            false => {
                if std::mem::take(&mut self.os_entered) && window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
            }
        }
    }

    /// Points the keyboard's fallback at the shell on show, or at nothing under the sign-in
    /// screen. Without focus, every shortcut and every action a button dispatches stops at the
    /// window's root and never reaches the handlers on this view.
    fn follow_focus_fallback(&self, cx: &mut App) {
        let fallback = match (self.signing_in, &self.view) {
            (true, _) => None,
            (false, RootView::Workspace) => Some(self.shells.workspace.read(cx).focus_handle()),
            (false, RootView::Fullscreen) => Some(self.shells.fullscreen.read(cx).focus_handle()),
        };
        ui::FocusFallback::set(fallback, cx);
    }

    fn toggle_fullscreen(&mut self, cx: &mut Context<Self>) {
        match self.view {
            RootView::Workspace => navigate(Destination::Fullscreen, cx),
            RootView::Fullscreen => back(cx),
        }
    }

    /// Escape that nothing on the page took. A focused text field lets go of the keyboard first,
    /// on any screen. Otherwise it leaves fullscreen, and on a settings page it closes an open
    /// menu or dialog, then clears the search. It never leaves settings.
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typing = window
            .context_stack()
            .iter()
            .any(|context| context.contains(INPUT_CONTEXT));
        if typing {
            match self.view {
                RootView::Workspace => self
                    .shells
                    .workspace
                    .update(cx, |workspace, cx| workspace.focus(window, cx)),
                RootView::Fullscreen => self
                    .shells
                    .fullscreen
                    .update(cx, |fullscreen, cx| fullscreen.focus(window, cx)),
            }
            return;
        }
        if let RootView::Fullscreen = self.view {
            back(cx);
            return;
        }
        match router::trail(cx).read(cx).current() {
            Destination::Equalizer => {
                self.screens.equalizer.update(cx, |view, cx| {
                    if view.escape() {
                        cx.notify();
                    }
                });
            }
            Destination::Settings(_) => {
                self.screens.settings.update(cx, |view, cx| view.escape(cx));
            }
            Destination::Artist(_) => {
                if let Some(artist) = self.screens.artist.clone() {
                    artist.update(cx, |view, cx| view.escape(cx));
                }
            }
            Destination::Song(_) => {
                self.screens.song.update(cx, |view, cx| view.escape(cx));
            }
            Destination::Customize => customize::done(cx),
            Destination::Profile => {
                self.screens
                    .profile
                    .update(cx, |view, cx| view.escape(window, cx));
            }
            _ => {}
        }
    }

    fn options(&self, cx: &Context<Self>) -> TitleBarOptions {
        let content = self.toolbar.clone().map(Into::into);

        match self.view {
            RootView::Workspace => self.shells.workspace.read(cx).title_bar(content, cx),
            RootView::Fullscreen => self.shells.fullscreen.read(cx).title_bar(content, cx),
        }
    }

    /// Opens settings on Account over the current page.
    fn open_settings(&mut self, cx: &mut Context<Self>) {
        router::open_settings(cx);
    }

    /// Drops what the current page shows and fetches it again from its provider, so the page
    /// sits in its loading state until the new data lands. Ctrl/Cmd+R, the menu and the
    /// title-bar button all land here while a window is open, and pages with nothing to reload
    /// ignore it. A page still loading ignores it too, so a held key or repeated presses cannot
    /// keep restarting the load. The title-bar button turns until the page has its data.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let destination = router::trail(cx).read(cx).current();
        let Some(busy) = self.loading(&destination, cx) else {
            return;
        };
        if busy(cx) {
            return;
        }
        self.reload_page(destination, cx);
        self.title_bar
            .update(cx, |bar, cx| bar.refreshing(busy, cx));
    }

    /// How to tell whether `destination` is still loading, or `None` for a page with nothing
    /// to reload.
    fn loading(&self, destination: &Destination, cx: &App) -> Option<Busy> {
        let library = Musicat::global(cx).library.clone();
        let shelf = |shelf: Shelf| -> Busy {
            let library = library.clone();
            Box::new(move |cx| matches!(library.read(cx).state(shelf), LibraryState::Loading))
        };
        Some(match destination {
            Destination::Home => {
                let home = self.screens.home.clone();
                Box::new(move |cx| home.read(cx).is_loading(cx))
            }
            Destination::History => {
                let history = Musicat::global(cx).history.clone();
                Box::new(move |cx| matches!(history.read(cx).state(), HistoryState::Loading))
            }
            // the cards read the history and the library of the shelf the session leads with
            Destination::Profile => {
                let history = Musicat::global(cx).history.clone();
                let session = Musicat::global(cx).session.clone();
                let library = library.clone();
                Box::new(move |cx| {
                    let shelf = session.read(cx).primary_shelf();
                    // a refresh keeps a loaded shelf ready and waits on its parts instead
                    let library = library.read(cx);
                    matches!(history.read(cx).state(), HistoryState::Loading)
                        || [LibraryPart::Playlists, LibraryPart::Albums]
                            .into_iter()
                            .any(|part| library.loading(shelf, part))
                })
            }
            Destination::Releases => {
                let releases = Musicat::global(cx).releases.clone();
                Box::new(move |cx| releases.read(cx).is_loading())
            }
            Destination::Library(_) => {
                let session = Musicat::global(cx).session.clone();
                let streaming = shelf(Shelf::Streaming);
                let local = shelf(Shelf::Local);
                Box::new(move |cx| session.read(cx).scanning() || streaming(cx) || local(cx))
            }
            Destination::Album(_) => {
                let detail = self.screens.album_detail.clone()?;
                Box::new(move |cx| detail.read(cx).is_loading())
            }
            Destination::Playlist(_) => {
                let detail = self.screens.playlist_detail.clone()?;
                Box::new(move |cx| detail.read(cx).is_loading())
            }
            Destination::Artist(_) => {
                let detail = self.screens.artist_detail.clone()?;
                Box::new(move |cx| detail.read(cx).is_loading())
            }
            Destination::Genre(_) | Destination::Picks | Destination::Shelf(_) => {
                let detail = self.screens.genre_detail.clone()?;
                Box::new(move |cx| detail.read(cx).is_loading())
            }
            Destination::Song(_) => {
                let detail = self.screens.song_detail.clone();
                Box::new(move |cx| detail.read(cx).is_loading())
            }
            Destination::User(_) => {
                let profile = self.screens.user_profile.clone();
                Box::new(move |cx| profile.read(cx).is_loading())
            }
            Destination::Folder(id) => {
                let shelf = Shelf::of(&routed(id));
                let library = library.clone();
                Box::new(move |cx| library.read(cx).outlining(shelf, cx))
            }
            Destination::Search
            | Destination::Settings(_)
            | Destination::Equalizer
            | Destination::Fullscreen
            | Destination::Customize => return None,
        })
    }

    /// Drops what `destination` shows and asks its provider for it again, past the caches.
    fn reload_page(&mut self, destination: Destination, cx: &mut Context<Self>) {
        let library = Musicat::global(cx).library.clone();
        match destination {
            Destination::Home => self.screens.home.update(cx, |home, cx| home.refresh(cx)),
            Destination::History => {
                let history = Musicat::global(cx).history.clone();
                history.update(cx, |history, cx| history.reload(cx));
            }
            Destination::Releases => {
                let releases = Musicat::global(cx).releases.clone();
                releases.update(cx, |releases, cx| releases.reload(cx));
            }
            Destination::Library(_) => {
                library.update(cx, |library, cx| {
                    library.reload(Shelf::Streaming, cx);
                    library.reload(Shelf::Local, cx);
                });
                self.screens
                    .library
                    .update(cx, |view, cx| view.reshuffle(cx));
            }
            Destination::Album(id) => {
                if let Some(detail) = self.screens.album_detail.clone() {
                    detail.update(cx, |detail, cx| detail.refresh(cx));
                }
                library.update(cx, |library, cx| {
                    library.refresh(Shelf::of(&routed(&id)), cx)
                });
            }
            Destination::Playlist(id) => {
                if let Some(detail) = self.screens.playlist_detail.clone() {
                    detail.update(cx, |detail, cx| detail.refresh(cx));
                }
                library.update(cx, |library, cx| {
                    library.refresh(Shelf::of(&routed(&id)), cx)
                });
            }
            Destination::Artist(_) => {
                if let Some(detail) = self.screens.artist_detail.clone() {
                    detail.update(cx, |detail, cx| detail.refresh(cx));
                }
            }
            Destination::Genre(_) | Destination::Picks | Destination::Shelf(_) => {
                if let Some(detail) = self.screens.genre_detail.clone() {
                    detail.update(cx, |detail, cx| detail.refresh(cx));
                }
            }
            Destination::Song(_) => self
                .screens
                .song_detail
                .update(cx, |detail, cx| detail.refresh(cx)),
            Destination::User(_) => self
                .screens
                .user_profile
                .update(cx, |profile, cx| profile.refresh(cx)),
            Destination::Profile => {
                // the cards read the history and the library of the shelf the session leads with
                let history = Musicat::global(cx).history.clone();
                history.update(cx, |history, cx| history.reload(cx));
                let shelf = Musicat::global(cx).session.read(cx).primary_shelf();
                library.update(cx, |library, cx| library.refresh(shelf, cx));
            }
            Destination::Folder(id) => library.update(cx, |library, cx| {
                library.refresh(Shelf::of(&routed(&id)), cx)
            }),
            Destination::Search
            | Destination::Settings(_)
            | Destination::Equalizer
            | Destination::Fullscreen
            | Destination::Customize => {}
        }
    }

    /// Moves to `destination`. Opening the fullscreen player zooms it in, a move back to the
    /// workspace plays the entrance over the whole window, a move within the workspace plays it
    /// over the page, and reduced motion skips them all.
    fn transition_to(&mut self, destination: Destination, cx: &mut Context<Self>) {
        if self.screens.song_detail.read(cx).lyrics_loading() {
            self.screens
                .song_detail
                .update(cx, SongDetail::cancel_lyrics);
        }
        self.navigation_transition = None;
        self.shell_entrance = None;
        self.shell_zoom = None;
        self.shell_leave = None;
        self.shell_left = false;

        let next = RootView::of(&destination);
        let moving = next != self.view;
        if moving || next == RootView::Fullscreen || cx.reduce_motion() {
            self.shells
                .workspace
                .update(cx, |workspace, cx| workspace.finish_transition(cx));
            self.show(destination, true, cx);
            if moving && !cx.reduce_motion() {
                // Set here rather than in render, so the cached player bar hears of it before
                // the first frame of the move draws.
                cx.set_global(ShellSwap {
                    phase: match next {
                        RootView::Fullscreen => Phase::Opening,
                        RootView::Workspace => Phase::Closing,
                    },
                    ..ShellSwap::global(cx)
                });
                match next {
                    RootView::Fullscreen => self.shell_zoom = Some(Sprung::at(1.)),
                    RootView::Workspace => {
                        self.shell_leave = Some(Sprung::at(1.));
                        self.reveal_shell(cx);
                    }
                }
            }
            return;
        }

        // settings open, move between their pages and close over a page that stays as it was,
        // so only a move to another page plays its entrance
        if !self.show(destination, true, cx) {
            return;
        }
        let enter = self
            .shells
            .workspace
            .update(cx, |workspace, cx| workspace.reveal_content(cx));
        self.navigation_transition = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(enter).await;
            this.update(cx, |this, cx| {
                this.navigation_transition = None;
                this.shells
                    .workspace
                    .update(cx, |workspace, cx| workspace.finish_transition(cx));
            })
            .ok();
        }));
    }

    /// Plays the page entrance over the whole shell, for a move from one shell to another.
    fn reveal_shell(&mut self, cx: &mut Context<Self>) {
        let entrance = Entrance::start();
        self.shell_entrance = Some(entrance);
        self.navigation_transition = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(entrance.span()).await;
            this.update(cx, |this, cx| {
                this.navigation_transition = None;
                this.shell_entrance = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// The font the window is set in, built again only once a different font is chosen or Persian
    /// is turned on or off, since Persian swaps the bundled interface font.
    fn font(&mut self, cx: &App) -> Font {
        let chosen = Musicat::global(cx).settings.read(cx).font();
        let persian = i18n::language() == i18n::Language::Persian;
        let key = match persian {
            true => format!("{chosen}:fa"),
            false => chosen.to_owned(),
        };
        match &self.font {
            Some((name, font)) if *name == key => font.clone(),
            _ => {
                let font = ui_font(chosen, persian);
                self.font = Some((key, font.clone()));
                font
            }
        }
    }

    /// How much of the shell its entrance still hides, asking for the next frame while it runs.
    /// A see-through window fades the shell itself, so every frame of that fade is a full
    /// refresh, or the workspace's cached views would replay the opacity they were first
    /// painted with.
    fn shell_hidden(&mut self, window: &mut Window, cx: &Context<Self>) -> f32 {
        let Some(entrance) = self.shell_entrance else {
            return 0.;
        };
        if cx.reduce_motion() {
            self.shell_entrance = None;
            return 0.;
        }
        if entrance.running() {
            match cx.theme().transparent {
                true => window.on_next_frame(|window, _| window.refresh()),
                false => window.request_animation_frame(),
            }
        }
        entrance.hidden()
    }

    /// How much of the fullscreen player its opening zoom still hides, stepping the spring and
    /// asking for the next frame while it runs. The player holds cached views, which replay the
    /// opacity they were first painted with, so every frame of the fade repaints the window.
    fn fullscreen_hidden(&mut self, window: &mut Window, cx: &Context<Self>) -> f32 {
        let Some(zoom) = self.shell_zoom.as_mut() else {
            return 0.;
        };
        let hidden = match self.view {
            RootView::Fullscreen => zoom.follow(0., Springs::shell(), SHELL_ZOOM_REST, window, cx),
            RootView::Workspace => 0.,
        };
        match hidden > 0. {
            true => window.on_next_frame(|window, _| window.refresh()),
            false => self.shell_zoom = None,
        }
        hidden
    }

    /// How much of the fullscreen player still shows over the workspace as it closes, stepping
    /// the spring and repainting the window for every frame of the fade, as its opening does.
    /// It runs at the pace the cover flies back to the player bar, and answers 0 for one frame
    /// more once it is done, `None` when no player is closing.
    fn fullscreen_left(&mut self, window: &mut Window, cx: &Context<Self>) -> Option<f32> {
        let leave = self.shell_leave.as_mut()?;
        let left = match self.view {
            RootView::Workspace => {
                leave.follow(0., Springs::ARTWORK_FLIGHT, SHELL_ZOOM_REST, window, cx)
            }
            RootView::Fullscreen => 0.,
        };
        if left <= 0. && std::mem::replace(&mut self.shell_left, true) {
            self.shell_leave = None;
            self.shell_left = false;
            return None;
        }
        window.on_next_frame(|window, _| window.refresh());
        Some(left)
    }

    /// Loads the screen on show again, which is what a page that gave up while the network was
    /// gone needs once it is back. Focus stays where the user left it, since nothing moved.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let destination = router::trail(cx).read(cx).current();
        // settings keep the page beneath them as it was, so the page they cover is let go here
        // and laid out again under them, or a page that gave up offline would stay empty
        if self.screens.settings_open {
            self.screens.beneath = None;
        }
        let pending = self.pending.take();
        self.show(destination, false, cx);
        self.pending = pending;
    }

    /// Tells the settings views about a move. The equalizer reads its meters only while it is
    /// the page on show and the previews run only while settings are open, so every move tells
    /// them, settings or not.
    fn follow_settings(&mut self, destination: &Destination, cx: &mut Context<Self>) {
        let equalizer = matches!(destination, Destination::Equalizer);
        self.screens
            .equalizer
            .update(cx, |view, cx| view.set_visible(equalizer, cx));
        let open = destination.in_settings();
        if (open && !self.screens.settings_open)
            || matches!(destination, Destination::Settings(SettingsPage::Account))
        {
            self.screens
                .settings_modal
                .update(cx, |modal, cx| modal.reset_scroll(cx));
        }
        if open != self.screens.settings_open {
            self.screens.settings_open = open;
            self.screens
                .settings
                .update(cx, |view, cx| view.set_open(open, cx));
        }
        if let Destination::Settings(page) = destination {
            let page = *page;
            self.screens
                .settings
                .update(cx, |view, cx| view.select(page, cx));
        } else if equalizer {
            self.screens
                .settings
                .update(cx, |view, cx| view.reset_scroll(cx));
        }
    }

    /// Returns the incoming workspace page to the top on a navigation move.
    fn reset_page_scroll(&self, destination: &Destination, cx: &mut App) {
        match destination {
            Destination::Home => self
                .screens
                .home
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::History => self
                .screens
                .history
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Releases => self
                .screens
                .releases
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Library(_) => self
                .screens
                .library
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Song(_) => self
                .screens
                .song
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::User(_) => self
                .screens
                .user
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Search => self
                .screens
                .search
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Customize => self
                .screens
                .customize
                .update(cx, |view, cx| view.scroll_to_top(cx)),
            Destination::Album(_) => {
                if let Some(view) = &self.screens.album {
                    view.update(cx, |view, cx| view.scroll_to_top(cx));
                }
            }
            Destination::Playlist(_) => {
                if let Some(view) = &self.screens.playlist {
                    view.update(cx, |view, cx| view.scroll_to_top(cx));
                }
            }
            Destination::Folder(_) => {
                if let Some(view) = &self.screens.folder {
                    view.update(cx, |view, cx| view.scroll_to_top(cx));
                }
            }
            Destination::Artist(_) => {
                if let Some(view) = &self.screens.artist {
                    view.update(cx, |view, cx| view.scroll_to_top(cx));
                }
            }
            Destination::Genre(_) | Destination::Picks | Destination::Shelf(_) => {
                if let Some(view) = &self.screens.genre {
                    view.update(cx, |view, cx| view.scroll_to_top(cx));
                }
            }
            // The profile resets its own scroll in open when arriving from another page.
            Destination::Profile
            | Destination::Equalizer
            | Destination::Settings(_)
            | Destination::Fullscreen => {}
        }
    }

    /// Shows `destination`, and returns whether the page in the workspace changed. A settings
    /// destination opens the settings dialog over the page beneath it, and closing settings back
    /// onto that page leaves the page as it was.
    fn show(
        &mut self,
        destination: Destination,
        reset_scroll: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let opening = matches!(destination, Destination::Fullscreen);
        if opening != matches!(self.view, RootView::Fullscreen) {
            self.os_follow = Some(opening);
            self.parted = Some(*cx.theme());
            self.shells
                .fullscreen
                .update(cx, |fullscreen, cx| fullscreen.set_shown(opening, cx));
            self.shells
                .workspace
                .update(cx, |workspace, cx| workspace.cover(opening, cx));
            if opening {
                self.ambient.update(cx, |ambient, _| ambient.enter());
            }
        }
        // Leaving settings is what clears the note about the last scan, so every move tells it.
        let settings = destination.in_settings();
        Scan::global(cx).update(cx, |scan, cx| scan.viewing_settings(settings, cx));
        let closing = self.screens.settings_open && !settings;
        self.follow_settings(&destination, cx);
        if let Destination::Fullscreen = destination {
            clear_listing(cx);
            self.screens
                .home
                .update(cx, |view, cx| view.set_visible(false, cx));
            self.screens
                .song_detail
                .update(cx, |detail, cx| detail.set_shown(false, cx));
            if let Some(detail) = &self.screens.playlist_detail {
                detail.update(cx, |detail, cx| detail.set_shown(false, cx));
            }
            self.view = RootView::Fullscreen;
            self.announce_fullscreen(true, cx);
            self.pending = Some(Focus::Fullscreen);
            cx.notify();
            return true;
        }
        self.announce_fullscreen(false, cx);
        let shell = self.view != RootView::Workspace;
        self.view = RootView::Workspace;

        // Settings stand over the page they opened on. A move in history straight into settings
        // lays out the page that came before them first, so closing lands where the dialog says.
        let page = match settings {
            true => router::trail(cx)
                .read(cx)
                .under_settings()
                .unwrap_or(Destination::Home),
            false => destination.clone(),
        };
        let dialog = settings.then(|| AnyView::from(self.screens.settings_modal.clone()));
        self.shells
            .workspace
            .update(cx, |workspace, cx| workspace.set_dialog(dialog, cx));
        let home = matches!(page, Destination::Home);
        self.screens
            .home
            .update(cx, |view, cx| view.set_visible(home, cx));
        // the song page stops its reads while another page shows, and `open` below picks them
        // up when it shows again
        if !matches!(page, Destination::Song(_)) {
            self.screens
                .song_detail
                .update(cx, |detail, cx| detail.set_shown(false, cx));
        }
        // The playlist page reads nothing while another page shows. It counts as shown with
        // settings standing over it, and `open_playlist` below or the kept page says so again.
        if !matches!(page, Destination::Playlist(_))
            && let Some(detail) = &self.screens.playlist_detail
        {
            detail.update(cx, |detail, cx| detail.set_shown(false, cx));
        }
        let kept = (settings || closing) && self.screens.beneath.as_ref() == Some(&page);
        let recalled = self.page_spots.arrive(&page);
        // Only explicit search actions focus the field, so coming back to the page from
        // fullscreen or through history leaves the field alone.
        self.pending = Some(match (&destination, self.pending.take()) {
            (_, _) if settings => Focus::Settings,
            (_, _) if closing && kept => Focus::Restore,
            (Destination::Search, Some(Focus::Search)) => Focus::Search,
            (_, None | Some(Focus::Workspace)) if shell => Focus::Unfold,
            (Destination::Search, Some(Focus::Results)) => Focus::Results,
            (Destination::Search, _) => Focus::Returned,
            (_, None | Some(Focus::Workspace)) if recalled => Focus::Recall,
            _ => Focus::Workspace,
        });
        if !settings && !(closing && kept) {
            self.before_settings = None;
        }
        // the page beneath keeps its listing claimed while settings stand over it, since the
        // workspace holds back the list keys while a dialog is up, so closing finds them working
        if kept {
            // a song page kept under settings that opened over fullscreen was hidden there, so it
            // picks up what hiding stopped, while one that stayed on show asks nothing again
            if matches!(page, Destination::Song(_)) {
                self.screens
                    .song_detail
                    .update(cx, |detail, cx| detail.set_shown(true, cx));
            }
            // a playlist page under settings is on show, so one let go of while the listener
            // signed in to another account there is read again now, not when they come back
            if matches!(page, Destination::Playlist(_))
                && let Some(detail) = &self.screens.playlist_detail
            {
                detail.update(cx, |detail, cx| detail.set_shown(true, cx));
            }
            cx.notify();
            return shell;
        }
        clear_listing(cx);
        // A reconnect refreshes the current page without making it a new visit.
        let arrived = self.screens.beneath.as_ref() != Some(&page);
        // search reached again through history keeps its place and the result marked there
        let returning = matches!(self.pending, Some(Focus::Returned | Focus::Recall));
        if reset_scroll && arrived && !returning {
            self.reset_page_scroll(&page, cx);
        }
        if arrived {
            self.page_spots.leave(self.screens.beneath.clone());
        }
        self.screens.beneath = Some(page.clone());

        let mut toolbar = None;
        let cached = page != Destination::Equalizer;

        let content: AnyView = match page {
            Destination::Fullscreen => return true,
            Destination::Home => self.screens.home.clone().into(),
            Destination::History => {
                let history = self.screens.history.clone();
                history.update(cx, |history, cx| history.refresh(cx));
                toolbar = Some(history.read(cx).toolbar());
                history.into()
            }
            Destination::Releases => {
                let releases = self.screens.releases.clone();
                releases.update(cx, |releases, cx| releases.refresh(cx));
                releases.into()
            }
            Destination::Library(tab) => {
                self.screens
                    .library
                    .update(cx, |library, cx| library.select(tab.into(), cx));
                let library = self.screens.library.clone();
                toolbar = Some(library.read(cx).toolbar());
                library.into()
            }
            Destination::Album(id) => {
                let (album, detail) = self.album(cx);
                detail.update(cx, |detail, cx| detail.open_album(&routed(&id), cx));
                toolbar = Some(album.read(cx).toolbar());
                album.into()
            }
            Destination::Song(id) => {
                self.screens.song_detail.update(cx, |detail, cx| {
                    detail.open(&TrackId::from(id.as_ref()), cx)
                });
                self.screens.song.clone().into()
            }
            Destination::Playlist(id) => {
                let (playlist, detail) = self.playlist(cx);
                detail.update(cx, |detail, cx| {
                    detail.open_playlist(&routed(&id), cx);
                    detail.set_shown(true, cx);
                });
                toolbar = Some(playlist.read(cx).toolbar());
                playlist.into()
            }
            Destination::Folder(id) => {
                let folder = self.folder(cx);
                folder.update(cx, |folder, cx| folder.open(&id, cx));
                folder.into()
            }
            Destination::User(id) => {
                self.screens
                    .user_profile
                    .update(cx, |profile, cx| profile.open(&id, cx));
                self.screens.user.clone().into()
            }
            Destination::Profile => {
                let profile = self.screens.profile.clone();
                profile.update(cx, |profile, cx| profile.open(reset_scroll && arrived, cx));
                profile.into()
            }
            Destination::Artist(id) => {
                let (artist, detail) = self.artist(cx);
                detail.update(cx, |artist, cx| artist.open(&routed(&id), cx));
                toolbar = Some(artist.read(cx).toolbar());
                artist.into()
            }
            Destination::Genre(id) => {
                let (genre, detail) = self.genre(cx);
                let page = BrowsePage::Genre(routed(&id));
                detail.update(cx, |detail, cx| detail.open(&page, cx));
                toolbar = Some(genre.read(cx).toolbar());
                genre.into()
            }
            Destination::Picks => {
                let (genre, detail) = self.genre(cx);
                detail.update(cx, |detail, cx| detail.open(&BrowsePage::Picks, cx));
                toolbar = Some(genre.read(cx).toolbar());
                genre.into()
            }
            Destination::Shelf(id) => {
                let (genre, detail) = self.genre(cx);
                let page = BrowsePage::Shelf(id.to_string());
                detail.update(cx, |detail, cx| detail.open(&page, cx));
                toolbar = Some(genre.read(cx).toolbar());
                genre.into()
            }
            Destination::Search => {
                self.screens.genres.update(cx, |genres, cx| genres.load(cx));
                self.screens.search.clone().into()
            }
            // a settings page is never laid out beneath the dialog, since `page` is the one
            // settings opened over
            Destination::Equalizer | Destination::Settings(_) => self.screens.home.clone().into(),
            Destination::Customize => self.screens.customize.clone().into(),
        };

        if let Some(toolbar) = toolbar
            .as_ref()
            .filter(|toolbar| self.toolbar.as_ref() != Some(toolbar))
        {
            toolbar.update(cx, |toolbar, cx| toolbar.rest(cx));
        }
        self.toolbar_watch = toolbar.as_ref().map(|tools| {
            let mut filtering = tools.read(cx).filtering();
            cx.observe(tools, move |_, tools, cx| {
                let open = tools.read(cx).filtering();
                if filtering != open {
                    filtering = open;
                    cx.notify();
                }
            })
        });
        self.toolbar = toolbar;

        self.shells.workspace.update(cx, |workspace, cx| {
            workspace.set_content(content, cached, cx)
        });
        cx.notify();
        true
    }
}

const UI_FONT: &str = "Inter";
/// The embedded Hangul-only font that draws Korean. It has no Latin, so it is never offered as
/// the interface font.
pub(crate) const HANGUL_FONT: &str = "Musicat Hangul";

/// The embedded font that takes over from Inter while Persian is active. Persian text that falls
/// back from Inter keeps Inter's line metrics and sits too low in buttons.
const VAZIRMATN: &str = "Vazirmatn";

const SCRIPTS: [&str; 20] = [
    HANGUL_FONT,
    "Source Han Sans",
    "Noto Sans CJK JP",
    "Noto Sans CJK SC",
    "Noto Sans CJK TC",
    "Noto Sans CJK KR",
    "Noto Sans Arabic",
    VAZIRMATN,
    "Noto Sans Hebrew",
    "Noto Sans Thai",
    "Noto Sans Devanagari",
    "Hiragino Sans",
    "PingFang SC",
    "Apple SD Gothic Neo",
    "Yu Gothic UI",
    "Microsoft YaHei UI",
    "Malgun Gothic",
    "Noto Color Emoji",
    "Apple Color Emoji",
    "Segoe UI Emoji",
];

/// The font the window is set in, for a view drawn outside the root such as a dragged card.
pub(crate) fn window_font(cx: &App) -> Font {
    let chosen = Musicat::global(cx).settings.read(cx).font();
    ui_font(chosen, i18n::language() == i18n::Language::Persian)
}

fn ui_font(chosen: &str, persian: bool) -> Font {
    match chosen == SYSTEM_FONT {
        true => Font {
            fallbacks: Some(scripts(false).clone()),
            ..font(match persian {
                true => VAZIRMATN,
                false => UI_FONT,
            })
        },
        false => Font {
            fallbacks: Some(scripts(true).clone()),
            ..font(SharedString::from(chosen.to_owned()))
        },
    }
}

fn scripts(custom: bool) -> &'static FontFallbacks {
    static BUNDLED: std::sync::OnceLock<FontFallbacks> = std::sync::OnceLock::new();
    static CHOSEN: std::sync::OnceLock<FontFallbacks> = std::sync::OnceLock::new();
    let named = || SCRIPTS.iter().map(|name| (*name).to_owned());
    match custom {
        true => CHOSEN.get_or_init(|| {
            FontFallbacks::from_fonts(std::iter::once(UI_FONT.to_owned()).chain(named()).collect())
        }),
        false => BUNDLED.get_or_init(|| FontFallbacks::from_fonts(named().collect())),
    }
}

/// Tells the wake lock whether the window has focus, which the display lock needs.
fn update_focus_for_wake(window: &Window, cx: &mut App) {
    let focused = window.is_window_active();
    let wake = Musicat::global(cx).wake.clone();
    wake.update(cx, |wake, cx| wake.set_focused(focused, cx));
}

/// How much of the see-through shell underneath has to show while the one over it shows `over`
/// of itself, so the two let the desktop through exactly as much as one shell alone whose ground
/// keeps `ground` of the desktop out, and their colours blend in step with `over`. Fading both
/// linearly would leave the window clearer than either halfway through.
fn stacked(over: f32, ground: f32) -> f32 {
    ((1. - over) / (1. - ground * over).max(f32::EPSILON)).clamp(0., 1.)
}

/// Fades the fullscreen `player` to `opacity` as it opens or closes. It fades as one layer, which
/// makes it a backdrop root: the visualizer's band blurs only the player and keeps its full
/// strength for the whole fade.
///
/// The player fades each primitive on its own instead, the band with them, wherever the layer
/// would do harm or nothing. A background image showing through lies under the layer, out of
/// the band's reach, so `pictured` it would stay sharp under the band until the layer let go
/// and then blur at once. A renderer that may not composite layers would not fade the player at
/// all. And with effects off there is no band to keep whole.
fn fading(player: Div, opacity: f32, pictured: bool) -> Div {
    match LAYERED && ui::effects() && !pictured {
        true => player.layer_opacity(opacity.min(NEARLY_WHOLE)),
        false => player.opacity(opacity),
    }
}

/// The shell on its way out, in the `theme` it wore and on its `ground` when it had one, since
/// neither shell paints a background of its own. It fills its box and keeps the top `bar` free
/// for the title bar, so the caller places it to cover the bar's strip or to sit under it.
fn parting(
    theme: &Theme,
    bar: Pixels,
    radius: Option<Pixels>,
    ground: Option<Ground>,
    shell: impl IntoElement,
) -> impl IntoElement {
    let (page, strip, field) = match ground {
        Some(Ground::Page) => (true, false, None),
        Some(Ground::Bar) => (false, true, None),
        Some(Ground::Field(field)) => (false, false, Some(field)),
        None => (false, false, None),
    };
    Themed::new(
        *theme,
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .pt(bar)
            .when(page, |this| {
                this.bg(theme.background)
                    .when_some(radius, |this, radius| this.rounded(radius))
            })
            .when(strip, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(bar)
                        .bg(theme.sidebar)
                        .when_some(radius, |this, radius| this.rounded_t(radius)),
                )
            })
            .text_color(theme.foreground)
            .children(field)
            .child(shell),
    )
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // settings that close in this frame still hold the keyboard on their own controls, which
        // go with them, so what the keyboard held outside them is kept until it is handed back
        let restoring = matches!(self.pending, Some(Focus::Restore));
        if !ui::Menu::any_open(cx)
            && !Modal::any_open(window, cx)
            && !self.screens.settings_open
            && !restoring
        {
            self.held_outside = window.focused(cx);
        }
        // An account that could not be reached is still an account, so nothing about a lost
        // network puts the sign-in page up: the workspace stays, on what the library kept and
        // on the local files.
        // Only a Musicat account opens the app: another provider or a local-only run keeps the
        // welcome up.
        let session = self.session.read(cx);
        let show_sign_in = shows_welcome(session.state(), session.on_identity(), self.signing_in);
        self.signing_in = show_sign_in;
        // The welcome fills the window with no sidebar beside it, so the room it lays itself
        // out in is the whole window, whatever the workspace last left open.
        if show_sign_in {
            Chrome::publish(
                (Pixels::ZERO, Pixels::ZERO),
                (Pixels::ZERO, Pixels::ZERO),
                Pixels::ZERO,
                cx,
            );
        }
        self.follow_focus_fallback(cx);

        // the page just left was drawn in the last frame, so the stop the keyboard left it from,
        // and the stops beside it, are noted before anything moves the keyboard
        let noting = matches!(
            self.pending,
            Some(Focus::Workspace | Focus::Recall | Focus::Returned)
        );
        self.page_spots.note_left(noting, window, cx);
        let focused = window.focused(cx);
        match self.pending.take() {
            Some(Focus::Search | Focus::Results | Focus::Returned) if show_sign_in => {}
            Some(Focus::Search) => self
                .screens
                .search
                .update(cx, |search, cx| search.focus_field(window, cx)),
            Some(Focus::Results) => self
                .screens
                .search
                .update(cx, |search, cx| search.focus(window, cx)),
            Some(Focus::Workspace) => self
                .shells
                .workspace
                .update(cx, |workspace, cx| workspace.settle(window, cx)),
            Some(Focus::Fullscreen) => {
                // the control that opened the player is focused as it opens, and gets the
                // keyboard back as it closes
                self.before_fullscreen = window.focused(cx);
                log::debug!(target: "focus", "focus: fullscreen open over {:?}", self.before_fullscreen);
                self.shells
                    .fullscreen
                    .update(cx, |fullscreen, cx| fullscreen.focus(window, cx))
            }
            // the workspace is drawn again in this frame, so what opened the player takes the
            // keyboard back when it kept its focus while the player stood over it
            Some(Focus::Unfold) => match self.before_fullscreen.take() {
                Some(focus) => {
                    log::debug!(target: "focus", "focus: fullscreen closed, giving back {focus:?}");
                    window.focus(&focus, cx)
                }
                None => self
                    .shells
                    .workspace
                    .update(cx, |workspace, cx| workspace.settle(window, cx)),
            },
            Some(Focus::Recall) => {
                let page = router::trail(cx).read(cx).current();
                let workspace = self.shells.workspace.clone();
                let otherwise = move |window: &mut Window, cx: &mut App| {
                    workspace.update(cx, |workspace, cx| workspace.focus(window, cx))
                };
                if !self.page_spots.recall(&page, otherwise, window, cx) {
                    self.shells
                        .workspace
                        .update(cx, |workspace, cx| workspace.settle(window, cx));
                }
            }
            Some(Focus::Returned) => self
                .screens
                .search
                .update(cx, |search, cx| search.come_back(window, cx)),
            Some(Focus::Settings) => {
                // what held focus is kept once per opening, not at every move inside settings
                let opening = self.before_settings.is_none();
                if opening {
                    log::debug!(target: "focus", "focus: settings open over {:?}", window.focused(cx));
                    self.before_settings = Some(ui::KeyboardSpot::note(window, cx));
                }
                // the dialog's page is drawn for the first time in this frame, so it takes the
                // keyboard once the frame is done, the way every other dialog does: on the
                // category on show as it opens or after Enter opened it from the categories, a
                // stop Tab goes on from, and on the page after any other move inside it
                let modal = self.screens.settings_modal.clone();
                let focus = match opening || modal.read(cx).holds_category(window) {
                    true => modal.update(cx, |modal, cx| modal.entry_focus(cx)),
                    false => modal.read(cx).dialog_focus(cx),
                };
                focus.focus_after_frame(window, cx);
            }
            // what settings opened from, or the control its menu opened from when the menu went
            // with it, then the stop nearest it in its region, and the workspace only when none
            // of those is drawn any more
            Some(Focus::Restore) => {
                let spot = self.before_settings.take().flatten();
                log::debug!(
                    target: "focus",
                    "focus: restore begins, settings closed onto {:?}, giving back {:?} or {:?} from {:?}",
                    router::trail(cx).read(cx).current(),
                    spot.as_ref().map(ui::KeyboardSpot::held),
                    self.held_outside,
                    window.focused(cx)
                );
                let workspace = self.shells.workspace.clone();
                let to_workspace = move |window: &mut Window, cx: &mut App| {
                    log::debug!(target: "focus", "focus: nothing to give back is drawn, to the workspace");
                    workspace.update(cx, |workspace, cx| workspace.focus(window, cx))
                };
                let outside = self
                    .held_outside
                    .clone()
                    .filter(|focus| focus.is_rendered(window));
                match (spot, outside) {
                    (Some(spot), _) if spot.is_rendered(window) => {
                        spot.give_back_once_drawn(to_workspace, window, cx)
                    }
                    (_, Some(outside)) => {
                        log::debug!(target: "focus", "focus: gave back {outside:?}, still drawn");
                        window.focus(&outside, cx)
                    }
                    // what stood beneath the dialog may be drawn again only in this frame
                    (Some(spot), None) => spot.give_back_once_drawn(to_workspace, window, cx),
                    (None, None) => to_workspace(window, cx),
                }
            }
            None => {}
        }
        // focus moved here, mid-draw, leaves a cached page replaying its last frame until the
        // window draws again, with no ring and the accessibility focus elsewhere
        if window.focused(cx) != focused {
            ui::redraw_for_focus(window, cx);
        }
        self.follow_os_fullscreen(window, cx);

        let mut options = match show_sign_in {
            // The sign-in screen runs under the bar, so the bar keeps only the window controls
            // and its drag area over it.
            true => TitleBarOptions {
                border: false,
                transparent: true,
                ..TitleBarOptions::default()
            },
            false => self.options(cx),
        };
        // On small pages keep the page tools and their expandable filter in a row of
        // their own, leaving the title bar for navigation, search and window controls.
        let filtering = self
            .toolbar
            .as_ref()
            .is_some_and(|tools| tools.read(cx).filtering());
        let inline = TitleBar::fits_tools(window, cx)
            && (!filtering || Chrome::room(window, cx).fits(ui::Room::Vast));
        let tools = match inline {
            true => None,
            false => options.content.take(),
        };
        self.title_bar
            .update(cx, |bar, cx| bar.set_options(options, cx));

        let theme = *cx.theme();
        window.set_rem_size(theme.font_size);
        window.set_zoom(Musicat::global(cx).settings.read(cx).interface_scale(), cx);
        // An image behind the window covers it whole, so the desktop never shows through and
        // the window is opaque to it however thin its fills are.
        let backed = self.wallpaper.follow(window, cx);
        ui::Backed::set(backed, cx);
        let appearance = ui::backdrop(theme.blur_window, theme.transparent && !backed);
        if self.background != Some(appearance) {
            self.background = Some(appearance);
            window.set_background_appearance(appearance);
        }

        // Windows can only round a window's corners while it's opaque (DWM never rounds a
        // per-pixel-alpha window), so this only takes effect once `backdrop` above lands on
        // `Opaque`; Linux/FreeBSD round their own chrome directly instead, below.
        #[cfg(target_os = "windows")]
        {
            let rounding = match window.is_fullscreen() {
                true => ui::Rounding::Square,
                false => Musicat::global(cx).settings.read(cx).window_rounding(),
            };
            if self.rounded != Some(rounding) {
                self.rounded = Some(rounding);
                state::apply_window_rounding(window, rounding, cx);
            }
        }

        // AppKit lays the window out again while its toolbar changes and calls back into it, so
        // the change waits until this frame has drawn. Fullscreen has no corners to pick, and
        // AppKit keeps a fullscreen window's toolbar as a bar above the content, so the toolbar
        // goes on the way in and the frame is picked again on the way out.
        #[cfg(target_os = "macos")]
        match window.is_fullscreen() {
            true => {
                if self.framed.take().is_some() {
                    window.defer(cx, |window, cx| {
                        state::apply_window_rounding(window, ui::Rounding::Square, cx);
                    });
                }
            }
            false => {
                let settings = Musicat::global(cx).settings.read(cx);
                let framed = (
                    settings.window_rounding(),
                    crate::chrome::traffic_lights(
                        settings,
                        ui::snapped(theme.metrics.title_bar, window),
                        window.zoom(),
                    ),
                    window.zoom(),
                );
                if self.framed != Some(framed) {
                    self.framed = Some(framed);
                    window.defer(cx, move |window, cx| {
                        state::apply_window_rounding(window, framed.0, cx);
                        window.set_traffic_light_position(framed.1);
                    });
                }
            }
        }

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        {
            let decorations = Musicat::global(cx).settings.read(cx).window_decorations();
            if self.decorations != decorations {
                self.decorations = decorations;
                window.request_decorations(decorations);
            }
        }

        // GPUI can't clip a subtree to a rounded parent (its content mask is a plain
        // rectangle), so on Linux/FreeBSD each edge of the chrome that actually touches a
        // corner rounds itself to match — see `chrome::window_radius`, and `TitleBar` /
        // `PlayerBar` for the top and bottom edges. Rounding the root too keeps its own
        // background quad correct and costs nothing.
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let radius =
            crate::chrome::window_radius(Musicat::global(cx).settings.read(cx), cx, window);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        window.set_client_corner_radii(gpui::Corners::all(radius.unwrap_or_default()));
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let radius: Option<gpui::Pixels> = None;

        // The ambient field covers the window whole and carries the window's own opacity, so
        // the page colour under it would only stack a second alpha beneath that and leave a
        // see-through fullscreen reading nearly solid.
        let ambient = matches!(self.view, RootView::Fullscreen) && ambient::shown(cx);

        // The shell enters the way a page enters the workspace. An opaque window fades it
        // under a scrim of the page colour, which leaves the workspace's cached views alone,
        // and a see-through one fades the shell itself in under the player leaving, at the pace
        // `stacked` gives so the window stays as see-through as it is. The scrim reaches the
        // bottom corners of the window, so it rounds them. No shell takes the veil. The renderer
        // drops a backdrop inside a filtered layer, so fullscreen's frosted controls would show
        // flat until the veil lifted.
        let hidden = self.shell_hidden(window, cx);
        let dissolving = theme.transparent;
        // A see-through workspace paints its chrome and its sheet itself, each once, and the
        // page colour under them would stack a second alpha beneath both.
        let grounded = dissolving && !show_sign_in && matches!(self.view, RootView::Workspace);
        // A background image shows through only once it has decoded and the window's fills are
        // thin enough to let it. Behind opaque fills it is as good as absent.
        let pictured = backed && dissolving && self.wallpaper.shows();
        // Opening fullscreen fades the player in while it zooms up from a little smaller. The zoom
        // lets go as soon as what is left of it is under half a pixel. The player fades as one
        // layer, so the visualizer's band blurs only the player and arrives with it at full
        // strength rather than frosting the workspace under the fade. See `fading` for where it
        // fades each primitive on its own instead.
        let zooming = self.fullscreen_hidden(window, cx);
        let left = self.fullscreen_left(window, cx);
        let away = (zooming > 0. || left.is_some_and(|left| left > 0.))
            && self.shells.fullscreen.read(cx).cover_flies(window);
        // A player opening on its artwork tab below `Room::Wide` tucks the bar's cover away as
        // it fades in, and one closing from there brings it back as it fades out, so the player
        // bar under the fade moves along with the player's. The player is read only while it is
        // drawn, so a closed one redraws nothing when it changes.
        let drawn = matches!(self.view, RootView::Fullscreen) || left.is_some();
        let room = match drawn && self.shells.fullscreen.read(cx).tucks_cover(window) {
            false => 1.,
            true => match self.view {
                RootView::Fullscreen => zooming,
                RootView::Workspace => left.map_or(1., |left| 1. - left),
            },
        };
        let fade = 1. - zooming;
        // The fullscreen button swaps in place for the whole move, the workspace's entrance
        // included, since that scrim would otherwise dim the player bar's button once it is back.
        let swap = match self.view {
            RootView::Fullscreen if zooming > 0. => Phase::Opening,
            RootView::Workspace if left.is_some() || hidden > 0. => Phase::Closing,
            _ => Phase::Settled,
        };
        let viewport = window.viewport_size();
        let reach = f32::from(viewport.width.max(viewport.height));
        // Below `Room::Wide` the player keeps its controls where the player bar has them, so it
        // only fades in, since a zoom would slide them off the bar's under the fade. A see-through
        // window only fades it in too. The zoom is a layer, and a backdrop blurred into a layer
        // already holds the window's alpha, which the layer then lays over the window once more,
        // so the visualizer's band would stand darker until the zoom let go and then jump.
        let grows = ui::Room::of(viewport.width).fits(ui::Room::Wide) && !dissolving;
        // How many pixels the zoom still takes off the window's longer side. It lets go once
        // that is under one, half a pixel at each edge.
        let spread = zooming * SHELL_ZOOM * reach;
        let zoom = (grows && spread / 2. >= 0.5).then_some(1. - SHELL_ZOOM * zooming);
        let swap = ShellSwap {
            phase: swap,
            away,
            room,
            fade,
        };
        if cx.try_global::<ShellSwap>().is_none_or(|was| *was != swap) {
            cx.set_global(swap);
        }
        // A settled shell replays while something inside it redraws alone: the ambient field
        // under the player, or the page and the lyrics sheet in the workspace. Every move between
        // the shells renders it whole, since a cached view would replay the opacity and zoom it
        // was cached under.
        let settled = zooming == 0. && hidden == 0. && left.is_none();
        let shell = match self.view {
            RootView::Workspace if settled => self
                .shells
                .workspace
                .clone()
                .cached(StyleRefinement::default().flex_1().min_h_0().w_full())
                .into_any_element(),
            RootView::Workspace => self.shells.workspace.clone().into_any_element(),
            RootView::Fullscreen if settled => self
                .shells
                .fullscreen
                .clone()
                .cached(StyleRefinement::default().flex_1().min_h_0().w_full())
                .into_any_element(),
            RootView::Fullscreen => self.shells.fullscreen.clone().into_any_element(),
        };
        let footing = match self.view {
            RootView::Workspace => self.shells.workspace.read(cx).footing(window, cx),
            RootView::Fullscreen => self.shells.fullscreen.read(cx).footing(window, cx),
        };
        let raisable = matches!(self.view, RootView::Workspace);
        self.toasts.update(cx, |toasts, cx| {
            toasts.stand(footing, raisable, cx);
            toasts.over_welcome(show_sign_in, cx);
        });
        // The shell on its way out keeps the theme it wore, so a light workspace stays light
        // under the dark fullscreen coming in and the dark player stays dark over the workspace.
        let parted = self.parted.unwrap_or(theme);
        let bar = ui::snapped(theme.metrics.title_bar, window);
        // While fullscreen opens, the workspace it leaves stays whole under the title bar and the
        // player's ground fades in over it. gpui fades each primitive on its own rather than a
        // subtree as one, so fading the workspace out instead would keep its stacked panels
        // opaque while the page between them is already gone. A see-through window has nothing
        // solid to cover, so there the workspace fades out under the ground coming in, at the
        // pace that keeps the two together exactly as see-through as either. Nothing in it
        // answers the pointer, since the player above it occludes the window.
        let opening = zooming > 0. && matches!(self.view, RootView::Fullscreen);
        let leaving = opening.then(|| {
            div()
                .absolute()
                .inset_0()
                .when(dissolving, |this| {
                    this.opacity(stacked(1. - zooming, theme.background.a))
                })
                .child(parting(
                    &parted,
                    bar,
                    radius,
                    Some(match parted.transparent {
                        true => Ground::Bar,
                        false => Ground::Page,
                    }),
                    self.shells.workspace.clone(),
                ))
        });
        let arriving = opening.then(|| {
            div()
                .absolute()
                .inset_0()
                .opacity(1. - zooming)
                .map(|this| match ambient {
                    true => this.child(self.ambient.clone()),
                    false => this
                        .bg(theme.background)
                        .when_some(radius, |this, radius| this.rounded(radius)),
                })
        });
        let shell = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when(hidden > 0. && dissolving, |this| {
                        this.opacity(stacked(hidden, parted.background.a))
                    })
                    .when(zooming > 0., |this| {
                        fading(this, 1. - zooming, pictured).occlude()
                    })
                    .when_some(zoom, |this, zoom| this.layer_scale(zoom))
                    .child(shell),
            )
            // The scrim stops at the player bar, which the closing player hands its controls
            // back to in place, so the bar is whole the moment the player starts to fade.
            .when(hidden > 0. && !dissolving, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom(PlayerBar::height(window, cx))
                        .bg(theme.background)
                        .opacity(hidden),
                )
            })
            // The fullscreen player fades out over the workspace it gives way to, as one layer
            // that keeps the visualizer's band blurring at full strength until it is gone. The
            // layer stays just short of whole from its first frame, so the band never blurs the
            // workspace under it. See `fading` for where it fades each primitive on its own
            // instead.
            // Its cover draws above the fade and flies down onto the player bar's. Over a
            // see-through workspace it fades out with that workspace's entrance instead.
            .when_some(left, |this, left| {
                this.child(
                    fading(
                        div().absolute().left_0().right_0().bottom_0().top(-bar),
                        match grounded {
                            true => hidden,
                            false => left * left,
                        },
                        pictured,
                    )
                    .child(parting(
                        &parted,
                        bar,
                        radius,
                        match ambient::shown(cx) {
                            true => Some(Ground::Field(self.ambient.clone())),
                            // The root lays no page colour under a see-through workspace,
                            // so the player brings its own as it fades.
                            false => grounded.then_some(Ground::Page),
                        },
                        self.shells.fullscreen.clone(),
                    )),
                )
            })
            // Deferred above the dialogs, which are deferred too, so a toast raised while one is
            // open shows over it and its backdrop.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(deferred(self.toasts.clone()).with_priority(TOAST_LAYER)),
            )
            // Mounted over both shells, so a menu left open while they swap draws once.
            .children(self.overlays.mount(&CardMenu::entity(cx), window, cx))
            .children(self.dialogs.mount(&mut self.overlays, window, cx))
            .children(self.overlays.mount(&self.theme_invite, window, cx))
            .child(self.powerbar.clone());

        // Whether the page colour goes down under everything. The ambient field, the ground
        // fading in under an opening player and a see-through workspace each bring their own.
        let paged = !ambient && !opening && !grounded;
        let root = div()
            .relative()
            .flex()
            .font(self.font(cx))
            .flex_col()
            // Under a fractional scale a whole number of logical pixels can end between two
            // device pixels. Laying the root out on the device grid keeps everything hung from
            // the window's foot on it too, so the player bar draws the same at every height.
            .w(ui::snapped(viewport.width, window))
            .h(ui::snapped(viewport.height, window))
            .when_some(radius, |this, radius| {
                this.rounded(radius).overflow_hidden()
            })
            .when(paged && !backed, |this| this.bg(theme.background))
            .text_color(theme.foreground)
            .capture_any_mouse_down(|_, window, cx| {
                if ui::MiddleScroll::cancel(cx) {
                    window.refresh();
                    cx.stop_propagation();
                }
            })
            .capture_any_mouse_up(|event, window, cx| {
                if event.button == MouseButton::Middle
                    && ui::MiddleScroll::release(event.position, cx)
                {
                    window.refresh();
                }
            })
            .on_mouse_up_out(MouseButton::Middle, |event, window, cx| {
                if ui::MiddleScroll::release(event.position, cx) {
                    window.refresh();
                }
            })
            .capture_key_down(|event, window, cx| {
                if event.keystroke.key == "escape" && ui::MiddleScroll::cancel(cx) {
                    window.refresh();
                    cx.stop_propagation();
                }
            })
            .on_mouse_move(|event, window, cx| {
                ui::MiddleScroll::follow(event.position, window, cx);
            })
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, _, cx| this.through_history(false, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, _, cx| this.through_history(true, cx)),
            )
            // Tab walks the window's stops and F6 its regions from the title bar and the toasts
            // too, which lie outside the shells.
            .tabs_through_window()
            .jumps_regions()
            // A held toggle key would open and close its screen on every repeat.
            .throttle_toggles()
            .on_action(cx.listener(|this, _: &NavigateBack, _, cx| this.through_history(false, cx)))
            .on_action(
                cx.listener(|this, _: &NavigateForward, _, cx| this.through_history(true, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenFilter, window, cx| this.open_filter(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSearch, _, cx| this.open_search(cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .on_action(cx.listener(|this, _: &OpenHome, window, cx| {
                this.open_page(Destination::Home, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenHistory, window, cx| {
                this.open_page(Destination::History, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSongs, window, cx| {
                this.open_page(Destination::Library(LibraryTab::Songs), window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenAlbums, window, cx| {
                this.open_page(Destination::Library(LibraryTab::Albums), window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenArtists, window, cx| {
                this.open_page(Destination::Library(LibraryTab::Artists), window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenPlaylists, window, cx| {
                this.open_page(Destination::Library(LibraryTab::Playlists), window, cx)
            }))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
            .on_action(cx.listener(|this, _: &ToggleFullscreen, _, cx| this.toggle_fullscreen(cx)))
            .on_action(|_: &CloseWindow, window, cx| ui::request_window_close(window, cx))
            .on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
            .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
            .on_action(|_: &ToggleWindowFullscreen, window, _| window.toggle_fullscreen())
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(
                cx.listener(|this, _: &ToggleQueue, _, cx| this.show_side(SideTab::Queue, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleLyrics, _, cx| this.show_side(SideTab::Lyrics, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &TogglePowerbar, window, cx| {
                // The sign-in screen stands in for every shell, so there is nothing to search.
                if !this.signing_in && !this.screens.settings_open {
                    Powerbar::toggle(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ShowMembers, _, cx| this.reveal_side(SideTab::Members, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ShowComments, _, cx| {
                    this.reveal_side(SideTab::Comments, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ToggleMembers, _, cx| this.show_side(SideTab::Members, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleComments, _, cx| {
                    this.show_side(SideTab::Comments, cx)
                }),
            )
            // The background image lies under all of it and takes the page colour over itself.
            .when(backed, |this| {
                this.child(
                    self.wallpaper
                        .layer(radius, paged.then_some(theme.background), cx),
                )
            })
            // The ambient background sits behind everything, title bar included.
            .when(ambient && !opening, |this| this.child(self.ambient.clone()))
            .children(leaving)
            .children(arriving)
            // The sign-in screen fills the whole window, under the bar.
            .when(show_sign_in, |this| {
                this.child(div().absolute().inset_0().child(self.welcome.clone()))
            })
            // The bar only changes when it is told to, so a frame drawn for the lyrics or the
            // progress bar replays it rather than building it again.
            .child(
                div()
                    .w_full()
                    .flex_none()
                    // A see-through workspace's bar paints its own ground, so it fades in with
                    // the rest of the workspace rather than standing whole under the player
                    // leaving.
                    .when(hidden > 0. && grounded, |this| {
                        this.opacity(stacked(hidden, parted.background.a))
                    })
                    // A closed suggestion list passes its arrow keys on to the results.
                    .when(
                        router::trail(cx).read(cx).current() == Destination::Search,
                        |bar| {
                            bar.on_action(cx.listener(
                                |this, action: &ui::SelectNext, window, cx| {
                                    this.screens.search.update(cx, |view, cx| {
                                        view.select_next(action, window, cx)
                                    });
                                },
                            ))
                            .on_action(cx.listener(
                                |this, action: &ui::SelectPrevious, window, cx| {
                                    this.screens.search.update(cx, |view, cx| {
                                        view.select_previous(action, window, cx)
                                    });
                                },
                            ))
                        },
                    )
                    .child(
                        self.title_bar.clone().cached(
                            StyleRefinement::default()
                                .w_full()
                                .h(ui::snapped(theme.metrics.title_bar, window))
                                .flex_none(),
                        ),
                    )
                    // the page's tools in a row of their own are the page's, as they are in the
                    // bar: Tab and F6 reach them with the page and the window's keys work there
                    .when_some(tools, |this, tools| {
                        this.child(
                            div().region(ui::Region::Page).w_full().child(
                                ui::RailScroll::open("page-tools", window, cx).surface(
                                    div()
                                        .flex()
                                        .w_full()
                                        .items_center()
                                        .justify_end()
                                        .h(bar)
                                        .px(theme.metrics.pad)
                                        .bg(theme.sidebar)
                                        .key_context(input::WORKSPACE_CONTEXT)
                                        .child(tools),
                                    "page-tools-scroll",
                                    Pixels::ZERO,
                                ),
                            ),
                        )
                    }),
            )
            .when(!show_sign_in, |this| this.child(shell))
            // The welcome has no shell, and what a sign-out could not finish on this device is
            // said in a toast with a button to try again, so the stack is drawn over it too. It
            // shows those cleanups alone there, and nothing said to the account that left.
            .when(show_sign_in, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(deferred(self.toasts.clone()).with_priority(TOAST_LAYER)),
                )
            });
        // A closed menu or dialog fades out here, over everything else in the window.
        let root = root.child(ui::lingers());
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let root = root.child(WindowFrame::new());
        root
    }
}

/// Whether a page navigation shortcut may run: not during sign-in, not while settings or a
/// modal are open, and not while an input, form, quick search or cover viewer holds focus.
fn can_open_page(
    signing_in: bool,
    settings_open: bool,
    modal_open: bool,
    contexts: &[KeyContext],
) -> bool {
    if signing_in || settings_open || modal_open {
        return false;
    }
    !contexts.iter().any(|context| {
        context.contains(INPUT_CONTEXT)
            || context.contains(FORM_CONTEXT)
            || context.contains(SETTINGS_CONTEXT)
            || context.contains(POWERBAR_CONTEXT)
            || context.contains(COVER_VIEWER_CONTEXT)
    })
}

/// Whether the welcome stands in for the app: signed out, a sign-in that failed, or any session
/// not on a Musicat account. A Musicat account that is only out of reach keeps the workspace.
/// A sign-in in flight keeps whatever was showing when it started (`signing_in`).
fn shows_welcome(state: &SessionState, on_identity: bool, signing_in: bool) -> bool {
    match state {
        SessionState::SignedOut | SessionState::Failed(_) => true,
        SessionState::Restoring | SessionState::SignedIn(_) | SessionState::Offline(_) => {
            !on_identity
        }
        SessionState::Authorizing(_) => signing_in || !on_identity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure() -> state::Failure {
        state::Failure {
            problem: None,
            summary: "cannot reach musicat".to_owned(),
            detail: None,
        }
    }

    fn profile() -> music::UserProfile {
        music::UserProfile {
            id: "owner".to_owned(),
            display_name: "owner".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn no_session_and_a_sign_out_show_the_welcome() {
        assert!(shows_welcome(&SessionState::SignedOut, true, false));
        assert!(shows_welcome(&SessionState::SignedOut, false, false));
    }

    #[test]
    fn a_restored_or_unreachable_musicat_account_opens_the_app() {
        assert!(!shows_welcome(&SessionState::Restoring, true, false));
        assert!(!shows_welcome(
            &SessionState::SignedIn(profile()),
            true,
            false
        ));
        assert!(!shows_welcome(
            &SessionState::Offline(failure()),
            true,
            false
        ));
    }

    #[test]
    fn a_session_off_musicat_keeps_the_welcome() {
        assert!(shows_welcome(
            &SessionState::SignedIn(profile()),
            false,
            false
        ));
        assert!(shows_welcome(
            &SessionState::Offline(failure()),
            false,
            false
        ));
        assert!(shows_welcome(
            &SessionState::Authorizing(None),
            false,
            false
        ));
    }

    #[test]
    fn a_failed_sign_in_stays_on_the_welcome() {
        assert!(shows_welcome(&SessionState::Failed(failure()), true, false));
        assert!(shows_welcome(&SessionState::Authorizing(None), true, true));
        assert!(!shows_welcome(
            &SessionState::Authorizing(None),
            true,
            false
        ));
    }

    fn contexts(names: &[&str]) -> Vec<KeyContext> {
        names
            .iter()
            .map(|name| KeyContext::parse(name).expect("a valid context name"))
            .collect()
    }

    #[test]
    fn page_shortcuts_respect_sign_in_and_modal_focus() {
        assert!(can_open_page(
            false,
            false,
            false,
            &contexts(&["Workspace"])
        ));
        assert!(!can_open_page(
            true,
            false,
            false,
            &contexts(&["Workspace"])
        ));
        assert!(!can_open_page(
            false,
            true,
            false,
            &contexts(&["Workspace"])
        ));
        // A confirmation modal without a focus handle (such as Recents' Clear history dialog)
        // leaves only Workspace in the context stack and must still block Ctrl+1 navigation.
        assert!(!can_open_page(
            false,
            false,
            true,
            &contexts(&["Workspace"])
        ));
        for modal in [
            INPUT_CONTEXT,
            FORM_CONTEXT,
            SETTINGS_CONTEXT,
            POWERBAR_CONTEXT,
            COVER_VIEWER_CONTEXT,
        ] {
            assert!(
                !can_open_page(false, false, false, &contexts(&["Workspace", modal])),
                "page shortcut should be blocked under {modal}"
            );
        }
    }
}
