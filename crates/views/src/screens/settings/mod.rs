use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, FocusHandle, Focusable, KeyContext,
    MouseButton, MouseDownEvent, Pixels, Render, ScrollHandle, SharedString, Subscription, Task,
    Window, canvas, div, px,
};
use i18n::{Language, t};
use input::SEARCH_CONTEXT;
use router::{Destination, SettingsPage, SettingsTab, navigate};
use state::{
    AppSettings, DownloadsChanged, Equalizer, Io, Linked, Musicat, Outputs, Playback, Scan,
    Scrobbling, Session, Sleep, Updates,
};
use ui::FocusAfterFrame as _;
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Button, Card, Cascade, Choices, Deck, Dismiss, Dropdown, Input, Label, Lazy,
    Popovers, Roving, Scrollbar, ScrubberState, SelectNext, SelectPrevious, Spin, Submit,
    TabsWithin as _, Unfold, Vacancy, ease_out_quad, paced, snapped,
};

use crate::chrome::{Chrome, OutputPicker};
use crate::shared::part::Part;
use crate::shared::popups::SearchPopup;
use crate::shared::row_button::{GUTTER, RowButton as _};
use crate::shared::text;

mod about;
mod accounts;
mod appearance;
mod connect;
mod discord;
mod general;
mod keybinds;
mod layout;
mod linked;
mod lyrics;
mod modal;
mod now_playing;
mod playback;
mod player_bar;
mod preview;
mod rows;
mod scrobbling;
mod sound;
mod storage;
mod themes;

pub(crate) use layout::{Layout, SettingsFrame};
pub use modal::SettingsModal;
pub(crate) use rows::Row;

/// How much of the secondary colour fills the surface a group's rows stand on.
const SURFACE: f32 = 0.45;
/// The space between the parts of a page: its preview, its groups and what stands under them.
pub(super) const GROUPS: Pixels = px(28.);
/// Minimum width of the suggestions panel in covers, bounded by the dialog.
const SUGGESTION_WIDTH: f32 = 2.5;
/// How much a query found in a setting's title counts over one found in its detail.
const TITLE_WEIGHT: u32 = 2;
/// How many settings the panel under the search field suggests.
const SUGGESTED: usize = 6;
/// How long the setting a search result opened stays lit, so the eye finds it once the page
/// has moved to it.
const MARK_HOLD: Duration = Duration::from_millis(1400);
/// How long that light takes to fade once it has held, before the listener's pace stretches it.
const MARK_FADE: Duration = Duration::from_millis(900);
/// The picker keys the page's render watches, shared with the rows that open them.
const LANGUAGES: &str = "languages";
const TYPEFACES: &str = "typefaces";
/// The shortcut that puts the caret in the search field, whose key the field shows.
const OPEN_FILTER: &str = "open-filter";
/// How often the storage section measures the cache and the downloads again while its tab shows.
const STORAGE_POLL: Duration = Duration::from_secs(2);

/// The key context every settings row sets, naming its slot, so the page knows which row holds
/// the keyboard.
const SETTINGS_ROW: &str = "SettingsRow";

/// One setting, named without building anything. Pages list their settings as slots in groups,
/// a search scores slots by their title and detail, and only visible groups build their rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    IncludeSoundCloud,
    LocalFolder,
    /// Opens the Musicat account's own settings in the browser.
    ManageAccount,
    /// Toggles syncing playback history and queue continuation across Musicat devices.
    PlaybackSync,
    /// Logs the Musicat account out, as the account button's menu does.
    SignOut,
    /// The YouTube account connected beside the Musicat account, as a card.
    LinkedAccount,
    /// Whether the connected account's library shows among the listener's own.
    LinkedLibrary,
    /// Whether logging out of Musicat also signs out of the connected account.
    LinkedSignOut,
    Folders,
    Theme,
    Adaptive,
    Icons,
    Corners,
    /// How large every window draws, as a stepper of percents.
    Scale,
    /// The typeface and the text size, chosen in one row.
    Font,
    /// The image laid behind the whole window: its file's name, and the buttons that pick
    /// another and take it away.
    BackgroundImage,
    Opacity,
    /// The blur of the window over the desktop and of the menus over the app, as chips.
    Blur,
    /// The ambient background and its motion, as chips.
    Ambient,
    Visualizer,
    VisualizerScreens,
    VisualizerAbsolute,
    PlayerBarLayout,
    PlayerBarIsland,
    PlayerBarIslandPage,
    PlayerBarTransparent,
    PlayerBarTimeLeft,
    FullscreenControlsAutohide,
    OsFullscreen,
    Lyrics,
    Karaoke,
    BlurLyrics,
    ScrollPlainLyrics,
    Romanized,
    PanelLyricsSize,
    FullscreenLyricsSize,
    LyricsForLocal,
    Normalisation,
    Gapless,
    SponsorBlock,
    SkipAiMusic,
    IncludeMusicVideos,
    KeepTracks,
    CacheSize,
    CacheUsage,
    RetiredPlayer,
    DownloadsUsage,
    OfflineMode,
    OpenDownloads,
    Sleep,
    StayAwake,
    StreamQuality,
    StreamFormat,
    StreamBitrate,
    OutputDevice,
    OutputFailure,
    SampleRate,
    Buffer,
    MatchRate,
    Equalizer,
    YouTubeCast,
    /// The Discord status drawn as Discord shows it, changed by clicking its parts.
    Discord,
    /// The status's choices the card cannot show, as chips under it.
    DiscordOptions,
    DiscordCoverOfficial,
    /// The listener's own cover server, used while the official one is off.
    DiscordCoverServer,
    /// The switch that puts the playing track on the listener's Discord profile.
    DiscordPresence,
    /// Every scrobbling service, as cards.
    Scrobbles,
    ScrobbleProvider,
    /// The shortcut at this place in `input::shortcuts`.
    Keybind(usize),
    KeybindsReset,
    Startup,
    LaunchAtLogin,
    Panels,
    RowSize,
    Language,
    Tray,
    TrayIcon,
    NowPlayingOnFileOpen,
    TaskbarProgress,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    ServerSideDecorations,
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    Decorations,
    #[cfg(not(target_os = "macos"))]
    Side,
    Motion,
    Pace,
    AdaptiveMenu,
    ReadAhead,
    Version,
    Updates,
    AutoUpdate,
    Channel,
    Log,
    /// The row that opens a drill-in page of settings.
    Subpage(SettingsPage),
}

/// One group of a page: its name in a column of its own beside it, an optional block of option
/// cards, and the rows below them. A line sets it apart from the group above.
struct Group {
    title: Option<&'static str>,
    cards: Option<Slot>,
    rows: Vec<Slot>,
}

impl Group {
    /// A group named by the Fluent key `title`.
    fn new(title: &'static str) -> Self {
        Self {
            title: Some(title),
            cards: None,
            rows: Vec::new(),
        }
    }

    /// A group with no name, for a page whose first rows need none.
    fn untitled() -> Self {
        Self {
            title: None,
            cards: None,
            rows: Vec::new(),
        }
    }

    /// The setting drawn as option cards between the heading and the rows.
    fn cards(mut self, slot: Slot) -> Self {
        self.cards = Some(slot);
        self
    }

    fn rows(mut self, rows: impl IntoIterator<Item = Slot>) -> Self {
        self.rows.extend(rows);
        self
    }

    /// Every setting the group shows, cards first.
    fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        self.cards.into_iter().chain(self.rows.iter().copied())
    }
}

pub struct SettingsView {
    session: Entity<Session>,
    playback: Entity<Playback>,
    /// Measures the cache and the downloads again every so often while the storage section's
    /// tab is on screen, since tracks are kept and evicted as they play. None on every other page.
    storage: Option<Task<()>>,
    retired_player: Vec<std::path::PathBuf>,
    equalizer: Entity<Equalizer>,
    settings: Entity<AppSettings>,
    outputs: Entity<Outputs>,
    output_picker: Entity<OutputPicker>,
    /// The page the route names: a page of the tab on show, or a drill-in.
    page: SettingsPage,
    search: Entity<Input>,
    /// The search field's text, trimmed, which the panel under the field suggests settings for.
    typed: String,
    /// The query whose every match the page lists in place of its own settings, set by Enter in
    /// the search field. Empty means the page shows its own settings.
    query: String,
    /// Whether the panel under the search field is put away. Escape, Enter, a chosen result and
    /// the field losing the keyboard put it away. A click in the field or typing brings it back.
    dismissed: bool,
    /// The panel row the arrow keys are on.
    pick: Option<usize>,
    /// Keeps the keyboard choice visible when a short dialog cannot fit all the suggestions.
    suggestions: ScrollHandle,
    /// The panel's rows surfacing one after another as the query changes.
    cascade: Cascade,
    /// The panel's box, stretching to fit as rows come and go.
    unfold: Unfold,
    /// The setting the page holds in view once it is laid out: the one a search result opened,
    /// or the interface scale while its steps resize everything round it.
    reveal: Option<Slot>,
    /// The setting a search result opened and when, lit for a moment after the page moves to it.
    marked: Option<(Slot, Instant)>,
    /// Whether the next route keeps the search, for the list Enter asks for on the equalizer,
    /// which shares the header but not the page that lists it.
    keep_search: bool,
    scrollbar: Entity<Scrollbar>,
    /// Invalidates off-screen heights when data changes, without rebuilding them for each
    /// playback tick, animation frame or scroll update.
    layout_revision: u64,
    /// The column width, text size and rounding the cached heights were measured for.
    geometry: Option<(Pixels, Pixels, Pixels)>,
    opacity: ScrubberState,
    sleep: ScrubberState,
    pending_sleep: Option<Option<Sleep>>,
    cache: ScrubberState,
    /// The cache size a drag of its slider points at, until it lets go.
    pending_cache: Option<u32>,
    popovers: Popovers,
    /// The theme family whose variant menu opened last, which owns that menu's popover.
    theme_variants: Option<String>,
    /// The user's theme family waiting for the user to confirm its deletion.
    deleting_theme: Option<String>,
    scrobbling: Entity<Scrobbling>,
    scrobble_first: Entity<Input>,
    scrobble_second: Entity<Input>,
    /// The address of the listener's own cover server for the Discord status.
    cover_server: Entity<Input>,
    /// The service whose link dialog is open, by slug.
    scrobble_prompt: Option<&'static str>,
    /// The account connected beside the Musicat account.
    linked: Entity<Linked>,
    /// The field its cookies are pasted into.
    linked_secret: Entity<Input>,
    /// Whether the dialog that offers its ways to sign in is up.
    linked_choosing: bool,
    /// Whether its sign-in takes pasted cookies rather than the browser window's.
    linked_pasting: bool,
    /// Whether settings are the page on show, which is when a sign-in asked for elsewhere can
    /// be started here.
    open: bool,
    /// Holds the key focus while a dialog is up, so escape reaches the page and closes it,
    /// and is where the language and typeface pickers put it back when they close.
    focus: FocusHandle,
    /// Whether the focus has already been taken for the dialog that is up.
    grabbed: bool,
    /// What a dialog over the page lies in, so Tab walks that dialog's controls alone.
    dialog_area: FocusHandle,
    languages: SearchPopup,
    typefaces: SearchPopup,
    typeface_faced: RefCell<HashSet<SharedString>>,
    installed: Option<Vec<SharedString>>,
    loading_fonts: bool,
    font_task: Option<Task<()>>,
    /// The file dialog a background image is being picked in.
    background_task: Option<Task<()>>,
    /// What the pages' previews keep between frames.
    previews: preview::Previews,
    /// Each page's groups as a view of its own, made the first time the page shows, so a preview
    /// that moves renders the page without building them again.
    parts: Vec<(SettingsPage, Entity<Part<SettingsView>>)>,
    /// The shortcut, by id, whose new key the page is waiting for.
    recording: Option<&'static str>,
    /// Catches every key pressed while a shortcut records, before it does anything else.
    recorder: Option<Subscription>,
    /// The rails of option cards, each one stop for Tab that the arrows walk.
    theme_choices: Choices,
    /// The focus of the card beside the themes that opens their folder, which the theme rail
    /// glides into view as it does a theme.
    theme_folder: FocusHandle,
    icon_choices: Choices,
    corner_choices: Choices,
    layout_choices: Choices,
    /// The shortcuts' buttons, one stop for Tab that the arrows walk.
    keybind_rows: Entity<Roving<keybinds::KeyStop>>,
    /// Whether the keyboard walks the page, which then builds every group at once so Tab
    /// reaches the ones below the fold.
    walking: bool,
    updates: Entity<Updates>,
    /// Turns the icon of the button that checks for updates while the check runs.
    update_spin: RefCell<Spin>,
}

impl SettingsView {
    pub fn new(
        session: Entity<Session>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Musicat::global(cx).settings.clone();
        let scrobbling = Musicat::global(cx).scrobbling.clone();
        let equalizer = Musicat::global(cx).equalizer.clone();
        let outputs = Musicat::global(cx).outputs.clone();
        let updates = Musicat::global(cx).updates.clone();
        cx.observe(&updates, |this, _, cx| this.remeasure(cx))
            .detach();
        cx.observe(&equalizer, |this, _, cx| this.remeasure(cx))
            .detach();
        cx.observe(&outputs, |this, _, cx| this.remeasure(cx))
            .detach();
        cx.observe(&session, |this, _, cx| this.remeasure(cx))
            .detach();
        cx.observe(&scrobbling, |this, _, cx| this.remeasure(cx))
            .detach();
        let linked = Musicat::global(cx).linked.clone();
        cx.observe(&linked, |this, _, cx| {
            this.answer_linked_ask(cx);
            this.remeasure(cx);
        })
        .detach();
        cx.observe(&settings, |this, _, cx| {
            this.show_filter_shortcut(cx);
            this.remeasure(cx);
        })
        .detach();
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        let downloads = Musicat::global(cx).downloads.clone();
        cx.subscribe(&downloads, |_, _, _: &DownloadsChanged, cx| cx.notify())
            .detach();
        playback.update(cx, |playback, cx| playback.measure_storage(cx));
        let trail = router::trail(cx);
        cx.observe(&trail, |this, _, cx| this.poll_storage(cx))
            .detach();
        cx.observe(&Scan::global(cx), |this, _, cx| this.remeasure(cx))
            .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe_global::<ui::WindowBlur>(|this, cx| this.remeasure(cx))
            .detach();
        let me = cx.entity_id();
        let focus = cx.focus_handle();
        let languages = SearchPopup::new("settings-language-search", me, focus.clone(), cx);
        cx.observe(&languages.input(), |this, _, cx| {
            this.languages.changed(cx);
            cx.notify();
        })
        .detach();
        let typefaces = SearchPopup::new("settings-typeface-search", me, focus.clone(), cx);
        cx.observe(&typefaces.input(), |this, _, cx| {
            this.typefaces.changed(cx);
            cx.notify();
        })
        .detach();
        let search = cx.new(|cx| {
            Input::new("settings-search", cx)
                .icon("icons/search.svg")
                .blurred()
                .clearable()
        });
        // the search and the cover server's address are stops for Tab like the controls around
        let _ = search.read(cx).focus_handle(cx).tab_stop(true);
        let filter =
            input::shown(OPEN_FILTER, settings.read(cx).keybinds()).map(SharedString::from);
        search.update(cx, |input, cx| input.set_shortcut(filter, cx));
        cx.observe(&search, |this, input, cx| {
            let typed = input.read(cx).text().trim().to_owned();
            if typed == this.typed {
                return;
            }
            this.typed = typed;
            this.dismissed = false;
            this.pick = None;
            this.suggestions.scroll_to_item(0);
            // An emptied field goes back to the page rather than keeping the last results.
            if this.typed.is_empty() {
                this.list(String::new(), cx);
            }
            cx.notify();
        })
        .detach();

        let cover_server =
            cx.new(|cx| Input::new("settings-discord-cover-server-hint", cx).compact());
        let _ = cover_server.read(cx).focus_handle(cx).tab_stop(true);
        let typed = settings.read(cx).discord_cover_server().to_owned();
        cover_server.update(cx, |input, cx| input.set_text(typed, cx));
        // what is typed is kept only once the Save button is pressed, so no cover goes to a
        // half-typed address
        cx.observe(&cover_server, |_, _, cx| cx.notify()).detach();

        let popovers = Popovers::default();
        let output_picker = cx.new(|cx| OutputPicker::new(outputs.clone(), popovers.clone(), cx));
        let previews = preview::Previews::new(cx);

        let mut this = Self {
            session,
            updates,
            update_spin: RefCell::default(),
            storage: None,
            retired_player: Vec::new(),
            playback,
            equalizer,
            settings,
            outputs,
            output_picker,
            page: SettingsTab::General.lead(),
            search,
            typed: String::new(),
            query: String::new(),
            dismissed: false,
            pick: None,
            suggestions: ScrollHandle::new(),
            cascade: Cascade::default(),
            unfold: Unfold::default(),
            reveal: None,
            marked: None,
            keep_search: false,
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(me)),
            layout_revision: 0,
            geometry: None,
            opacity: ScrubberState::new("opacity"),
            sleep: ScrubberState::new("sleep"),
            pending_sleep: None,
            cache: ScrubberState::new("cache-size"),
            pending_cache: None,
            popovers,
            theme_variants: None,
            deleting_theme: None,
            focus,
            grabbed: false,
            dialog_area: cx.focus_handle(),
            scrobbling,
            scrobble_first: cx.new(|cx| Input::new("common-api-key", cx)),
            scrobble_second: cx.new(|cx| Input::new("settings-scrobble-secret", cx)),
            cover_server,
            scrobble_prompt: None,
            linked,
            // the cookies are a sign-in, so they draw as dots and are never read out or copied
            linked_secret: cx.new(|cx| Input::new("login-cookie-hint", cx).masked()),
            linked_choosing: false,
            linked_pasting: false,
            open: false,
            languages,
            typefaces,
            typeface_faced: RefCell::new(HashSet::new()),
            installed: None,
            loading_fonts: false,
            font_task: None,
            background_task: None,
            previews,
            parts: Vec::new(),
            recording: None,
            recorder: None,
            theme_choices: Choices::new(cx),
            theme_folder: cx.focus_handle().tab_stop(true),
            icon_choices: Choices::new(cx),
            corner_choices: Choices::new(cx),
            layout_choices: Choices::new(cx),
            keybind_rows: cx.new(|_| Roving::default()),
            walking: false,
        };
        this.poll_storage(cx);
        this
    }

    /// The folders may have been deleted while the file manager was in front.
    pub(crate) fn refresh_retired_player(&mut self, cx: &mut Context<Self>) {
        if matches!(
            router::trail(cx).read(cx).current(),
            Destination::Settings(_)
        ) {
            let folders = music::retired::folders();
            if self.retired_player != folders {
                self.retired_player = folders;
                self.remeasure(cx);
            }
        }
    }

    /// Starts measuring storage every [`STORAGE_POLL`] when the Storage tab comes on screen and
    /// stops when it leaves, so no other page wakes the app for it.
    fn poll_storage(&mut self, cx: &mut Context<Self>) {
        self.refresh_retired_player(cx);
        let shown = router::trail(cx).read(cx).current();
        let on_storage =
            matches!(shown, Destination::Settings(page) if page.tab() == SettingsTab::Storage);
        if !on_storage {
            self.storage = None;
            return;
        }
        if self.storage.is_some() {
            return;
        }
        self.storage = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STORAGE_POLL).await;
                let measured = this.update(cx, |this, cx| {
                    this.playback
                        .update(cx, |playback, cx| playback.measure_storage(cx));
                });
                if measured.is_err() {
                    return;
                }
            }
        }));
    }

    /// Resets the shared settings content before the equalizer covers it.
    pub(crate) fn reset_scroll(&mut self, cx: &mut Context<Self>) {
        self.reveal = None;
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        cx.notify();
    }

    /// Shows a page and ends any search. A new route starts at the top of its page, or at the
    /// setting a search result opened on it.
    pub(crate) fn select(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page != page {
            self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
            self.reveal = self.reveal.filter(|slot| {
                self.groups(page, cx)
                    .iter()
                    .any(|group| group.slots().any(|shown| shown == *slot))
            });
        }
        if self.page != page {
            self.stop_recording(cx);
        }
        self.page = page;
        self.popovers.close();
        self.previews.shown(page.tab());
        // a device plugged in since the list was read is only found by asking again
        if page.tab() == SettingsTab::Sound {
            self.outputs.update(cx, |outputs, cx| outputs.refresh(cx));
        }
        if !std::mem::take(&mut self.keep_search) {
            self.clear_search(cx);
        }
        self.answer_linked_ask(cx);
        cx.notify();
    }

    /// Starts the preview clock on opening and stops preview activity on closing.
    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.open = open;
        match open {
            true => {
                self.previews.opened();
                // every opening starts afresh: no search, drill-in, menu or scroll is kept from
                // the last time, while the settings themselves stay as they were saved
                self.clear_search(cx);
                self.query.clear();
                self.typed.clear();
                self.dismissed = false;
                self.reveal = None;
                self.walking = false;
                self.close_dialog(cx);
                self.popovers.close();
                self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
                cx.notify();
            }
            false => {
                self.previews.closed();
                self.stop_recording(cx);
            }
        }
    }

    /// Notes that the keyboard walks the dialog, so every group of the page is built for Tab to
    /// reach and the row it lands on scrolls into view.
    pub(crate) fn walk(&mut self, cx: &mut Context<Self>) {
        self.walking = true;
        cx.notify();
    }

    pub(crate) fn searching(&self) -> bool {
        !self.query.is_empty()
    }

    /// What holds the keyboard while settings are open, so keys and Tab stay in their dialog.
    pub(crate) fn dialog_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// The search field, which the keyboard shortcut for the page's filter focuses.
    pub(crate) fn search(&self) -> Entity<Input> {
        self.search.clone()
    }

    /// The search field with the panel of the settings that best answer what is typed, which the
    /// header draws. Enter opens the row the arrow keys are on, or else lists every match in
    /// place of the page. Building it never redraws the view, since the header draws it.
    pub(crate) fn search_field(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        // The field losing the keyboard puts the panel away, so focusing it again leaves the panel
        // shut until a click or a key asks for it. A change of focus redraws every view, so the
        // header always sees it. A blur listener would not do: the panel opening under the cached
        // header reads to it as a blur while the field keeps the keyboard.
        if !self.typing(window, cx) {
            self.dismissed = true;
            self.pick = None;
        }
        let open = self.panel_open(window, cx);
        // A closed panel forgets its rows and height, so the next one unfolds from nothing.
        if !open {
            self.cascade.clear();
            self.unfold.reset();
        }
        let panel = open.then(|| self.panel(window, cx));
        let metrics = cx.theme().metrics;
        let available = Layout::of(window, cx).dialog.width - metrics.inset * 2.;
        let field = div()
            // A click in the field asks for the panel. It listens in the capture phase because the
            // field stops the press.
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if event.button == MouseButton::Left && this.dismissed {
                    this.dismissed = false;
                    cx.notify();
                }
            }))
            .child(self.search.clone());
        let me = cx.entity().downgrade();

        div()
            .w_full()
            .key_context(SEARCH_CONTEXT)
            .on_action(cx.listener(Self::suggest_next))
            .on_action(cx.listener(Self::suggest_previous))
            .on_action(cx.listener(Self::submit_search))
            .child(
                Dropdown::new("settings-search-field", field)
                    .w_full()
                    .panel_min_width((metrics.cover * SUGGESTION_WIDTH).min(available))
                    .open(open)
                    .on_close(move |_, cx| {
                        me.update(cx, |this, cx| this.close_panel(cx)).ok();
                    })
                    .children(panel),
            )
            .into_any_element()
    }

    pub(crate) fn clear_search(&mut self, cx: &mut Context<Self>) {
        if !self.search.read(cx).text().is_empty() {
            self.search.update(cx, |input, cx| input.set_text("", cx));
        }
    }

    /// Lists every setting that answers `query` in place of the page, or brings the page back for
    /// an empty one. A new list starts at the top, since where the page was scrolled to answers
    /// for nothing there.
    fn list(&mut self, query: String, cx: &mut Context<Self>) {
        if self.query == query {
            return;
        }
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        if !query.is_empty() {
            self.reveal = None;
        }
        self.query = query;
        cx.notify();
    }

    /// Whether the panel under the search field shows: the field has the keyboard and holds
    /// something, and nothing put the panel away.
    fn panel_open(&self, window: &Window, cx: &App) -> bool {
        !self.dismissed && !self.typed.is_empty() && self.typing(window, cx)
    }

    /// Whether the search field has the keyboard.
    fn typing(&self, window: &Window, cx: &App) -> bool {
        self.search.read(cx).focus_handle(cx).is_focused(window)
    }

    fn close_panel(&mut self, cx: &mut Context<Self>) {
        self.dismissed = true;
        self.pick = None;
        cx.notify();
    }

    /// The settings the panel under the search field suggests for what is typed, best first.
    fn offers(&self, cx: &App) -> Vec<(SettingsPage, Slot)> {
        let mut offers = self.found(&self.typed, cx);
        offers.truncate(SUGGESTED);
        offers
    }

    /// Down in the search field: the next row of the panel, or the panel back once it was put
    /// away.
    fn suggest_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panel_open(window, cx) {
            if self.dismissed && !self.typed.is_empty() {
                self.dismissed = false;
                cx.notify();
            }
            return;
        }
        let Some(last) = self.offers(cx).len().checked_sub(1) else {
            return;
        };
        let next = self.pick.map_or(0, |at| (at + 1).min(last));
        self.pick = Some(next);
        self.suggestions.scroll_to_item(next);
        cx.notify();
    }

    /// Up in the search field: the row above in the panel, or back to the text from the first.
    fn suggest_previous(
        &mut self,
        _: &SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.panel_open(window, cx) {
            return;
        }
        if let Some(at) = self.pick {
            self.pick = at.checked_sub(1);
            self.suggestions.scroll_to_item(at.saturating_sub(1));
            cx.notify();
        }
    }

    /// Enter in the search field: opens the panel row the arrow keys are on, or else lists every
    /// setting that answers what is typed in place of the page.
    fn submit_search(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let picked = self
            .pick
            .filter(|_| self.panel_open(window, cx))
            .and_then(|at| self.offers(cx).get(at).copied());
        match picked {
            Some((page, slot)) => self.open_result(page, slot, window, cx),
            None => {
                self.list(self.typed.clone(), cx);
                self.close_panel(cx);
                // the equalizer draws the header over a page of its own, so the list opens on
                // the settings page it came from
                let shown = router::trail(cx).read(cx).current();
                if self.searching() && !matches!(shown, Destination::Settings(_)) {
                    self.keep_search = true;
                    navigate(Destination::Settings(self.page), cx);
                }
            }
        }
    }

    /// Takes one step back out of whatever is open on the page: a shortcut being recorded, then a
    /// dialog, then a menu, then the search. Returns false when nothing was open.
    pub(crate) fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.recording.is_some() {
            self.stop_recording(cx);
            return true;
        }
        if self.close_dialog(cx) {
            return true;
        }
        if self.popovers.any() {
            self.popovers.close();
            cx.notify();
            return true;
        }
        if !self.search.read(cx).text().is_empty() {
            self.clear_search(cx);
            return true;
        }
        false
    }

    /// The groups a page shows, in order.
    fn groups(&self, page: SettingsPage, cx: &App) -> Vec<Group> {
        match page {
            SettingsPage::Account => self.account_groups(cx),
            SettingsPage::Library => self.library_groups(),
            SettingsPage::Appearance => self.appearance_groups(),
            SettingsPage::PlayerBar => self.player_bar_groups(),
            SettingsPage::NowPlaying => self.now_playing_groups(cx),
            SettingsPage::Lyrics => self.lyrics_groups(cx),
            SettingsPage::Playback => self.playback_groups(cx),
            SettingsPage::Sound => self.sound_groups(cx),
            SettingsPage::Storage => self.storage_groups(cx),
            SettingsPage::Discord => self.discord_groups(cx),
            SettingsPage::Scrobbling => self.scrobbling_groups(cx),
            SettingsPage::General => self.general_groups(),
            SettingsPage::About => self.about_groups(),
            SettingsPage::Keybinds => self.keybinds_groups(),
            SettingsPage::MusicFolders => self.music_folders_groups(),
        }
    }

    /// Draws the key that opens the search in its field, which the user may have rebound.
    fn show_filter_shortcut(&self, cx: &mut Context<Self>) {
        let filter =
            input::shown(OPEN_FILTER, self.settings.read(cx).keybinds()).map(SharedString::from);
        self.search
            .update(cx, |input, cx| input.set_shortcut(filter, cx));
    }

    /// Invalidates cached block heights after data or settings change their layout.
    fn remeasure(&mut self, cx: &mut Context<Self>) {
        self.layout_revision = self.layout_revision.wrapping_add(1);
        cx.notify();
    }

    /// Keeps a block's measured height while it is off screen and builds its content only
    /// when visible, or once after its layout changes.
    fn lazy(
        &self,
        id: impl Into<ElementId>,
        cx: &Context<Self>,
        build: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) -> AnyElement + 'static,
    ) -> Lazy {
        let view = cx.entity();
        Lazy::new(id, move |window, cx| {
            view.update(cx, |this, cx| build(this, window, cx))
        })
        .revision(self.layout_revision)
    }

    /// What a page shows between its title and its groups, built only while visible.
    fn header(&self, page: SettingsPage, cx: &mut Context<Self>) -> Option<AnyElement> {
        match page {
            SettingsPage::Account | SettingsPage::About => Some(
                self.lazy((page.id(), 0_usize), cx, move |this, _, cx| match page {
                    SettingsPage::Account => this.profile(cx).into_any_element(),
                    _ => this.mark(cx).into_any_element(),
                })
                .into_any_element(),
            ),
            _ => None,
        }
    }

    /// The row that opens the drill-in `page`, named by it.
    fn subpage_row(&self, page: SettingsPage, cx: &App) -> AnyElement {
        Button::new(SharedString::from(format!(
            "settings-subpage-{}",
            page.id()
        )))
        .reachable()
        .label(i18n::lookup(page.key(), None))
        .drill(cx)
        .on_click(move |_, _, cx| navigate(Destination::Settings(page), cx))
        .into_any_element()
    }

    /// What a page shows under its groups, each part set apart by a line as a group is.
    fn footer(&self, page: SettingsPage) -> Vec<AnyElement> {
        match page {
            SettingsPage::About => {
                vec![
                    Beside::new(
                        Label::new(t!("settings-built-with-heart"))
                            .spoken("settings-built-with-heart"),
                    )
                    .into_any_element(),
                ]
            }
            _ => Vec::new(),
        }
    }

    /// The live preview above a page's first group, built and animated only while visible.
    fn preview(&self, page: SettingsPage, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(
            page,
            SettingsPage::NowPlaying | SettingsPage::Lyrics | SettingsPage::Sound
        ) {
            return None;
        }
        let view = cx.entity();
        Some(
            self.lazy((page.id(), 1_usize), cx, move |this, window, cx| {
                let previews = &this.previews;
                match page {
                    SettingsPage::NowPlaying => {
                        Some(previews.now_playing.clone().into_any_element())
                    }
                    SettingsPage::Lyrics => Some(previews.lyrics.clone().into_any_element()),
                    SettingsPage::Sound => {
                        preview::sound::preview(&previews.sound, this, window, cx)
                    }
                    _ => None,
                }
                .unwrap_or_else(|| div().into_any_element())
            })
            .on_visibility(move |shown, _, cx| {
                if !shown && page == SettingsPage::Sound {
                    view.update(cx, |this, _| this.previews.sound.hide());
                }
            })
            .into_any_element(),
        )
    }

    /// Every setting of every page that answers the query, best match first, with the page it
    /// lives on. Ties keep the order of the pages. Only titles and details are read and no row
    /// is built.
    fn found(&self, query: &str, cx: &App) -> Vec<(SettingsPage, Slot)> {
        let mut hits: Vec<(u32, SettingsPage, Slot)> = SettingsPage::ALL
            .into_iter()
            .flat_map(|page| {
                self.groups(page, cx)
                    .into_iter()
                    .flat_map(|group| group.slots().collect::<Vec<_>>())
                    .map(move |slot| (page, slot))
            })
            .filter_map(|(page, slot)| {
                self.slot_score(slot, query, cx)
                    .map(|score| (score, page, slot))
            })
            .collect();
        hits.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
        hits.into_iter()
            .map(|(_, page, slot)| (page, slot))
            .collect()
    }

    /// How well the slot answers `query`, or `None` when it does not. The query may span
    /// the title and the detail, and a hit in the title alone counts on top.
    fn slot_score(&self, slot: Slot, query: &str, cx: &App) -> Option<u32> {
        let (title, detail) = self.slot_meta(slot, cx)?;
        let both = format!("{} {}", title, detail);
        let whole = text::fuzzy(&both, query)?;
        let titled = text::fuzzy(&title, query).unwrap_or(0) * TITLE_WEIGHT;
        Some(whole + titled)
    }

    /// The title and detail a search is matched against, without building the row. Kept next
    /// to the slots: a new row needs its pair here to be found. A slot with no pair is left out
    /// of searches.
    fn slot_meta(&self, slot: Slot, cx: &App) -> Option<(SharedString, SharedString)> {
        let meta = match slot {
            Slot::Folders => return None,
            Slot::Startup => (t!("settings-startup"), t!("settings-startup-detail")),
            Slot::LaunchAtLogin => (
                t!("settings-launch-at-login"),
                t!("settings-launch-at-login-detail"),
            ),
            Slot::Panels => (t!("panels-customize"), t!("settings-panels-detail")),
            Slot::RowSize => (t!("settings-row-size"), t!("settings-row-size-detail")),
            Slot::Language => (t!("settings-language"), t!("settings-language-detail")),
            Slot::Tray => (
                t!("settings-close-to-tray"),
                t!("settings-close-to-tray-detail"),
            ),
            Slot::TrayIcon => (t!("settings-tray-icon"), t!("settings-tray-icon-detail")),
            Slot::NowPlayingOnFileOpen => (
                t!("settings-now-playing-on-file-open"),
                t!("settings-now-playing-on-file-open-detail"),
            ),
            Slot::TaskbarProgress => (
                t!("settings-taskbar-progress"),
                t!("settings-taskbar-progress-detail"),
            ),
            Slot::IncludeSoundCloud => (
                t!("settings-include-soundcloud"),
                t!("settings-include-soundcloud-detail"),
            ),
            Slot::LocalFolder => (
                t!("settings-local-music-folders"),
                match self.session.read(cx).local_paths().is_empty() {
                    true => t!("settings-local-folder-empty"),
                    false => SharedString::default(),
                },
            ),
            Slot::ManageAccount => (
                t!("settings-account-manage"),
                t!("settings-account-manage-detail"),
            ),
            Slot::PlaybackSync => (
                t!("settings-account-playback-sync"),
                t!("settings-account-playback-sync-detail"),
            ),
            Slot::SignOut => (
                t!("settings-account-log-out"),
                match self.session.read(cx).on_musicat() {
                    true => t!("settings-account-log-out-musicat-detail"),
                    false => t!("settings-account-log-out-detail"),
                },
            ),
            Slot::LinkedAccount => self.linked_meta(),
            Slot::LinkedLibrary => (
                t!("settings-youtube-library"),
                t!("settings-youtube-library-detail"),
            ),
            Slot::LinkedSignOut => (
                t!("settings-youtube-sign-out"),
                t!("settings-youtube-sign-out-detail"),
            ),
            Slot::Theme => (t!("settings-theme"), t!("settings-theme-detail")),
            Slot::Adaptive => (t!("settings-adaptive"), t!("settings-adaptive-detail")),
            Slot::Ambient => (
                t!("settings-group-background"),
                format!(
                    "{} {} {} {}",
                    t!("settings-ambient"),
                    t!("settings-ambient-detail"),
                    t!("settings-ambient-motion"),
                    t!("settings-ambient-motion-detail")
                )
                .into(),
            ),
            Slot::Visualizer => (t!("settings-visualizer"), t!("settings-visualizer-detail")),
            Slot::PlayerBarLayout => (
                t!("settings-player-bar-layout"),
                t!("settings-player-bar-layout-detail"),
            ),
            Slot::PlayerBarIsland => (
                t!("settings-player-bar-island"),
                t!("settings-player-bar-island-detail"),
            ),
            Slot::PlayerBarIslandPage => (
                t!("settings-player-bar-island-page"),
                t!("settings-player-bar-island-page-detail"),
            ),
            Slot::PlayerBarTransparent => (
                t!("settings-player-bar-transparent"),
                t!("settings-player-bar-transparent-detail"),
            ),
            Slot::PlayerBarTimeLeft => (
                t!("settings-player-bar-time-left"),
                t!("settings-player-bar-time-left-detail"),
            ),
            Slot::VisualizerScreens => (
                t!("settings-visualizer-screens"),
                t!("settings-visualizer-screens-detail"),
            ),
            Slot::VisualizerAbsolute => (
                t!("settings-visualizer-absolute"),
                t!("settings-visualizer-absolute-detail"),
            ),
            Slot::Icons => (t!("settings-icons"), t!("settings-icons-detail")),
            Slot::BackgroundImage => (
                t!("settings-background-image"),
                t!("settings-background-image-detail"),
            ),
            Slot::Opacity => (t!("settings-opacity"), t!("settings-opacity-detail")),
            Slot::Blur => (
                t!("settings-blur-title"),
                format!(
                    "{} {} {} {}",
                    t!("settings-blur-window"),
                    match ui::COMPOSITOR_OPACITY {
                        true => t!("settings-blur-window-compositor-detail"),
                        false => t!("settings-blur-window-detail"),
                    },
                    t!("settings-blur"),
                    t!("settings-blur-detail")
                )
                .into(),
            ),
            Slot::Corners => (t!("settings-corners"), t!("settings-corners-detail")),
            Slot::FullscreenControlsAutohide => (
                t!("settings-fullscreen-controls-autohide"),
                t!("settings-fullscreen-controls-autohide-detail"),
            ),
            Slot::OsFullscreen => (
                t!("settings-os-fullscreen"),
                t!("settings-os-fullscreen-detail"),
            ),
            Slot::PanelLyricsSize => (
                t!("settings-panel-lyrics-size"),
                t!("settings-panel-lyrics-size-detail"),
            ),
            Slot::FullscreenLyricsSize => (
                t!("settings-fullscreen-lyrics-size"),
                t!("settings-fullscreen-lyrics-size-detail"),
            ),
            Slot::BlurLyrics => (
                t!("settings-blur-lyrics"),
                t!("settings-blur-lyrics-detail"),
            ),
            Slot::ScrollPlainLyrics => (
                t!("settings-scroll-plain-lyrics"),
                t!("settings-scroll-plain-lyrics-detail"),
            ),
            Slot::Font => (
                t!("settings-typeface"),
                format!(
                    "{} {} {}",
                    t!("settings-typeface-detail"),
                    t!("settings-font"),
                    t!("settings-font-detail")
                )
                .into(),
            ),
            Slot::Scale => (t!("settings-scale"), t!("settings-scale-detail")),
            Slot::Motion => (t!("settings-motion"), t!("settings-motion-detail")),
            Slot::Pace => (t!("settings-pace"), t!("settings-pace-detail")),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Slot::ServerSideDecorations => (
                t!("settings-server-side-decorations"),
                t!("settings-server-side-decorations-detail"),
            ),
            #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
            Slot::Decorations => (
                t!("settings-window-controls"),
                t!("settings-window-controls-detail"),
            ),
            #[cfg(not(target_os = "macos"))]
            Slot::Side => (
                t!("settings-controls-side"),
                t!("settings-controls-side-detail"),
            ),
            Slot::AdaptiveMenu => (
                t!("settings-adaptive-menu"),
                t!("settings-adaptive-menu-detail"),
            ),
            Slot::ReadAhead => (t!("settings-read-ahead"), t!("settings-read-ahead-detail")),
            Slot::Normalisation => (
                t!("settings-normalisation"),
                t!("settings-normalisation-detail"),
            ),
            Slot::Gapless => (t!("settings-gapless"), t!("settings-gapless-detail")),
            Slot::SponsorBlock => (
                t!("settings-sponsorblock"),
                t!("settings-sponsorblock-detail"),
            ),
            Slot::SkipAiMusic => (
                t!("settings-skip-ai-music"),
                t!("settings-skip-ai-music-detail"),
            ),
            Slot::IncludeMusicVideos => (
                t!("settings-include-music-videos"),
                t!("settings-include-music-videos-detail"),
            ),
            Slot::KeepTracks => (
                t!("settings-keep-tracks"),
                match self.session.read(cx).on_musicat() {
                    true => t!("settings-keep-tracks-musicat-detail"),
                    false => t!("settings-keep-tracks-detail"),
                },
            ),
            Slot::CacheSize => (t!("settings-cache-size"), t!("settings-cache-size-detail")),
            Slot::RetiredPlayer => (
                t!("settings-retired-player"),
                t!("settings-retired-player-detail"),
            ),
            Slot::CacheUsage => (
                t!("settings-space-used"),
                match self.session.read(cx).on_musicat() {
                    true => t!("settings-cache-used-musicat-detail"),
                    false => t!("settings-cache-used-detail"),
                },
            ),
            Slot::DownloadsUsage => (
                t!("settings-space-used"),
                match self.session.read(cx).on_musicat() {
                    true => t!("settings-downloads-used-musicat-detail"),
                    false => t!("settings-downloads-used-detail"),
                },
            ),
            Slot::OfflineMode => (
                t!("settings-offline-mode"),
                match self.session.read(cx).on_musicat() {
                    true => t!("settings-offline-mode-musicat-detail"),
                    false => t!("settings-offline-mode-detail"),
                },
            ),
            Slot::OpenDownloads => (
                t!("settings-downloads-open"),
                t!("settings-downloads-open-detail"),
            ),
            Slot::StreamQuality => (
                t!("settings-stream-quality"),
                t!("settings-stream-quality-detail"),
            ),
            Slot::StreamFormat => (
                t!("settings-stream-format"),
                t!("settings-stream-format-detail"),
            ),
            Slot::StreamBitrate => (
                t!("settings-stream-bitrate"),
                t!("settings-stream-bitrate-detail"),
            ),
            Slot::Sleep => (t!("settings-sleep"), t!("settings-sleep-detail")),
            Slot::StayAwake => (t!("settings-stay-awake"), t!("settings-stay-awake-detail")),
            Slot::OutputDevice => (
                t!("settings-output-device"),
                t!("settings-output-device-detail"),
            ),
            Slot::OutputFailure => self.output_failure(cx),
            Slot::SampleRate => (
                t!("settings-sample-rate"),
                t!("settings-sample-rate-detail"),
            ),
            Slot::Buffer => (t!("settings-buffer"), t!("settings-buffer-detail")),
            Slot::MatchRate => (t!("settings-match-rate"), t!("settings-match-rate-detail")),
            Slot::Equalizer => (
                t!("settings-equalizer"),
                format!(
                    "{} {}",
                    t!("settings-equalizer-detail"),
                    t!("settings-equalizer-preset-detail")
                )
                .into(),
            ),
            Slot::Lyrics => (t!("settings-lyrics"), t!("settings-lyrics-detail")),
            Slot::Karaoke => (
                t!("settings-karaoke-lyrics"),
                t!("settings-karaoke-lyrics-detail"),
            ),
            Slot::Romanized => (
                t!("settings-romanized-lyrics"),
                t!("settings-romanized-lyrics-detail"),
            ),
            Slot::LyricsForLocal => (
                t!("settings-lyrics-for-local-files"),
                t!("settings-lyrics-for-local-files-detail"),
            ),
            Slot::YouTubeCast => (
                t!("settings-youtube-cast"),
                t!("settings-youtube-cast-detail"),
            ),
            Slot::DiscordPresence => (t!("settings-discord"), t!("settings-discord-detail")),
            Slot::Discord => (
                t!("settings-discord-preview"),
                [
                    "settings-discord-name",
                    "settings-discord-name-detail",
                    "settings-discord-display",
                    "settings-discord-display-detail",
                    "settings-discord-badge",
                    "settings-discord-badge-detail",
                    "settings-discord-buttons",
                    "settings-discord-buttons-detail",
                ]
                .map(|key| i18n::lookup(key, None).to_string())
                .join(" ")
                .into(),
            ),
            Slot::DiscordOptions => (
                t!("settings-group-status"),
                [
                    "settings-discord-show-paused",
                    "settings-discord-show-paused-detail",
                    "settings-discord-anonymous",
                    "settings-discord-anonymous-detail",
                    "settings-discord-show-album",
                    "settings-discord-show-album-detail",
                    "settings-discord-upload-covers",
                    "settings-discord-upload-covers-detail",
                    "settings-artwork-for-local-files",
                    "settings-artwork-for-local-files-detail",
                ]
                .map(|key| i18n::lookup(key, None).to_string())
                .join(" ")
                .into(),
            ),
            Slot::DiscordCoverOfficial => (
                t!("settings-discord-cover-official"),
                SharedString::default(),
            ),
            Slot::DiscordCoverServer => (t!("common-server-address"), SharedString::default()),
            Slot::Scrobbles => self.scrobbles_meta(cx),
            Slot::ScrobbleProvider => self.scrobble_provider_meta(cx)?,
            Slot::Keybind(index) => self.keybind_meta(index, cx)?,
            Slot::KeybindsReset => (t!("keybinds-reset-all"), SharedString::default()),
            Slot::Version => (t!("settings-version"), t!("settings-version-detail")),
            Slot::Updates => (
                t!("settings-auto-check"),
                t!("settings-check-updates-detail"),
            ),
            Slot::AutoUpdate => (
                t!("settings-auto-update"),
                t!("settings-auto-update-detail"),
            ),
            Slot::Channel => (
                t!("settings-update-channel"),
                t!("settings-update-channel-detail"),
            ),
            Slot::Log => (t!("settings-log"), t!("settings-log-detail")),
            Slot::Subpage(page) => (i18n::lookup(page.key(), None), SharedString::default()),
        };
        Some(meta)
    }

    /// Builds the slot's row or cards when its group is visible or needs measuring.
    fn slot_element(&self, slot: Slot, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match slot {
            Slot::Startup => self.startup_row(cx),
            Slot::LaunchAtLogin => self.launch_at_login_row(cx),
            Slot::Panels => self.panels_row(cx),
            Slot::RowSize => self.row_size_row(cx),
            Slot::Language => self.language_row(cx),
            Slot::Tray => self.tray_row(cx),
            Slot::TrayIcon => self.tray_icon_row(cx),
            Slot::NowPlayingOnFileOpen => self.now_playing_on_file_open_row(cx),
            Slot::TaskbarProgress => self.taskbar_progress_row(cx),
            Slot::IncludeSoundCloud => self.include_soundcloud_row(cx),
            Slot::LocalFolder => self.local_folder_row(cx),
            Slot::ManageAccount => self.manage_account_row(),
            Slot::PlaybackSync => self.playback_sync_row(cx),
            Slot::SignOut => self.sign_out_row(cx),
            Slot::LinkedAccount => self.linked_card(cx),
            Slot::LinkedLibrary => self.linked_library_row(cx),
            Slot::LinkedSignOut => self.linked_sign_out_row(cx),
            Slot::Folders => self.folders(cx),
            Slot::Theme | Slot::Icons | Slot::Corners => div().into_any_element(),
            Slot::Adaptive => self.adaptive_row(cx),
            Slot::Ambient => self.ambient_row(cx),
            Slot::Visualizer => self.visualizer_row(cx),
            Slot::PlayerBarLayout => div().into_any_element(),
            Slot::PlayerBarIsland => self.player_bar_island_row(cx),
            Slot::PlayerBarIslandPage => self.player_bar_island_page_row(cx),
            Slot::PlayerBarTransparent => self.player_bar_transparent_row(cx),
            Slot::PlayerBarTimeLeft => self.player_bar_time_left_row(cx),
            Slot::VisualizerScreens => self.visualizer_screens_row(cx),
            Slot::VisualizerAbsolute => self.visualizer_absolute_row(cx),
            Slot::BackgroundImage => self.background_image_row(cx),
            Slot::Opacity => self.opacity_row(cx),
            Slot::Blur => self.blur_row(cx),
            Slot::FullscreenControlsAutohide => self.fullscreen_controls_autohide_row(cx),
            Slot::OsFullscreen => self.os_fullscreen_row(cx),
            Slot::PanelLyricsSize => self.panel_lyrics_size_row(cx),
            Slot::FullscreenLyricsSize => self.fullscreen_lyrics_size_row(cx),
            Slot::BlurLyrics => self.blur_lyrics_row(cx),
            Slot::ScrollPlainLyrics => self.scroll_plain_lyrics_row(cx),
            Slot::Scale => self.scale_row(cx),
            Slot::Font => self.font_row(window, cx),
            Slot::Motion => self.motion_row(cx),
            Slot::Pace => self.pace_row(cx),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Slot::ServerSideDecorations => self.server_side_decorations_row(cx),
            #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
            Slot::Decorations => self.decorations_row(cx),
            #[cfg(not(target_os = "macos"))]
            Slot::Side => self.side_row(window, cx),
            Slot::AdaptiveMenu => self.adaptive_menu_row(cx),
            Slot::ReadAhead => self.read_ahead_row(cx),
            Slot::Normalisation => self.playback_row(cx),
            Slot::Gapless => self.gapless_row(cx),
            Slot::SponsorBlock => self.sponsorblock_row(cx),
            Slot::SkipAiMusic => self.skip_ai_music_row(cx),
            Slot::IncludeMusicVideos => self.include_music_videos_row(cx),
            Slot::KeepTracks => self.keep_tracks_row(cx),
            Slot::CacheSize => self.cache_size_row(window, cx),
            Slot::CacheUsage => self.cache_usage_row(cx),
            Slot::RetiredPlayer => self.retired_player_row(),
            Slot::DownloadsUsage => self.downloads_usage_row(cx),
            Slot::OfflineMode => self.offline_mode_row(cx),
            Slot::OpenDownloads => self.open_downloads_row(cx),
            Slot::StreamQuality => self.stream_quality_row(cx),
            Slot::StreamFormat => self.stream_format_row(cx),
            Slot::StreamBitrate => self.stream_bitrate_row(cx),
            Slot::Sleep => self.sleep_row(window, cx),
            Slot::StayAwake => self.stay_awake_row(cx),
            Slot::OutputDevice => self.output_device_row(cx),
            Slot::OutputFailure => self.output_failure_row(cx),
            Slot::SampleRate => self.sample_rate_row(cx),
            Slot::Buffer => self.buffer_row(cx),
            Slot::MatchRate => self.match_rate_row(cx),
            Slot::Equalizer => self.equalizer_row(cx),
            Slot::Lyrics => self.lyrics_row(cx),
            Slot::Karaoke => self.karaoke_lyrics_row(cx),
            Slot::Romanized => self.romanized_lyrics_row(cx),
            Slot::LyricsForLocal => self.lyrics_for_local_files_row(cx),
            Slot::YouTubeCast => self.youtube_cast_row(cx),
            Slot::DiscordPresence => self.discord_presence_row(cx),
            Slot::Discord => self.discord_card(window, cx),
            Slot::DiscordOptions => self.discord_options(cx),
            Slot::DiscordCoverOfficial => self.discord_cover_official_row(cx),
            Slot::DiscordCoverServer => self.discord_cover_server_row(cx),
            Slot::Scrobbles => div().into_any_element(),
            Slot::ScrobbleProvider => self.scrobble_provider_row(cx),
            Slot::Keybind(index) => self.keybind_row(index, cx),
            Slot::KeybindsReset => self.keybinds_reset_row(cx),
            Slot::Version => self.version_row(window, cx),
            Slot::Updates => self.updates_row(cx),
            Slot::AutoUpdate => self.auto_update_row(cx),
            Slot::Channel => self.channel_row(cx),
            Slot::Log => self.log_row(cx),
            Slot::Subpage(page) => self.subpage_row(page, cx),
        }
    }

    /// Builds the option cards a group shows above its rows. A slot with no cards of its own
    /// draws its row instead.
    fn cards(&self, slot: Slot, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match slot {
            Slot::Scrobbles => self.scrobble_cards(window, cx),
            Slot::Theme => self.theme_cards(window, cx),
            Slot::Icons => self.icon_cards(window, cx),
            Slot::Corners => self.corner_cards(window, cx),
            Slot::PlayerBarLayout => self.player_bar_cards(window, cx),
            slot => self.slot_element(slot, window, cx),
        }
    }

    /// One group: its name over it, heard as a heading at `level`, its option cards, then its
    /// rows together on a surface with a hairline between each two, the way Liner groups a
    /// section's rows.
    fn group(
        &self,
        group: Group,
        level: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let Group { title, cards, rows } = group;
        let carded = cards.is_some();
        // Let longer translations wrap above both cards and rows.
        let heading = title.map(|key| {
            Label::new(i18n::lookup(key, None))
                .eyebrow()
                .flex_1()
                .min_w_0()
                .heading(SharedString::from(format!("settings-group-{key}")), level)
        });
        let cards = cards.map(|slot| {
            let cards = self.cards(slot, window, cx);
            let cards = self.marking(slot, cards, window, cx);
            self.revealing(slot, cards, cx)
        });
        let rows = rows
            .into_iter()
            .map(|slot| {
                let row = self.slot_element(slot, window, cx);
                let row = self.marking(slot, row, window, cx);
                self.revealing(slot, row, cx)
            })
            .collect::<Vec<_>>();
        // the rows stand together on a surface of their own, a hairline between each two, padded
        // as far in as a drill row's hover and a search's light reach, so both fill it edge to
        // edge
        let rows = (!rows.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .when(carded, |rows| rows.mt_3())
                .px(theme.metrics.pad * GUTTER)
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(SURFACE))
                .children(rows.into_iter().enumerate().map(|(index, row)| {
                    div()
                        .when(index > 0, |row| {
                            row.border_t_1().border_color(theme.table_row_border)
                        })
                        .child(row)
                }))
        });

        let body = div().flex().flex_col().children(cards).children(rows);
        Beside::new(body)
            .when_some(heading, Beside::label)
            .into_any_element()
    }

    /// Lights `element` while it is the setting a search result just opened, in the fill the
    /// result had while picked in the panel, and lets the light fade once it has held. The light
    /// reaches a little past the column on both sides, as a drill row's hover does.
    fn marking(&self, slot: Slot, element: AnyElement, window: &Window, cx: &App) -> AnyElement {
        let level = self.mark_level(slot, window, cx);
        if level <= 0. {
            return element;
        }
        let theme = cx.theme();

        div()
            .relative()
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .mx(-(theme.metrics.pad * GUTTER))
                    .rounded(theme.radius)
                    .bg(theme.table_active.opacity(level)),
            )
            .child(element)
            .into_any_element()
    }

    /// How lit `slot` stands: 1 while a search result has just opened it, easing to 0 once the
    /// light has held, and 0 for any other setting. It asks for frames until the light is out.
    /// Under reduced motion the light goes out at once rather than fading.
    fn mark_level(&self, slot: Slot, window: &Window, cx: &App) -> f32 {
        let Some((marked, since)) = self.marked else {
            return 0.;
        };
        if marked != slot {
            return 0.;
        }
        let level = match since.elapsed().checked_sub(MARK_HOLD) {
            None => 1.,
            Some(_) if cx.reduce_motion() => 0.,
            Some(fading) => {
                let span = paced(MARK_FADE).as_secs_f32().max(f32::EPSILON);
                1. - ease_out_quad((fading.as_secs_f32() / span).min(1.))
            }
        };
        if level > 0. {
            window.request_animation_frame();
        }
        level
    }

    /// Wraps `element` in its row's key context, which tells the page which row holds the
    /// keyboard, and, while it is what the tab waits to reveal, keeps it just below the header,
    /// clear of the fade. The tab holds it there through content above it arriving late, until
    /// the user scrolls, clicks, walks into another row with the keyboard or leaves.
    ///
    /// A stop the keyboard reaches brings itself into view through the page's scroller, as
    /// `ui::reveal` has every stop do, so a row asks for nothing of its own.
    fn revealing(&self, slot: Slot, element: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let element = div().key_context(row_context(slot)).child(element);
        if self.reveal != Some(slot) {
            return element.into_any_element();
        }
        let element = element.into_any_element();
        let bar = self.scrollbar.clone();
        let view = cx.entity().downgrade();

        div()
            .relative()
            .child(element)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let lead = Layout::of(window, cx).clear();
                        let scroll = bar.read(cx).scroll().clone();
                        let at = scroll.offset().y;
                        let top = bounds.top() - scroll.bounds().top() - at;
                        let to = (-(top - lead).max(Pixels::ZERO)).max(-scroll.max_offset().y);
                        if (to - at).abs() < px(0.5) {
                            return;
                        }
                        window.on_next_frame(move |_, cx| {
                            bar.update(cx, |bar, _| bar.place(to));
                            view.update(cx, |_, cx| cx.notify()).ok();
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }

    /// The page on show: what stands over its groups, its preview, and its groups. The frame
    /// draws the page's name.
    fn tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let page = self.page;
        let part = self.part(page, cx);
        let inset = cx.theme().metrics.inset;

        // the Now playing preview stands beside its settings where the column has room, and
        // every other preview over them
        let groups = div().flex().flex_col().child(Part::shown(&part, cx));
        let preview = self.preview(page, cx);
        let beside = (page == SettingsPage::NowPlaying)
            .then(|| preview::now_playing::beside(window, cx))
            .flatten();
        let (above, body) = match (preview, beside) {
            (Some(preview), Some(width)) => (
                None,
                div()
                    .flex()
                    .items_start()
                    .gap(inset)
                    .child(div().flex_none().w(width).child(preview))
                    .child(groups.flex_1().min_w_0())
                    .into_any_element(),
            ),
            (preview, _) => (preview, groups.into_any_element()),
        };

        div()
            .flex()
            .flex_col()
            .gap(GROUPS)
            .children(self.header(page, cx))
            .children(above)
            .child(body)
    }

    /// The view that draws `page`'s groups, made the first time the page shows.
    fn part(&mut self, page: SettingsPage, cx: &mut Context<Self>) -> Entity<Part<Self>> {
        if let Some((_, part)) = self.parts.iter().find(|(shown, _)| *shown == page) {
            return part.clone();
        }
        let view = cx.entity();
        let part = cx.new(|cx| {
            Part::new(
                &view,
                move |this: &mut Self, window, cx| this.sections(page, window, cx),
                cx,
            )
        });
        self.parts.push((page, part.clone()));
        part
    }

    /// The groups of `page` and what it shows under them, each set apart from the one above as
    /// far as the parts of a page are, as the page's part draws them. The groups' names are
    /// headings a level under the page's title.
    fn sections(&self, page: SettingsPage, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let level = 2;
        let groups = self.groups(page, cx);
        let mut blocks = groups
            .into_iter()
            .enumerate()
            .map(|(index, group)| {
                let key = ElementId::from((page.id(), index + 3));
                // A search target must lay out even off screen so its reveal marker
                // can position the scroll. The other groups keep their cached heights.
                match self.walking
                    || self
                        .reveal
                        .is_some_and(|reveal| group.slots().any(|slot| reveal == slot))
                {
                    // built in place under the id its lazy block has, so every control inside
                    // keeps its focus as Tab starts the walk that builds them all
                    true => div()
                        .id(key)
                        .w_full()
                        .flex_none()
                        .child(self.group(group, level, window, cx))
                        .into_any_element(),
                    false => self
                        .lazy(key, cx, move |this, window, cx| {
                            this.group(group, level, window, cx)
                        })
                        .into_any_element(),
                }
            })
            .collect::<Vec<_>>();
        blocks.extend(self.footer(page));
        let blocks = blocks
            .into_iter()
            .enumerate()
            .map(|(index, shown)| div().when(index > 0, |this| this.mt(GROUPS)).child(shown))
            .collect::<Vec<_>>();

        div().flex().flex_col().children(blocks).into_any_element()
    }

    /// What a search shows instead of the page: every setting that answers it, each naming the
    /// page it lives on and opening it there.
    pub(crate) fn results(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = *cx.theme();
        let hits = self.found(&self.query, cx);
        if hits.is_empty() {
            let empty = t!("search-no-matches");
            return div().child(
                Vacancy::new(empty)
                    .icon("icons/search.svg")
                    .py_6()
                    .spoken("settings-results-empty"),
            );
        }
        let row = snapped(theme.metrics.list_row, window);
        let count = hits.len();

        // the cards pad their art in from their own edge, so the list reaches out by as much to
        // put the art in line with the column
        div().child(
            div()
                .id("settings-results-list")
                .list(t!("settings-search-results"), Some(count))
                .mx(-theme.metrics.pad)
                .child(
                    Deck::new("settings-results")
                        .rows(hits.iter().map(|_| row))
                        .draw(cx.processor(move |this: &mut Self, index: usize, _, cx| {
                            match hits.get(index) {
                                Some((page, slot)) => {
                                    this.result(index, *page, *slot, cx).into_any_element()
                                }
                                None => div().into_any_element(),
                            }
                        })),
                ),
        )
    }

    /// The panel under the search field: the settings that best answer what is typed, or a line
    /// saying none do.
    fn panel(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let offers = self.offers(cx);
        let heading = t!("settings-search-results");
        let none = offers
            .is_empty()
            .then(|| Vacancy::new(t!("search-no-matches")).spoken("settings-search-none"));

        // New rows surface one after another and the panel stretches to fit them, the way the
        // suggestions under the search page's field fill.
        self.cascade.show(
            offers
                .iter()
                .map(|(page, slot)| SharedString::from(result_key(*page, *slot))),
        );
        let count = offers.len();
        let rows = offers
            .iter()
            .enumerate()
            .map(|(at, (page, slot))| {
                let level = self.cascade.level(&result_key(*page, *slot), window, cx);
                let chosen = self.pick == Some(at);
                let row = self
                    .result(at, *page, *slot, cx)
                    .tucked()
                    .chosen(chosen)
                    // The keyboard stays in the field, so the chosen card claims the active
                    // descendant while every card reports its seat in the list.
                    .when(chosen, |card| card.aria_active_descendant());
                Cascade::surface(row, level)
            })
            .collect::<Vec<_>>();
        // Leave room for the search field, its insets and the dropdown's own padding.
        let metrics = cx.theme().metrics;
        let height = Layout::of(window, cx).dialog.height - metrics.field - metrics.inset * 2.;
        let list = div()
            .id("settings-search-offers")
            .role(Role::ListBox)
            .set_size(count)
            .aria_label(heading)
            .flex()
            .flex_col()
            .gap_px()
            .max_h(height.max(metrics.list_row))
            .overflow_y_scroll()
            .track_scroll(&self.suggestions)
            .children(none)
            .children(rows);
        self.unfold.wrap(list, false, window, cx).into_any_element()
    }

    /// One search result, placed by its rank: the setting's name over the page it lives on.
    fn result(&self, index: usize, page: SettingsPage, slot: Slot, cx: &mut Context<Self>) -> Card {
        let title = self
            .slot_meta(slot, cx)
            .map(|(title, _)| title)
            .unwrap_or_default();
        let tab = page.tab();
        let section = match slot {
            Slot::CacheUsage => Some("settings-group-cache"),
            Slot::DownloadsUsage => Some("settings-group-downloads"),
            _ => page.parent().map(|_| page.key()),
        };
        let place = match section {
            Some(key) => t!(
                "settings-result-place",
                parent = i18n::lookup(tab.key(), None).to_string(),
                page = i18n::lookup(key, None).to_string()
            ),
            None => i18n::lookup(tab.key(), None),
        };

        Card::new(SharedString::from(result_key(page, slot)), title)
            .aria_description(place.clone())
            .set_index(index)
            .fallback(tab.icon())
            .meta(place)
            .press(cx.listener(move |this, _, window, cx| this.open_result(page, slot, window, cx)))
    }

    /// Opens the page a result lives on and scrolls its setting into view. The search field lets
    /// go of the keyboard, so the keys reach the page the result opened.
    fn open_result(
        &mut self,
        page: SettingsPage,
        slot: Slot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reveal = Some(slot);
        self.marked = Some((slot, Instant::now()));
        self.close_panel(cx);
        if self.typing(window, cx) {
            window.focus(&self.focus, cx);
        }
        self.clear_search(cx);
        navigate(Destination::Settings(page), cx);
        cx.notify();
    }

    /// Starts reading the installed fonts the first time the typeface picker could need them.
    fn load_fonts(&mut self, cx: &mut Context<Self>) {
        let picking = self.popovers.shows(TYPEFACES);
        let wanted = self.page.tab() == SettingsTab::Appearance || picking;
        if !wanted || self.installed.is_some() || self.loading_fonts {
            return;
        }
        self.loading_fonts = true;
        let text_system = cx.text_system().clone();
        let io = Io::global(cx);
        self.font_task = Some(cx.spawn(async move |this, cx| {
            let names = io
                .spawn_blocking(move || appearance::usable_fonts(text_system))
                .await
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                this.installed = Some(names);
                this.loading_fonts = false;
                this.font_task = None;
                // the picker may already be open on an empty list: put the
                // cursor on the chosen face now that it can be found
                if this.popovers.shows(TYPEFACES) {
                    let chosen = this.settings.read(cx).font();
                    let place = this
                        .typeface_entries()
                        .iter()
                        .position(|name| name.as_ref() == chosen);
                    this.typefaces.place(place, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let geometry = (Layout::of(window, cx).width, theme.font_size, theme.radius);
        if self.geometry.replace(geometry) != Some(geometry) {
            self.layout_revision = self.layout_revision.wrapping_add(1);
            for (_, part) in &self.parts {
                part.update(cx, |part, _| part.unsettle());
            }
        }
        self.load_fonts(cx);

        let picking_languages = self.popovers.shows(LANGUAGES);
        if picking_languages {
            let chosen_language = self.settings.read(cx).language();
            let language_selected = Language::ALL
                .into_iter()
                .position(|language| language.id() == chosen_language)
                .map(|place| place + 1)
                .or(Some(0));
            self.languages.sync(true, language_selected, window, cx);
        } else {
            self.languages.sync(false, None, window, cx);
        }

        if self.popovers.shows(TYPEFACES) {
            let chosen_typeface = self.settings.read(cx).font();
            let typeface_selected = self
                .typeface_entries()
                .iter()
                .position(|name| name.as_ref() == chosen_typeface);
            self.typefaces.sync(true, typeface_selected, window, cx);
        } else {
            self.typefaces.sync(false, None, window, cx);
        }

        // a dialog takes the key focus, since escape only reaches the page from inside it
        let theme_delete = self.theme_delete_modal(cx);
        let linked_dialog = self.linked_dialog(cx);
        let dialog =
            self.scrobble_prompt.is_some() || theme_delete.is_some() || linked_dialog.is_some();
        match (dialog, self.grabbed) {
            (true, false) => {
                self.focus.focus_after_frame(window, cx);
                self.grabbed = true;
            }
            (false, true) => self.grabbed = false,
            _ => {}
        }

        if self.page == SettingsPage::Keybinds {
            self.arrange_keybinds(window, cx);
        }
        if let Some(held) = self.reveal
            && lets_go(
                held,
                keyboard_row(&window.context_stack()).as_ref(),
                window.last_input_was_keyboard(),
            )
        {
            self.reveal = None;
        }
        let body = match self.searching() {
            true => self.results(window, cx),
            false => self.tab(window, cx),
        };
        let destination = Destination::Settings(self.page);
        let searching = self.searching();
        let frame = SettingsFrame::new("settings", &self.scrollbar, destination)
            .when(searching, |frame| {
                frame.named(t!("settings-search-results"))
            })
            .child(body);

        div()
            .relative()
            .size_full()
            .child(frame)
            .track_focus(&self.focus)
            // the user taking the page in hand lets go of whatever it was holding in view
            .on_scroll(cx.listener(|this, _, _, _| this.reveal = None))
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.reveal = None))
            // an action stops where it is handled unless told to go on, so an escape with nothing
            // to close here goes on to the workspace
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                if !this.escape(cx) {
                    cx.propagate();
                }
            }))
            // while a dialog stands over the page, Tab walks its controls alone
            .when(dialog, |this| this.tabs_within(&self.dialog_area))
            .when_some(self.scrobble_prompt, |this, service| {
                this.child(
                    div()
                        .track_focus(&self.dialog_area)
                        .child(self.scrobble_modal(service, cx)),
                )
            })
            .when_some(theme_delete, |this, modal| {
                this.child(div().track_focus(&self.dialog_area).child(modal))
            })
            .when_some(linked_dialog, |this, dialog| {
                this.child(
                    div()
                        .track_focus(&self.dialog_area)
                        .child(self.linked_modal(dialog, cx)),
                )
            })
    }
}

/// The name a row's key context carries, which tells the page which row holds the keyboard.
fn row_name(slot: Slot) -> SharedString {
    format!("{slot:?}").into()
}

/// The key context of `slot`'s row: `SettingsRow` with the row's name as its value. The value
/// is set alone, since a key context keeps the first entry of a key and one added bare
/// beforehand would leave the name out.
fn row_context(slot: Slot) -> KeyContext {
    let mut context = KeyContext::default();
    context.set(SETTINGS_ROW, row_name(slot));
    context
}

/// The row the focus is in, read from the key contexts round the focused element, none when
/// the focus is outside every row.
fn keyboard_row(contexts: &[KeyContext]) -> Option<SharedString> {
    contexts
        .iter()
        .find_map(|context| context.get(SETTINGS_ROW).cloned())
}

/// Whether the page lets go of `held`, the row it keeps in view. The keyboard walking into
/// another row takes the page in hand as a scroll or a click does, so that row can scroll itself
/// into view. `keyboard_row` is the row the focus is in, none when it is outside every row, as it
/// is right after a search result opens, and `by_keyboard` whether a key moved it there.
fn lets_go(held: Slot, keyboard_row: Option<&SharedString>, by_keyboard: bool) -> bool {
    by_keyboard && keyboard_row.is_some_and(|row| *row != row_name(held))
}

/// What tells one search result from another, as its element id and across the panel's frames.
/// Two settings of a page may share a title, so the key names the setting itself.
fn result_key(page: SettingsPage, slot: Slot) -> String {
    format!("settings-result-{}-{slot:?}", page.id())
}

/// A group's body under its heading, as Liner sets a section's name over its rows, so the body
/// takes the column's whole width. With no label the body stands alone.
#[derive(IntoElement)]
pub(super) struct Beside {
    label: Option<AnyElement>,
    body: AnyElement,
}

impl Beside {
    pub(super) fn new(body: impl IntoElement) -> Self {
        Self {
            label: None,
            body: body.into_any_element(),
        }
    }

    pub(super) fn label(mut self, label: impl IntoElement) -> Self {
        self.label = Some(label.into_any_element());
        self
    }
}

impl RenderOnce for Beside {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { label, body } = self;
        let theme = cx.theme();
        div()
            .flex()
            .flex_col()
            .children(label.map(|label| {
                div()
                    .px(theme.metrics.pad * 0.5)
                    .mb(theme.metrics.pad)
                    .child(label)
            }))
            .child(body)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBindingContextPredicate, TestAppContext};

    use super::*;

    /// Two rows in their key contexts as the page builds them, each with a stop, and a stop
    /// outside every row, as the dialog's own focus is.
    struct Rows {
        outside: FocusHandle,
        scale: FocusHandle,
        font: FocusHandle,
    }

    impl Render for Rows {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let row = |slot, stop: &FocusHandle| {
                div()
                    .key_context(row_context(slot))
                    .child(div().size_4().track_focus(stop))
            };
            div()
                .size_full()
                .key_context("Settings")
                .child(div().size_4().track_focus(&self.outside))
                .child(row(Slot::Scale, &self.scale))
                .child(row(Slot::Font, &self.font))
        }
    }

    #[test]
    fn a_row_context_carries_the_name_of_its_row() {
        let context = row_context(Slot::Font);
        assert_eq!(context.get(SETTINGS_ROW), Some(&row_name(Slot::Font)));
        // a binding that names the bare identifier still matches a row
        assert!(context.contains(SETTINGS_ROW));
        let bare = KeyBindingContextPredicate::parse(SETTINGS_ROW).unwrap();
        assert!(bare.eval(std::slice::from_ref(&context)));

        let settings = KeyContext::parse("Settings").unwrap();
        assert_eq!(
            keyboard_row(&[settings.clone(), context]),
            Some(row_name(Slot::Font))
        );
        assert_eq!(keyboard_row(&[settings]), None);
    }

    #[gpui::test]
    fn the_window_tells_which_row_holds_the_focus(cx: &mut TestAppContext) {
        let (rows, cx) = cx.add_window_view(|_, cx| Rows {
            outside: cx.focus_handle(),
            scale: cx.focus_handle(),
            font: cx.focus_handle(),
        });
        let mut row_of = |stop: fn(&Rows) -> &FocusHandle| {
            rows.update_in(cx, |rows, window, cx| window.focus(stop(rows), cx));
            cx.run_until_parked();
            cx.update(|window, _| keyboard_row(&window.context_stack()))
        };

        // The page holds the scale row: the keyboard on its own stepper keeps the hold, a walk
        // into the font row lets go, and the focus outside every row keeps it.
        let scale = row_of(|rows| &rows.scale);
        assert_eq!(scale, Some(row_name(Slot::Scale)));
        assert!(!lets_go(Slot::Scale, scale.as_ref(), true));

        let font = row_of(|rows| &rows.font);
        assert_eq!(font, Some(row_name(Slot::Font)));
        assert!(lets_go(Slot::Scale, font.as_ref(), true));

        let outside = row_of(|rows| &rows.outside);
        assert_eq!(outside, None);
        assert!(!lets_go(Slot::Scale, outside.as_ref(), true));
    }

    #[test]
    fn the_keyboard_in_another_row_lets_go_of_the_held_row() {
        let font = row_name(Slot::Font);
        assert!(lets_go(Slot::Scale, Some(&font), true));
        assert!(lets_go(Slot::Font, Some(&row_name(Slot::Opacity)), true));
    }

    #[test]
    fn the_held_row_stays_while_nothing_walks_away_from_it() {
        let scale = row_name(Slot::Scale);
        // Enter on the stepper keeps the focus in the row it resizes.
        assert!(!lets_go(Slot::Scale, Some(&scale), true));
        // A search result opened with Enter leaves the focus outside every row.
        assert!(!lets_go(Slot::Scale, None, true));
        // A click on the stepper while the focus rests in another row is no walk.
        assert!(!lets_go(Slot::Scale, Some(&row_name(Slot::Font)), false));
    }
}
