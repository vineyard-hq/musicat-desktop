mod link;
mod navigation;

pub use link::Link;
pub use navigation::{Navigation, NavigationEvent};

use gpui::{App, AppContext as _, Entity, Global, SharedString};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryTab {
    Songs,
    Albums,
    Playlists,
    Artists,
}

impl LibraryTab {
    /// The glyph of what the tab lists, the same one a pin of that kind falls back to.
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Songs => ui::PinKind::Song.icon(),
            Self::Albums => ui::PinKind::Album.icon(),
            Self::Playlists => ui::PinKind::Playlist.icon(),
            Self::Artists => ui::PinKind::Artist.icon(),
        }
    }
}

/// A row the sidebar can hide from Settings. The four library pages are rows of their own,
/// each opening its page of the merged streaming and local library. History and Settings always
/// sit in the account menu, so their rows are optional and stay out of the sidebar until asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavEntry {
    Home,
    /// The provider's page of what its editors picked as new, labelled Editors' Picks and shown
    /// only where the provider has one.
    New,
    Search,
    Songs,
    Albums,
    Artists,
    Playlists,
    History,
    Releases,
    Settings,
    Pins,
}

impl NavEntry {
    pub const ALL: [Self; 11] = [
        Self::Home,
        Self::Search,
        Self::New,
        Self::Releases,
        Self::History,
        Self::Settings,
        Self::Songs,
        Self::Albums,
        Self::Artists,
        Self::Playlists,
        Self::Pins,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::New => "new",
            Self::Search => "search",
            Self::Songs => "songs",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Playlists => "playlists",
            Self::History => "history",
            Self::Releases => "releases",
            Self::Settings => "settings",
            Self::Pins => "sidebar-pins",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Home => "nav-home",
            Self::New => "nav-new",
            Self::Search => "nav-search",
            Self::Songs => "nav-songs",
            Self::Albums => "nav-albums",
            Self::Artists => "nav-artists",
            Self::Playlists => "nav-playlists",
            Self::History => "nav-history",
            Self::Releases => "nav-releases",
            Self::Settings => "nav-settings",
            Self::Pins => "nav-pinned",
        }
    }

    /// Whether the row stays out of the sidebar until the listener adds it, rather than showing
    /// until hidden.
    pub fn optional(self) -> bool {
        matches!(self, Self::Settings)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Search,
    History,
    Songs,
    Albums,
    Playlists,
    Artists,
}

impl Screen {
    pub const ALL: [Self; 7] = [
        Self::Home,
        Self::Search,
        Self::Songs,
        Self::Albums,
        Self::Artists,
        Self::Playlists,
        Self::History,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Search => "search",
            Self::History => "history",
            Self::Songs => "songs",
            Self::Albums => "albums",
            Self::Playlists => "playlists",
            Self::Artists => "artists",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Home => "nav-home",
            Self::Search => "nav-search",
            Self::History => "nav-history",
            Self::Songs => "nav-songs",
            Self::Albums => "nav-albums",
            Self::Playlists => "nav-playlists",
            Self::Artists => "nav-artists",
        }
    }

    /// The screen a stored id names. The local music screen joined Songs, so its old id opens there.
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "imported" => Some(Self::Songs),
            id => Self::ALL.into_iter().find(|screen| screen.id() == id),
        }
    }

    pub fn destination(self) -> Destination {
        match self {
            Self::Home => Destination::Home,
            Self::Search => Destination::Search,
            Self::History => Destination::History,
            Self::Songs => Destination::Library(LibraryTab::Songs),
            Self::Albums => Destination::Library(LibraryTab::Albums),
            Self::Playlists => Destination::Library(LibraryTab::Playlists),
            Self::Artists => Destination::Library(LibraryTab::Artists),
        }
    }
}

/// One page of settings. Every tab opens on a page of its own, and the drill-ins open from a row
/// on their parent page, which may itself be a drill-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    /// The Musicat account itself: who is signed in, its email, password and log out.
    Account,
    Library,
    General,
    Appearance,
    PlayerBar,
    NowPlaying,
    Lyrics,
    Playback,
    Sound,
    Storage,
    Discord,
    Scrobbling,
    About,
    Keybinds,
    MusicFolders,
}

impl SettingsPage {
    /// Every page, the tabs' own pages first and the drill-ins after them.
    pub const ALL: [Self; 15] = [
        Self::Account,
        Self::General,
        Self::Keybinds,
        Self::Appearance,
        Self::NowPlaying,
        Self::Lyrics,
        Self::Playback,
        Self::Sound,
        Self::Storage,
        Self::Discord,
        Self::Scrobbling,
        Self::Library,
        Self::About,
        Self::PlayerBar,
        Self::MusicFolders,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Library => "library",
            Self::General => "general",
            Self::Appearance => "appearance",
            Self::PlayerBar => "player-bar",
            Self::NowPlaying => "now-playing",
            Self::Lyrics => "lyrics",
            Self::Playback => "playback",
            Self::Sound => "sound",
            Self::Storage => "storage",
            Self::Discord => "discord",
            Self::Scrobbling => "scrobbling",
            Self::About => "about",
            Self::Keybinds => "keybinds",
            Self::MusicFolders => "music-folders",
        }
    }

    /// The Fluent key of the page's name.
    pub fn key(self) -> &'static str {
        match self {
            Self::Account => "settings-page-account",
            Self::Library => "settings-group-library",
            Self::General => "settings-page-general",
            Self::Appearance => "settings-page-appearance",
            Self::PlayerBar => "settings-page-player-bar",
            Self::NowPlaying => "settings-page-now-playing",
            Self::Lyrics => "settings-page-lyrics",
            Self::Playback => "settings-page-playback",
            Self::Sound => "settings-page-sound",
            Self::Storage => "settings-page-storage",
            Self::Discord => "settings-page-discord",
            Self::Scrobbling => "settings-page-scrobbling",
            Self::About => "settings-page-about",
            Self::Keybinds => "settings-page-keybinds",
            Self::MusicFolders => "settings-local-music-folders",
        }
    }

    /// The page a drill-in returns to, or `None` for a tab's own page.
    pub fn parent(self) -> Option<Self> {
        match self {
            Self::Library | Self::About => Some(Self::General),
            Self::PlayerBar => Some(Self::Appearance),
            Self::MusicFolders => Some(Self::Library),
            _ => None,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "providers" | "accounts" => Some(Self::Library),
            "lyrics-sources" => Some(Self::Lyrics),
            _ => Self::ALL.into_iter().find(|page| page.id() == id),
        }
    }

    /// The tab the page shows in. A drill-in belongs to the tab its parents lead back to.
    pub fn tab(self) -> SettingsTab {
        match self {
            Self::Account => SettingsTab::Account,
            Self::General | Self::Library | Self::MusicFolders | Self::About => {
                SettingsTab::General
            }
            Self::Keybinds => SettingsTab::Keybinds,
            Self::Appearance | Self::PlayerBar => SettingsTab::Appearance,
            Self::NowPlaying => SettingsTab::NowPlaying,
            Self::Lyrics => SettingsTab::Lyrics,
            Self::Playback => SettingsTab::Playback,
            Self::Sound => SettingsTab::Sound,
            Self::Storage => SettingsTab::Storage,
            Self::Discord => SettingsTab::Discord,
            Self::Scrobbling => SettingsTab::Scrobbling,
        }
    }
}

/// A heading over a run of tabs in the settings dialog's navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsGroup {
    Preferences,
    Interface,
    Player,
    Integrations,
}

impl SettingsGroup {
    /// Every group, in the order the navigation shows them.
    pub const ALL: [Self; 4] = [
        Self::Preferences,
        Self::Interface,
        Self::Player,
        Self::Integrations,
    ];

    /// The Fluent key of the group's heading.
    pub fn key(self) -> &'static str {
        match self {
            Self::Preferences => "settings-category-preferences",
            Self::Interface => "settings-category-interface",
            Self::Player => "settings-category-player",
            Self::Integrations => "settings-category-integrations",
        }
    }

    /// The tabs under the group's heading, top to bottom.
    pub fn tabs(self) -> &'static [SettingsTab] {
        match self {
            Self::Preferences => &[
                SettingsTab::Account,
                SettingsTab::General,
                SettingsTab::Keybinds,
            ],
            Self::Interface => &[
                SettingsTab::Appearance,
                SettingsTab::NowPlaying,
                SettingsTab::Lyrics,
            ],
            Self::Player => &[
                SettingsTab::Playback,
                SettingsTab::Sound,
                SettingsTab::Storage,
            ],
            Self::Integrations => &[SettingsTab::Discord, SettingsTab::Scrobbling],
        }
    }
}

/// One entry of the settings dialog's navigation, which opens a page of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    /// The signed-in Musicat account and its preferences.
    Account,
    General,
    Keybinds,
    Appearance,
    NowPlaying,
    Lyrics,
    Playback,
    Sound,
    Storage,
    Discord,
    Scrobbling,
}

impl SettingsTab {
    /// Every tab, in the order the navigation shows them, group by group.
    pub const ALL: [Self; 11] = [
        Self::Account,
        Self::General,
        Self::Keybinds,
        Self::Appearance,
        Self::NowPlaying,
        Self::Lyrics,
        Self::Playback,
        Self::Sound,
        Self::Storage,
        Self::Discord,
        Self::Scrobbling,
    ];

    pub fn id(self) -> &'static str {
        self.lead().id()
    }

    /// The Fluent key of the tab's name.
    pub fn key(self) -> &'static str {
        self.lead().key()
    }

    /// The heading the tab stands under.
    pub fn group(self) -> SettingsGroup {
        match self {
            Self::Account | Self::General | Self::Keybinds => SettingsGroup::Preferences,
            Self::Appearance | Self::NowPlaying | Self::Lyrics => SettingsGroup::Interface,
            Self::Playback | Self::Sound | Self::Storage => SettingsGroup::Player,
            Self::Discord | Self::Scrobbling => SettingsGroup::Integrations,
        }
    }

    /// The icon before the tab's name in the navigation, and beside a search result found in it.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Account => "icons/circle-user-round.svg",
            Self::General => "icons/settings.svg",
            Self::Keybinds => "icons/keyboard.svg",
            Self::Appearance => "icons/palette.svg",
            Self::NowPlaying => "icons/disc-3.svg",
            Self::Lyrics => "icons/mic-vocal.svg",
            Self::Playback => "icons/play.svg",
            Self::Sound => "icons/volume-2.svg",
            Self::Storage => "icons/download.svg",
            Self::Discord => "icons/discord.svg",
            Self::Scrobbling => "icons/audio-lines.svg",
        }
    }

    /// The page the tab opens on.
    pub fn lead(self) -> SettingsPage {
        match self {
            Self::Account => SettingsPage::Account,
            Self::General => SettingsPage::General,
            Self::Keybinds => SettingsPage::Keybinds,
            Self::Appearance => SettingsPage::Appearance,
            Self::NowPlaying => SettingsPage::NowPlaying,
            Self::Lyrics => SettingsPage::Lyrics,
            Self::Playback => SettingsPage::Playback,
            Self::Sound => SettingsPage::Sound,
            Self::Storage => SettingsPage::Storage,
            Self::Discord => SettingsPage::Discord,
            Self::Scrobbling => SettingsPage::Scrobbling,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Home,
    History,
    /// The new releases of the followed artists, day by day.
    Releases,
    Library(LibraryTab),
    Album(SharedString),
    Song(SharedString),
    Playlist(SharedString),
    /// A folder of playlists, by the id its provider's library gives it.
    Folder(SharedString),
    Artist(SharedString),
    User(SharedString),
    /// The signed-in listener's own profile.
    Profile,
    Genre(SharedString),
    /// The provider's page of what its editors picked as new.
    Picks,
    /// A shelf of the provider's home feed in full, by the provider's id of the shelf.
    Shelf(SharedString),
    Search,
    Settings(SettingsPage),
    /// The equalizer's own settings page, opened from Sound.
    Equalizer,
    Fullscreen,
    /// The page that arranges the title bar, the sidebar and the player bar. The bars stand
    /// ready to take and give up items for as long as it shows.
    Customize,
}

impl From<&ui::Pin> for Destination {
    fn from(pin: &ui::Pin) -> Self {
        let id = SharedString::from(pin.id.clone());
        match pin.kind {
            ui::PinKind::Album => Destination::Album(id),
            ui::PinKind::Artist => Destination::Artist(id),
            ui::PinKind::Playlist => Destination::Playlist(id),
            ui::PinKind::Folder => Destination::Folder(id),
            ui::PinKind::Song => Destination::Song(id),
            ui::PinKind::Liked => Destination::Library(LibraryTab::Songs),
            // Legacy station pins are filtered out of Pins and have no page of their own.
            ui::PinKind::Station => Destination::Home,
        }
    }
}

impl Destination {
    /// Whether the sidebar row leading to `self` is lit while `other` is open. Every settings page
    /// lights the one Settings row, and every other row is lit only on its own page.
    pub fn same_section(&self, other: &Destination) -> bool {
        (self.in_settings() && other.in_settings()) || self == other
    }

    /// Whether this destination is a settings page, the equalizer included.
    pub fn in_settings(&self) -> bool {
        matches!(self, Destination::Settings(_) | Destination::Equalizer)
    }

    /// The settings page a drill-in's back button returns to. Only drill-ins have one.
    pub fn parent(&self) -> Option<Destination> {
        match self {
            Destination::Equalizer => Some(Destination::Settings(SettingsPage::Sound)),
            Destination::Settings(page) => page.parent().map(Destination::Settings),
            _ => None,
        }
    }

    /// The page of the settings tab this destination belongs to: the page itself, or the tab's
    /// own page for a drill-in, however deep.
    pub fn settings_page(&self) -> Option<SettingsPage> {
        match self {
            Destination::Equalizer => Some(SettingsPage::Sound),
            Destination::Settings(page) => Some(page.tab().lead()),
            _ => None,
        }
    }

    /// Whether this page shows provider data that Refresh can load again. Settings, search and
    /// the fullscreen player have nothing to reload, so they get no refresh button.
    pub fn refreshes(&self) -> bool {
        !matches!(
            self,
            Destination::Search
                | Destination::Settings(_)
                | Destination::Equalizer
                | Destination::Fullscreen
                | Destination::Customize
        )
    }
}

#[derive(Clone)]
struct Router(Entity<Navigation>);

impl Global for Router {}

pub fn init(start: Destination, cx: &mut App) {
    let navigation = cx.new(|_| Navigation::new(start));
    cx.set_global(Router(navigation));
}

pub fn trail(cx: &App) -> Entity<Navigation> {
    cx.global::<Router>().0.clone()
}

pub fn navigate(destination: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.go(destination, cx));
}

/// Replaces the current destination so Back and Forward do not revisit a page that disappeared.
pub fn replace(destination: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.replace(destination, cx));
}

pub fn back(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.back(cx));
}

pub fn forward(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.forward(cx));
}

/// Steps up from a drill-in to `parent`, going back when it is the page before so the history
/// holds no loop, and replacing the drill-in otherwise.
pub fn up(parent: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.up(parent, cx));
}

/// Opens settings on the page they last showed, or on General the first time.
pub fn open_settings(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.open_settings(cx));
}

/// Closes the settings dialog onto the page it opened over, stepping back past every settings
/// page visited since, so the history before settings is left as it was.
pub fn close_settings(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.close_settings(cx));
}

#[cfg(test)]
mod tests {
    use super::{Destination, SettingsGroup, SettingsPage, SettingsTab};

    #[test]
    fn the_groups_list_every_tab_once_in_order() {
        let listed = SettingsGroup::ALL
            .into_iter()
            .flat_map(|group| group.tabs().iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(listed, SettingsTab::ALL);
        for group in SettingsGroup::ALL {
            assert!(group.tabs().iter().all(|tab| tab.group() == group));
        }
    }

    #[test]
    fn every_tab_opens_on_a_page_of_its_own() {
        for tab in SettingsTab::ALL {
            let page = tab.lead();
            assert_eq!(page.parent(), None, "{tab:?}");
            assert_eq!(page.tab(), tab);
        }
    }

    #[test]
    fn drill_ins_lead_back_to_the_tab_that_lists_them() {
        for page in SettingsPage::ALL {
            let mut root = page;
            while let Some(parent) = root.parent() {
                assert_eq!(parent.tab(), page.tab(), "{page:?}");
                root = parent;
            }
            assert_eq!(root, page.tab().lead(), "{page:?}");
            assert_eq!(
                Destination::Settings(page).settings_page(),
                Some(page.tab().lead())
            );
        }
        assert_eq!(
            SettingsPage::MusicFolders.parent(),
            Some(SettingsPage::Library)
        );
        assert_eq!(
            Destination::Equalizer
                .settings_page()
                .map(SettingsPage::tab),
            Some(SettingsTab::Sound)
        );
    }

    #[test]
    fn old_links_still_open_their_page() {
        assert_eq!(
            SettingsPage::from_id("providers"),
            Some(SettingsPage::Library)
        );
        assert_eq!(
            SettingsPage::from_id("lyrics-sources"),
            Some(SettingsPage::Lyrics)
        );
        for page in SettingsPage::ALL {
            assert_eq!(SettingsPage::from_id(page.id()), Some(page));
        }
    }
}
