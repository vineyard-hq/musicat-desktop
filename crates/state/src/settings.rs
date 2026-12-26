//! User preferences and runtime state
//!
//! Preferences a user sets on purpose go in `settings.toml` as [`Values`], which keeps only what
//! differs from the defaults. Everything the app changes on its own while running, such as the
//! window frame or the volume, goes in `state.sqlite` as [`StateValues`]. [`AppSettings`] holds
//! both and saves each on its own debounce, so a sidebar drag never rewrites the preferences file.
//! The `settings.json` an older Musicat kept is moved over once at launch.

mod equalizer;
mod file;
mod legacy;
mod themes;

pub use self::equalizer::equalizer_profile_label;
pub use self::themes::{ThemeFamily, ThemeOffer, ThemeVariant};
pub(crate) use self::themes::{is_own_link, read_link as read_theme_link};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use gpui::WindowDecorations;
use gpui::{
    App, Bounds, Context, DisplayId, EventEmitter, Pixels, Size, Subscription, Task, Window,
    WindowBounds, point, px, size,
};
use lyrics::LOCAL;
use music::{Codec, ItemId, Quality, Track, TrackId, Transcode, WritingSystem};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use storage::Database;
use ui::{
    Layout, Look, Mode, Pace, Pin, Rounding, RowSize, Sorting, Stillness, ThemeKind, ThemeOverrides,
};
use uuid::Uuid;

use self::equalizer::Profile;
use crate::equalizer::DeviceRule;
use crate::panels::{Item, Panels, StoredPanels};
use crate::pins::PinSort;
use crate::queue::{QueueKind, Resume, Stub, gap_target};
use crate::updates::{Channel, updates_itself};
use crate::{Hit, Musicat, Outcome, Repeat, Shuffle, Toasts, Whence};

/// The small picture on the Discord status's cover. `Artist` is the track's first artist's
/// picture and `Musicat` Musicat's icon. Settings saved before the choice existed, and ones that
/// chose the provider badge since removed, read as `Off`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscordBadge {
    #[default]
    Off,
    Artist,
    Musicat,
}

impl DiscordBadge {
    pub const ALL: [Self; 3] = [Self::Artist, Self::Musicat, Self::Off];

    pub fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Artist => "artist",
            Self::Musicat => "musicat",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "settings-discord-badge-off",
            Self::Artist => "settings-discord-badge-artist",
            Self::Musicat => "common-musicat",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|badge| badge.id() == id)
    }
}

impl<'de> Deserialize<'de> for DiscordBadge {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // an older boolean or a removed choice reads as the default rather than failing the load
        let saved = serde_json::Value::deserialize(deserializer)?;
        Ok(saved.as_str().and_then(Self::from_id).unwrap_or_default())
    }
}

/// What the Discord status calls itself. `Musicat` leaves Discord's own name, Musicat, and is also
/// what a removed choice reads as.
/// `AlbumArtist` is who the album is credited to, and `ArtistTitle` shows as "Artist - Title".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscordName {
    #[default]
    Musicat,
    Music,
    Title,
    Artist,
    AlbumArtist,
    ArtistTitle,
}

impl DiscordName {
    pub const ALL: [Self; 6] = [
        Self::Musicat,
        Self::Music,
        Self::Title,
        Self::Artist,
        Self::AlbumArtist,
        Self::ArtistTitle,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Musicat => "musicat",
            Self::Music => "music",
            Self::Title => "title",
            Self::Artist => "artist",
            Self::AlbumArtist => "album-artist",
            Self::ArtistTitle => "artist-title",
        }
    }

    /// Whether this name is read off the track, so hidden details must not send it.
    pub fn names_track(self) -> bool {
        match self {
            Self::Musicat | Self::Music => false,
            Self::Title | Self::Artist | Self::AlbumArtist | Self::ArtistTitle => true,
        }
    }

    /// The name hidden details leave: a name read off the track says Music instead.
    pub fn shown(self, hidden: bool) -> Self {
        match hidden && self.names_track() {
            true => Self::Music,
            false => self,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Musicat => "common-musicat",
            Self::Music => "settings-discord-name-music",
            Self::Title => "settings-discord-name-title",
            Self::Artist => "settings-discord-name-artist",
            Self::AlbumArtist => "settings-discord-name-album-artist",
            Self::ArtistTitle => "settings-discord-name-artist-title",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|name| name.id() == id)
    }
}

/// What Discord's member list shows of the status: the name set by [`DiscordName`], the track's
/// artists or its title. The profile card is the same whichever is picked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscordDisplay {
    #[default]
    Name,
    Artist,
    Title,
}

impl DiscordDisplay {
    pub const ALL: [Self; 3] = [Self::Name, Self::Artist, Self::Title];

    pub fn id(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Artist => "artist",
            Self::Title => "title",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "settings-discord-name",
            Self::Artist => "settings-discord-name-artist",
            Self::Title => "settings-discord-name-title",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|display| display.id() == id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FullscreenControlsAutohide {
    #[default]
    Automatic,
    AlwaysShown,
    AlwaysHidden,
}

impl FullscreenControlsAutohide {
    pub const ALL: [Self; 3] = [Self::Automatic, Self::AlwaysShown, Self::AlwaysHidden];

    pub fn id(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::AlwaysHidden => "always-hidden",
            Self::AlwaysShown => "always-shown",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "automatic" => Self::Automatic,
            "always-hidden" => Self::AlwaysHidden,
            "always-shown" => Self::AlwaysShown,
            _ => Self::Automatic,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Automatic => "settings-fullscreen-controls-autohide-automatic",
            Self::AlwaysHidden => "settings-fullscreen-controls-autohide-always-hidden",
            Self::AlwaysShown => "settings-fullscreen-controls-autohide-always-shown",
        }
    }
}

/// Which panel the right sidebar shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SideTab {
    #[default]
    Queue,
    Lyrics,
    /// The people in the listen-together session the listener is in.
    Members,
    /// The listeners' comments on the song playing, on a service that keeps them.
    Comments,
}

/// The writing systems lyrics romanization applies to. Only CJK are enabled by default.
/// A partial table in `settings.toml` keeps the defaults for the scripts it leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RomanizationScripts {
    japanese: bool,
    chinese: bool,
    korean: bool,
    cyrillic: bool,
    greek: bool,
    arabic: bool,
    other: bool,
}

impl RomanizationScripts {
    pub fn contains(self, writing_system: WritingSystem) -> bool {
        match writing_system {
            WritingSystem::Japanese => self.japanese,
            WritingSystem::Chinese => self.chinese,
            WritingSystem::Korean => self.korean,
            WritingSystem::Cyrillic => self.cyrillic,
            WritingSystem::Greek => self.greek,
            WritingSystem::Arabic => self.arabic,
            WritingSystem::Other => self.other,
        }
    }

    fn set(&mut self, writing_system: WritingSystem, enabled: bool) {
        match writing_system {
            WritingSystem::Japanese => self.japanese = enabled,
            WritingSystem::Chinese => self.chinese = enabled,
            WritingSystem::Korean => self.korean = enabled,
            WritingSystem::Cyrillic => self.cyrillic = enabled,
            WritingSystem::Greek => self.greek = enabled,
            WritingSystem::Arabic => self.arabic = enabled,
            WritingSystem::Other => self.other = enabled,
        }
    }
}

impl Default for RomanizationScripts {
    fn default() -> Self {
        Self {
            japanese: true,
            chinese: true,
            korean: true,
            cyrillic: false,
            greek: false,
            arabic: false,
            other: false,
        }
    }
}

/// The views of the fullscreen player the visualizer is drawn in. Only the cover has it by
/// default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualizerScreens {
    cover: bool,
    lyrics: bool,
    queue: bool,
}

impl VisualizerScreens {
    /// Whether the visualizer is drawn while the fullscreen player shows `panel`, which is the
    /// cover alone when there is none. The members panel never shows there.
    pub fn contains(self, panel: Option<SideTab>) -> bool {
        match panel {
            None => self.cover,
            Some(SideTab::Lyrics) => self.lyrics,
            Some(SideTab::Queue) => self.queue,
            Some(SideTab::Members | SideTab::Comments) => false,
        }
    }

    fn set(&mut self, panel: Option<SideTab>, shown: bool) {
        match panel {
            None => self.cover = shown,
            Some(SideTab::Lyrics) => self.lyrics = shown,
            Some(SideTab::Queue) => self.queue = shown,
            Some(SideTab::Members | SideTab::Comments) => {}
        }
    }
}

impl Default for VisualizerScreens {
    fn default() -> Self {
        Self {
            cover: true,
            lyrics: false,
            queue: false,
        }
    }
}

/// A window's saved position and size in logical pixels, plus whether it was maximized.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Frame {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    maximized: bool,
}

impl Frame {
    fn of(window: &Window) -> Self {
        let placement = window.window_bounds();
        let bounds = placement.get_bounds();
        Self {
            x: bounds.origin.x / px(1.),
            y: bounds.origin.y / px(1.),
            width: bounds.size.width / px(1.),
            height: bounds.size.height / px(1.),
            maximized: matches!(placement, WindowBounds::Maximized(_)),
        }
    }

    /// Rejects what a corrupt write could produce: a non-finite coordinate or an empty size.
    fn sane(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|it| it.is_finite())
            && self.width > 0.
            && self.height > 0.
    }

    /// Turns the frame back into a gpui placement, never smaller than `least`.
    fn placement(self, least: Size<Pixels>) -> WindowBounds {
        let bounds = Bounds {
            origin: point(px(self.x), px(self.y)),
            size: size(
                px(self.width).max(least.width),
                px(self.height).max(least.height),
            ),
        };
        match self.maximized {
            true => WindowBounds::Maximized(bounds),
            false => WindowBounds::Windowed(bounds),
        }
    }
}

fn system_font() -> String {
    SYSTEM_FONT.to_owned()
}

/// How long a save waits after the last change, so a slider drag lands as one write.
const SAVE_DELAY: Duration = Duration::from_millis(300);
/// The `app_state` row of the runtime state.
const RUNTIME: &str = "runtime";
/// How many signed-out accounts keep their queue for when they sign in again.
const SHELVED: usize = 4;

/// The `app_state` row of the resumed track's position, newer than the runtime state's own.
const RESUME_POSITION: &str = "resume_position";
/// The `app_state` rows of personal lyric delays: this prefix, then the song's opaque key. Each
/// song has a row of its own beside the runtime state, so a build that rewrites the runtime row
/// keeps them and a change writes one row.
const LYRIC_OFFSET: &str = "lyric_offset:";
/// The first key past every [`LYRIC_OFFSET`] row, since `;` follows `:`.
const LYRIC_OFFSET_END: &str = "lyric_offset;";
/// The length of a song's key: a SHA-256 digest in unpadded base64url.
const LYRIC_OFFSET_KEY: usize = 43;
/// The largest delay kept either way, in milliseconds.
const LYRIC_OFFSET_LIMIT: i32 = 10_000;
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(1);
const SAVE_RETRIES: usize = 3;
/// How long the watcher waits for files to go quiet before reading them.
const RELOAD_DELAY: Duration = Duration::from_millis(150);
const RELOAD_RETRY_DELAY: Duration = Duration::from_secs(1);
const RELOAD_RETRIES: usize = 3;
const THEMES_DIRECTORY: &str = "themes";
/// The preferences file in the config folder.
const SETTINGS_FILE: &str = "settings.toml";
/// The previous valid preferences, kept beside them before each save.
const BACKUP_FILE: &str = "settings.backup.toml";
/// The provider kinds that are always sources on the streaming services page: Musicat, the
/// default, and YouTube Music, searched as a guest.
pub const MUSICAT_SOURCE: &str = "musicat";
pub const YOUTUBE_SOURCE: &str = "youtube";
const DEFAULT_VOLUME: f32 = 0.7;
/// The lowest frame rate cap settings.toml can set, so a typo cannot leave the window unusable.
const MIN_FRAME_RATE: u32 = 15;
/// How many chosen search results the history keeps, across every provider.
const PICKS: usize = 40;
const DEFAULT_SIDEBAR_WIDTH: f32 = 195.;
const DEFAULT_SIDEBAR_RIGHT_WIDTH: f32 = 254.;
const DEFAULT_FONT_SIZE: f32 = 14.;
/// The interface scale that draws a window at the display's own scale.
const DEFAULT_INTERFACE_SCALE: f32 = 1.;
const DEFAULT_LYRICS_SCALE: f32 = 1.;
const DEFAULT_STARTUP: &str = "home";
/// "Whatever the platform uses".
pub const SYSTEM_FONT: &str = "auto";
/// Every lyrics source Musicat knows by the name its provider reports, in the order a fresh
/// install prefers them.
const LYRICS_SOURCES: [&str; 7] = [
    LOCAL,
    "Musicat",
    "YouTube Music",
    "Apple Music",
    "LrcLib",
    "Kugou",
    "NetEase",
];

/// Whose pin a sidebar entry belongs to: its provider slug, and the account id within that
/// provider when pins are isolated per account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinScope {
    slug: &'static str,
    account: Option<String>,
}

impl PinScope {
    /// A provider whose pins are shared by slug alone.
    pub(crate) fn provider(slug: &'static str) -> Self {
        Self {
            slug,
            account: None,
        }
    }

    /// A provider account whose pins stay apart from every other sign-in to the same provider.
    pub(crate) fn account(slug: &'static str, account: impl Into<String>) -> Self {
        Self {
            slug,
            account: Some(account.into()),
        }
    }

    /// The provider slug this scope belongs to.
    pub(crate) fn slug(&self) -> &'static str {
        self.slug
    }

    fn matches(&self, held: &Held) -> bool {
        held.slug == self.slug && held.account == self.account
    }
}

/// A pin together with the provider it belongs to, and the account id when that provider scopes
/// pins per account. The pin is flattened so the stored JSON reads as a pin with `slug` and an
/// optional `account` key.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Held {
    slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(flatten)]
    pin: Pin,
}

/// A search result the listener chose, with the provider it belongs to.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Picked {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    slug: String,
    hit: Hit,
}

impl Picked {
    /// Never assign unscoped history from an older build to a signed-in account.
    fn belongs_to(&self, scope: &PinScope) -> bool {
        self.slug == scope.slug && self.account == scope.account
    }

    /// Whether clearing the search history of `scope` drops this pick. An account's clear also
    /// takes the provider's unscoped picks from an older build, which no account is ever shown.
    fn cleared_by(&self, scope: &PinScope) -> bool {
        self.belongs_to(scope) || self.hidden_by(scope)
    }

    /// Whether this is an unscoped pick from an older build of a provider that `scope` shows to
    /// one account at a time. Such a provider is always scoped by account, so no scope can ever
    /// show the pick again.
    fn hidden_by(&self, scope: &PinScope) -> bool {
        self.slug == scope.slug && self.account.is_none() && scope.account.is_some()
    }
}

/// Retired station hits must not prevent the rest of an older queue and settings from loading.
fn read_picks<'de, D: serde::Deserializer<'de>>(reader: D) -> Result<Vec<Picked>, D::Error> {
    Vec::<serde_json::Value>::deserialize(reader)?
        .into_iter()
        .filter(|row| row["hit"].get("Station").is_none())
        .map(|row| serde_json::from_value(row).map_err(serde::de::Error::custom))
        .collect()
}

/// The preferences a user sets on purpose, safe to edit by hand. They keep the flat shape an
/// older Musicat saved in `settings.json`, and `file` lays them out in the tables of
/// `settings.toml`. Missing keys take their defaults, unknown keys are ignored.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Values {
    /// The startup provider an older Musicat saved in `settings.json`. This client restores the
    /// last-used provider instead, and `settings.toml` leaves it out.
    #[serde(rename = "provider", skip_serializing_if = "Option::is_none")]
    legacy_startup_provider: Option<String>,
    /// Whether listening history and queue continuation sync across devices through Musicat.
    playback_sync: bool,
    /// Whether the library of the account connected beside the Musicat account shows among the
    /// listener's own playlists and albums.
    linked_library: bool,
    /// Whether signing out of Musicat also ends the account connected beside it.
    linked_sign_out: bool,
    /// Whether ordinary catalog searches include SoundCloud.
    include_soundcloud: bool,
    normalisation: bool,
    gapless: bool,
    sponsorblock: bool,
    /// Whether songs the streaming service marks as made by AI are taken out of the queue.
    skip_ai_music: bool,
    /// Whether music videos are allowed in autoplay, radio and other automatic queues.
    include_music_videos: bool,
    /// Whether played tracks are kept, sealed, so playing one again downloads nothing.
    keep_tracks: bool,
    /// How many gigabytes the cache of played tracks may take. Downloads do not count.
    cache_gb: u32,
    /// Whether the listener put Musicat offline, so it shows and plays only what was downloaded
    /// until they go online again.
    offline_mode: bool,
    equalizer: bool,
    /// Whether the output is limited under full scale while the equalizer is on, so a boost can
    /// play without a preamp turning everything down.
    equalizer_limiter: bool,
    /// The ten band gains an older Musicat saved. Read once to seed the profiles when there are
    /// none, never written back, and read leniently like the keys that replaced it.
    #[serde(skip_serializing, deserialize_with = "equalizer::read_gains")]
    equalizer_bands: Vec<f32>,
    /// The stored curves, kept even while `equalizer` is off. `equalizer_profile` picks the one
    /// that plays. Both read leniently, so a hand-edited mistake never makes the file unreadable.
    #[serde(deserialize_with = "equalizer::Profile::read_all")]
    equalizer_profiles: Vec<Profile>,
    #[serde(deserialize_with = "equalizer::read_index")]
    equalizer_profile: usize,
    /// Which sound plays once the sound moves to a device, one rule per device, read leniently
    /// like the profiles.
    #[serde(
        deserialize_with = "equalizer::read_rules",
        serialize_with = "equalizer::write_rules"
    )]
    equalizer_rules: Vec<DeviceRule>,
    /// Whether the equalizer screen shows its advanced controls, off so a first look shows only
    /// the switch, the curve and the presets.
    equalizer_advanced: bool,
    /// The bass and treble shelves laid over whichever sound plays, in decibels, read leniently
    /// like the profiles.
    #[serde(deserialize_with = "equalizer::read_tone")]
    equalizer_bass: f64,
    #[serde(deserialize_with = "equalizer::read_tone")]
    equalizer_treble: f64,
    // Preserve the discovery opt-out when rolling back to an older build.
    #[serde(rename = "spotify_connect", alias = "youtube_cast")]
    youtube_cast: bool,
    discord_presence: bool,
    #[serde(deserialize_with = "read_or_default")]
    discord_name: DiscordName,
    #[serde(deserialize_with = "read_discord_display")]
    discord_display: DiscordDisplay,
    discord_show_paused: bool,
    discord_badge: DiscordBadge,
    discord_without_details: bool,
    /// Whether the Discord status names the album on the line under the artist.
    discord_show_album: bool,
    discord_provider_button: bool,
    artwork_for_local_files: bool,
    discord_upload_covers: bool,
    /// Whether covers are uploaded to the official cover server rather than
    /// `discord_cover_server`.
    discord_cover_official: bool,
    /// The address of the cover server to upload to instead of the official one, as typed.
    discord_cover_server: String,
    lyrics_for_local_files: bool,
    /// The output device to play on, as a cpal device id, or `None` to follow the system's
    /// default. Kept while the device is gone, so playback returns to it, and cleared once it is
    /// there but will not open.
    output_device: Option<String>,
    /// The sample rate to open the output device at, in hertz, or `None` for the rate it runs
    /// at. A device that does not offer it opens at its own.
    output_rate: Option<u32>,
    /// The buffer to ask the output device for, in frames, or `None` for Musicat's own. A device
    /// that does not allow it gets the nearest it does.
    output_buffer: Option<u32>,
    /// Whether a direct output device is switched to the sample rate of each track that plays.
    output_match_rate: bool,
    /// The format a Subsonic server is asked to convert tracks into, by its Subsonic name, or
    /// `None` to take what the server sends.
    subsonic_format: Option<String>,
    /// The highest bitrate a Subsonic server is asked to send, in kilobits per second, or `None`
    /// for no ceiling.
    subsonic_bitrate: Option<u32>,
    /// The stream level asked of a streaming service, by its settings name. A service that does
    /// not serve it plays the nearest one it does.
    stream_quality: String,
    /// Set once Local has been added to a list saved before it existed, so a user who turns it
    /// off afterwards is not given it back.
    local_lyrics_offered: bool,
    /// Whether lyrics show anywhere and are looked up at all.
    lyrics_enabled: bool,
    /// Set once Musicat has been added to a list saved before it existed, so a user who turns it
    /// off afterwards is not given it back.
    musicat_lyrics_offered: bool,
    /// Set once a stream level saved before Musicat offered levels was put back to the default.
    /// Musicat always played the upload until then, so an older choice made for another service
    /// never moves it onto an Opus copy unasked.
    musicat_levels_offered: bool,
    lyrics_providers: Vec<String>,
    /// Every known lyrics source, the preferred one first. Lyrics of the same kind from two
    /// sources go to the one listed higher.
    lyrics_provider_priority: Vec<String>,
    /// Whether lyrics timed word by word are shown ahead of any others, whatever source they
    /// come from. The source order then only settles lyrics of the same kind. It took a new key
    /// when it came on by default, so settings saved while it was off pick up the new default.
    lyrics_prefer_word_synced: bool,
    karaoke_lyrics: bool,
    blur_lyrics: bool,
    /// Whether lyrics without timing scroll on their own over the length of the song.
    scroll_plain_lyrics: bool,
    romanized_lyrics: bool,
    panel_lyrics_scale: f32,
    fullscreen_lyrics_scale: f32,
    romanization_scripts: RomanizationScripts,
    adaptive_menu: bool,
    /// Whether an album or playlist is read while the pointer rests on a link to it, so a press
    /// opens it at once.
    read_ahead: bool,
    /// What an earlier build kept for whether a search also asks YouTube Music. YouTube Music is
    /// now always on, so a saved `false` is read and ignored.
    outside_search: bool,
    /// The services picked as sources on the streaming services page, by provider kind. A kind
    /// missing here falls back to `source_default`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    sources: BTreeMap<String, bool>,
    check_updates: bool,
    /// Whether a release found is downloaded in the background and installed the next time
    /// Musicat starts, rather than only offered.
    auto_update: bool,
    /// The release channel chosen in settings, by its id. Empty follows the running build's own
    /// channel, and a copy a package manager installed ignores it.
    update_channel: String,
    close_to_tray: bool,
    tray_icon: bool,
    /// Whether Musicat starts by itself when the user logs in. `Autostart` keeps the system's
    /// entry in step with it.
    launch_at_login: bool,
    stay_awake: bool,
    /// Whether a file handed in by the OS goes straight to the now playing view.
    now_playing_on_file_open: bool,
    /// Whether the Windows taskbar button fills with the track's progress while it plays. Off
    /// clears the fill, so the button shows only its icon.
    taskbar_progress: bool,
    language: String,
    #[serde(default = "system_font")]
    font: String,
    startup: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    local_folders: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hidden_nav: Vec<String>,
    /// The optional sidebar rows the user added, which stay out of the sidebar otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    added_nav: Vec<String>,
    /// What every slot of the title bar, the sidebar and the player bar holds, once the
    /// listener arranged them. Until then the slots follow the defaults with the sidebar rows and
    /// the Sessions button an older Musicat hid.
    #[serde(skip_serializing_if = "Option::is_none")]
    panels: Option<StoredPanels>,
    /// Missing system requirements the user asked never to hear about again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    silenced_requirements: Vec<String>,
    /// Linked scrobbling services, by slug, that the user switched off. Their link stays.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    scrobbling_off: BTreeSet<String>,
    /// Providers, by slug, whose plays stay out of the linked scrobbling services. Some of them
    /// scrobble to Last.fm on their own, and with both on every listen is counted twice.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    unscrobbled: BTreeSet<String>,
    /// The percent of a track that has to play before the play is scrobbled, from 50 to 100.
    /// Settings shows no control for it, so it is edited by hand.
    scrobble_percent: u8,
    /// Whether four minutes of listening scrobble a play however long the track is. Edited by
    /// hand like `scrobble_percent`.
    scrobble_four_minutes: bool,
    /// The keys the user chose for shortcuts under Settings, Keybinds, by shortcut id. A shortcut
    /// missing here keeps its defaults, and an empty list leaves it without a key.
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "read_keybinds"
    )]
    keybinds: BTreeMap<String, Vec<String>>,
    appearance: Appearance,
}

/// The arrangement of the workspace's player bar, independent of its surface material and of
/// whether it floats as an island.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerBarLayout {
    #[default]
    Classic,
    Centered,
    Compact,
    /// The transport, the track over a thin seek line that opens under the pointer, and the
    /// tools, in one low row.
    Minimal,
}

impl PlayerBarLayout {
    pub const ALL: [Self; 4] = [Self::Classic, Self::Centered, Self::Compact, Self::Minimal];

    pub fn id(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Centered => "centered",
            Self::Compact => "compact",
            Self::Minimal => "minimal",
        }
    }

    /// The label's Fluent key, resolved by the view when it renders the layout cards.
    pub fn key(self) -> &'static str {
        match self {
            Self::Classic => "settings-player-bar-classic",
            Self::Centered => "settings-player-bar-centered",
            Self::Compact => "settings-player-bar-compact",
            Self::Minimal => "settings-player-bar-minimal",
        }
    }

    /// Reads a saved layout id, keeping the original bar for missing or unknown choices.
    pub fn from_id(id: &str) -> Self {
        match id {
            "centered" => Self::Centered,
            "compact" => Self::Compact,
            "minimal" => Self::Minimal,
            _ => Self::Classic,
        }
    }
}

/// When the player bar floats over the page as a rounded island rather than running along the
/// window's foot. The island holds the chosen layout, and a window without room for it keeps
/// the bar whatever the choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerBarIsland {
    #[default]
    Off,
    /// Only on a vast window, where a bar across the whole foot would stretch thin.
    Wide,
    /// As soon as the window has room for the layout as an island.
    Fits,
}

impl PlayerBarIsland {
    pub const ALL: [Self; 3] = [Self::Off, Self::Wide, Self::Fits];

    pub fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Wide => "wide",
            Self::Fits => "fits",
        }
    }

    /// The segment's Fluent key, resolved by the view when it renders the choice.
    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "settings-player-bar-island-off",
            Self::Wide => "settings-player-bar-island-wide",
            Self::Fits => "settings-player-bar-island-fits",
        }
    }

    /// Reads a saved choice, keeping the bar for missing or unknown ones.
    pub fn from_id(id: &str) -> Self {
        match id {
            "wide" => Self::Wide,
            "fits" => Self::Fits,
            _ => Self::Off,
        }
    }
}

/// How wide pages stretch on a wide window. `Centered` caps a page at `metrics.page` and stands
/// it in the middle of the content area, `Wide` lets it fill the whole content area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageWidth {
    #[default]
    Centered,
    Wide,
}

impl PageWidth {
    pub const ALL: [Self; 2] = [Self::Centered, Self::Wide];

    pub fn id(self) -> &'static str {
        match self {
            Self::Centered => "centered",
            Self::Wide => "wide",
        }
    }

    /// The label's Fluent key, resolved by the view when it renders the option cards.
    pub fn key(self) -> &'static str {
        match self {
            Self::Centered => "settings-page-width-centered",
            Self::Wide => "settings-page-width-wide",
        }
    }

    /// Reads a saved width id, keeping the centred layout for missing or unknown choices.
    pub fn from_id(id: &str) -> Self {
        match id {
            "wide" => Self::Wide,
            _ => Self::Centered,
        }
    }
}

/// The `appearance` block of [`Values`]. Fixed choices are stored by id, removed variant
/// falls back to the default instead of failing the parse.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Appearance {
    theme: String,
    adaptive_theme: bool,
    ambient: bool,
    ambient_motion: bool,
    visualizer: bool,
    visualizer_style: String,
    /// Whether the visualizer draws the track at its own level rather than at the volume.
    visualizer_absolute: bool,
    visualizer_screens: VisualizerScreens,
    player_bar_layout: String,
    /// When the player bar floats as an island, by its id. See `PlayerBarIsland`.
    player_bar_island: String,
    /// Whether the island stands in the middle of the page between the sidebars rather than in
    /// the middle of the window.
    player_bar_island_page: bool,
    player_bar_transparent: bool,
    /// Whether the player bar's right clock counts down what is left of the track instead of
    /// showing its length.
    player_bar_time_left: bool,
    icons: String,
    rounding: String,
    /// How tall table rows stand, by its id. See `RowSize`.
    row_size: String,
    /// How wide pages stretch on a wide window, by its id. See `PageWidth`.
    page_width: String,
    /// How many times larger than the display's own scale every window draws, icons and spacing
    /// included.
    #[serde(deserialize_with = "read_interface_scale")]
    interface_scale: f32,
    /// Whether the app paints its frosted treatments. The key kept its old name, which stood
    /// for a blurred desktop behind the window, so a stored preference carries over.
    blur: bool,
    /// Whether a see-through window asks the platform to blur the desktop behind it.
    blur_window: bool,
    font_size: f32,
    transparent: bool,
    transparency: f32,
    /// The image laid behind the whole window, by its path. None leaves the window plain.
    #[serde(skip_serializing_if = "Option::is_none")]
    background_image: Option<PathBuf>,
    /// How see-through the window is over `background_image`. It is kept apart from
    /// `transparency`, so taking the image away leaves the window as it was before.
    background_image_transparency: f32,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    server_side_decorations: bool,
    /// The window's own corner rounding, independent of `rounding` (the UI element radius).
    /// On Windows this maps onto DWM's two fixed presets and on macOS onto the toolbar styles
    /// AppKit sizes its corners by. On Linux/FreeBSD it only has an effect with client-side
    /// decorations, since server-side ones are the compositor's call.
    #[cfg(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "macos"
    ))]
    window_rounding: String,
    window_controls: bool,
    /// Whether the window controls Musicat draws are colored dots. Set only in settings.toml.
    #[cfg(not(target_os = "macos"))]
    traffic_light_controls: bool,
    /// Whether the dots swap minimize and maximize, so they keep the order of the plain controls
    /// with close at the outer edge. Set only in settings.toml.
    #[cfg(not(target_os = "macos"))]
    traffic_light_reversed: bool,
    controls_on_left: bool,
    reduce_motion: String,
    motion_pace: String,
    /// The frame rate cap of the window while it is behind others, 0 for none.
    #[serde(deserialize_with = "read_frame_rate")]
    battery_saver: u32,
    /// The frame rate cap of the window at all times, 0 for none.
    #[serde(deserialize_with = "read_frame_rate")]
    frame_cap: u32,
    theme_overrides: ThemeOverrides,
    fullscreen_controls_autohide: String,
    os_fullscreen: bool,
    /// Whether artists, albums and playlists lay a banner or their washed cover behind the hero,
    /// and pages without a picture a darkened accent, with the hero standing lower to leave it room.
    /// Set only in settings.toml.
    backdrops: bool,
}

/// Which watched sources may have changed in one filesystem event.
#[derive(Clone, Copy, Default)]
struct FileChanges {
    settings: bool,
    themes: bool,
}

impl FileChanges {
    const ALL: Self = Self {
        settings: true,
        themes: true,
    };

    fn merge(&mut self, other: Self) {
        self.settings |= other.settings;
        self.themes |= other.themes;
    }

    fn any(self) -> bool {
        self.settings || self.themes
    }
}

/// The result of trying to reload `settings.toml`.
#[derive(Clone, Copy)]
enum SettingsReload {
    Unchanged,
    Changed,
    Retry,
}

/// Whether a settings save should be tried again after a transient failure, which carries the
/// error so the last attempt can show it.
enum SettingsSave {
    Complete,
    Retry(String),
}

/// What the app last read from or wrote to `settings.toml`, shared with the writes that run on a
/// background thread. A write holds the lock from its read to its rename, and so does a reload,
/// so each compares against the one before it and the watcher never takes the app's own write for
/// another program's.
#[derive(Default)]
struct Disk {
    bytes: Option<Vec<u8>>,
    /// The sequence number of the newest write that landed, so an older one still in flight never
    /// replaces it.
    written: u64,
    /// How many times the app took up another program's change to the file, so a write staged
    /// from the values before it never replaces it.
    reloads: u64,
}

/// One write of `settings.toml`, staged on the UI thread and carried out wherever it runs.
struct SettingsWrite {
    path: PathBuf,
    /// The values to save, laid out over the file as it stands when the write lands.
    values: Values,
    /// Orders this write among the others, newest highest.
    sequence: u64,
    /// [`Disk::reloads`] when the values were staged.
    reloads: u64,
    disk: Arc<Mutex<Disk>>,
}

/// How a settings write went.
enum Written {
    /// It landed, or a newer write already had.
    Done,
    /// Another program changed the file, so it was left alone. `overridden` says the reload that
    /// follows drops values the app meant to save.
    Changed { overridden: bool },
    /// It failed in a way that may pass if tried again.
    Retry(String),
}

impl SettingsWrite {
    /// Writes the file unless another program changed it since the app last saw it, or a newer
    /// write already landed. The values are laid out over the text the app last saw, which is
    /// what the file still holds, so the user's comments stay. Blocks on the file system, so it
    /// belongs off the UI thread.
    fn run(self) -> Written {
        let Some(parent) = self.path.parent() else {
            return Written::Done;
        };
        if let Err(error) = fs::create_dir_all(parent) {
            log::error!("settings: cannot create {}: {error}", parent.display());
            return Written::Retry(error.to_string());
        }
        let mut disk = lock(&self.disk);
        if disk.written > self.sequence || disk.reloads != self.reloads {
            return Written::Done;
        }
        // Coordinate with the Nix writer across the disk check, backup and publication.
        // Both writers replace the files, so lock their stable parent directory. A busy
        // helper uses the normal save retry path without blocking the UI on a reload.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let _profile = match fs::File::open(parent) {
            Ok(folder) => match folder.try_lock() {
                Ok(()) => Some(folder),
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Written::Retry("settings folder is busy".into());
                }
                // Some filesystems cannot lock directories. The helper refuses a merge
                // there, so leave ordinary application saves available.
                Err(std::fs::TryLockError::Error(_)) => None,
            },
            Err(error) => return Written::Retry(error.to_string()),
        };
        let current = match fs::read(&self.path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                log::warn!("settings: cannot read {}: {error}", self.path.display());
                return Written::Retry(error.to_string());
            }
        };
        if current != disk.bytes {
            log::warn!(
                "settings: not saving {}, file changed on disk",
                self.path.display()
            );
            let overridden = current.as_deref().is_some_and(|current| {
                file::write(&self.values, "").is_ok_and(|ours| overrides(current, ours.as_bytes()))
            });
            return Written::Changed { overridden };
        }
        let previous = current
            .as_deref()
            .and_then(|current| file::text(current).ok())
            .unwrap_or_default();
        let bytes = match file::write(&self.values, previous) {
            Ok(text) => text.into_bytes(),
            Err(error) => {
                log::error!("settings: cannot lay the values out: {error}");
                return Written::Done;
            }
        };
        if let Err(error) = save_settings(&self.path, &bytes, current.as_deref()) {
            log::error!("settings: cannot write {}: {error:#}", self.path.display());
            return Written::Retry(format!("{error:#}"));
        }
        disk.bytes = Some(bytes);
        disk.written = self.sequence;
        Written::Done
    }
}

impl Default for Values {
    fn default() -> Self {
        Self {
            legacy_startup_provider: None,
            playback_sync: true,
            linked_library: true,
            linked_sign_out: false,
            include_soundcloud: true,
            normalisation: false,
            gapless: true,
            sponsorblock: false,
            skip_ai_music: false,
            include_music_videos: false,
            keep_tracks: true,
            offline_mode: false,
            cache_gb: crate::vault::CACHE_GB,
            equalizer: false,
            equalizer_limiter: false,
            equalizer_bands: Vec::new(),
            equalizer_profiles: Vec::new(),
            equalizer_profile: 0,
            equalizer_rules: Vec::new(),
            equalizer_advanced: false,
            equalizer_bass: 0.,
            equalizer_treble: 0.,
            youtube_cast: true,
            discord_presence: false,
            discord_name: DiscordName::Musicat,
            discord_display: DiscordDisplay::Name,
            discord_show_paused: false,
            discord_badge: DiscordBadge::Off,
            discord_without_details: false,
            discord_show_album: true,
            discord_provider_button: true,
            // finding a cover by name sends the track's title and artist to Deezer, iTunes and
            // MusicBrainz, and an upload sends the cover to a server, so both wait for the
            // listener, and the upload never defaults to the official cover server
            artwork_for_local_files: false,
            discord_upload_covers: false,
            discord_cover_official: false,
            discord_cover_server: String::new(),
            lyrics_for_local_files: true,
            output_device: None,
            output_rate: None,
            output_buffer: None,
            output_match_rate: false,
            subsonic_format: None,
            subsonic_bitrate: None,
            stream_quality: Quality::default().id().to_owned(),
            local_lyrics_offered: false,
            lyrics_enabled: true,
            musicat_lyrics_offered: false,
            musicat_levels_offered: false,
            lyrics_provider_priority: lyrics_priority(&[]),
            // Kugou and NetEase, the last two, start switched off.
            lyrics_providers: LYRICS_SOURCES[..5]
                .iter()
                .map(|name| name.to_string())
                .collect(),
            lyrics_prefer_word_synced: true,
            karaoke_lyrics: true,
            blur_lyrics: true,
            scroll_plain_lyrics: true,
            romanized_lyrics: true,
            panel_lyrics_scale: DEFAULT_LYRICS_SCALE,
            fullscreen_lyrics_scale: DEFAULT_LYRICS_SCALE,
            romanization_scripts: RomanizationScripts::default(),
            adaptive_menu: false,
            read_ahead: true,
            outside_search: true,
            sources: BTreeMap::new(),
            check_updates: cfg!(target_os = "windows") || updates_itself(),
            auto_update: true,
            update_channel: String::new(),
            close_to_tray: true,
            tray_icon: true,
            launch_at_login: false,
            stay_awake: true,
            now_playing_on_file_open: true,
            taskbar_progress: true,
            language: i18n::AUTO.to_owned(),
            font: system_font(),
            startup: DEFAULT_STARTUP.to_owned(),
            local_folders: Vec::new(),
            hidden_nav: Vec::new(),
            added_nav: Vec::new(),
            panels: None,
            silenced_requirements: Vec::new(),
            scrobbling_off: BTreeSet::new(),
            unscrobbled: BTreeSet::new(),
            scrobble_percent: scrobble::Threshold::default().percent,
            scrobble_four_minutes: scrobble::Threshold::default().full_play,
            keybinds: BTreeMap::new(),
            appearance: Appearance::default(),
        }
    }
}

impl Values {
    /// The values as they are used, with whatever a hand edit or an older Musicat left settled.
    fn settled(mut self) -> Self {
        self.settle_equalizer();
        // Search now lives in the title bar. Retire only its old panel id, leaving
        // Quick Search, the startup screen and unknown custom controls alone.
        self.hidden_nav.retain(|id| id != "search");
        self.added_nav.retain(|id| id != "search");
        if let Some(panels) = &mut self.panels {
            for items in panels.values_mut() {
                items.retain(|id| id != "search");
            }
        }
        self
    }
}

/// One narrowed filter axis as stored per table: a flag that is on, or a range the user
/// shrank. Whole ranges and flags that are off read as untouched and take no space.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum FilterValue {
    Flag(bool),
    Range(f32, f32),
}

/// Everything `state.sqlite` holds under the `runtime` key: values the app changes on its own
/// while running, so saving them never rewrites `settings.toml`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct StateValues {
    volume: f32,
    sidebar_width: f32,
    sidebar_open: bool,
    sidebar_rail: bool,
    sidebar_right_width: f32,
    sidebar_right_open: bool,
    sidebar_right_tab: SideTab,
    /// Older builds reject the whole runtime record for an unknown tab. They read the queue
    /// instead and ignore this flag, keeping the listener's saved queues and device identity.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sidebar_right_comments: bool,
    fullscreen_tab: Option<SideTab>,
    /// How the queue shuffles, kept as two switches since an older build reads the first one as
    /// a plain on or off.
    shuffle: bool,
    /// Whether that shuffle is smart shuffle. An older build ignores it and shuffles plainly.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    smart_shuffle: bool,
    repeat: Repeat,
    radio: bool,
    provider: String,
    /// YouTube's last authenticated timing scope for offline starts. No account text.
    #[serde(skip_serializing_if = "Option::is_none")]
    youtube_timing: Option<String>,
    tables: HashMap<String, Layout>,
    sorting: HashMap<String, Option<Sorting>>,
    filters: HashMap<String, HashMap<String, FilterValue>>,
    views: HashMap<String, Mode>,
    pinned: Vec<Held>,
    sidebar_pinned_open: bool,
    sidebar_full_library: bool,
    sidebar_pin_sort: String,
    sidebar_pin_reversed: bool,
    resume: Option<Resume>,
    /// The queues of accounts signed out of on this computer, newest first, each waiting for
    /// its account to sign in again.
    shelved: Vec<Resume>,
    window: Option<Frame>,
    system_theme: String,
    /// The variant last chosen in each theme family, by family id.
    theme_variants: HashMap<String, String>,
    /// The search results the listener chose, newest first, without repeats.
    #[serde(deserialize_with = "read_picks")]
    picks: Vec<Picked>,
    /// Stable random anonymous UUID v4 retained per installation for Musicat playback sync.
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_device_id: Option<String>,
    /// Whether the tag editor puts back the dates of the files it rewrites, as the listener
    /// last left its checkbox.
    keep_tag_dates: bool,
}

impl Default for StateValues {
    fn default() -> Self {
        Self {
            volume: DEFAULT_VOLUME,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_open: true,
            sidebar_rail: false,
            sidebar_right_width: DEFAULT_SIDEBAR_RIGHT_WIDTH,
            sidebar_right_open: false,
            sidebar_right_tab: SideTab::Queue,
            sidebar_right_comments: false,
            fullscreen_tab: None,
            shuffle: false,
            smart_shuffle: false,
            repeat: Repeat::Off,
            radio: true,
            // a new profile starts at Musicat's welcome
            provider: "musicat".to_owned(),
            youtube_timing: None,
            tables: HashMap::new(),
            sorting: HashMap::new(),
            filters: HashMap::new(),
            views: HashMap::new(),
            pinned: Vec::new(),
            sidebar_pinned_open: false,
            sidebar_full_library: false,
            sidebar_pin_sort: String::new(),
            sidebar_pin_reversed: false,
            resume: None,
            shelved: Vec::new(),
            window: None,
            system_theme: ThemeKind::Dark.id().to_owned(),
            theme_variants: HashMap::new(),
            picks: Vec::new(),
            sync_device_id: None,
            keep_tag_dates: false,
        }
    }
}

impl StateValues {
    fn sidebar_tab(&self) -> SideTab {
        match self.sidebar_right_comments {
            true => SideTab::Comments,
            false => self.sidebar_right_tab,
        }
    }

    /// Keeps the tab field readable by versions that predate comments.
    fn set_sidebar_tab(&mut self, tab: SideTab) {
        self.sidebar_right_comments = tab == SideTab::Comments;
        self.sidebar_right_tab = match tab {
            SideTab::Comments => SideTab::Queue,
            other => other,
        };
    }

    /// How the queue shuffles. Smart shuffle without shuffle, as nothing here saves, is none.
    fn shuffle(&self) -> Shuffle {
        match self.shuffle && self.smart_shuffle {
            true => Shuffle::Smart,
            false => self.shuffle.into(),
        }
    }

    /// Keeps the shuffle field readable by versions that predate smart shuffle.
    fn set_shuffle(&mut self, shuffle: Shuffle) {
        self.shuffle = shuffle.shuffles();
        self.smart_shuffle = shuffle == Shuffle::Smart;
    }
}

/// Stages the runtime JSON and resume position for writes through a shared SQLite connection.
/// Saving the whole runtime state clears the separate position saved before it.
struct StateStore {
    database: Database,
    /// Held for the whole of a write, so two writers never interleave.
    connection: Mutex<Option<rusqlite::Connection>>,
    /// What no writer has taken yet.
    staged: Mutex<Staged>,
}

/// The state waiting to be written: the encoded runtime state, the position the resumed
/// track has moved to since it was encoded, and the lyric delays changed since the last write.
#[derive(Default)]
struct Staged {
    runtime: Option<String>,
    position: Option<f32>,
    /// The latest delay of each changed song, where zero removes its row.
    offsets: BTreeMap<String, i32>,
}

impl Staged {
    fn is_empty(&self) -> bool {
        self.runtime.is_none() && self.position.is_none() && self.offsets.is_empty()
    }

    /// Puts back what a failed write took, under anything newer staged meanwhile. A newer
    /// runtime state carries a newer position too, and a song staged again keeps its newer delay.
    fn restore(&mut self, failed: Staged) {
        for (song, ms) in failed.offsets {
            self.offsets.entry(song).or_insert(ms);
        }
        if self.runtime.is_some() {
            return;
        }
        self.runtime = failed.runtime;
        if self.position.is_none() {
            self.position = failed.position;
        }
    }
}

impl StateStore {
    fn new(database: Database) -> Self {
        Self {
            database,
            connection: Mutex::new(None),
            staged: Mutex::new(Staged::default()),
        }
    }

    /// Runs `work` on the kept connection, opening one when there is none. A failure drops the
    /// connection, so the next call starts from a fresh one.
    fn with<T>(&self, work: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
        let mut kept = lock(&self.connection);
        let connection = match kept.take() {
            Some(connection) => connection,
            None => self.database.open()?,
        };
        let done = work(&connection);
        if done.is_ok() {
            *kept = Some(connection);
        }
        done
    }

    /// The runtime state, with the resumed track at the position saved after it. A database
    /// from before the position had a row of its own has the position in the blob alone.
    fn load(&self) -> Result<Option<StateValues>> {
        let (encoded, position): (Option<String>, Option<String>) = self.with(|connection| {
            let value = |key: &str| {
                connection
                    .query_row(
                        "SELECT value FROM app_state WHERE key = ?",
                        params![key],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("cannot read app state")
            };
            Ok((value(RUNTIME)?, value(RESUME_POSITION)?))
        })?;
        let Some(encoded) = encoded else {
            return Ok(None);
        };
        let mut state: StateValues =
            serde_json::from_str(&encoded).context("cannot decode app state")?;
        if let (Some(resume), Some(position)) = (
            state.resume.as_mut(),
            position.and_then(|position| position.parse().ok()),
        ) {
            resume.position = position;
        }
        Ok(Some(state))
    }

    /// Encodes `state` as the next value to write, replacing one no writer has taken yet. It
    /// carries the position, so a position staged before it is dropped. Staged lyric delays are
    /// not part of it and stay.
    fn stage(&self, state: &StateValues) -> Result<()> {
        let encoded = serde_json::to_string(state).context("cannot encode app state")?;
        let mut staged = lock(&self.staged);
        staged.runtime = Some(encoded);
        staged.position = None;
        Ok(())
    }

    /// Stages where the resumed track has moved to, without encoding the rest of the state.
    fn stage_position(&self, position: f32) {
        lock(&self.staged).position = Some(position);
    }

    /// Stages one song's delay for the next write, over one staged for it before. Zero removes
    /// its row.
    fn stage_offset(&self, song: &str, ms: i32) {
        lock(&self.staged).offsets.insert(song.to_owned(), ms);
    }

    /// Every song's saved lyric delay. Rows another build left that do not read as a key and a
    /// nonzero delay within the limit are skipped and left as they are.
    fn load_offsets(&self) -> Result<HashMap<String, i32>> {
        self.with(|connection| {
            let mut statement = connection
                .prepare("SELECT key, value FROM app_state WHERE key >= ? AND key < ?")
                .context("cannot read lyric offsets")?;
            let rows = statement
                .query_map(params![LYRIC_OFFSET, LYRIC_OFFSET_END], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .context("cannot read lyric offsets")?;
            let mut offsets = HashMap::new();
            for row in rows {
                let (key, value) = row.context("cannot read lyric offsets")?;
                let Some(song) = key.strip_prefix(LYRIC_OFFSET) else {
                    continue;
                };
                match (
                    offset_key(song),
                    value.parse::<i32>().ok().filter(|ms| offset_ms(*ms)),
                ) {
                    (true, Some(ms)) => {
                        offsets.insert(song.to_owned(), ms);
                    }
                    _ => log::debug!("settings: skipping an unreadable lyric offset row"),
                }
            }
            Ok(offsets)
        })
    }

    /// Takes the latest staged values while holding the connection and writes them in order.
    /// A failed write leaves values staged unless newer ones arrived, and the UI thread calls this only on quit.
    fn write_staged(&self) -> Result<()> {
        self.with(|connection| {
            let staged = std::mem::take(&mut *lock(&self.staged));
            if staged.is_empty() {
                return Ok(());
            }
            let written = write_state(connection, &staged);
            if written.is_err() {
                lock(&self.staged).restore(staged);
            }
            written.context("cannot save app state")
        })
    }

    #[cfg(test)]
    fn save(&self, state: &StateValues) -> Result<()> {
        self.stage(state)?;
        self.write_staged()
    }
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: "dark".to_owned(),
            adaptive_theme: false,
            ambient: true,
            ambient_motion: true,
            visualizer: true,
            visualizer_style: ui::VisualizerStyle::default().id().to_owned(),
            visualizer_absolute: false,
            visualizer_screens: VisualizerScreens::default(),
            player_bar_layout: PlayerBarLayout::default().id().to_owned(),
            player_bar_island: PlayerBarIsland::default().id().to_owned(),
            player_bar_island_page: true,
            player_bar_transparent: true,
            player_bar_time_left: false,
            icons: icons::BASE.to_owned(),
            rounding: Rounding::Rounded.id().to_owned(),
            row_size: RowSize::default().id().to_owned(),
            page_width: PageWidth::default().id().to_owned(),
            interface_scale: DEFAULT_INTERFACE_SCALE,
            blur: true,
            blur_window: true,
            font_size: DEFAULT_FONT_SIZE,
            transparent: false,
            transparency: ui::BACKDROP_TRANSPARENCY,
            background_image: None,
            background_image_transparency: ui::WALLPAPER_TRANSPARENCY,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            server_side_decorations: true,
            #[cfg(target_os = "windows")]
            window_rounding: Rounding::Rounded.id().to_owned(),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            window_rounding: Rounding::Square.id().to_owned(),
            #[cfg(target_os = "macos")]
            window_rounding: Rounding::Subtle.id().to_owned(),
            window_controls: true,
            #[cfg(not(target_os = "macos"))]
            traffic_light_controls: false,
            #[cfg(not(target_os = "macos"))]
            traffic_light_reversed: false,
            controls_on_left: false,
            reduce_motion: Stillness::default().id().to_owned(),
            motion_pace: Pace::default().id().to_owned(),
            battery_saver: 0,
            frame_cap: 0,
            theme_overrides: ThemeOverrides::default(),
            fullscreen_controls_autohide: FullscreenControlsAutohide::Automatic.id().to_owned(),
            os_fullscreen: false,
            backdrops: true,
        }
    }
}

/// Preferences from `settings.toml` and runtime state from `state.sqlite`, each saved on its own
/// debounce. `broken` protects a file that does not read from being overwritten with defaults.
pub struct AppSettings {
    values: Values,
    state: StateValues,
    path: PathBuf,
    /// The theme files in the user's themes folder.
    themes: Vec<ThemeVariant>,
    /// The bundled themes and `themes`, grouped the way the Appearance page lists them.
    families: Vec<ThemeFamily>,
    store: Arc<StateStore>,
    save: Option<Task<()>>,
    save_state: Option<Task<()>>,
    /// The debounced write of the resumed track's position alone.
    save_position: Option<Task<()>>,
    /// Each song's personal lyric delay, read from its own `state.sqlite` row at launch. Changes
    /// are staged per song, never with the runtime state.
    lyric_offsets: HashMap<String, i32>,
    /// The debounced write of changed lyric delays alone.
    save_offsets: Option<Task<()>>,
    /// Set from a runtime state change until the debounce stages it for writing.
    state_changed: bool,
    watch: Option<Subscription>,
    writable: bool,
    /// What `settings.toml` held when it was last read or written, so the watcher can tell our
    /// own writes from another program's, and a save can keep the user's comments.
    disk: Arc<Mutex<Disk>>,
    /// The sequence number the next settings write gets.
    sequence: u64,
    /// Advances on a new image selection, including when a later selection restores an old path.
    background_revision: u64,
    /// The UI thread's copy of [`Disk::reloads`], read when a write is staged.
    reloads: u64,
    /// The line of the error while `settings.toml` does not read.
    broken: Option<usize>,
    /// Set when the `settings.json` an older Musicat kept could not be moved over, which keeps
    /// the settings from saving so the next launch tries again.
    unmoved: bool,
    /// The watch on the config folder. Dropping it ends the watch.
    watcher: Option<RecommendedWatcher>,
    reload: Option<Task<()>>,
    /// Set once a save gives up after its retries, so the failure toast shows once until a
    /// save lands again.
    failing: bool,
}

/// Emitted after settings reload or the selected custom palette changes.
/// Theme owners repaint because a reload never calls `Theme::set` itself.
pub struct Reloaded;

impl EventEmitter<Reloaded> for AppSettings {}

impl AppSettings {
    /// Loads from the standard config and data paths.
    pub fn load(database: Database) -> Self {
        Self::load_from(settings_path(), StateStore::new(database))
    }

    /// A missing or unreadable `state.sqlite` row yields the default runtime state.
    fn load_from(path: PathBuf, store: StateStore) -> Self {
        let (bytes, writable) = match fs::read(&path) {
            Ok(bytes) => (Some(bytes), true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, true),
            Err(error) => {
                log::warn!("settings: cannot read {}: {error}", path.display());
                (None, false)
            }
        };
        let read = bytes.map(|bytes| {
            if let Ok(text) = file::text(&bytes) {
                warn_unknown(&path, text);
            }
            (file::read_bytes(&bytes), bytes)
        });
        let mut unmoved = false;
        let (values, writable, disk, broken) = match read {
            Some((Ok(values), bytes)) => {
                legacy::note_leftover(&path);
                (values, writable, Some(bytes), None)
            }
            Some((Err(line), _)) => {
                log::warn!("settings: cannot read {}, line {line}", path.display());
                (Values::default(), false, None, Some(line))
            }
            None if writable => match legacy::import(&path) {
                Ok(Some(imported)) => {
                    // values read but not written leave the legacy file to the next launch, so
                    // no save may write a settings file that would hide it
                    unmoved = imported.disk.is_none();
                    (imported.values, !unmoved, imported.disk, None)
                }
                Ok(None) => (Values::default(), true, create_settings(&path), None),
                Err(error) => {
                    log::error!("settings: {error:#}");
                    unmoved = true;
                    (Values::default(), false, None, None)
                }
            },
            None => (Values::default(), false, None, None),
        };
        let values = values.settled();

        let mut state = match store.load() {
            Ok(Some(saved)) => saved,
            Ok(None) => StateValues::default(),
            Err(error) => {
                log::warn!("settings: cannot load app state: {error:#}");
                StateValues::default()
            }
        };
        let lyric_offsets = store.load_offsets().unwrap_or_else(|error| {
            log::warn!("settings: cannot load lyric offsets: {error:#}");
            HashMap::new()
        });
        // Lyrics may stay open across moves in the current run, but never reopen on launch.
        if state.sidebar_right_tab == SideTab::Lyrics {
            state.sidebar_right_open = false;
        }
        if state.fullscreen_tab == Some(SideTab::Lyrics) {
            state.fullscreen_tab = None;
        }
        let themes = themes::load(&themes_path(&path), &[]).themes;
        let families = themes::catalog(&themes);

        Self {
            values,
            state,
            path,
            themes,
            families,
            store: Arc::new(store),
            save: None,
            save_state: None,
            save_position: None,
            lyric_offsets,
            save_offsets: None,
            state_changed: false,
            watch: None,
            writable,
            disk: Arc::new(Mutex::new(Disk {
                bytes: disk,
                written: 0,
                reloads: 0,
            })),
            sequence: 0,
            background_revision: 0,
            reloads: 0,
            broken,
            unmoved,
            watcher: None,
            reload: None,
            failing: false,
        }
    }

    /// Tells the user that `settings.toml` does not read, or that the `settings.json` an older
    /// Musicat kept could not be moved over, and that changes are not saved until it does. Does
    /// nothing while the files are fine.
    pub fn report_broken(&self, cx: &mut App) {
        if let Some(line) = self.broken {
            Toasts::about(
                Outcome::Failed,
                "toast-settings-broken",
                line.to_string(),
                cx,
            );
        } else if self.unmoved {
            Toasts::about(
                Outcome::Failed,
                "toast-settings-unmoved",
                legacy::LEGACY_FILE.to_owned(),
                cx,
            );
        }
    }

    pub fn volume(&self) -> f32 {
        self.state.volume.clamp(0., 1.)
    }

    pub fn normalisation(&self) -> bool {
        self.values.normalisation
    }

    pub fn gapless(&self) -> bool {
        self.values.gapless
    }

    pub fn sponsorblock(&self) -> bool {
        self.values.sponsorblock
    }

    pub fn skip_ai_music(&self) -> bool {
        self.values.skip_ai_music
    }

    /// Whether ordinary catalog searches include SoundCloud. An unreadable or broken settings
    /// file may contain an opt-out, so the catalog stays off until the file can be read again.
    pub fn include_soundcloud(&self) -> bool {
        self.writable && self.values.include_soundcloud
    }

    /// Whether music videos are allowed in autoplay, radio and other automatic queues.
    pub fn include_music_videos(&self) -> bool {
        self.values.include_music_videos
    }

    pub fn keep_tracks(&self) -> bool {
        self.values.keep_tracks
    }

    /// The cache limit in gigabytes, held within the setting's bounds whatever a hand-edited
    /// settings file says.
    pub fn cache_gb(&self) -> u32 {
        let (low, high) = crate::vault::CACHE_GB_RANGE;
        self.values.cache_gb.clamp(low, high)
    }

    pub fn offline_mode(&self) -> bool {
        self.values.offline_mode
    }

    /// Whether playback history and queue continuation sync across devices through Musicat.
    pub fn playback_sync(&self) -> bool {
        self.values.playback_sync
    }

    /// Whether the library of the account connected beside the Musicat account shows among the
    /// listener's own playlists and albums.
    pub fn linked_library(&self) -> bool {
        self.values.linked_library
    }

    /// Whether signing out of Musicat also ends the account connected beside it. Off keeps the
    /// connection on this device for when the same Musicat account signs back in.
    pub fn linked_sign_out(&self) -> bool {
        self.values.linked_sign_out
    }

    /// The installation's stable random anonymous UUID for Musicat playback sync.
    /// Generates and persists a random UUID v4 the first time it is requested.
    pub fn sync_device_id(&mut self, cx: &mut Context<Self>) -> String {
        let (id, created) = ensure_sync_device_id(&mut self.state.sync_device_id);
        if created {
            self.save_state_quietly(cx);
        }
        id
    }

    /// Whether YouTube Music may connect to Cast devices.
    pub fn youtube_cast(&self) -> bool {
        self.values.youtube_cast
    }

    /// Whether the player bar holds the Sessions button.
    pub fn sessions_button(&self) -> bool {
        self.panels().holds(Item::Sessions)
    }

    /// What every slot of the bars holds.
    pub fn panels(&self) -> Panels {
        match &self.values.panels {
            Some(stored) => Panels::read(stored),
            None => Panels::seeded(&self.values.hidden_nav, &self.values.added_nav),
        }
    }

    /// Whether the playing track is published to a local Discord client.
    pub fn discord_presence(&self) -> bool {
        self.values.discord_presence
    }

    /// What the Discord status names itself after "listening to".
    pub fn discord_name(&self) -> DiscordName {
        self.values.discord_name
    }

    /// What Discord's member list shows of the status.
    pub fn discord_display(&self) -> DiscordDisplay {
        self.values.discord_display
    }

    /// Whether the Discord status stays up while the track is paused.
    pub fn discord_show_paused(&self) -> bool {
        self.values.discord_show_paused
    }

    /// Which small picture the Discord status carries on its cover.
    pub fn discord_badge(&self) -> DiscordBadge {
        self.values.discord_badge
    }

    /// Whether the Discord status leaves the track out and only says that music is playing.
    pub fn discord_without_details(&self) -> bool {
        self.values.discord_without_details
    }

    /// Whether the Discord status names the album on the line under the artist.
    pub fn discord_show_album(&self) -> bool {
        self.values.discord_show_album
    }

    /// Whether the Discord status carries a button that opens the track on its provider.
    pub fn discord_provider_button(&self) -> bool {
        self.values.discord_provider_button
    }

    /// Whether a local file's artist and album may be sent to a public catalogue to find a cover
    /// for its Discord status. Streamed tracks are looked up regardless.
    pub fn artwork_for_local_files(&self) -> bool {
        self.values.artwork_for_local_files
    }

    /// Whether a cover no public catalogue has may be fetched from the provider and uploaded to
    /// a temporary public host, so the Discord status can show it. On unless the user turns it off.
    pub fn discord_upload_covers(&self) -> bool {
        self.values.discord_upload_covers
    }

    /// Whether covers are uploaded to the official cover server.
    pub fn discord_cover_official(&self) -> bool {
        self.values.discord_cover_official
    }

    /// The address of the cover server to use instead of the official one, as typed.
    pub fn discord_cover_server(&self) -> &str {
        &self.values.discord_cover_server
    }

    pub fn lyrics_for_local_files(&self) -> bool {
        self.values.lyrics_for_local_files
    }

    pub fn output_device(&self) -> Option<&str> {
        self.values.output_device.as_deref()
    }

    pub fn output_rate(&self) -> Option<u32> {
        self.values.output_rate
    }

    pub fn output_buffer(&self) -> Option<u32> {
        self.values.output_buffer
    }

    pub fn output_match_rate(&self) -> bool {
        self.values.output_match_rate
    }

    /// How a Subsonic server is asked to convert tracks. A format this build does not know reads
    /// as none.
    pub fn transcode(&self) -> Transcode {
        Transcode {
            codec: self
                .values
                .subsonic_format
                .as_deref()
                .and_then(Codec::from_id),
            bitrate: self.values.subsonic_bitrate,
        }
    }

    /// The stream level asked of a streaming service. A level this build does not know reads as
    /// the best.
    pub fn quality(&self) -> Quality {
        Quality::from_id(&self.values.stream_quality).unwrap_or_default()
    }

    pub fn lyrics_enabled(&self) -> bool {
        self.values.lyrics_enabled
    }

    pub fn lyrics_providers(&self) -> &[String] {
        &self.values.lyrics_providers
    }

    /// Every known lyrics source, the preferred one first, disabled ones included.
    pub fn lyrics_provider_priority(&self) -> Vec<String> {
        lyrics_priority(&self.values.lyrics_provider_priority)
    }

    /// The enabled lyrics sources, the preferred one first.
    pub fn enabled_lyrics_provider_priority(&self) -> Vec<String> {
        self.lyrics_provider_priority()
            .into_iter()
            .filter(|name| self.lyrics_provider_enabled(name))
            .collect()
    }

    pub fn lyrics_provider_enabled(&self, provider: &str) -> bool {
        self.values
            .lyrics_providers
            .iter()
            .any(|name| name == provider)
    }

    pub fn karaoke_lyrics(&self) -> bool {
        self.values.karaoke_lyrics
    }

    pub fn blur_lyrics(&self) -> bool {
        self.values.blur_lyrics
    }

    pub fn scroll_plain_lyrics(&self) -> bool {
        self.values.scroll_plain_lyrics
    }

    pub fn romanized_lyrics(&self) -> bool {
        self.values.romanized_lyrics
    }

    pub fn panel_lyrics_scale(&self) -> f32 {
        self.values
            .panel_lyrics_scale
            .clamp(ui::MIN_LYRICS_SCALE, ui::MAX_LYRICS_SCALE)
    }

    pub fn fullscreen_lyrics_scale(&self) -> f32 {
        self.values
            .fullscreen_lyrics_scale
            .clamp(ui::MIN_LYRICS_SCALE, ui::MAX_LYRICS_SCALE)
    }

    pub fn romanization_scripts(&self) -> RomanizationScripts {
        self.values.romanization_scripts
    }

    pub fn adaptive_menu(&self) -> bool {
        self.values.adaptive_menu
    }

    pub fn update_channel(&self) -> Channel {
        Channel::from_id(&self.values.update_channel)
    }

    pub fn check_updates(&self) -> bool {
        self.values.check_updates
    }

    pub fn auto_update(&self) -> bool {
        self.values.auto_update
    }

    pub fn close_to_tray(&self) -> bool {
        self.values.close_to_tray
    }

    pub fn tray_icon(&self) -> bool {
        self.values.tray_icon
    }

    pub fn launch_at_login(&self) -> bool {
        self.values.launch_at_login
    }

    /// Whether the values come from a `settings.toml` Musicat can save to. It is false while the
    /// file cannot be read or does not parse, or while an older `settings.json` could not be moved
    /// over, when defaults stand in for what the user chose.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// Whether music keeps the system awake and, in fullscreen, the display.
    pub fn stay_awake(&self) -> bool {
        self.values.stay_awake
    }

    /// Whether a file opened from a file manager goes straight to the now playing view.
    pub fn now_playing_on_file_open(&self) -> bool {
        self.values.now_playing_on_file_open
    }

    /// Whether the Windows taskbar button fills with the track's progress while it plays.
    pub fn taskbar_progress(&self) -> bool {
        self.values.taskbar_progress
    }

    /// Whether plays from the provider with this slug are submitted to the linked scrobbling
    /// services. The provider itself hears about them either way.
    pub fn scrobbles(&self, provider: &str) -> bool {
        !self.values.unscrobbled.contains(provider)
    }

    /// Whether listens go to the scrobbling service with this slug once it is linked.
    pub fn scrobbling_on(&self, service: &str) -> bool {
        !self.values.scrobbling_off.contains(service)
    }

    /// How much of a track has to play before it is scrobbled, with the percent held within
    /// [`scrobble::PERCENT_RANGE`] whatever a hand-edited settings file says.
    pub fn scrobble_threshold(&self) -> scrobble::Threshold {
        let range = scrobble::PERCENT_RANGE;
        scrobble::Threshold {
            percent: self
                .values
                .scrobble_percent
                .clamp(*range.start(), *range.end()),
            full_play: self.values.scrobble_four_minutes,
        }
    }

    pub fn sidebar_width(&self) -> f32 {
        self.state.sidebar_width
    }

    pub fn sidebar_open(&self) -> bool {
        self.state.sidebar_open
    }

    pub fn sidebar_rail(&self) -> bool {
        self.state.sidebar_rail
    }

    pub fn sidebar_right_width(&self) -> f32 {
        self.state.sidebar_right_width
    }

    pub fn sidebar_right_open(&self) -> bool {
        self.state.sidebar_right_open
    }

    /// The queue stands in for the lyrics while they are turned off.
    pub fn sidebar_right_tab(&self) -> SideTab {
        match self.state.sidebar_tab() {
            SideTab::Lyrics if !self.lyrics_enabled() => SideTab::Queue,
            tab => tab,
        }
    }

    /// The panel the fullscreen view last showed beside the cover, or `None` when it showed the
    /// artwork alone, or while lyrics are turned off.
    pub fn fullscreen_tab(&self) -> Option<SideTab> {
        self.state
            .fullscreen_tab
            .filter(|tab| *tab != SideTab::Lyrics || self.lyrics_enabled())
    }

    pub fn shuffle(&self) -> Shuffle {
        self.state.shuffle()
    }

    pub fn repeat(&self) -> Repeat {
        self.state.repeat
    }

    pub fn radio(&self) -> bool {
        self.state.radio
    }

    pub fn language(&self) -> &str {
        &self.values.language
    }

    pub fn font(&self) -> &str {
        &self.values.font
    }

    pub fn provider(&self) -> &str {
        &self.state.provider
    }

    pub fn local_folders(&self) -> &[PathBuf] {
        &self.values.local_folders
    }

    pub fn startup(&self) -> &str {
        &self.values.startup
    }

    pub fn theme(&self) -> &str {
        &self.values.appearance.theme
    }

    /// Every theme file, bundled first and then the user's, grouped into families. The built-in
    /// System, Dark and Light themes are not in it and stay in `ThemeKind::ALL`.
    pub fn theme_families(&self) -> &[ThemeFamily] {
        &self.families
    }

    /// The family and variant of the selected theme, or `None` while a built-in theme is
    /// selected or the selected file is gone.
    pub fn theme_variant(&self) -> Option<(&ThemeFamily, &ThemeVariant)> {
        self.families.iter().find_map(|family| {
            family
                .variant(self.theme())
                .map(|variant| (family, variant))
        })
    }

    /// The variant choosing `family` would select: the one last chosen in it, else the first
    /// whose lightness matches the system appearance, else the first.
    pub fn family_variant(&self, family: &str, cx: &App) -> Option<&ThemeVariant> {
        let family = self.families.iter().find(|found| found.id == family)?;
        let light = ThemeKind::System.resolved(cx) == ThemeKind::Light;
        self.state
            .theme_variants
            .get(&family.id)
            .and_then(|id| family.variant(id))
            .or_else(|| {
                family
                    .variants
                    .iter()
                    .find(|variant| variant.is_light() == light)
            })
            .or_else(|| family.variants.first())
    }

    pub fn adaptive_theme(&self) -> bool {
        self.values.appearance.adaptive_theme
    }

    /// The arrangement of the workspace's playback controls. Unknown saved ids use Classic, and
    /// so does Compact while the bar may float as an island, which is as low in every layout.
    /// Compact stays saved and comes back once the island is off.
    pub fn player_bar_layout(&self) -> PlayerBarLayout {
        match PlayerBarLayout::from_id(&self.values.appearance.player_bar_layout) {
            PlayerBarLayout::Compact if self.player_bar_island() != PlayerBarIsland::Off => {
                PlayerBarLayout::Classic
            }
            layout => layout,
        }
    }

    /// When the player bar floats as an island. Unknown saved ids keep the bar.
    pub fn player_bar_island(&self) -> PlayerBarIsland {
        PlayerBarIsland::from_id(&self.values.appearance.player_bar_island)
    }

    /// Whether the island stands in the middle of the page rather than of the window.
    pub fn player_bar_island_page(&self) -> bool {
        self.values.appearance.player_bar_island_page
    }

    /// Whether the listener asked for a see-through player bar. What the bar does is
    /// `player_bar_translucent`, which also needs the blur.
    pub fn player_bar_transparent(&self) -> bool {
        self.values.appearance.player_bar_transparent
    }

    /// Whether the player bar is drawn see-through with pages scrolling under it. It takes Blur
    /// UI as well, since without the blur the bar's text would sit on the bare page.
    pub fn player_bar_translucent(&self) -> bool {
        self.player_bar_transparent() && self.blur()
    }

    /// Whether the player bar shows the time left in the track where it would show its length.
    pub fn player_bar_time_left(&self) -> bool {
        self.values.appearance.player_bar_time_left
    }

    /// Whether fullscreen paints the ambient background sampled from the cover.
    pub fn ambient(&self) -> bool {
        self.values.appearance.ambient
    }

    /// Whether the ambient background drifts. Off leaves it a still gradient, which is what
    /// the system reduce-motion preference does too.
    pub fn ambient_motion(&self) -> bool {
        self.values.appearance.ambient_motion
    }

    /// Whether the playing cover should colour the theme, given whether fullscreen is up. The
    /// ambient background is painted out of the tint, so fullscreen tints whatever the adaptive
    /// theme setting says.
    pub fn cover_tint(&self, fullscreen: bool) -> bool {
        self.adaptive_theme() || (fullscreen && self.ambient())
    }

    /// The visualizer's style, `None` when it is off. The old `visualizer` switch is still the
    /// off state, so a settings file written before the two were one setting keeps its answer.
    pub fn visualizer_style(&self) -> ui::VisualizerStyle {
        match self.values.appearance.visualizer {
            true => ui::VisualizerStyle::from_id(&self.values.appearance.visualizer_style),
            false => ui::VisualizerStyle::None,
        }
    }

    /// Whether the visualizer ignores Musicat's volume and draws the track at its own level.
    pub fn visualizer_absolute(&self) -> bool {
        self.values.appearance.visualizer_absolute
    }

    /// The views of the fullscreen player the visualizer is drawn in.
    pub fn visualizer_screens(&self) -> VisualizerScreens {
        self.values.appearance.visualizer_screens
    }

    pub fn fullscreen_controls_autohide(&self) -> FullscreenControlsAutohide {
        FullscreenControlsAutohide::from_id(&self.values.appearance.fullscreen_controls_autohide)
    }

    pub fn icons(&self) -> &str {
        &self.values.appearance.icons
    }

    pub fn rounding(&self) -> &str {
        &self.values.appearance.rounding
    }

    /// How tall table rows stand. An unknown saved id reads as standard.
    pub fn row_size(&self) -> RowSize {
        RowSize::from_id(&self.values.appearance.row_size)
    }

    /// How wide pages stretch on a wide window. An unknown saved id reads as centred.
    pub fn page_width(&self) -> PageWidth {
        PageWidth::from_id(&self.values.appearance.page_width)
    }

    /// Whether pages lay a banner, a washed cover or a darkened accent behind the hero.
    pub fn backdrops(&self) -> bool {
        self.values.appearance.backdrops
    }

    /// Whether the app paints its frosted treatments. See `ui::blurring`.
    pub fn blur(&self) -> bool {
        self.values.appearance.blur
    }

    pub fn blur_window(&self) -> bool {
        self.values.appearance.blur_window
    }

    /// Whether opening the fullscreen view also puts the window into OS fullscreen.
    pub fn os_fullscreen(&self) -> bool {
        self.values.appearance.os_fullscreen
    }

    pub fn stillness(&self) -> Stillness {
        Stillness::from_id(&self.values.appearance.reduce_motion)
    }

    pub fn pace(&self) -> Pace {
        Pace::from_id(&self.values.appearance.motion_pace)
    }

    /// The shortest frame interval of the window while it is behind others. Set only in
    /// settings.toml and read once at start.
    pub fn battery_saver(&self) -> Option<Duration> {
        frame_interval(self.values.appearance.battery_saver)
    }

    /// The shortest frame interval the window keeps even while it is in front. Set only in
    /// settings.toml and read once at start.
    pub fn frame_cap(&self) -> Option<Duration> {
        frame_interval(self.values.appearance.frame_cap)
    }

    pub fn system_theme(&self) -> ThemeKind {
        ThemeKind::from_id(&self.state.system_theme)
    }

    pub fn look(&self) -> Look {
        Look {
            kind: ThemeKind::from_id(self.theme()),
            rounding: Rounding::from_id(self.rounding()),
            rows: self.row_size(),
            font: self.font_size(),
            transparent: self.transparent(),
            transparency: self.transparency(),
            blur: self.blur(),
            blur_window: self.blur_window(),
            tint: None,
            tint_secondary: None,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn server_side_decorations(&self) -> bool {
        self.values.appearance.server_side_decorations
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn window_decorations(&self) -> WindowDecorations {
        match self.server_side_decorations() {
            true => WindowDecorations::Server,
            false => WindowDecorations::Client,
        }
    }

    #[cfg(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "macos"
    ))]
    pub fn window_rounding(&self) -> Rounding {
        Rounding::from_id(&self.values.appearance.window_rounding)
    }

    pub fn window_controls(&self) -> bool {
        self.values.appearance.window_controls
    }

    #[cfg(not(target_os = "macos"))]
    pub fn traffic_light_controls(&self) -> bool {
        self.values.appearance.traffic_light_controls
    }

    /// Whether the traffic light controls swap minimize and maximize.
    #[cfg(not(target_os = "macos"))]
    pub fn traffic_light_reversed(&self) -> bool {
        self.values.appearance.traffic_light_reversed
    }

    pub fn controls_on_left(&self) -> bool {
        self.values.appearance.controls_on_left
    }

    pub fn font_size(&self) -> f32 {
        self.values
            .appearance
            .font_size
            .clamp(ui::MIN_FONT, ui::MAX_FONT)
    }

    /// How many times larger than the display's own scale every window draws its content.
    pub fn interface_scale(&self) -> f32 {
        interface_scale(self.values.appearance.interface_scale)
    }

    /// Whether the window's fills are thinned to show what is behind them: the background
    /// image when there is one, the desktop otherwise.
    pub fn transparent(&self) -> bool {
        match self.background_image() {
            Some(_) => self.transparency() > 0.,
            None => self.values.appearance.transparent,
        }
    }

    /// How see-through the window is over the background image when there is one, and over
    /// the desktop otherwise.
    pub fn transparency(&self) -> f32 {
        let appearance = &self.values.appearance;
        match appearance.background_image {
            Some(_) => appearance.background_image_transparency,
            None => appearance.transparency,
        }
        .clamp(0., ui::MAX_TRANSPARENCY)
    }

    /// The image laid behind the whole window, when the listener chose one.
    pub fn background_image(&self) -> Option<&Path> {
        self.values.appearance.background_image.as_deref()
    }

    /// Identifies which selection a decoded background belongs to, without copying its path.
    pub fn background_revision(&self) -> u64 {
        self.background_revision
    }

    /// Captures the image and the last settings reload so a slow file picker cannot replace
    /// a newer choice, even when two edits have brought the same path back.
    pub fn background_selection(&self) -> (u64, u64, Option<PathBuf>) {
        (
            self.reloads,
            self.background_revision,
            self.values.appearance.background_image.clone(),
        )
    }

    /// Combines the selected theme file with overrides from `settings.toml`.
    pub fn theme_overrides(&self) -> ThemeOverrides {
        let inline = &self.values.appearance.theme_overrides;
        self.theme_variant()
            .map(|(_, variant)| variant.overrides.clone().merged(inline))
            .unwrap_or_else(|| inline.clone())
    }

    /// Writes the theme or family a link offered into the themes folder and selects it the way
    /// choosing its card does, turning the adaptive theme off since only the neutral themes wear
    /// it. Returns the family's id.
    pub fn install_theme(&mut self, offer: &ThemeOffer, cx: &mut Context<Self>) -> Result<String> {
        let directory = themes_path(&self.path);
        let id = themes::install(offer, &directory, &self.themes)?;
        let loaded = themes::load(&directory, &self.themes);
        let count = loaded
            .themes
            .iter()
            .filter(|theme| theme.family == id)
            .count();
        anyhow::ensure!(
            count >= offer.family.variants.len(),
            "cannot load the installed theme {id}"
        );
        self.families = themes::catalog(&loaded.themes);
        self.themes = loaded.themes;
        if self.adaptive_theme() {
            self.set_adaptive_theme(false, cx);
        }
        self.set_theme_family(&id, cx);
        cx.notify();
        Ok(id)
    }

    /// Deletes the user's theme family `id` from the themes folder and says whether it worked.
    /// A selected theme in it falls back to Dark. A failure is logged and shown as a toast.
    pub fn delete_theme_family(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(family) = self.families.iter().find(|family| family.id == id).cloned() else {
            return false;
        };
        let directory = themes_path(&self.path);
        if let Err(error) = themes::remove(&family, &directory) {
            log::warn!("settings: cannot delete theme {id}: {error:#}");
            Toasts::about(
                Outcome::Failed,
                "toast-theme-delete-failed",
                family.name,
                cx,
            );
            return false;
        }
        log::info!("settings: deleted theme {id}");
        let loaded = themes::load(&directory, &self.themes);
        self.families = themes::catalog(&loaded.themes);
        self.themes = loaded.themes;
        if family.variant(self.theme()).is_some() {
            self.set_theme(ThemeKind::Dark.id(), cx);
        }
        if self.state.theme_variants.remove(id).is_some() {
            self.schedule_state_save(cx);
        }
        cx.notify();
        true
    }

    /// Creates and returns the folder that holds custom themes.
    pub fn ensure_themes_directory(&self) -> PathBuf {
        let path = themes_path(&self.path);
        if let Err(error) = fs::create_dir_all(&path) {
            log::warn!("settings: cannot create {}: {error}", path.display());
        }
        path
    }

    pub fn set_local_folders(&mut self, folders: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.values.local_folders == folders {
            return;
        }
        self.values.local_folders = folders;
        self.schedule_save(cx);
    }

    /// Persists playback's volume without invalidating views that observe preferences.
    /// Live volume changes are published by `Playback`, not by settings.
    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.state.volume = volume.clamp(0., 1.);
        self.save_state_quietly(cx);
    }

    pub fn set_normalisation(&mut self, normalisation: bool, cx: &mut Context<Self>) {
        self.values.normalisation = normalisation;
        self.schedule_save(cx);
    }

    pub fn set_gapless(&mut self, gapless: bool, cx: &mut Context<Self>) {
        self.values.gapless = gapless;
        self.schedule_save(cx);
    }

    pub fn set_sponsorblock(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.sponsorblock = enabled;
        self.schedule_save(cx);
    }

    pub fn set_skip_ai_music(&mut self, skip: bool, cx: &mut Context<Self>) {
        self.values.skip_ai_music = skip;
        self.schedule_save(cx);
    }

    /// Applies the catalog choice and attempts to persist it before returning to the settings UI.
    pub fn set_include_soundcloud(&mut self, include: bool, cx: &mut Context<Self>) {
        if !self.writable {
            Toasts::show(Outcome::Failed, "toast-settings-save-failed", cx);
            return;
        }
        if self.values.include_soundcloud == include {
            return;
        }
        self.values.include_soundcloud = include;
        if let SettingsSave::Retry(error) = self.save_now(cx) {
            self.give_up(error, cx);
            self.save_quietly(cx);
        }
        cx.notify();
    }

    /// Sets whether music videos are allowed in automatic queues and persists the preference.
    pub fn set_include_music_videos(&mut self, include: bool, cx: &mut Context<Self>) {
        if self.values.include_music_videos == include {
            return;
        }
        self.values.include_music_videos = include;
        self.schedule_save(cx);
    }

    pub fn set_keep_tracks(&mut self, keep_tracks: bool, cx: &mut Context<Self>) {
        self.values.keep_tracks = keep_tracks;
        self.schedule_save(cx);
    }

    pub fn set_offline_mode(&mut self, offline_mode: bool, cx: &mut Context<Self>) {
        self.values.offline_mode = offline_mode;
        self.schedule_save(cx);
    }

    /// Enables or disables Musicat playback history and queue sync and persists the preference.
    pub fn set_playback_sync(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.values.playback_sync == enabled {
            return;
        }
        self.values.playback_sync = enabled;
        self.schedule_save(cx);
    }

    /// Shows or hides the connected account's library and persists the preference.
    pub fn set_linked_library(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.values.linked_library == shown {
            return;
        }
        self.values.linked_library = shown;
        self.schedule_save(cx);
    }

    /// Sets whether signing out of Musicat also ends the connected account, and persists it.
    pub fn set_linked_sign_out(&mut self, together: bool, cx: &mut Context<Self>) {
        if self.values.linked_sign_out == together {
            return;
        }
        self.values.linked_sign_out = together;
        self.schedule_save(cx);
    }

    pub fn set_cache_gb(&mut self, cache_gb: u32, cx: &mut Context<Self>) {
        self.values.cache_gb = cache_gb;
        self.schedule_save(cx);
    }

    pub fn set_youtube_cast(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.youtube_cast = enabled;
        self.schedule_save(cx);
    }

    pub fn set_panels(&mut self, panels: Panels, cx: &mut Context<Self>) {
        let stored = Some(panels.stored());
        if self.values.panels == stored {
            return;
        }
        self.values.panels = stored;
        self.schedule_save(cx);
    }

    /// Puts the bars back the way a first run has them, forgetting the sidebar rows and the
    /// pinned section an older Musicat hid.
    pub fn reset_panels(&mut self, cx: &mut Context<Self>) {
        self.values.panels = None;
        self.values.added_nav.clear();
        self.values.hidden_nav.clear();
        self.schedule_save(cx);
    }

    pub fn set_discord_presence(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_presence = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_name(&mut self, name: DiscordName, cx: &mut Context<Self>) {
        self.values.discord_name = name;
        self.schedule_save(cx);
    }

    pub fn set_discord_display(&mut self, display: DiscordDisplay, cx: &mut Context<Self>) {
        self.values.discord_display = display;
        self.schedule_save(cx);
    }

    pub fn set_fullscreen_controls_autohide(
        &mut self,
        fca: FullscreenControlsAutohide,
        cx: &mut Context<Self>,
    ) {
        self.values.appearance.fullscreen_controls_autohide = fca.id().to_owned();
        self.schedule_save(cx);
    }

    pub fn set_discord_show_paused(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_show_paused = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_badge(&mut self, badge: DiscordBadge, cx: &mut Context<Self>) {
        self.values.discord_badge = badge;
        self.schedule_save(cx);
    }

    pub fn set_discord_without_details(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_without_details = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_show_album(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_show_album = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_provider_button(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_provider_button = enabled;
        self.schedule_save(cx);
    }

    pub fn set_artwork_for_local_files(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.artwork_for_local_files = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_upload_covers(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.discord_upload_covers = enabled;
        self.schedule_save(cx);
    }

    pub fn set_discord_cover_official(&mut self, official: bool, cx: &mut Context<Self>) {
        self.values.discord_cover_official = official;
        self.schedule_save(cx);
    }

    pub fn set_discord_cover_server(&mut self, server: String, cx: &mut Context<Self>) {
        if self.values.discord_cover_server == server {
            return;
        }
        self.values.discord_cover_server = server;
        self.schedule_save(cx);
    }

    pub fn set_lyrics_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.lyrics_enabled = enabled;
        self.schedule_save(cx);
    }

    pub fn set_lyrics_for_local_files(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.values.lyrics_for_local_files = enabled;
        self.schedule_save(cx);
    }

    pub fn set_output_device(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.values.output_device = id;
        self.schedule_save(cx);
    }

    pub fn set_output_rate(&mut self, rate: Option<u32>, cx: &mut Context<Self>) {
        self.values.output_rate = rate;
        self.schedule_save(cx);
    }

    pub fn set_output_buffer(&mut self, frames: Option<u32>, cx: &mut Context<Self>) {
        self.values.output_buffer = frames;
        self.schedule_save(cx);
    }

    pub fn set_output_match_rate(&mut self, on: bool, cx: &mut Context<Self>) {
        self.values.output_match_rate = on;
        self.schedule_save(cx);
    }

    pub fn set_transcode(&mut self, transcode: Transcode, cx: &mut Context<Self>) {
        self.values.subsonic_format = transcode.codec.map(|codec| codec.id().to_owned());
        self.values.subsonic_bitrate = transcode.bitrate;
        self.schedule_save(cx);
    }

    pub fn set_quality(&mut self, quality: Quality, cx: &mut Context<Self>) {
        self.values.stream_quality = quality.id().to_owned();
        self.schedule_save(cx);
    }

    pub fn set_karaoke_lyrics(&mut self, karaoke: bool, cx: &mut Context<Self>) {
        self.values.karaoke_lyrics = karaoke;
        self.schedule_save(cx);
    }

    pub fn set_blur_lyrics(&mut self, blur: bool, cx: &mut Context<Self>) {
        self.values.blur_lyrics = blur;
        self.schedule_save(cx);
    }

    pub fn set_scroll_plain_lyrics(&mut self, scroll: bool, cx: &mut Context<Self>) {
        self.values.scroll_plain_lyrics = scroll;
        self.schedule_save(cx);
    }

    pub fn set_romanized_lyrics(&mut self, romanized: bool, cx: &mut Context<Self>) {
        self.values.romanized_lyrics = romanized;
        self.schedule_save(cx);
    }

    pub fn set_panel_lyrics_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.values.panel_lyrics_scale = scale.clamp(ui::MIN_LYRICS_SCALE, ui::MAX_LYRICS_SCALE);
        self.schedule_save(cx);
    }

    pub fn set_fullscreen_lyrics_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.values.fullscreen_lyrics_scale =
            scale.clamp(ui::MIN_LYRICS_SCALE, ui::MAX_LYRICS_SCALE);
        self.schedule_save(cx);
    }

    pub fn set_romanization_script(
        &mut self,
        writing_system: WritingSystem,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.values
            .romanization_scripts
            .set(writing_system, enabled);
        self.schedule_save(cx);
    }

    /// Whether pages are read while the pointer rests on a link to them.
    pub fn read_ahead(&self) -> bool {
        self.values.read_ahead
    }

    pub fn set_read_ahead(&mut self, read_ahead: bool, cx: &mut Context<Self>) {
        self.values.read_ahead = read_ahead;
        self.schedule_save(cx);
    }

    pub fn set_adaptive_menu(&mut self, adaptive_menu: bool, cx: &mut Context<Self>) {
        self.values.adaptive_menu = adaptive_menu;
        self.schedule_save(cx);
    }

    /// Whether a search also asks the outside catalogs, such as YouTube Music. It always does for
    /// now, whatever an earlier build saved, since YouTube Music cannot be turned off.
    pub fn outside_search(&self) -> bool {
        source_on(&self.values.sources, YOUTUBE_SOURCE)
    }

    /// The keys the user chose for shortcuts, by shortcut id.
    pub fn keybinds(&self) -> &BTreeMap<String, Vec<String>> {
        &self.values.keybinds
    }

    /// Replaces the keys the user chose for shortcuts. The app binds them once observers hear
    /// of the change.
    pub fn set_keybinds(
        &mut self,
        keybinds: BTreeMap<String, Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        self.values.keybinds = keybinds;
        self.schedule_save(cx);
    }

    pub fn set_update_channel(&mut self, channel: Channel, cx: &mut Context<Self>) {
        self.values.update_channel = channel.id().to_owned();
        self.schedule_save(cx);
    }

    pub fn set_check_updates(&mut self, check_updates: bool, cx: &mut Context<Self>) {
        self.values.check_updates = check_updates;
        self.schedule_save(cx);
    }

    pub fn set_auto_update(&mut self, auto_update: bool, cx: &mut Context<Self>) {
        self.values.auto_update = auto_update;
        self.schedule_save(cx);
    }

    pub fn set_close_to_tray(&mut self, close_to_tray: bool, cx: &mut Context<Self>) {
        self.values.close_to_tray = close_to_tray;
        self.schedule_save(cx);
    }

    pub fn set_tray_icon(&mut self, tray_icon: bool, cx: &mut Context<Self>) {
        self.values.tray_icon = tray_icon;
        self.schedule_save(cx);
    }

    pub fn set_launch_at_login(&mut self, launch_at_login: bool, cx: &mut Context<Self>) {
        self.values.launch_at_login = launch_at_login;
        self.schedule_save(cx);
    }

    pub fn set_stay_awake(&mut self, stay_awake: bool, cx: &mut Context<Self>) {
        self.values.stay_awake = stay_awake;
        self.schedule_save(cx);
    }

    pub fn set_now_playing_on_file_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.values.now_playing_on_file_open = open;
        self.schedule_save(cx);
    }

    pub fn set_taskbar_progress(&mut self, taskbar_progress: bool, cx: &mut Context<Self>) {
        self.values.taskbar_progress = taskbar_progress;
        self.schedule_save(cx);
    }

    pub fn set_scrobbles(&mut self, provider: &str, enabled: bool, cx: &mut Context<Self>) {
        match enabled {
            true => self.values.unscrobbled.remove(provider),
            false => self.values.unscrobbled.insert(provider.to_owned()),
        };
        self.schedule_save(cx);
    }

    /// Turns submissions to one scrobbling service on or off, leaving its link alone.
    pub fn set_scrobbling(&mut self, service: &str, enabled: bool, cx: &mut Context<Self>) {
        let changed = match enabled {
            true => self.values.scrobbling_off.remove(service),
            false => self.values.scrobbling_off.insert(service.to_owned()),
        };
        if changed {
            self.schedule_save(cx);
        }
    }

    pub fn table(&self, table: &str) -> Layout {
        self.state.tables.get(table).cloned().unwrap_or_default()
    }

    /// Saves quietly: a column drag calls this on every move, and the table already shows the
    /// layout it hands in, while waking every settings observer would rebuild far more.
    pub fn set_table(&mut self, table: &str, layout: Layout, cx: &mut Context<Self>) {
        if self.state.tables.get(table) == Some(&layout) {
            return;
        }
        self.state.tables.insert(table.to_owned(), layout);
        self.save_state_quietly(cx);
    }

    pub(crate) fn youtube_timing(&self) -> Option<&str> {
        self.state.youtube_timing.as_deref()
    }

    pub(crate) fn set_youtube_timing(&mut self, owner: Option<String>, cx: &mut Context<Self>) {
        if self.state.youtube_timing != owner {
            self.state.youtube_timing = owner;
            self.save_state_quietly(cx);
        }
    }

    /// The listener's lyric delay for `song`, an opaque key, in milliseconds. Zero when unset.
    pub(crate) fn lyric_offset(&self, song: &str) -> i32 {
        self.lyric_offsets.get(song).copied().unwrap_or_default()
    }

    /// Saves the delay for `song` on its own row after a short debounce, clamped to the limit.
    /// Zero removes it. Other songs and the runtime state are not rewritten.
    pub(crate) fn set_lyric_offset(&mut self, song: &str, ms: i32, cx: &mut Context<Self>) {
        if !self.change_lyric_offset(song, ms) {
            return;
        }
        self.save_offsets = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok(store) = this.update(cx, |this, _| this.store.clone()) else {
                return;
            };
            let written = cx
                .background_executor()
                .spawn(async move { store.write_staged() })
                .await;
            if let Err(error) = written {
                log::error!("settings: cannot save lyric offsets: {error:#}");
            }
        }));
    }

    /// Applies a delay in memory and stages its row, answering whether anything changed. A key
    /// that is not a song key is refused, so no other text lands under the prefix.
    fn change_lyric_offset(&mut self, song: &str, ms: i32) -> bool {
        if !offset_key(song) {
            log::warn!("settings: refusing a lyric offset under a malformed key");
            return false;
        }
        let ms = ms.clamp(-LYRIC_OFFSET_LIMIT, LYRIC_OFFSET_LIMIT);
        if self.lyric_offset(song) == ms {
            return false;
        }
        match ms {
            0 => self.lyric_offsets.remove(song),
            ms => self.lyric_offsets.insert(song.to_owned(), ms),
        };
        self.store.stage_offset(song, ms);
        true
    }

    pub fn view_or(&self, table: &str, fallback: Mode) -> Mode {
        self.state.views.get(table).copied().unwrap_or(fallback)
    }

    pub fn set_view(&mut self, table: &str, mode: Mode, cx: &mut Context<Self>) {
        if self.state.views.get(table) == Some(&mode) {
            return;
        }
        self.state.views.insert(table.to_owned(), mode);
        self.schedule_state_save(cx);
    }

    pub fn sorting(&self, table: &str) -> Option<Option<Sorting>> {
        self.state.sorting.get(table).cloned()
    }

    pub fn set_sorting(&mut self, table: &str, sorting: Option<Sorting>, cx: &mut Context<Self>) {
        if self.state.sorting.get(table) == Some(&sorting) {
            return;
        }
        self.state.sorting.insert(table.to_owned(), sorting);
        self.schedule_state_save(cx);
    }

    /// The narrowed filter axes stored under a table key, if any.
    pub fn filters(&self, table: &str) -> Option<HashMap<String, FilterValue>> {
        self.state.filters.get(table).cloned()
    }

    /// Stores the narrowed filter axes of a table. An empty map drops the entry, so resetting
    /// a table clears its stored filters on the next store.
    pub fn set_filters(
        &mut self,
        table: &str,
        filters: HashMap<String, FilterValue>,
        cx: &mut Context<Self>,
    ) {
        if filters.is_empty() {
            if self.state.filters.remove(table).is_none() {
                return;
            }
        } else {
            if self.state.filters.get(table) == Some(&filters) {
                return;
            }
            self.state.filters.insert(table.to_owned(), filters);
        }
        self.schedule_state_save(cx);
    }

    pub(crate) fn pinned(&self, scopes: &[PinScope]) -> Vec<Pin> {
        gather(&self.state.pinned, scopes)
    }

    pub fn resume(&self) -> Option<&Resume> {
        self.state.resume.as_ref()
    }

    /// Records where playback picks up on the next launch. See `carry` for what survives. Saves
    /// quietly, since only startup reads it and every queue edit and track change calls this.
    pub fn set_resume(&mut self, resume: Option<Resume>, cx: &mut Context<Self>) {
        let mut resume = resume;
        if let Some(next) = resume.as_mut() {
            carry(self.state.resume.as_ref(), next);
        }
        if self.state.resume == resume {
            return;
        }
        self.state.resume = resume;
        self.save_state_quietly(cx);
    }

    /// The saved queue that `account` of `provider` picks up on signing in. A queue another
    /// account of the provider left is put aside for that account first, and this account's own
    /// comes back from where it was put aside. A queue saved before queues named their account
    /// goes only to a `reopened` sign-in, the one this computer kept, whose queue it must be; a
    /// fresh sign-in cannot be shown to own it, so the queue is let go. Until the account is
    /// `signed_in`, as on an offline start, such a queue is left as it is for the sign-in to
    /// decide.
    pub fn resume_for(
        &mut self,
        provider: &str,
        account: Option<&str>,
        reopened: bool,
        signed_in: bool,
        cx: &mut Context<Self>,
    ) -> Option<Resume> {
        if let Some(saved) = self.state.resume.as_ref() {
            if saved.provider != provider {
                return None;
            }
            if saved.account.is_none() && !signed_in {
                return None;
            }
            match claim(saved, account, reopened) {
                Claim::Mine => return Some(saved.clone()),
                Claim::Unowned => {
                    log::info!("settings: a saved queue with no account was let go");
                    self.state.resume = None;
                    self.save_state_quietly(cx);
                }
                Claim::Another => {
                    self.shelve_resume(cx);
                }
            }
        }
        let resume = unshelve(&mut self.state.shelved, provider, account?)?;
        // saved as the queue at once, so a quit before it is restored does not lose it
        self.state.resume = Some(resume.clone());
        self.save_state_quietly(cx);
        Some(resume)
    }

    /// Puts the saved queue aside for its account, as that account signs out, and says whether
    /// there was an account's queue to put aside. A queue saved before queues named their
    /// account cannot be given back to the right one, so it goes.
    pub fn shelve_resume(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(resume) = self.state.resume.take() else {
            return false;
        };
        let owned = resume.account.is_some();
        shelve(&mut self.state.shelved, resume);
        self.save_state_quietly(cx);
        owned
    }

    /// Drops deleted local files from saved queues owned by `account` on `provider`, without
    /// touching another account's or an unowned queue. Saves quietly only when anything changed.
    pub(crate) fn remove_deleted_from_resume(
        &mut self,
        provider: &str,
        account: &str,
        ids: &[TrackId],
        cx: &mut Context<Self>,
    ) {
        let include_music_videos = self.include_music_videos();
        if remove_deleted_from_resumes(
            &mut self.state.resume,
            &mut self.state.shelved,
            provider,
            account,
            ids,
            include_music_videos,
        ) {
            self.save_state_quietly(cx);
        }
    }

    /// Forgets the collections `gone` names in the queue saved for the next launch and in
    /// every queue shelved for an account signed out of, as the live queue forgets them.
    pub(crate) fn forget_resume_origins(
        &mut self,
        gone: fn(&crate::Origin) -> bool,
        cx: &mut Context<Self>,
    ) {
        let mut forgot = false;
        for resume in self.state.resume.iter_mut().chain(&mut self.state.shelved) {
            // every one of them, whether or not an earlier one held any
            forgot |= resume.forget_origins(gone);
        }
        if forgot {
            self.save_state_quietly(cx);
        }
    }

    /// Saves quietly, since playback calls this every few seconds while it plays. Only the
    /// position is written, not the whole state with the queue it carries.
    pub fn set_resume_position(&mut self, position: f32, cx: &mut Context<Self>) {
        let Some(resume) = self.state.resume.as_mut() else {
            return;
        };
        if resume.position == position {
            return;
        }
        resume.position = position;
        // a whole save on its way carries the position with the rest
        if self.state_changed {
            return;
        }
        self.store.stage_position(position);
        self.save_position = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok(store) = this.update(cx, |this, _| this.store.clone()) else {
                return;
            };
            let written = cx
                .background_executor()
                .spawn(async move { store.write_staged() })
                .await;
            if let Err(error) = written {
                log::error!("settings: cannot save the resume position: {error:#}");
            }
        }));
    }

    /// Pins at `gap`, a slot counted among the pins of `scopes`. An existing pin in the same
    /// scope moves instead of duplicating, and nothing is saved when it already sits there.
    pub(crate) fn pin(
        &mut self,
        scope: &PinScope,
        pin: Pin,
        gap: Option<usize>,
        scopes: &[PinScope],
        cx: &mut Context<Self>,
    ) {
        if !place(&mut self.state.pinned, scope, pin, gap, scopes) {
            return;
        }
        self.schedule_state_save(cx);
    }

    pub(crate) fn unpin(&mut self, scope: &PinScope, pin: &Pin, cx: &mut Context<Self>) {
        if !take(&mut self.state.pinned, scope, pin) {
            return;
        }
        self.schedule_state_save(cx);
    }

    /// Saves quietly: a drag of the edge calls this on every move, and the sidebar holds its
    /// own width and fold while it runs, reading these only when it is built.
    pub fn set_sidebar(&mut self, width: f32, open: bool, rail: bool, cx: &mut Context<Self>) {
        if self.state.sidebar_width == width
            && self.state.sidebar_open == open
            && self.state.sidebar_rail == rail
        {
            return;
        }
        self.state.sidebar_width = width;
        self.state.sidebar_open = open;
        self.state.sidebar_rail = rail;
        self.save_state_quietly(cx);
    }

    /// Saves quietly, for the same reason as `set_sidebar`.
    pub fn set_sidebar_right_width(&mut self, width: f32, cx: &mut Context<Self>) {
        if self.state.sidebar_right_width == width {
            return;
        }
        self.state.sidebar_right_width = width;
        self.save_state_quietly(cx);
    }

    pub fn set_sidebar_right_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.state.sidebar_right_open = open;
        self.schedule_state_save(cx);
    }

    pub fn set_sidebar_right_tab(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        if self.state.sidebar_tab() == tab {
            return;
        }
        self.state.set_sidebar_tab(tab);
        self.schedule_state_save(cx);
    }

    pub fn set_fullscreen_tab(&mut self, tab: Option<SideTab>, cx: &mut Context<Self>) {
        if self.state.fullscreen_tab == tab {
            return;
        }
        self.state.fullscreen_tab = tab;
        self.schedule_state_save(cx);
    }

    pub fn set_shuffle(&mut self, shuffle: Shuffle, cx: &mut Context<Self>) {
        self.state.set_shuffle(shuffle);
        self.schedule_state_save(cx);
    }

    pub fn set_repeat(&mut self, repeat: Repeat, cx: &mut Context<Self>) {
        self.state.repeat = repeat;
        self.schedule_state_save(cx);
    }

    pub fn set_radio(&mut self, radio: bool, cx: &mut Context<Self>) {
        self.state.radio = radio;
        self.schedule_state_save(cx);
    }

    pub fn set_language(&mut self, language: impl Into<String>, cx: &mut Context<Self>) {
        self.values.language = language.into();
        i18n::set(i18n::resolve(&self.values.language));
        cx.refresh_windows();
        self.schedule_save(cx);
    }

    pub fn set_font(&mut self, font: impl Into<String>, cx: &mut Context<Self>) {
        let font = font.into();
        if self.values.font == font {
            return;
        }
        self.values.font = font;
        cx.refresh_windows();
        self.schedule_save(cx);
    }

    /// Whether the sidebar's pinned section is expanded. Collapsed on a first run.
    pub fn sidebar_pinned_open(&self) -> bool {
        self.state.sidebar_pinned_open
    }

    pub fn set_sidebar_pinned_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.state.sidebar_pinned_open = open;
        self.schedule_state_save(cx);
    }

    /// Whether the sidebar lists the rest of the library under the pins.
    pub fn sidebar_full_library(&self) -> bool {
        self.state.sidebar_full_library
    }

    pub fn set_sidebar_full_library(&mut self, full: bool, cx: &mut Context<Self>) {
        self.state.sidebar_full_library = full;
        self.schedule_state_save(cx);
    }

    pub fn sidebar_pin_sort(&self) -> Option<PinSort> {
        PinSort::from_id(&self.state.sidebar_pin_sort)
    }

    pub fn sidebar_pin_reversed(&self) -> bool {
        self.state.sidebar_pin_reversed
    }

    pub fn set_sidebar_pin_sort(
        &mut self,
        sort: Option<PinSort>,
        reversed: bool,
        cx: &mut Context<Self>,
    ) {
        self.state.sidebar_pin_sort = sort.map(PinSort::id).unwrap_or_default().to_owned();
        self.state.sidebar_pin_reversed = reversed;
        self.schedule_state_save(cx);
    }

    /// The search results chosen on the accounts in `scopes`, newest first.
    pub(crate) fn picks(&self, scopes: &[PinScope]) -> Vec<Hit> {
        self.state
            .picks
            .iter()
            .filter(|picked| scopes.iter().any(|scope| picked.belongs_to(scope)))
            .map(|picked| picked.hit.clone())
            .collect()
    }

    /// Puts `hit` at the top of the search history, dropping an earlier copy and the oldest
    /// entry past the cap. The save skips settings observers, so the caller repaints what shows
    /// the history.
    pub(crate) fn remember_pick(&mut self, scope: PinScope, hit: Hit, cx: &mut Context<Self>) {
        let key = hit.key();
        let picks = &mut self.state.picks;
        picks.retain(|picked| !picked.belongs_to(&scope) || picked.hit.key() != key);
        picks.insert(
            0,
            Picked {
                slug: scope.slug.to_owned(),
                account: scope.account,
                hit,
            },
        );
        picks.truncate(PICKS);
        self.save_state_quietly(cx);
    }

    /// Drops the hit with `key` from the search history. Like `remember_pick`, it wakes no
    /// observers.
    pub(crate) fn forget_pick(&mut self, scopes: &[PinScope], key: &str, cx: &mut Context<Self>) {
        let kept = self.state.picks.len();
        self.state.picks.retain(|picked| {
            !scopes.iter().any(|scope| picked.belongs_to(scope)) || picked.hit.key() != key
        });
        if self.state.picks.len() != kept {
            self.save_state_quietly(cx);
        }
    }

    /// Drops every search result of the accounts in `scopes` from the search history. Like
    /// `remember_pick`, it wakes no observers.
    pub(crate) fn clear_picks(&mut self, scopes: &[PinScope], cx: &mut Context<Self>) {
        if clear_picks(&mut self.state.picks, scopes) {
            self.save_state_quietly(cx);
        }
    }

    /// Drops the unscoped picks an older build saved for the provider of the account `scope`,
    /// which no scope can show any more. Saves quietly, and only when any went.
    pub(crate) fn drop_hidden_picks(&mut self, scope: &PinScope, cx: &mut Context<Self>) {
        if drop_hidden_picks(&mut self.state.picks, scope) {
            log::info!("settings: search picks saved with no account were let go");
            self.save_state_quietly(cx);
        }
    }

    /// Rewrites the pins of `scopes` into `order`, leaving another provider's or account's pins
    /// in their slots. Nothing happens unless `order` holds exactly the pins already there.
    pub(crate) fn rearrange(&mut self, order: &[Pin], scopes: &[PinScope], cx: &mut Context<Self>) {
        if !rearrange(&mut self.state.pinned, order, scopes) {
            return;
        }
        self.schedule_state_save(cx);
    }

    pub fn requirement_silenced(&self, slug: &str) -> bool {
        self.values
            .silenced_requirements
            .iter()
            .any(|silenced| silenced == slug)
    }

    pub fn silence_requirement(&mut self, slug: &str, cx: &mut Context<Self>) {
        if self.requirement_silenced(slug) {
            return;
        }
        self.values.silenced_requirements.push(slug.to_owned());
        self.schedule_save(cx);
    }

    /// Whether a tag edit leaves the modification time of the files it rewrites as it was.
    pub fn keep_tag_dates(&self) -> bool {
        self.state.keep_tag_dates
    }

    pub fn set_keep_tag_dates(&mut self, keep: bool, cx: &mut Context<Self>) {
        self.state.keep_tag_dates = keep;
        self.schedule_state_save(cx);
    }

    pub fn set_startup(&mut self, screen: impl Into<String>, cx: &mut Context<Self>) {
        let screen = screen.into();
        if self.values.startup == screen {
            return;
        }
        self.values.startup = screen;
        self.schedule_save(cx);
    }

    pub fn set_provider(&mut self, provider: impl Into<String>, cx: &mut Context<Self>) {
        let provider = provider.into();
        if self.state.provider == provider {
            return;
        }
        self.state.provider = provider;
        self.schedule_state_save(cx);
    }

    /// Selects a built-in theme by its `ThemeKind` id or a theme file by its variant id, and
    /// remembers a variant as the one its family opens on next time.
    pub fn set_theme(&mut self, theme: impl Into<String>, cx: &mut Context<Self>) {
        self.values.appearance.theme = theme.into();
        if let Some(family) = self.theme_variant().map(|(family, _)| family.id.clone())
            && self.state.theme_variants.get(&family) != Some(&self.values.appearance.theme)
        {
            let variant = self.values.appearance.theme.clone();
            self.state.theme_variants.insert(family, variant);
            self.schedule_state_save(cx);
        }
        self.schedule_save(cx);
    }

    /// Selects the variant `family_variant` picks for `family`. Returns false and changes
    /// nothing when there is no such family.
    pub fn set_theme_family(&mut self, family: &str, cx: &mut Context<Self>) -> bool {
        let Some(variant) = self
            .family_variant(family, cx)
            .map(|variant| variant.id.clone())
        else {
            return false;
        };
        self.set_theme(variant, cx);
        true
    }

    pub fn set_adaptive_theme(&mut self, adaptive: bool, cx: &mut Context<Self>) {
        self.values.appearance.adaptive_theme = adaptive;
        self.schedule_save(cx);
    }

    pub fn set_ambient(&mut self, ambient: bool, cx: &mut Context<Self>) {
        self.values.appearance.ambient = ambient;
        self.schedule_save(cx);
    }

    /// Applies a player bar layout immediately and saves it in the appearance preferences.
    pub fn set_player_bar_layout(&mut self, layout: PlayerBarLayout, cx: &mut Context<Self>) {
        self.values.appearance.player_bar_layout = layout.id().to_owned();
        self.schedule_save(cx);
    }

    /// Applies when the player bar floats as an island and saves it.
    pub fn set_player_bar_island(&mut self, island: PlayerBarIsland, cx: &mut Context<Self>) {
        self.values.appearance.player_bar_island = island.id().to_owned();
        self.schedule_save(cx);
    }

    pub fn set_player_bar_island_page(&mut self, page: bool, cx: &mut Context<Self>) {
        self.values.appearance.player_bar_island_page = page;
        self.schedule_save(cx);
    }

    /// Lets the page scroll under the player bar, or restores the solid bar below the page.
    pub fn set_player_bar_transparent(&mut self, transparent: bool, cx: &mut Context<Self>) {
        self.values.appearance.player_bar_transparent = transparent;
        self.schedule_save(cx);
    }

    pub fn set_player_bar_time_left(&mut self, time_left: bool, cx: &mut Context<Self>) {
        self.values.appearance.player_bar_time_left = time_left;
        self.schedule_save(cx);
    }

    pub fn set_ambient_motion(&mut self, motion: bool, cx: &mut Context<Self>) {
        self.values.appearance.ambient_motion = motion;
        self.schedule_save(cx);
    }

    /// Picking a style turns the visualizer on; picking `None` turns it off and leaves the style
    /// behind it alone, so the old choice comes back with it.
    pub fn set_visualizer_style(&mut self, style: ui::VisualizerStyle, cx: &mut Context<Self>) {
        self.values.appearance.visualizer = style.shown();
        if style.shown() {
            self.values.appearance.visualizer_style = style.id().to_owned();
        }
        self.schedule_save(cx);
    }

    pub fn set_visualizer_absolute(&mut self, absolute: bool, cx: &mut Context<Self>) {
        self.values.appearance.visualizer_absolute = absolute;
        self.schedule_save(cx);
    }

    /// Draws the visualizer, or stops drawing it, while the fullscreen player shows `panel`,
    /// which is the cover alone when there is none.
    pub fn set_visualizer_screen(
        &mut self,
        panel: Option<SideTab>,
        shown: bool,
        cx: &mut Context<Self>,
    ) {
        self.values.appearance.visualizer_screens.set(panel, shown);
        self.schedule_save(cx);
    }

    pub fn set_icons(&mut self, pack: impl Into<String>, cx: &mut Context<Self>) {
        let pack = pack.into();
        if self.values.appearance.icons == pack {
            return;
        }
        icons::set(&pack);
        self.values.appearance.icons = pack;
        cx.refresh_windows();
        self.schedule_save(cx);
    }

    pub fn set_rounding(&mut self, rounding: impl Into<String>, cx: &mut Context<Self>) {
        self.values.appearance.rounding = rounding.into();
        self.schedule_save(cx);
    }

    pub fn set_row_size(&mut self, rows: RowSize, cx: &mut Context<Self>) {
        self.values.appearance.row_size = rows.id().to_owned();
        self.schedule_save(cx);
    }

    /// Saves the page width and redraws every window, since each page reads it while rendering.
    pub fn set_page_width(&mut self, width: PageWidth, cx: &mut Context<Self>) {
        if self.page_width() == width {
            return;
        }
        self.values.appearance.page_width = width.id().to_owned();
        cx.refresh_windows();
        self.schedule_save(cx);
    }

    pub fn set_blur(&mut self, blur: bool, cx: &mut Context<Self>) {
        self.values.appearance.blur = blur;
        self.schedule_save(cx);
    }

    pub fn set_blur_window(&mut self, blur: bool, cx: &mut Context<Self>) {
        self.values.appearance.blur_window = blur;
        self.schedule_save(cx);
    }

    pub fn set_os_fullscreen(&mut self, value: bool, cx: &mut Context<Self>) {
        self.values.appearance.os_fullscreen = value;
        self.schedule_save(cx);
    }

    pub fn set_stillness(&mut self, stillness: Stillness, cx: &mut Context<Self>) {
        if self.stillness() == stillness {
            return;
        }
        self.values.appearance.reduce_motion = stillness.id().to_owned();
        ui::motion::apply(stillness, self.pace(), cx);
        self.schedule_save(cx);
    }

    pub fn set_pace(&mut self, pace: Pace, cx: &mut Context<Self>) {
        if self.pace() == pace {
            return;
        }
        self.values.appearance.motion_pace = pace.id().to_owned();
        ui::motion::apply(self.stillness(), pace, cx);
        self.schedule_save(cx);
    }

    pub fn set_system_theme(&mut self, kind: ThemeKind, cx: &mut Context<Self>) {
        if self.system_theme() == kind {
            return;
        }
        self.state.system_theme = kind.id().to_owned();
        self.schedule_state_save(cx);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn set_server_side_decorations(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.values.appearance.server_side_decorations = shown;
        self.schedule_save(cx);
    }

    #[cfg(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "macos"
    ))]
    pub fn set_window_rounding(&mut self, rounding: Rounding, cx: &mut Context<Self>) {
        self.values.appearance.window_rounding = rounding.id().to_owned();
        self.schedule_save(cx);
    }

    pub fn set_window_controls(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.values.appearance.window_controls = shown;
        self.schedule_save(cx);
    }

    pub fn set_controls_on_left(&mut self, left: bool, cx: &mut Context<Self>) {
        self.values.appearance.controls_on_left = left;
        self.schedule_save(cx);
    }

    pub fn set_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.values.appearance.font_size = size.clamp(ui::MIN_FONT, ui::MAX_FONT);
        self.schedule_save(cx);
    }

    pub fn reset_font_size(&mut self, cx: &mut Context<Self>) {
        self.set_font_size(DEFAULT_FONT_SIZE, cx);
    }

    /// Draws every window `scale` times larger than the display's own scale, kept to the range
    /// the stepper offers.
    pub fn set_interface_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.values.appearance.interface_scale = interface_scale(scale);
        self.schedule_save(cx);
    }

    /// Makes the window see-through to the desktop or opaque. A window with a background
    /// image shows that instead, at its own transparency, so this waits until the image goes.
    pub fn set_transparent(&mut self, transparent: bool, cx: &mut Context<Self>) {
        if self.background_image().is_none() {
            self.values.appearance.transparent = transparent;
        }
        self.schedule_save(cx);
    }

    /// Sets how see-through the window is over what `transparency` reads: the background
    /// image when there is one, the desktop otherwise.
    pub fn set_transparency(&mut self, transparency: f32, cx: &mut Context<Self>) {
        let transparency = transparency.clamp(0., ui::MAX_TRANSPARENCY);
        let appearance = &mut self.values.appearance;
        match appearance.background_image {
            Some(_) => appearance.background_image_transparency = transparency,
            None => appearance.transparency = transparency,
        }
        self.schedule_save(cx);
    }

    /// Lays `image` behind the whole window, or takes the image away with none. A window that
    /// had no image starts at `ui::WALLPAPER_TRANSPARENCY`, wherever the slider was left the last
    /// time one was shown. Swapping one image for another keeps the slider where it is.
    pub fn set_background_image(&mut self, image: Option<PathBuf>, cx: &mut Context<Self>) {
        // An unrepresentable path would also prevent unrelated preferences from saving.
        if image.as_ref().is_some_and(|path| path.to_str().is_none()) {
            return;
        }
        let appearance = &mut self.values.appearance;
        if image.is_some() && appearance.background_image.is_none() {
            appearance.background_image_transparency = ui::WALLPAPER_TRANSPARENCY;
        }
        self.background_revision += 1;
        appearance.background_image = image;
        self.schedule_save(cx);
    }

    /// Saves the window frame now and on every move or resize.
    pub fn watch_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_frame(window, cx);
        self.watch = Some(cx.observe_window_bounds(window, |this, window, cx| {
            this.keep_frame(window, cx);
        }));
    }

    fn keep_frame(&mut self, window: &Window, cx: &mut Context<Self>) {
        let frame = Frame::of(window);
        if !frame.sane() || self.state.window == Some(frame) {
            return;
        }
        self.state.window = Some(frame);
        // Nothing draws the stored frame, so a move or resize wakes no observer.
        self.save_state_quietly(cx);
    }

    /// Wakes observers and debounces a `settings.toml` write.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        self.save_quietly(cx);
    }

    /// Debounces a `settings.toml` write. Replacing the task restarts the delay.
    fn save_quietly(&mut self, cx: &mut Context<Self>) {
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            for attempt in 0..=SAVE_RETRIES {
                let Ok(Some(write)) = this.update(cx, |this, _| this.stage_settings()) else {
                    break;
                };
                let written = cx
                    .background_executor()
                    .spawn(async move { write.run() })
                    .await;
                let Ok(result) = this.update(cx, |this, cx| this.settled(written, cx)) else {
                    break;
                };
                let SettingsSave::Retry(error) = result else {
                    break;
                };
                if attempt == SAVE_RETRIES {
                    this.update(cx, |this, cx| this.give_up(error, cx)).ok();
                    break;
                }
                cx.background_executor().timer(SAVE_RETRY_DELAY).await;
            }
        }));
    }

    /// Wakes observers and debounces a `state.sqlite` write.
    fn schedule_state_save(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        self.save_state_quietly(cx);
    }

    /// Debounces a `state.sqlite` write without waking settings observers. The state is encoded
    /// on the UI thread and written on a background one.
    fn save_state_quietly(&mut self, cx: &mut Context<Self>) {
        self.state_changed = true;
        self.save_state = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok(store) = this.update(cx, |this, _| this.stage_state()) else {
                return;
            };
            // Should a newer save drop this task before the write runs, the value stays staged
            // and that save writes it.
            let written = cx
                .background_executor()
                .spawn(async move { store.write_staged() })
                .await;
            if let Err(error) = written {
                log::error!("settings: cannot save app state: {error:#}");
            }
        }));
    }

    /// Stages the current runtime state for the next write and hands back the store to write it.
    fn stage_state(&mut self) -> Arc<StateStore> {
        self.state_changed = false;
        if let Err(error) = self.store.stage(&self.state) {
            log::error!("settings: cannot save app state: {error:#}");
        }
        self.store.clone()
    }

    /// Flushes pending preferences and runtime state before the app exits.
    pub fn save_settings_on_quit(&mut self, cx: &mut Context<Self>) {
        cx.on_app_quit(|this, cx| {
            if this.save.take().is_some()
                && let SettingsSave::Retry(error) = this.save_now(cx)
            {
                log::error!("settings: cannot save preferences on quit: {error}");
            }
            this.save_state = None;
            this.save_position = None;
            this.save_offsets = None;
            if this.state_changed {
                this.stage_state();
            }
            if let Err(error) = this.store.write_staged() {
                log::error!("settings: cannot save app state on quit: {error:#}");
            }
            std::future::ready(())
        })
        .detach();
    }

    /// Tells the user that `settings.toml` could not be written, once per run of failed saves.
    fn give_up(&mut self, error: String, cx: &mut App) {
        if std::mem::replace(&mut self.failing, true) {
            return;
        }
        Toasts::with_detail(
            Outcome::Failed,
            "toast-settings-save-failed",
            None,
            error,
            cx,
        );
    }

    /// Writes `settings.toml` now on the calling thread, or logs why it cannot. Kept for the
    /// save on quit and the few choices that must land before they return.
    fn save_now(&mut self, cx: &mut App) -> SettingsSave {
        let Some(write) = self.stage_settings() else {
            return SettingsSave::Complete;
        };
        let written = write.run();
        self.settled(written, cx)
    }

    /// Takes the values for a write of `settings.toml`, or `None` while the file cannot be
    /// written. Each write staged is newer than every one before it. The write lays them out over
    /// whatever the file holds when it lands, so the user's comments stay.
    fn stage_settings(&mut self) -> Option<SettingsWrite> {
        if !self.writable {
            return None;
        }
        self.sequence += 1;
        Some(SettingsWrite {
            path: self.path.clone(),
            values: self.values.clone(),
            sequence: self.sequence,
            reloads: self.reloads,
            disk: self.disk.clone(),
        })
    }

    /// Applies how a write went. A save skipped because another program changed the file warns
    /// the user when the reload that follows drops their change.
    fn settled(&mut self, written: Written, cx: &mut App) -> SettingsSave {
        match written {
            Written::Done => {
                self.failing = false;
                SettingsSave::Complete
            }
            Written::Changed { overridden } => {
                if overridden {
                    Toasts::show(Outcome::Warning, "toast-settings-overwritten", cx);
                }
                SettingsSave::Complete
            }
            Written::Retry(error) => SettingsSave::Retry(error),
        }
    }

    /// Watches the config and themes folders for changes made by another program.
    pub fn watch_files(&mut self, cx: &mut Context<Self>) {
        let (Some(folder), Some(settings_name)) = (self.path.parent(), self.path.file_name())
        else {
            return;
        };
        if let Err(error) = fs::create_dir_all(folder) {
            log::warn!("settings: cannot create {}: {error}", folder.display());
            return;
        }
        let themes = themes_path(&self.path);
        if let Err(error) = fs::create_dir_all(&themes) {
            log::warn!("settings: cannot create {}: {error}", themes.display());
        }
        let case_insensitive = filesystem_ignores_case(&themes);

        let folder = fs::canonicalize(folder).unwrap_or_else(|_| absolute_path(folder));
        let mut settings_paths = vec![folder.join(settings_name)];
        if let Ok(path) = fs::canonicalize(&self.path)
            && !settings_paths.contains(&path)
        {
            settings_paths.push(path);
        }
        let mut theme_roots = vec![folder.join(THEMES_DIRECTORY)];
        if fs::symlink_metadata(&themes).is_ok_and(|metadata| metadata.file_type().is_dir())
            && let Ok(path) = fs::canonicalize(&themes)
            && !theme_roots
                .iter()
                .any(|root| same_path(root, &path, case_insensitive))
        {
            theme_roots.push(path);
        }

        let (sender, mut changes) = tokio::sync::mpsc::unbounded_channel();
        let trigger = sender.clone();
        let watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| match result {
                Ok(event) => {
                    let changed =
                        changed_files(&event, &settings_paths, &theme_roots, case_insensitive);
                    if changed.any() {
                        sender.send(changed).ok();
                    }
                }
                Err(error) => log::warn!("settings: watch failed: {error}"),
            },
            Config::default().with_follow_symlinks(false),
        );
        let mut watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                log::warn!("settings: cannot watch {}: {error}", folder.display());
                return;
            }
        };
        if let Err(error) = watcher.watch(&folder, RecursiveMode::Recursive) {
            log::warn!("settings: cannot watch {}: {error}", folder.display());
            return;
        }

        self.watcher = Some(watcher);
        self.reload = Some(cx.spawn(async move |this, cx| {
            let mut retry = FileChanges::default();
            let mut retry_attempts = 0;
            loop {
                let mut pending = if retry.any() {
                    let delay = cx.background_executor().timer(RELOAD_RETRY_DELAY);
                    tokio::pin!(delay);
                    tokio::select! {
                        biased;
                        next = changes.recv() => {
                            let Some(next) = next else {
                                break;
                            };
                            retry_attempts = 0;
                            retry.merge(next);
                            retry
                        },
                        _ = &mut delay => retry,
                    }
                } else {
                    let Some(next) = changes.recv().await else {
                        break;
                    };
                    retry_attempts = 0;
                    next
                };
                let mut disconnected = false;
                loop {
                    let delay = cx.background_executor().timer(RELOAD_DELAY);
                    tokio::pin!(delay);
                    tokio::select! {
                        biased;
                        next = changes.recv() => match next {
                            Some(next) => {
                                retry_attempts = 0;
                                pending.merge(next);
                            }
                            None => {
                                disconnected = true;
                                break;
                            }
                        },
                        _ = &mut delay => break,
                    }
                }

                let requested = match this.update(cx, |this, cx| this.reload_files(pending, cx)) {
                    Ok(retry) => retry,
                    Err(_) => break,
                };
                if requested.any() && retry_attempts < RELOAD_RETRIES {
                    retry_attempts += 1;
                    retry = requested;
                } else {
                    retry_attempts = 0;
                    retry = FileChanges::default();
                }
                if disconnected {
                    break;
                }
            }
        }));
        // An edit made between `load` and the watch would go unseen, and app saves would then
        // refuse to overwrite it. Reading the one settings file again is a byte comparison when
        // nothing changed. The themes are not read again: they cost far more, and a missed edit
        // there only shows at the next one.
        trigger
            .send(FileChanges {
                settings: true,
                themes: false,
            })
            .ok();
    }

    /// Reloads changed sources together so a theme and its selection appear at once.
    fn reload_files(&mut self, changed: FileChanges, cx: &mut Context<Self>) -> FileChanges {
        let previous_theme = self.theme_overrides();
        let was_writable = self.writable;
        let (themes_changed, themes_retry) = if changed.themes {
            let loaded = themes::load(&themes_path(&self.path), &self.themes);
            let different = loaded.themes != self.themes;
            if different {
                self.families = themes::catalog(&loaded.themes);
                self.themes = loaded.themes;
            }
            (different, loaded.retry)
        } else {
            (false, false)
        };
        let settings = match changed.settings {
            true => self.reload_settings(cx),
            false => SettingsReload::Unchanged,
        };
        let settings_changed = matches!(settings, SettingsReload::Changed);
        if settings_changed || previous_theme != self.theme_overrides() {
            cx.emit(Reloaded);
        }
        // a file that recovers by being emptied or deleted changes no value but unblocks observers
        if themes_changed || settings_changed || self.writable != was_writable {
            cx.notify();
        }
        FileChanges {
            settings: matches!(settings, SettingsReload::Retry),
            themes: themes_retry,
        }
    }

    /// Accepts valid external settings, reads an emptied file as every setting at its default,
    /// and protects a file that does not read from app saves. A deleted file is written again by
    /// the next save.
    /// Holds the lock on what the app last saw on disk throughout, so a write of the app's own
    /// that is still landing is never read halfway and taken for another program's.
    fn reload_settings(&mut self, cx: &mut Context<Self>) -> SettingsReload {
        let disk = self.disk.clone();
        let mut disk = lock(&disk);
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.settings_deleted(&mut disk);
                return SettingsReload::Unchanged;
            }
            Err(error) => {
                log::warn!("settings: cannot read {}: {error}", self.path.display());
                return SettingsReload::Retry;
            }
        };
        if disk.bytes.as_ref() == Some(&bytes) && self.broken.is_none() {
            self.writable = true;
            self.broken = None;
            return SettingsReload::Unchanged;
        }
        let values = match file::read_bytes(&bytes) {
            Ok(values) => {
                if let Ok(text) = file::text(&bytes) {
                    warn_unknown(&self.path, text);
                }
                values.settled()
            }
            Err(line) => {
                log::warn!("settings: cannot read {}, line {line}", self.path.display());
                let newly_broken = self.broken != Some(line);
                self.writable = false;
                self.broken = Some(line);
                self.save = None;
                self.took_up_change(&mut disk);
                if newly_broken {
                    self.report_broken(cx);
                }
                return SettingsReload::Unchanged;
            }
        };

        log::info!("settings: reloaded {}", self.path.display());
        if self.values.appearance.background_image != values.appearance.background_image {
            self.background_revision += 1;
        }
        let previous = std::mem::replace(&mut self.values, values);
        disk.bytes = Some(bytes);
        self.took_up_change(&mut disk);
        drop(disk);
        self.writable = true;
        self.broken = None;
        self.unmoved = false;
        self.save = None;
        self.push_globals(&previous, cx);
        SettingsReload::Changed
    }

    /// Notes that the file now holds another program's change, while the lock is held, so no
    /// write staged before it, running or waiting, replaces it.
    fn took_up_change(&mut self, disk: &mut Disk) {
        disk.reloads += 1;
        self.reloads = disk.reloads;
    }

    /// Lets the next save write `settings.toml` again once it is gone. A failed move from
    /// `settings.json` keeps settings from saving even then, so the next launch tries the move
    /// again rather than finding a file written from defaults. Called with the lock on what the
    /// app last saw on disk held, so no write staged before the deletion lands after it.
    fn settings_deleted(&mut self, disk: &mut Disk) {
        let had_file = disk.bytes.take().is_some();
        let was_broken = self.broken.take().is_some();
        if had_file || was_broken {
            self.save = None;
            self.took_up_change(disk);
        }
        self.writable = !self.unmoved;
    }

    /// Pushes the globals that the setters push themselves, for whatever a reload changed.
    fn push_globals(&self, previous: &Values, cx: &mut App) {
        let (before, now) = (&previous.appearance, &self.values.appearance);
        if previous.language != self.values.language {
            i18n::set(i18n::resolve(&self.values.language));
        }
        if before.icons != now.icons {
            icons::set(&now.icons);
        }
        if before.reduce_motion != now.reduce_motion || before.motion_pace != now.motion_pace {
            ui::motion::apply(self.stillness(), self.pace(), cx);
        }
        cx.refresh_windows();
    }
}

/// The saved window frame and its display, if its centre still lands on a connected display.
pub fn window_placement(least: Size<Pixels>, cx: &App) -> Option<(WindowBounds, DisplayId)> {
    let frame = Musicat::global(cx).settings.read(cx).state.window?;
    if !frame.sane() {
        return None;
    }

    let placement = frame.placement(least);
    let bounds = placement.get_bounds();
    cx.displays()
        .iter()
        .find(|display| display.bounds().contains(&bounds.center()))
        .map(|display| (placement, display.id()))
}

/// Starts saving the window frame for the next launch.
pub fn remember_window(window: &mut Window, cx: &mut App) {
    let settings = Musicat::global(cx).settings.clone();
    settings.update(cx, |settings, cx| settings.watch_window(window, cx));
}

/// Whether reloading `current` from disk would replace the values written as `ours`. A file
/// that does not read is left to the broken-file toast, since the reload keeps our values.
fn overrides(current: &[u8], ours: &[u8]) -> bool {
    let (Ok(theirs), Ok(ours)) = (file::read_bytes(current), file::read_bytes(ours)) else {
        return false;
    };
    file::json(&theirs.settled()).ok() != file::json(&ours.settled()).ok()
}

/// Logs the keys of a settings file that hold no setting, so a misspelt one is not ignored
/// without a word.
fn warn_unknown(path: &Path, text: &str) {
    let unknown = file::unknown(text);
    if !unknown.is_empty() {
        log::warn!(
            "settings: {} has keys Musicat does not know, which are ignored: {}",
            path.display(),
            unknown.join(", ")
        );
    }
}

/// Writes a settings file holding only its header on a first launch, so there is a file to
/// edit, and hands back what it holds. A file another program made meanwhile is kept, and the
/// first save then sees it as changed on disk. A failure is logged, and the first save tries
/// again.
fn create_settings(path: &Path) -> Option<Vec<u8>> {
    let created = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .context("cannot create the settings folder")
        .and_then(|()| write_settings(path, file::HEADER.as_bytes(), Publish::New));
    match created {
        Ok(()) => Some(file::HEADER.as_bytes().to_vec()),
        Err(error) => {
            log::warn!("settings: cannot create {}: {error:#}", path.display());
            None
        }
    }
}

fn themes_path(settings: &Path) -> PathBuf {
    settings
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(THEMES_DIRECTORY)
}

/// Classifies one notify event without relying on backend-specific path spelling.
fn changed_files(
    event: &Event,
    settings: &[PathBuf],
    theme_roots: &[PathBuf],
    case_insensitive: bool,
) -> FileChanges {
    if event.need_rescan() {
        return FileChanges::ALL;
    }
    if !matches!(
        event.kind,
        EventKind::Any | EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return FileChanges::default();
    }

    let mut changed = FileChanges::default();
    for path in &event.paths {
        let absolute = absolute_path(path);
        let canonical = fs::canonicalize(&absolute).ok();
        let is_setting = settings.iter().any(|setting| {
            same_path(setting, &absolute, case_insensitive)
                || canonical
                    .as_ref()
                    .is_some_and(|path| same_path(setting, path, case_insensitive))
        });
        if is_setting {
            changed.settings = true;
            continue;
        }

        let theme_path = |path: &Path| {
            let json = path
                .extension()
                .is_some_and(|extension| extension == "json");
            let within = |path: Option<&Path>| {
                path.is_some_and(|path| {
                    theme_roots
                        .iter()
                        .any(|root| same_path(path, root, case_insensitive))
                })
            };
            within(Some(path))
                || within(path.parent())
                || (json && within(path.parent().and_then(Path::parent)))
        };
        if theme_path(&absolute) || canonical.as_deref().is_some_and(theme_path) {
            changed.themes = true;
        }
    }
    changed
}

fn same_path(left: &Path, right: &Path, case_insensitive: bool) -> bool {
    match case_insensitive {
        true => left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy()),
        false => left == right,
    }
}

#[cfg(target_os = "windows")]
fn filesystem_ignores_case(_: &Path) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn filesystem_ignores_case(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy();
    let toggled = match name.bytes().any(|byte| byte.is_ascii_lowercase()) {
        true => name.to_ascii_uppercase(),
        false => name.to_ascii_lowercase(),
    };
    let other = path.with_file_name(toggled);
    if fs::symlink_metadata(&other).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return false;
    }
    match (fs::canonicalize(path), fs::canonicalize(other)) {
        (Ok(path), Ok(other)) => path == other,
        _ => false,
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn filesystem_ignores_case(_: &Path) -> bool {
    false
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    std::env::current_dir()
        .map(|directory| directory.join(path))
        .unwrap_or_else(|_| path.to_owned())
}

/// Whether Musicat reads the settings file `bytes` as a whole, as a launch would. The Nix settings
/// helper asks this before it publishes a merge or keeps a backup. `Err` holds the line to fix.
pub fn check_settings(bytes: &[u8]) -> Result<(), usize> {
    file::read_bytes(bytes).map(drop)
}

/// Keeps the previous valid settings in `settings.backup.toml` before saving a new version.
/// Unchanged saves and previous files that do not read leave the backup alone. The caller must
/// check that `previous` still matches the last contents it accepted from disk. When links lead
/// the backup and the settings file to one file, the save is refused before anything is
/// written, since the new version would replace the only previous one.
fn save_settings(path: &Path, bytes: &[u8], previous: Option<&[u8]>) -> Result<()> {
    if previous == Some(bytes) {
        return Ok(());
    }
    if let Some(previous) = previous.filter(|previous| file::read_bytes(previous).is_ok()) {
        let backup = path.with_file_name(BACKUP_FILE);
        // both are resolved once, so the check and the writes see the same files
        let (settings, kept) = (
            write_target(path).context("cannot resolve settings file")?,
            write_target(&backup).context("cannot back up settings")?,
        );
        anyhow::ensure!(
            !same_entry(&settings, &kept),
            "cannot back up settings, {} and {} lead to the same file",
            backup.display(),
            path.display()
        );
        write_resolved(&kept, previous, Publish::Replace).context("cannot back up settings")?;
        return write_resolved(&settings, bytes, Publish::Replace);
    }
    let publish = match previous {
        Some(_) => Publish::Replace,
        None => Publish::New,
    };
    write_settings(path, bytes, publish)
}

/// The path a [`Publish::Replace`] write of `path` lands on: where a link leads, through every
/// link on the way, or `path` itself.
fn write_target(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::canonicalize(path).context("cannot resolve settings symlink")
        }
        Ok(_) => Ok(path.to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(error).context("cannot inspect settings file"),
    }
}

/// Whether two write targets name one entry in one folder, so writing one replaces the other.
/// Folders are compared through their links, and names as the file system compares them. Hard
/// links count as apart, since a write moves a new file over the name and leaves the other be.
fn same_entry(left: &Path, right: &Path) -> bool {
    let entry = |path: &Path| {
        let folder = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty());
        let folder = fs::canonicalize(folder.unwrap_or_else(|| Path::new(".")));
        folder
            .ok()
            .zip(path.file_name())
            .map(|(folder, name)| folder.join(name))
    };
    match (entry(left), entry(right)) {
        (Some(left), Some(right)) => same_path(&left, &right, filesystem_ignores_case(&left)),
        // a folder that cannot be resolved cannot be told apart, so it is taken as one
        _ => true,
    }
}

/// Whether a settings write may replace a file already at its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Publish {
    /// Replaces the file the caller last read, following a link to where it points.
    Replace,
    /// Writes a file where none was, and fails with `AlreadyExists` when anything, a dangling
    /// link included, appeared at the path meanwhile, so a file another program made is kept.
    New,
}

/// Writes settings as a synced file beside the destination and moves it into place, so an
/// interrupted save leaves the previous contents intact. With [`Publish::Replace`] a link keeps
/// pointing to its target. On unix only the owner may read it, since an older Musicat kept
/// scrobbling keys in it.
fn write_settings(path: &Path, bytes: &[u8], publish: Publish) -> Result<()> {
    if publish == Publish::New && fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
            .context("cannot create settings file, one appeared meanwhile");
    }
    write_resolved(&write_target(path)?, bytes, publish)
}

/// Writes settings as [`write_settings`] does to `path`, a [`write_target`] the caller already
/// resolved, so a link changed since then is never followed to somewhere else.
fn write_resolved(path: &Path, bytes: &[u8], publish: Publish) -> Result<()> {
    let parent = path.parent().context("cannot find settings directory")?;
    match fs::metadata(path) {
        Ok(metadata) => anyhow::ensure!(
            !metadata.permissions().readonly(),
            "cannot write read-only settings file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("cannot read settings permissions"),
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".settings-")
        .tempfile_in(parent)
        .context("cannot create temporary settings file")?;
    temporary
        .write_all(bytes)
        .context("cannot write temporary settings file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("cannot restrict settings permissions")?;
    }
    temporary
        .as_file()
        .sync_all()
        .context("cannot sync temporary settings file")?;
    match publish {
        Publish::Replace => temporary
            .persist(path)
            .map_err(|error| error.error)
            .context("cannot replace settings file")?,
        Publish::New => temporary
            .persist_noclobber(path)
            .map_err(|error| error.error)
            .context("cannot create settings file")?,
    };
    #[cfg(unix)]
    if let Err(error) = fs::File::open(parent).and_then(|folder| folder.sync_all()) {
        log::debug!("settings: cannot sync {}: {error}", parent.display());
    }
    Ok(())
}

/// Writes the staged runtime state and position in one transaction. The runtime state carries
/// the position it was encoded with, so it drops the position's own row, and a position staged
/// after it goes over it.
fn write_state(connection: &rusqlite::Connection, staged: &Staged) -> rusqlite::Result<()> {
    let transaction = connection.unchecked_transaction()?;
    let put = |key: &str, value: &str| {
        transaction.execute(
            "INSERT INTO app_state (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
    };
    if let Some(runtime) = &staged.runtime {
        put(RUNTIME, runtime)?;
        transaction.execute(
            "DELETE FROM app_state WHERE key = ?",
            params![RESUME_POSITION],
        )?;
    }
    if let Some(position) = staged.position {
        put(RESUME_POSITION, &position.to_string())?;
    }
    for (song, ms) in &staged.offsets {
        let key = format!("{LYRIC_OFFSET}{song}");
        match ms {
            0 => transaction.execute("DELETE FROM app_state WHERE key = ?", params![key])?,
            ms => put(&key, &ms.to_string())?,
        };
    }
    transaction.commit()
}

/// Whether `song` is a lyric offset key: a SHA-256 digest in unpadded base64url.
fn offset_key(song: &str) -> bool {
    song.len() == LYRIC_OFFSET_KEY
        && song
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Whether `ms` is worth a row: a delay within the limit other than none.
fn offset_ms(ms: i32) -> bool {
    ms != 0 && (-LYRIC_OFFSET_LIMIT..=LYRIC_OFFSET_LIMIT).contains(&ms)
}

/// Locks `mutex` even after a panic elsewhere poisoned it, since neither the kept connection nor
/// the staged text is ever left half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn settings_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(instance::Instance::current().folder())
        .join(SETTINGS_FILE)
}

/// The pins of the given scopes, in stored order.
fn gather(pinned: &[Held], scopes: &[PinScope]) -> Vec<Pin> {
    shown(pinned, scopes)
        .map(|(_, held)| held.pin.clone())
        .collect()
}

/// The pins matching any scope in `scopes` with their index in the full list. Other providers'
/// and other accounts' pins are skipped, not removed, so they keep their place.
fn shown<'a>(
    pinned: &'a [Held],
    scopes: &'a [PinScope],
) -> impl Iterator<Item = (usize, &'a Held)> + 'a {
    pinned
        .iter()
        .enumerate()
        .filter(move |(_, held)| scopes.iter().any(|scope| scope.matches(held)))
}

/// Removes one pin from `scope` and reports whether it was there.
fn take(pinned: &mut Vec<Held>, scope: &PinScope, pin: &Pin) -> bool {
    let Some(index) = pinned
        .iter()
        .position(|held| scope.matches(held) && held.pin.same(pin))
    else {
        return false;
    };
    pinned.remove(index);
    true
}

/// Carries the position over from the previous record while the same track is current on the
/// same provider.
/// Puts `resume` first among the queues waiting for their account, in place of one that account
/// left before. A queue with no account is dropped, and the oldest go past `SHELVED`.
fn shelve(shelved: &mut Vec<Resume>, resume: Resume) {
    if resume.account.is_none() {
        return;
    }
    shelved.retain(|kept| kept.provider != resume.provider || kept.account != resume.account);
    shelved.insert(0, resume);
    shelved.truncate(SHELVED);
}

/// Whose the saved queue is, as `account` signs in.
#[derive(Debug, PartialEq)]
enum Claim {
    Mine,
    /// Saved before queues named their account, and not shown to be this account's.
    Unowned,
    Another,
}

fn claim(saved: &Resume, account: Option<&str>, reopened: bool) -> Claim {
    match saved.account.as_deref() {
        None if reopened => Claim::Mine,
        None => Claim::Unowned,
        Some(owner) if Some(owner) == account => Claim::Mine,
        Some(_) => Claim::Another,
    }
}

/// Takes the queue `account` of `provider` left waiting, if it left one.
fn unshelve(shelved: &mut Vec<Resume>, provider: &str, account: &str) -> Option<Resume> {
    let at = shelved
        .iter()
        .position(|kept| kept.provider == provider && kept.account.as_deref() == Some(account))?;
    Some(shelved.remove(at))
}

fn carry(previous: Option<&Resume>, next: &mut Resume) {
    let playing = |resume: &Resume| resume.current.as_ref().map(|stub| stub.id.clone());
    let same = previous.filter(|old| old.provider == next.provider && old.account == next.account);
    next.position = same
        .filter(|old| playing(old) == playing(next))
        .map_or(0., |old| old.position);
}

/// Removes deleted files only from the originating account, including a queue put aside at sign-out.
fn remove_deleted_from_resumes(
    active: &mut Option<Resume>,
    shelved: &mut Vec<Resume>,
    provider: &str,
    account: &str,
    ids: &[TrackId],
    include_music_videos: bool,
) -> bool {
    if provider.is_empty() || account.is_empty() || ids.is_empty() {
        return false;
    }
    let deleted = |id: &TrackId| id.is_local() && ids.contains(id);
    let mut changed = false;
    let mut prune = |resume: &mut Resume| {
        if resume.provider != provider
            || resume.account.as_deref() != Some(account)
            // a file kept only in the collection's own order counts too
            || !resume
                .ids()
                .chain(resume.source.iter().map(|mark| &mark.id))
                .any(deleted)
        {
            return false;
        }
        changed = true;
        let lost_current = resume.current.as_ref().is_some_and(|row| deleted(&row.id));
        // Legacy resumes store a count which is skipped on save. Migrate before filtering.
        for row in resume.upcoming.iter_mut().take(resume.manual) {
            row.kind = QueueKind::Queued;
            row.manual = true;
        }
        resume.manual = 0;
        resume.keep(|id| !deleted(id));
        if lost_current
            && let Some(index) = resume
                .upcoming
                .iter()
                .position(|row| !is_filtered_resume_stub(resume, row, include_music_videos))
        {
            resume.current = Some(resume.upcoming.remove(index));
        }
        // past the tracks kept whole, the next one saved by id alone plays instead
        if lost_current
            && resume.current.is_none()
            && let Some(index) = resume.later.iter().position(|mark| {
                !is_filtered_resume_stub(resume, &mark.stub(), include_music_videos)
            })
        {
            resume.current = Some(resume.later.remove(index).stub());
        }
        resume.ids().next().is_none()
    };
    if active.as_mut().is_some_and(&mut prune) {
        *active = None;
    }
    shelved.retain_mut(|resume| !prune(resume));
    changed
}

/// Whether a saved upcoming stub would be excluded by radio video filtering on restore, so
/// pruning a deleted current track does not promote it into `current`.
fn is_filtered_resume_stub(resume: &Resume, stub: &Stub, include_music_videos: bool) -> bool {
    if include_music_videos || stub.manual {
        return false;
    }
    let automatic = match stub.kind {
        QueueKind::Queued => false,
        QueueKind::Suggested => true,
        QueueKind::Context => {
            let origin = resume
                .origin
                .as_ref()
                .or_else(|| stub.from.and_then(|index| resume.origins.get(index)));
            origin.is_some_and(|origin| {
                origin.is_radio()
                    && !(origin.whence == Whence::Radio
                        && ItemId::of_track(&stub.id).as_ref() == Some(&origin.id))
            })
        }
    };
    automatic
        && !logic::station::automatic(
            &Track {
                content_kind: stub.content_kind,
                ..Track::default()
            },
            false,
        )
}

/// Inserts or moves `pin` in `scope` into the `gap`th slot among the pins of `scopes`. `None` or
/// a gap past the end means the end. Returns false when nothing moved.
fn place(
    pinned: &mut Vec<Held>,
    scope: &PinScope,
    pin: Pin,
    gap: Option<usize>,
    scopes: &[PinScope],
) -> bool {
    let visible: Vec<usize> = shown(pinned, scopes).map(|(index, _)| index).collect();
    let gap = gap.unwrap_or(visible.len()).min(visible.len());
    let target = match gap {
        0 => visible.first().copied().unwrap_or(pinned.len()),
        gap => visible[gap - 1] + 1,
    };

    let Some(from) = pinned
        .iter()
        .position(|held| scope.matches(held) && held.pin.same(&pin))
    else {
        pinned.insert(
            target,
            Held {
                slug: scope.slug.to_owned(),
                account: scope.account.clone(),
                pin,
            },
        );
        return true;
    };

    let to = gap_target(from, target, pinned.len());
    if to == from {
        return false;
    }

    let moved = pinned.remove(from);
    pinned.insert(to, moved);
    true
}

/// Rewrites the pins of `scopes` into `order`, leaving hidden entries in their slots. Returns
/// false unless `order` holds the exact set of visible pins.
fn rearrange(pinned: &mut [Held], order: &[Pin], scopes: &[PinScope]) -> bool {
    let slots: Vec<usize> = shown(pinned, scopes).map(|(index, _)| index).collect();
    if order.len() != slots.len() {
        return false;
    }
    let mut moved = Vec::with_capacity(slots.len());
    let mut used = vec![false; slots.len()];
    for pin in order {
        let Some(at) = slots
            .iter()
            .copied()
            .enumerate()
            .position(|(offset, slot)| !used[offset] && pinned[slot].pin.same(pin))
        else {
            return false;
        };
        used[at] = true;
        moved.push(pinned[slots[at]].clone());
    }
    for (slot, held) in slots.into_iter().zip(moved) {
        pinned[slot] = held;
    }
    true
}

/// The interface scale a saved or stepped value stands for: within the range the stepper offers
/// and to two decimals, so the file holds `1.1` rather than a float's tail. A value that is no
/// number stands for no scaling.
fn interface_scale(scale: f32) -> f32 {
    match scale.is_finite() {
        true => (scale.clamp(ui::MIN_SCALE, ui::MAX_SCALE) * 100.).round() / 100.,
        false => DEFAULT_INTERFACE_SCALE,
    }
}

/// Reads an interface scale. `nan` and `inf` are numbers to TOML that reach here as nothing,
/// and they read as no scaling, so a hand-written one never rejects the whole settings file. A
/// value of another kind is still refused with its line, like any other setting.
fn read_interface_scale<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<f32, D::Error> {
    Ok(Option::<f32>::deserialize(deserializer)?.unwrap_or(DEFAULT_INTERFACE_SCALE))
}

/// The interval of a frame rate cap, none for 0.
fn frame_interval(rate: u32) -> Option<Duration> {
    (rate > 0).then(|| Duration::from_secs(1) / rate.max(MIN_FRAME_RATE))
}

/// Reads a choice, falling back to its default when the saved one no longer exists, so a removed
/// choice never rejects the whole settings file.
fn read_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Reads `discord.display`, logging a warning and keeping the default when the file holds an
/// unknown value rather than rejecting the whole settings file.
fn read_discord_display<'de, D>(deserializer: D) -> Result<DiscordDisplay, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match serde_json::from_value(value.clone()) {
        Ok(display) => Ok(display),
        Err(_) => {
            log::warn!("settings: discord.display is {value}, keeping the default");
            Ok(DiscordDisplay::default())
        }
    }
}

/// Reads a frame rate cap, taking the `off`, `light`, `medium` and `strong` steps `battery_saver`
/// was saved as before it took a number.
fn read_frame_rate<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value.as_str() {
        Some("light") => 90,
        Some("medium") => 60,
        Some("strong") => 30,
        Some(_) => 0,
        None => value.as_f64().map_or(0, |rate| match rate == 0. {
            true => 0,
            false => rate.clamp(MIN_FRAME_RATE as f64, u32::MAX as f64) as u32,
        }),
    })
}

/// The saved order with unknown and repeated names dropped and every source it lacks appended
/// in the default order.
/// Reads the `keybinds` map leniently: a shortcut saved as one string counts as a list of one, and
/// any other value is dropped with a warning, so a hand edit never makes the file unreadable.
fn read_keybinds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<String>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let Some(entries) = value.as_object() else {
        log::warn!("settings: keybinds {value} is not an object, keeping the default shortcuts");
        return Ok(BTreeMap::new());
    };
    Ok(entries
        .iter()
        .filter_map(|(id, keys)| {
            let parsed = match keys {
                serde_json::Value::String(key) => Some(vec![key.clone()]),
                serde_json::Value::Array(list) => list
                    .iter()
                    .map(|key| key.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>(),
                _ => None,
            };
            if parsed.is_none() {
                log::warn!("settings: keybind {id} is {keys}, keeping its default keys");
            }
            parsed.map(|parsed| (id.clone(), parsed))
        })
        .collect())
}

/// The saved source order with every source it does not know put in, each right after the nearest
/// source before it in the default order, or last when the list has none of those. A source added
/// since a list was saved then ranks where a fresh install has it.
/// Whether provider `kind` is a source under the saved `picks`: Musicat and its guests
/// always, whatever was saved, and any other kind only once picked.
fn source_on(picks: &BTreeMap<String, bool>, kind: &str) -> bool {
    locked_source(kind) || picks.get(kind).copied().unwrap_or(false)
}

/// Whether provider `kind` is a source that cannot be dropped.
fn locked_source(kind: &str) -> bool {
    matches!(kind, MUSICAT_SOURCE | YOUTUBE_SOURCE | music::SOUNDCLOUD)
}

fn lyrics_priority(saved: &[String]) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for name in saved.iter().map(String::as_str) {
        if LYRICS_SOURCES.contains(&name) && !order.iter().any(|held| held == name) {
            order.push(name.to_owned());
        }
    }
    for (index, name) in LYRICS_SOURCES.iter().enumerate() {
        if order.iter().any(|held| held == name) {
            continue;
        }
        let after = LYRICS_SOURCES[..index]
            .iter()
            .rev()
            .find_map(|before| order.iter().position(|held| held == before));
        order.insert(after.map_or(order.len(), |at| at + 1), (*name).to_owned());
    }
    order
}

/// Returns the installation's retained anonymous sync device UUID, generating a random UUID v4
/// when missing or invalid and reporting whether a new id was created.
fn ensure_sync_device_id(slot: &mut Option<String>) -> (String, bool) {
    if let Some(existing) = slot.as_deref()
        && let Ok(parsed) = Uuid::parse_str(existing)
        && parsed.get_version() == Some(uuid::Version::Random)
    {
        return (existing.to_owned(), false);
    }
    let generated = Uuid::new_v4().to_string();
    *slot = Some(generated.clone());
    (generated, true)
}

/// Drops every saved search pick belonging to an account in `scopes`, returning whether any were
/// removed.
fn clear_picks(picks: &mut Vec<Picked>, scopes: &[PinScope]) -> bool {
    let kept = picks.len();
    picks.retain(|picked| !scopes.iter().any(|scope| picked.cleared_by(scope)));
    picks.len() != kept
}

/// Drops the picks that `scope` hides for good, returning whether any were removed.
fn drop_hidden_picks(picks: &mut Vec<Picked>, scope: &PinScope) -> bool {
    let kept = picks.len();
    picks.retain(|picked| !picked.hidden_by(scope));
    picks.len() != kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui::PinKind;

    #[test]
    fn discord_choices_save_as_musicat() {
        let badge: DiscordBadge = serde_json::from_str("\"musicat\"").unwrap();
        assert_eq!(badge, DiscordBadge::Musicat);
        let name: DiscordName = serde_json::from_str("\"musicat\"").unwrap();
        assert_eq!(name, DiscordName::Musicat);
        assert_eq!(
            serde_json::to_string(&DiscordBadge::Musicat).unwrap(),
            "\"musicat\""
        );
        assert_eq!(
            serde_json::to_string(&DiscordName::Musicat).unwrap(),
            "\"musicat\""
        );
    }

    #[test]
    fn a_removed_discord_name_keeps_the_other_settings() {
        let mut saved = serde_json::to_value(Values::default()).unwrap();
        saved["discord_name"] = "sonora".into();
        saved["discord_presence"] = (!Values::default().discord_presence).into();
        let values: Values = serde_json::from_value(saved).unwrap();
        assert_eq!(values.discord_name, DiscordName::Musicat);
        assert_eq!(values.discord_presence, !Values::default().discord_presence);
    }

    #[test]
    fn discord_display_round_trips_and_falls_back_on_unknown_values() {
        // the default writes nothing into settings.toml
        assert_eq!(
            file::write(&Values::default().settled(), "").unwrap(),
            file::HEADER
        );

        for (choice, saved) in [
            (DiscordDisplay::Artist, "artist"),
            (DiscordDisplay::Title, "title"),
        ] {
            let mut values = Values::default().settled();
            values.discord_display = choice;
            let text = file::write(&values, "").unwrap();
            assert!(
                text.contains(&format!("[discord]\ndisplay = \"{saved}\"")),
                "{text}"
            );
            let loaded = file::read(&text).expect("written settings read back");
            assert_eq!(loaded.discord_display, choice);
            assert_eq!(DiscordDisplay::from_id(saved), Some(choice));
        }

        // an unknown value falls back to Name without rejecting the file or losing other settings
        let loaded = file::read("[discord]\npresence = true\ndisplay = \"album\"\n")
            .expect("unknown discord.display does not make the file unreadable");
        assert_eq!(loaded.discord_display, DiscordDisplay::Name);
        assert!(loaded.discord_presence);
    }

    #[test]
    fn cast_opt_out_survives_a_settings_save_and_rollback() {
        for key in ["spotify_connect", "youtube_cast"] {
            let values: Values = serde_json::from_value(serde_json::json!({(key):false})).unwrap();
            assert!(!values.youtube_cast);
            assert_eq!(
                serde_json::to_value(values).unwrap()["spotify_connect"],
                false
            );
        }
    }

    /// The settings file in `root`.
    fn settings_file(root: &tempfile::TempDir) -> PathBuf {
        root.path().join(SETTINGS_FILE)
    }

    /// Writes the `settings.json` an older Musicat kept in `root`.
    fn legacy_file(root: &tempfile::TempDir, text: &str) {
        fs::write(root.path().join(legacy::LEGACY_FILE), text).unwrap();
    }

    /// Writes what a save of `values` writes over an empty file.
    fn save(path: &Path, values: &Values) {
        fs::write(path, file::write(values, "").unwrap()).unwrap();
    }

    #[test]
    fn taskbar_progress_defaults_on_and_loads_off_from_settings_json_after_a_restart() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert!(values.taskbar_progress);

        let root = tempfile::tempdir().unwrap();
        legacy_file(&root, r#"{"taskbar_progress": false}"#);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.taskbar_progress());
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.taskbar_progress());
    }

    #[test]
    fn a_fresh_launch_writes_a_settings_file_with_only_its_header() {
        let root = tempfile::tempdir().unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(settings.writable());
        let text = fs::read_to_string(settings_file(&root)).unwrap();
        assert_eq!(text, file::HEADER);
        assert_eq!(lock(&settings.disk).bytes.as_deref(), Some(text.as_bytes()));
    }

    #[test]
    fn a_settings_json_that_does_not_parse_stays_and_keeps_settings_from_saving() {
        let root = tempfile::tempdir().unwrap();
        legacy_file(&root, "{\"gapless\": false,");
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(settings.unmoved);
        assert!(!settings.writable());
        assert!(settings.gapless());
        assert!(!settings_file(&root).exists());
        assert!(root.path().join(legacy::LEGACY_FILE).exists());

        legacy_file(&root, "{\"gapless\": false}");
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.unmoved);
        assert!(settings.writable());
        assert!(!settings.gapless());
    }

    #[test]
    fn deleting_settings_toml_after_a_failed_move_keeps_settings_from_saving() {
        let root = tempfile::tempdir().unwrap();
        legacy_file(&root, "{\"gapless\": false,");
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut settings = AppSettings::load_from(settings_file(&root), store);
        assert!(settings.unmoved);
        // the watcher read a settings.toml written by hand that does not read, then saw it go
        settings.broken = Some(1);
        let disk = settings.disk.clone();
        settings.settings_deleted(&mut lock(&disk));
        assert!(!settings.writable());
        assert!(settings.broken.is_none());
        assert!(settings.unmoved);
    }

    #[test]
    fn deleting_a_settings_file_that_could_not_be_read_lets_settings_save_again() {
        let root = tempfile::tempdir().unwrap();
        // a folder where the settings file should be cannot be read
        fs::create_dir(settings_file(&root)).unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.writable());
        assert!(!settings.unmoved);
        fs::remove_dir(settings_file(&root)).unwrap();
        let disk = settings.disk.clone();
        settings.settings_deleted(&mut lock(&disk));
        assert!(settings.writable());
    }

    #[test]
    fn a_settings_json_left_unmoved_keeps_its_values_and_settings_from_saving() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("store-settings.json");
        fs::write(&target, r#"{"gapless": false}"#).unwrap();
        let old = root.path().join(legacy::LEGACY_FILE);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &old);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &old);
        if let Err(error) = linked {
            eprintln!("skipped, cannot create a link: {error}");
            return;
        }
        // every backup name taken leaves the link nowhere to be kept, so it is not moved over
        fs::write(root.path().join("settings.json.old"), "earlier").unwrap();
        for number in 1..100 {
            fs::write(root.path().join(format!("settings.json.old.{number}")), "").unwrap();
        }
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.gapless());
        assert!(settings.unmoved);
        assert!(!settings.writable());
        assert!(!settings_file(&root).exists());
        assert!(fs::symlink_metadata(&old).is_ok());
    }

    #[test]
    fn a_new_settings_file_never_replaces_one_that_appeared() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        fs::write(&path, "[playback]\ngapless = false\n").unwrap();
        assert!(create_settings(&path).is_none());
        let error = save_settings(&path, file::HEADER.as_bytes(), None).unwrap_err();
        assert!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists),
            "{error:#}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[playback]\ngapless = false\n"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_save_rechecks_disk_after_the_nix_writer_releases_the_profile() {
        let root = tempfile::tempdir().unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let path = settings_file(&root);
        let mut settings = AppSettings::load_from(path.clone(), store);
        let folder = fs::File::open(root.path()).unwrap();
        folder.try_lock().unwrap();
        assert!(matches!(
            settings.stage_settings().unwrap().run(),
            Written::Retry(_)
        ));
        let changed = "[playback]\ngapless = false\n";
        fs::write(&path, changed).unwrap();
        drop(folder);
        assert!(matches!(
            settings.stage_settings().unwrap().run(),
            Written::Changed { .. }
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), changed);
    }

    #[test]
    fn the_settings_check_reads_the_whole_file_as_a_launch_does() {
        let valid = "[playback]\ngapless = true\n\n[search]\nsoundcloud = false\n";
        assert_eq!(check_settings(valid.as_bytes()), Ok(()));
        let wrong_type = "[playback]\ngapless = \"yes\"\n\n[search]\nsoundcloud = false\n";
        assert_eq!(check_settings(wrong_type.as_bytes()), Err(2));
        assert!(check_settings(b"[playback\n").is_err());
        assert!(check_settings(b"\xff").is_err());
    }

    #[test]
    fn a_save_never_replaces_a_settings_file_made_after_the_launch() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let disk = Arc::new(Mutex::new(Disk {
            bytes: None,
            written: 0,
            reloads: 0,
        }));
        fs::write(&path, "[playback]\ngapless = false\n").unwrap();
        let write = SettingsWrite {
            path: path.clone(),
            values: Values::default().settled(),
            sequence: 1,
            reloads: 0,
            disk,
        };
        assert!(matches!(write.run(), Written::Changed { .. }));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[playback]\ngapless = false\n"
        );
    }

    #[test]
    fn a_new_settings_file_never_replaces_a_dangling_link() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let target = root.path().join("elsewhere.toml");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &path);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &path);
        if let Err(error) = linked {
            eprintln!("skipped, cannot create a link: {error}");
            return;
        }
        assert!(create_settings(&path).is_none());
        assert!(save_settings(&path, file::HEADER.as_bytes(), None).is_err());
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!target.exists());
    }

    /// Links `link` to `target`, or `false` where this account may not make links.
    fn file_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(target, link);
        match linked {
            Ok(()) => true,
            Err(error) => {
                eprintln!("skipped, cannot create a link: {error}");
                false
            }
        }
    }

    /// Saves over `previous` where links lead the backup and the settings file to one file, and
    /// checks that the save is refused with every file as it was.
    fn refused_over_one_file(root: &tempfile::TempDir, files: &[(&Path, &str)]) {
        let path = settings_file(root);
        let previous = "[playback]\ngapless = false\n";
        let error = save_settings(
            &path,
            b"[playback]\nnormalisation = true\n",
            Some(previous.as_bytes()),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("same file"), "{error:#}");
        for (file, text) in files {
            assert_eq!(
                fs::read_to_string(file).unwrap(),
                *text,
                "{}",
                file.display()
            );
        }
    }

    #[test]
    fn a_backup_linked_to_the_settings_file_refuses_the_save() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let previous = "[playback]\ngapless = false\n";
        fs::write(&path, previous).unwrap();
        if !file_link(&path, &root.path().join(BACKUP_FILE)) {
            return;
        }
        refused_over_one_file(&root, &[(&path, previous)]);
    }

    #[test]
    fn a_settings_file_linked_to_the_backup_refuses_the_save() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join(BACKUP_FILE);
        let previous = "[playback]\ngapless = false\n";
        fs::write(&backup, previous).unwrap();
        if !file_link(&backup, &settings_file(&root)) {
            return;
        }
        refused_over_one_file(&root, &[(&backup, previous)]);
    }

    #[test]
    fn links_leading_both_files_to_one_target_refuse_the_save() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("managed.toml");
        let middle = root.path().join("middle.toml");
        let previous = "[playback]\ngapless = false\n";
        fs::write(&target, previous).unwrap();
        if !file_link(&target, &settings_file(&root))
            || !file_link(&target, &middle)
            || !file_link(&middle, &root.path().join(BACKUP_FILE))
        {
            return;
        }
        refused_over_one_file(&root, &[(&target, previous)]);
    }

    #[test]
    fn a_backup_linked_elsewhere_still_takes_the_previous_file() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let elsewhere = root.path().join("elsewhere.toml");
        let previous = "[playback]\ngapless = false\n";
        fs::write(&path, previous).unwrap();
        fs::write(&elsewhere, "").unwrap();
        let backup = root.path().join(BACKUP_FILE);
        if !file_link(&elsewhere, &backup) {
            return;
        }
        let bytes = b"[playback]\nnormalisation = true\n";
        save_settings(&path, bytes, Some(previous.as_bytes())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), previous);
        assert!(
            fs::symlink_metadata(&backup)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn one_entry_spelt_two_ways_is_the_same_entry() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        let path = settings_file(&root);
        let spelt = root.path().join("sub").join("..").join(SETTINGS_FILE);
        assert!(same_entry(&path, &spelt));
        assert!(!same_entry(&path, &root.path().join(BACKUP_FILE)));
        // a hard link is a name of its own, which a save replaces without touching the other
        fs::write(&path, "").unwrap();
        fs::hard_link(&path, root.path().join(BACKUP_FILE)).unwrap();
        assert!(!same_entry(&path, &root.path().join(BACKUP_FILE)));
    }

    #[test]
    fn settings_toml_wins_over_a_settings_json_left_beside_it() {
        let root = tempfile::tempdir().unwrap();
        fs::write(settings_file(&root), "[playback]\ngapless = false\n").unwrap();
        legacy_file(&root, r#"{"gapless": true, "normalisation": true}"#);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.gapless());
        assert!(!settings.normalisation());
        assert!(root.path().join(legacy::LEGACY_FILE).exists());
    }

    #[test]
    fn a_save_keeps_the_previous_file_as_a_backup_and_the_users_comments() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let previous = "# mine\n[playback]\ngapless = false # off on purpose\n";
        fs::write(&path, previous).unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut settings = AppSettings::load_from(path.clone(), store);
        settings.values.normalisation = true;
        let bytes = file::write(&settings.values, previous).unwrap();
        save_settings(&path, bytes.as_bytes(), Some(previous.as_bytes())).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine\n"), "{text}");
        assert!(
            text.contains("gapless = false # off on purpose\nnormalisation = true"),
            "{text}"
        );
        let backup = fs::read_to_string(root.path().join(BACKUP_FILE)).unwrap();
        assert_eq!(backup, previous);
    }

    #[test]
    fn a_change_made_by_another_program_is_told_apart_from_a_rewrite() {
        let ours = file::write(&Values::default(), "").unwrap();
        let gapless = Values {
            gapless: false,
            ..Values::default()
        };
        let theirs = file::write(&gapless, "").unwrap();
        assert!(overrides(theirs.as_bytes(), ours.as_bytes()));
        let commented = format!("{ours}\n# only a comment\n");
        assert!(!overrides(commented.as_bytes(), ours.as_bytes()));
        assert!(!overrides(b"[playback\n", ours.as_bytes()));
    }

    #[test]
    fn include_music_videos_defaults_off_and_persists_across_restarts() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert!(!values.include_music_videos);

        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let default_settings = AppSettings::load_from(path.clone(), store);
        assert!(!default_settings.include_music_videos());

        let mut updated = default_settings.values;
        updated.include_music_videos = true;
        save(&path, &updated);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let reloaded = AppSettings::load_from(path, store);
        assert!(reloaded.include_music_videos());
    }

    #[test]
    fn soundcloud_search_defaults_on_for_older_settings_and_keeps_an_explicit_off() {
        let original: Values = serde_json::from_str("{}").unwrap();
        assert!(original.include_soundcloud);
        let updated = Values {
            include_soundcloud: false,
            ..original
        };
        let saved = serde_json::to_vec(&updated).unwrap();
        let reloaded: Values = serde_json::from_slice(&saved).unwrap();
        assert!(!reloaded.include_soundcloud);
    }

    #[test]
    fn unreadable_settings_do_not_enable_soundcloud_search() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let store = || StateStore::new(Database::at(root.path().join("state.sqlite")));
        assert!(AppSettings::load_from(path.clone(), store()).include_soundcloud());
        fs::write(&path, b"[malformed").unwrap();
        assert!(!AppSettings::load_from(path.clone(), store()).include_soundcloud());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(!AppSettings::load_from(path, store()).include_soundcloud());
    }

    #[test]
    fn a_fixed_table_written_as_something_else_keeps_its_file_and_soundcloud_off() {
        for text in ["search = false\n", "[[search]]\nsoundcloud = false\n"] {
            let root = tempfile::tempdir().unwrap();
            let path = settings_file(&root);
            fs::write(&path, text).unwrap();
            let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
            let mut settings = AppSettings::load_from(path.clone(), store);
            assert!(!settings.writable(), "{text}");
            assert!(settings.broken.is_some(), "{text}");
            assert!(!settings.include_soundcloud(), "{text}");
            assert!(settings.stage_settings().is_none(), "{text}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn a_save_keeps_comments_and_settings_this_build_has_no_field_for() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let previous = "\
# mine
[window]
background_image = \"picture.png\" # the beach
background_image_transparency = 0.4
traffic_lights = true
server_side_decorations = true
";
        fs::write(&path, previous).unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut settings = AppSettings::load_from(path.clone(), store);
        assert!(settings.writable());
        settings.values.gapless = false;
        let write = settings.stage_settings().expect("writable");
        assert!(matches!(write.run(), Written::Done));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine\n"), "{text}");
        assert!(
            text.contains("background_image = \"picture.png\" # the beach"),
            "{text}"
        );
        assert!(
            text.contains("background_image_transparency = 0.4"),
            "{text}"
        );
        assert!(text.contains("traffic_lights = true"), "{text}");
        assert!(text.contains("server_side_decorations = true"), "{text}");
        assert!(text.contains("[playback]\ngapless = false"), "{text}");
        assert_eq!(lock(&settings.disk).bytes.as_deref(), Some(text.as_bytes()));
    }

    #[test]
    fn an_old_startup_override_does_not_replace_the_last_used_provider() {
        let root = tempfile::tempdir().unwrap();
        legacy_file(&root, r#"{"provider":"old-startup-override"}"#);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut settings = AppSettings::load_from(settings_file(&root), store);
        settings.state.provider = "last-used".to_owned();
        assert_eq!(settings.provider(), "last-used");
        let saved = fs::read_to_string(settings_file(&root)).unwrap();
        assert!(!saved.contains("old-startup-override"), "{saved}");
    }

    #[test]
    fn page_width_defaults_to_centered_when_no_setting_is_stored() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert_eq!(
            PageWidth::from_id(&values.appearance.page_width),
            PageWidth::Centered
        );

        let root = tempfile::tempdir().unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert_eq!(settings.page_width(), PageWidth::Centered);
    }

    #[test]
    fn page_width_wide_loads_from_settings_json_and_unknown_ids_read_as_centered() {
        assert_eq!(PageWidth::from_id("wide"), PageWidth::Wide);
        assert_eq!(PageWidth::from_id("bogus"), PageWidth::Centered);

        let root = tempfile::tempdir().unwrap();
        legacy_file(&root, r#"{"appearance": {"page_width": "wide"}}"#);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert_eq!(settings.page_width(), PageWidth::Wide);
    }

    #[test]
    fn page_width_survives_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        fs::write(&path, "[appearance]\npage_width = \"wide\"\n").unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let before = AppSettings::load_from(path.clone(), store);
        assert_eq!(before.page_width(), PageWidth::Wide);

        // Write what a save would write, then load again as a fresh launch does.
        save(&path, &before.values);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let after = AppSettings::load_from(path, store);
        assert_eq!(after.page_width(), PageWidth::Wide);
    }

    /// Settings loaded from an empty folder, as on a first launch, in whichever file they keep.
    fn first_launch(root: &tempfile::TempDir) -> AppSettings {
        let path = root.path().join(settings_path().file_name().unwrap());
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        AppSettings::load_from(path, store)
    }

    #[test]
    fn a_pick_in_progress_expires_when_settings_reload_or_the_image_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = first_launch(&root);
        let started = settings.background_selection();
        settings.values.appearance.background_image = Some(PathBuf::from("new.png"));
        assert_ne!(started, settings.background_selection());
        let next = settings.background_selection();
        settings.values.appearance.background_image = None;
        assert_ne!(next, settings.background_selection());
        let disk = settings.disk.clone();
        settings.took_up_change(&mut lock(&disk));
        assert_ne!(started, settings.background_selection());
    }

    #[cfg(any(unix, windows))]
    #[gpui::test]
    fn an_unrepresentable_background_path_does_not_block_later_saves(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;

        #[cfg(unix)]
        let invalid = {
            use std::os::unix::ffi::OsStrExt as _;
            PathBuf::from(std::ffi::OsStr::from_bytes(b"sky\xff.png"))
        };
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt as _;
            PathBuf::from(std::ffi::OsString::from_wide(&[0xd800]))
        };
        assert!(invalid.to_str().is_none());
        let root = tempfile::tempdir().unwrap();
        let settings = cx.new(|_| first_launch(&root));
        let gapless = settings.update(cx, |settings, cx| {
            settings.set_background_image(Some(PathBuf::from("prior.png")), cx);
            settings.set_background_image(Some(invalid), cx);
            assert_eq!(settings.background_image(), Some(Path::new("prior.png")));
            let next = !settings.gapless();
            settings.set_gapless(next, cx);
            assert!(matches!(settings.save_now(cx), SettingsSave::Complete));
            next
        });
        let restored = first_launch(&root);
        assert_eq!(restored.background_image(), Some(Path::new("prior.png")));
        assert_eq!(restored.gapless(), gapless);
    }

    #[gpui::test]
    fn returning_to_the_same_background_requires_a_fresh_decode(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;

        let root = tempfile::tempdir().unwrap();
        let settings = cx.new(|_| first_launch(&root));
        settings.update(cx, |settings, cx| {
            let a = PathBuf::from("a.png");
            settings.set_background_image(Some(a.clone()), cx);
            let first = settings.background_revision();
            settings.set_background_image(Some(PathBuf::from("b.png")), cx);
            settings.set_background_image(Some(a.clone()), cx);
            assert_ne!(first, settings.background_revision());
            let second = settings.background_revision();
            settings.set_background_image(Some(a), cx);
            assert_ne!(second, settings.background_revision());
        });
    }

    #[gpui::test]
    fn a_background_image_keeps_its_own_transparency_apart_from_the_desktops(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;

        let root = tempfile::tempdir().unwrap();
        let settings = cx.new(|_| first_launch(&root));
        settings.update(cx, |settings, cx| {
            settings.set_transparency(0.15, cx);
            settings.set_background_image(Some(PathBuf::from("picture.png")), cx);
            assert_eq!(settings.background_image(), Some(Path::new("picture.png")));
            assert_eq!(settings.transparency(), ui::WALLPAPER_TRANSPARENCY);
            settings.set_transparency(0.4, cx);
            assert!(matches!(settings.save_now(cx), SettingsSave::Complete));
        });

        // A fresh launch reads back what the save wrote.
        let backed = first_launch(&root);
        assert_eq!(backed.background_image(), Some(Path::new("picture.png")));
        assert!(backed.transparent());
        assert_eq!(backed.transparency(), 0.4);

        settings.update(cx, |settings, cx| {
            settings.set_background_image(None, cx);
            assert!(matches!(settings.save_now(cx), SettingsSave::Complete));
        });
        let plain = first_launch(&root);
        assert_eq!(plain.background_image(), None);
        assert!(!plain.transparent());
        assert_eq!(plain.transparency(), 0.15);
    }

    #[test]
    fn a_fully_opaque_background_image_leaves_the_window_fills_whole() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = first_launch(&root);
        let appearance = &mut settings.values.appearance;
        appearance.transparent = true;
        appearance.background_image = Some(PathBuf::from("picture.gif"));
        appearance.background_image_transparency = 0.2;
        assert_eq!(settings.background_image(), Some(Path::new("picture.gif")));
        assert!(settings.transparent());

        settings.values.appearance.background_image_transparency = 0.;
        assert!(!settings.transparent());
    }

    #[test]
    fn settings_without_a_background_image_do_not_save_one() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert_eq!(values.appearance.background_image, None);
        assert_eq!(
            values.appearance.background_image_transparency,
            ui::WALLPAPER_TRANSPARENCY
        );
        let saved = serde_json::to_value(&values).unwrap();
        assert!(saved["appearance"].get("background_image").is_none());
    }

    #[test]
    fn lyrics_priority_defaults_and_round_trips_independently_of_enablement() {
        let mut values: Values = serde_json::from_str("{}").unwrap();
        assert_eq!(
            values.lyrics_provider_priority,
            [
                LOCAL,
                "Musicat",
                "YouTube Music",
                "Apple Music",
                "LrcLib",
                "Kugou",
                "NetEase"
            ]
            .map(str::to_owned)
        );
        assert_eq!(
            lyrics_priority(&values.lyrics_provider_priority),
            lyrics_priority(&[])
        );
        values.lyrics_provider_priority = vec!["LrcLib".into(), "Spotify".into()];
        values.lyrics_providers = vec!["Spotify".into()];
        let loaded: Values =
            serde_json::from_str(&serde_json::to_string(&values).unwrap()).unwrap();
        assert_eq!(
            loaded.lyrics_provider_priority,
            values.lyrics_provider_priority
        );
        assert_eq!(loaded.lyrics_providers, values.lyrics_providers);
    }

    #[test]
    fn saving_settings_preserves_lyrics_source_opt_outs() {
        let root = tempfile::tempdir().unwrap();
        legacy_file(
            &root,
            r#"{"lyrics_providers":["YouTube Music","Kugou"],"lyrics_provider_priority":["Kugou","YouTube Music"],"musicat_lyrics_offered":true}"#,
        );
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let settings = AppSettings::load_from(settings_file(&root), store);
        assert!(!settings.lyrics_provider_enabled("LrcLib"));
        assert!(!settings.lyrics_provider_enabled("Musicat"));
        assert_eq!(
            settings.enabled_lyrics_provider_priority(),
            ["Kugou", "YouTube Music"]
        );
        let saved = file::read(&fs::read_to_string(settings_file(&root)).unwrap()).unwrap();
        assert_eq!(saved.lyrics_providers, settings.values.lyrics_providers);
        assert_eq!(
            saved.lyrics_provider_priority,
            settings.values.lyrics_provider_priority
        );
    }

    #[test]
    fn lyrics_priority_ignores_unknown_and_duplicate_sources_and_appends_missing_ones() {
        let order = lyrics_priority(&["LrcLib".into(), "unknown".into(), "LrcLib".into()]);
        assert_eq!(order[0], "LrcLib");
        assert_eq!(order.len(), LYRICS_SOURCES.len());
        assert!(!order.iter().any(|name| name == "unknown"));
        assert_eq!(order.iter().filter(|name| *name == "LrcLib").count(), 1);
    }

    fn resume(provider: &str, playing: &str, position: f32) -> Resume {
        Resume {
            provider: provider.to_owned(),
            position,
            current: Some(Stub {
                id: playing.into(),
                ..Stub::default()
            }),
            ..Resume::default()
        }
    }

    #[test]
    fn the_pinned_section_starts_closed_in_the_dragged_order() {
        let state = StateValues::default();
        assert!(!state.sidebar_pinned_open);
        assert!(!state.sidebar_full_library);
        assert!(!state.sidebar_pin_reversed);
        assert!(PinSort::from_id(&state.sidebar_pin_sort).is_none());
        assert!(PinSort::from_id("nonsense").is_none());
    }

    #[test]
    fn lyrics_start_karaoke_and_romanize_only_cjk() {
        let values: Values = serde_json::from_str("{}").expect("empty settings use defaults");

        assert!(values.karaoke_lyrics);
        assert!(values.romanized_lyrics);
        let romanized = [
            WritingSystem::Japanese,
            WritingSystem::Chinese,
            WritingSystem::Korean,
        ];
        for system in WritingSystem::ALL {
            assert_eq!(
                values.romanization_scripts.contains(system),
                romanized.contains(&system)
            );
        }
    }

    #[test]
    fn one_saved_romanization_choice_keeps_the_other_defaults() {
        let values: Values = serde_json::from_str(
            r#"{
                "romanization_scripts": { "japanese": false }
            }"#,
        )
        .expect("partial script preferences use defaults");

        assert!(
            !values
                .romanization_scripts
                .contains(WritingSystem::Japanese)
        );
        assert!(values.romanization_scripts.contains(WritingSystem::Chinese));
        assert!(!values.romanization_scripts.contains(WritingSystem::Other));
    }

    fn of(account: &str, playing: &str) -> Resume {
        Resume {
            account: Some(account.to_owned()),
            ..resume("musicat", playing, 0.)
        }
    }

    #[test]
    fn each_account_gets_back_its_own_queue() {
        let mut shelved = Vec::new();
        shelve(&mut shelved, of("first", "abc"));
        shelve(&mut shelved, of("second", "def"));

        let first = unshelve(&mut shelved, "musicat", "first").expect("first kept its queue");
        assert_eq!(first.current.map(|stub| stub.id), Some("abc".into()));
        assert!(unshelve(&mut shelved, "musicat", "first").is_none());
        assert!(unshelve(&mut shelved, "spotify", "second").is_none());
        assert_eq!(shelved.len(), 1);
    }

    #[test]
    fn an_account_keeps_only_its_latest_queue_and_old_ones_go() {
        let mut shelved = Vec::new();
        shelve(&mut shelved, of("first", "abc"));
        shelve(&mut shelved, of("first", "def"));
        assert_eq!(shelved.len(), 1);
        for account in ["a", "b", "c", "d", "e"] {
            shelve(&mut shelved, of(account, "abc"));
        }
        assert_eq!(shelved.len(), SHELVED);
        assert!(unshelve(&mut shelved, "musicat", "first").is_none());
    }

    #[test]
    fn a_queue_with_no_account_goes_only_to_the_kept_sign_in() {
        let legacy = resume("musicat", "abc", 0.);
        assert_eq!(claim(&legacy, Some("first"), true), Claim::Mine);
        assert_eq!(claim(&legacy, Some("first"), false), Claim::Unowned);
        assert_eq!(
            claim(&of("first", "abc"), Some("first"), false),
            Claim::Mine
        );
        assert_eq!(
            claim(&of("first", "abc"), Some("second"), true),
            Claim::Another
        );
        assert_eq!(claim(&of("first", "abc"), None, true), Claim::Another);
    }

    #[test]
    fn a_queue_with_no_account_is_not_kept() {
        let mut shelved = Vec::new();
        shelve(&mut shelved, resume("musicat", "abc", 0.));
        assert!(shelved.is_empty());
    }

    #[test]
    fn another_account_never_inherits_a_position() {
        let previous = Resume {
            position: 42.,
            ..of("first", "abc")
        };
        let mut next = of("second", "abc");

        carry(Some(&previous), &mut next);

        assert_eq!(next.position, 0.);
    }

    #[test]
    fn the_saved_position_follows_the_same_track() {
        let previous = resume("spotify", "abc", 42.);
        let mut next = resume("spotify", "abc", 0.);

        carry(Some(&previous), &mut next);

        assert_eq!(next.position, 42.);
    }

    #[test]
    fn a_new_track_starts_from_the_beginning() {
        let previous = resume("spotify", "abc", 42.);
        let mut next = resume("spotify", "def", 0.);

        carry(Some(&previous), &mut next);

        assert_eq!(next.position, 0.);
    }

    #[test]
    fn another_provider_never_inherits_a_position() {
        let previous = resume("spotify", "abc", 42.);
        let mut next = resume("youtube", "abc", 0.);

        carry(Some(&previous), &mut next);

        assert_eq!(next.position, 0.);
    }

    #[test]
    fn a_first_record_starts_from_the_beginning() {
        let mut next = resume("spotify", "abc", 42.);

        carry(None, &mut next);

        assert_eq!(next.position, 0.);
    }

    #[test]
    fn deleted_local_files_are_removed_only_from_the_matching_accounts_resume() {
        let gone = TrackId::Local("/music/gone.mp3".into());
        let remote = TrackId::Provider("remote".into());
        let stub = |id| Stub {
            id,
            ..Stub::default()
        };
        let queue = |provider: &str, account: Option<&str>| Resume {
            provider: provider.to_owned(),
            account: account.map(str::to_owned),
            position: 42.,
            current: Some(stub(gone.clone())),
            ..Resume::default()
        };
        let mut owner = queue("musicat", Some("first"));
        owner.past.push(stub(gone.clone()));
        owner.upcoming.push(stub(remote.clone()));
        let other = queue("spotify", Some("first"));
        let mut shelved = vec![owner, other.clone()];
        let mut active = Some(queue("musicat", Some("second")));
        let ids = [gone.clone(), remote.clone()];
        let prune = |active: &mut Option<Resume>, shelved: &mut Vec<Resume>| {
            remove_deleted_from_resumes(active, shelved, "musicat", "first", &ids, false)
        };
        assert!(prune(&mut active, &mut shelved));
        assert!(!prune(&mut active, &mut shelved));
        assert_eq!(active, Some(queue("musicat", Some("second"))));
        let restored = unshelve(&mut shelved, "musicat", "first").unwrap();
        assert_eq!(shelved, [other]);
        assert_eq!(restored.position, 0.);
        assert_eq!(
            restored.current.as_ref().map(|stub| &stub.id),
            Some(&remote)
        );
        assert!(restored.upcoming.is_empty());
        assert_eq!(restored.ids().collect::<Vec<_>>(), [&remote]);

        active = Some(queue("musicat", None));
        assert!(!prune(&mut active, &mut shelved));
        active = Some(queue("musicat", Some("first")));
        assert!(prune(&mut active, &mut shelved));
        assert!(active.is_none());
    }

    #[test]
    fn pruning_saved_current_promotes_first_surviving_upcoming_and_preserves_order() {
        let gone_current = TrackId::Local("/music/gone-current.mp3".into());
        let gone_next = TrackId::Local("/music/gone-next.mp3".into());
        let past = TrackId::Provider("past".into());
        let first_upcoming = TrackId::Provider("first-upcoming".into());
        let second_upcoming = TrackId::Provider("second-upcoming".into());
        let stub = |id: &TrackId, occurrence: Option<usize>| Stub {
            id: id.clone(),
            occurrence,
            ..Stub::default()
        };

        let mut active = Some(Resume {
            provider: "musicat".to_owned(),
            account: Some("first".to_owned()),
            position: 42.,
            past: vec![stub(&past, Some(0)), stub(&gone_current, None)],
            current: Some(stub(&gone_current, None)),
            upcoming: vec![
                stub(&gone_next, None),
                stub(&first_upcoming, Some(1)),
                stub(&second_upcoming, Some(2)),
            ],
            manual: 2,
            ..Resume::default()
        });
        let prune = |resume: &mut Option<Resume>, deleted: &[TrackId]| {
            assert!(remove_deleted_from_resumes(
                resume,
                &mut Vec::new(),
                "musicat",
                "first",
                deleted,
                false,
            ));
        };
        let mut idle = active.clone();
        idle.as_mut().unwrap().current = None;
        prune(&mut idle, std::slice::from_ref(&gone_next));
        let idle = idle.unwrap();
        assert!(idle.current.is_none());
        assert!(idle.upcoming[0].manual);
        assert!(!idle.upcoming[1].manual);

        let mut surviving = active.clone();
        prune(&mut surviving, std::slice::from_ref(&gone_next));
        assert_eq!(surviving.unwrap().position, 42.);

        prune(&mut active, &[gone_current, gone_next]);
        let restored = active.unwrap();
        assert_eq!(restored.position, 0.);
        assert_eq!(restored.manual, 0);
        let current = restored.current.as_ref().unwrap();
        assert_eq!(
            (current.kind, current.manual, current.occurrence),
            (QueueKind::Queued, true, Some(1))
        );
        for shuffle in [false, true] {
            let mut order = logic::queue::Order::<crate::Origin>::new(shuffle);
            order.revive(restored.clone());
            order.set_shuffle(false);
            assert_eq!(
                order.current().and_then(|track| track.id.as_ref()),
                Some(&first_upcoming)
            );
            assert_eq!(
                order
                    .past()
                    .filter_map(|track| track.id.as_ref())
                    .collect::<Vec<_>>(),
                [&past]
            );
            assert_eq!(
                order
                    .upcoming()
                    .filter_map(|track| track.id.as_ref())
                    .collect::<Vec<_>>(),
                [&second_upcoming]
            );
        }
    }

    #[test]
    fn pruning_saved_current_promotes_a_track_saved_by_id_alone() {
        let gone = TrackId::Local("/music/gone.mp3".into());
        let survivor = TrackId::Provider("survivor".into());
        let mut active = Some(Resume {
            provider: "musicat".to_owned(),
            account: Some("first".to_owned()),
            current: Some(Stub {
                id: gone.clone(),
                ..Stub::default()
            }),
            upcoming: vec![Stub {
                id: gone.clone(),
                ..Stub::default()
            }],
            later: vec![logic::queue::Mark {
                id: survivor.clone(),
                occurrence: Some(2),
                ..logic::queue::Mark::default()
            }],
            ..Resume::default()
        });
        assert!(remove_deleted_from_resumes(
            &mut active,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            false,
        ));
        let resume = active.unwrap();
        let current = resume.current.unwrap();
        assert_eq!(current.id, survivor);
        assert!(current.bare);
        assert_eq!(current.occurrence, Some(2));
        assert!(resume.later.is_empty());
    }

    #[test]
    fn pruning_saved_current_skips_filtered_automatic_videos() {
        let gone = TrackId::Local("/music/gone.mp3".into());
        let seed_id = TrackId::Provider("seed-video".into());
        let auto_video = TrackId::Provider("auto-video".into());
        let suggested_video = TrackId::Provider("suggested-video".into());
        let manual_video = TrackId::Provider("manual-video".into());
        let next_song = TrackId::Provider("next-song".into());
        let radio = crate::Origin::radio(&seed_id);
        let stub = |id: &TrackId, content_kind, kind, manual, from| Stub {
            id: id.clone(),
            content_kind,
            kind,
            manual,
            from,
            ..Stub::default()
        };
        let make = |upcoming: Vec<Stub>| {
            Some(Resume {
                provider: "musicat".to_owned(),
                account: Some("first".to_owned()),
                origins: vec![radio.clone()],
                current: Some(stub(
                    &gone,
                    music::ContentKind::Unspecified,
                    QueueKind::Context,
                    false,
                    None,
                )),
                upcoming,
                ..Resume::default()
            })
        };

        // Filtered automatic radio and suggested videos are skipped in favor of the next song.
        let mut active = make(vec![
            stub(
                &auto_video,
                music::ContentKind::Video,
                QueueKind::Context,
                false,
                Some(0),
            ),
            stub(
                &suggested_video,
                music::ContentKind::Video,
                QueueKind::Suggested,
                false,
                Some(0),
            ),
            stub(
                &next_song,
                music::ContentKind::Song,
                QueueKind::Context,
                false,
                Some(0),
            ),
        ]);
        assert!(remove_deleted_from_resumes(
            &mut active,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            false,
        ));
        assert_eq!(
            active.unwrap().current.as_ref().map(|row| &row.id),
            Some(&next_song)
        );

        // When only filtered automatic videos remain, none is promoted into current.
        let mut videos_only = make(vec![stub(
            &auto_video,
            music::ContentKind::Video,
            QueueKind::Context,
            false,
            Some(0),
        )]);
        assert!(remove_deleted_from_resumes(
            &mut videos_only,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            false,
        ));
        assert!(videos_only.unwrap().current.is_none());

        // Manual videos and explicit track radio seeds stay exempt and can be promoted.
        let mut manual_exempt = make(vec![
            stub(
                &auto_video,
                music::ContentKind::Video,
                QueueKind::Context,
                false,
                Some(0),
            ),
            stub(
                &manual_video,
                music::ContentKind::Video,
                QueueKind::Context,
                true,
                Some(0),
            ),
        ]);
        assert!(remove_deleted_from_resumes(
            &mut manual_exempt,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            false,
        ));
        assert_eq!(
            manual_exempt.unwrap().current.as_ref().map(|row| &row.id),
            Some(&manual_video)
        );

        let mut seed_exempt = make(vec![
            stub(
                &auto_video,
                music::ContentKind::Video,
                QueueKind::Context,
                false,
                Some(0),
            ),
            stub(
                &seed_id,
                music::ContentKind::Video,
                QueueKind::Context,
                false,
                Some(0),
            ),
        ]);
        assert!(remove_deleted_from_resumes(
            &mut seed_exempt,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            false,
        ));
        assert_eq!(
            seed_exempt.unwrap().current.as_ref().map(|row| &row.id),
            Some(&seed_id)
        );

        // With music videos enabled, the automatic video is promoted normally.
        let mut allowed = make(vec![stub(
            &auto_video,
            music::ContentKind::Video,
            QueueKind::Context,
            false,
            Some(0),
        )]);
        assert!(remove_deleted_from_resumes(
            &mut allowed,
            &mut Vec::new(),
            "musicat",
            "first",
            std::slice::from_ref(&gone),
            true,
        ));
        assert_eq!(
            allowed.unwrap().current.as_ref().map(|row| &row.id),
            Some(&auto_video)
        );
    }

    fn spotify_scopes() -> [PinScope; 2] {
        [PinScope::provider("spotify"), PinScope::provider("local")]
    }

    fn pin(id: &str) -> Pin {
        Pin::new(PinKind::Album, id, id)
    }

    fn held(slug: &str, id: &str) -> Held {
        Held {
            slug: slug.to_owned(),
            account: None,
            pin: pin(id),
        }
    }

    #[test]
    fn runtime_state_round_trips_through_sqlite() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.sqlite");
        let store = StateStore::new(Database::at(path));
        let state = StateValues {
            volume: 0.2,
            provider: "youtube".to_owned(),
            sidebar_right_open: true,
            pinned: vec![held("spotify", "album")],
            ..StateValues::default()
        };

        store.save(&state).expect("state saves");
        let loaded = store.load().expect("state loads").expect("state exists");

        assert_eq!(loaded.volume, 0.2);
        assert_eq!(loaded.provider, "youtube");
        assert!(loaded.sidebar_right_open);
        assert_eq!(loaded.pinned.len(), 1);
    }

    #[test]
    fn comments_round_trip_without_breaking_the_previous_runtime_reader() {
        #[derive(Deserialize, PartialEq, Debug)]
        #[serde(rename_all = "lowercase")]
        enum PreviousTab {
            Queue,
            Lyrics,
            Members,
        }

        #[derive(Deserialize)]
        struct PreviousState {
            sidebar_right_tab: PreviousTab,
            sync_device_id: String,
            volume: f32,
        }

        let mut state = StateValues {
            sync_device_id: Some("test-device".to_owned()),
            volume: 0.2,
            ..StateValues::default()
        };
        state.set_sidebar_tab(SideTab::Comments);
        let bytes = serde_json::to_vec(&state).unwrap();
        let old: PreviousState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.sidebar_right_tab, PreviousTab::Queue);
        assert_eq!(old.sync_device_id, "test-device");
        assert_eq!(old.volume, 0.2);

        let mut restored: StateValues = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored.sidebar_tab(), SideTab::Comments);
        restored.set_sidebar_tab(SideTab::Queue);
        let saved = serde_json::to_value(&restored).unwrap();
        assert!(saved.get("sidebar_right_comments").is_none());
        assert_eq!(
            serde_json::from_value::<StateValues>(saved)
                .unwrap()
                .sidebar_tab(),
            SideTab::Queue
        );
    }

    #[test]
    fn smart_shuffle_is_saved_so_an_older_build_reads_plain_shuffle() {
        #[derive(Deserialize)]
        struct PreviousState {
            shuffle: bool,
        }

        let saved = |shuffle| {
            let mut state = StateValues::default();
            state.set_shuffle(shuffle);
            serde_json::to_value(&state).unwrap()
        };
        for (mode, plain) in [
            (Shuffle::Off, false),
            (Shuffle::On, true),
            (Shuffle::Smart, true),
        ] {
            let value = saved(mode);
            let old: PreviousState = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(old.shuffle, plain, "{mode:?}");
            let restored: StateValues = serde_json::from_value(value).unwrap();
            assert_eq!(restored.shuffle(), mode);
        }
        // only smart shuffle writes the second switch, and switching it off takes it back out
        assert!(saved(Shuffle::On).get("smart_shuffle").is_none());
        let mut state: StateValues = serde_json::from_value(saved(Shuffle::Smart)).unwrap();
        state.set_shuffle(Shuffle::Off);
        let off = serde_json::to_value(&state).unwrap();
        assert!(off.get("smart_shuffle").is_none());

        // what an older build saved has no second switch
        let old: StateValues = serde_json::from_str(r#"{"shuffle":true}"#).unwrap();
        assert_eq!(old.shuffle(), Shuffle::On);
        let old: StateValues = serde_json::from_str(r#"{"shuffle":false}"#).unwrap();
        assert_eq!(old.shuffle(), Shuffle::Off);
        // and one it wrote after switching shuffle off over a newer build's smart shuffle
        let mixed: StateValues =
            serde_json::from_str(r#"{"shuffle":false,"smart_shuffle":true}"#).unwrap();
        assert_eq!(mixed.shuffle(), Shuffle::Off);
    }

    /// A well-formed lyric offset key made of `c`.
    fn song(c: char) -> String {
        c.to_string().repeat(LYRIC_OFFSET_KEY)
    }

    /// The lyric offset rows in `database`, as stored.
    fn offset_rows(database: &Database) -> Vec<(String, String)> {
        let connection = database.open().unwrap();
        let mut statement = connection
            .prepare("SELECT key, value FROM app_state WHERE key LIKE 'lyric_offset%' ORDER BY key")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn lyric_offsets_save_reopen_and_reset_one_song_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let database = Database::at(root.path().join("state.sqlite"));
        let (a, b) = (song('a'), song('b'));

        let mut settings = AppSettings::load_from(path.clone(), StateStore::new(database.clone()));
        assert_eq!(settings.lyric_offset(&a), 0);
        assert!(settings.change_lyric_offset(&a, -200));
        assert!(settings.change_lyric_offset(&b, 15_000));
        assert!(!settings.change_lyric_offset(&b, 10_000));
        assert!(!settings.change_lyric_offset("short", 300));
        assert!(!settings.change_lyric_offset(&"a!".repeat(22)[..43], 300));
        settings.store.write_staged().unwrap();

        let mut settings = AppSettings::load_from(path.clone(), StateStore::new(database.clone()));
        assert_eq!(settings.lyric_offset(&a), -200);
        assert_eq!(settings.lyric_offset(&b), 10_000);
        assert!(settings.change_lyric_offset(&a, 0));
        settings.store.write_staged().unwrap();

        let settings = AppSettings::load_from(path, StateStore::new(database.clone()));
        assert_eq!(settings.lyric_offset(&a), 0);
        assert_eq!(settings.lyric_offset(&b), 10_000);
        assert_eq!(
            offset_rows(&database),
            [(format!("{LYRIC_OFFSET}{b}"), "10000".to_owned())]
        );
    }

    #[test]
    fn lyric_offsets_survive_a_runtime_rewrite_and_stay_out_of_it() {
        let root = tempfile::tempdir().unwrap();
        let database = Database::at(root.path().join("state.sqlite"));
        let store = StateStore::new(database.clone());
        store.stage_offset(&song('a'), 250);
        store.save(&StateValues::default()).unwrap();
        let runtime: String = database
            .open()
            .unwrap()
            .query_row(
                "SELECT value FROM app_state WHERE key = ?",
                params![RUNTIME],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!runtime.contains("lyric"));

        // an older build replaces the runtime row with what it knows and drops the position
        let connection = database.open().unwrap();
        write_state(
            &connection,
            &Staged {
                runtime: Some("{}".to_owned()),
                ..Staged::default()
            },
        )
        .unwrap();
        StateStore::new(database.clone())
            .save(&StateValues::default())
            .unwrap();

        let offsets = StateStore::new(database).load_offsets().unwrap();
        assert_eq!(offsets, HashMap::from([(song('a'), 250)]));
    }

    #[test]
    fn lyric_offsets_coalesce_per_song_and_ride_along_with_runtime_saves() {
        let root = tempfile::tempdir().unwrap();
        let database = Database::at(root.path().join("state.sqlite"));
        let store = StateStore::new(database.clone());
        store.stage_offset(&song('a'), 100);
        store.stage_offset(&song('a'), 200);
        store.stage_offset(&song('b'), 300);
        store.stage_offset(&song('b'), 0);
        store.stage_position(4.0);
        store.stage(&StateValues::default()).unwrap();
        {
            let staged = lock(&store.staged);
            assert_eq!(
                staged.offsets,
                BTreeMap::from([(song('a'), 200), (song('b'), 0)])
            );
            assert!(staged.runtime.is_some() && staged.position.is_none());
        }
        store.write_staged().unwrap();
        assert!(lock(&store.staged).is_empty());
        assert_eq!(
            offset_rows(&database),
            [(format!("{LYRIC_OFFSET}{}", song('a')), "200".to_owned())]
        );
    }

    #[test]
    fn a_failed_lyric_offset_write_keeps_newer_values_and_writes_nothing() {
        let mut staged = Staged {
            offsets: BTreeMap::from([(song('a'), 500)]),
            ..Staged::default()
        };
        staged.restore(Staged {
            runtime: Some("{}".to_owned()),
            offsets: BTreeMap::from([(song('a'), 100), (song('b'), 0)]),
            ..Staged::default()
        });
        assert_eq!(
            staged.offsets,
            BTreeMap::from([(song('a'), 500), (song('b'), 0)])
        );
        assert_eq!(staged.runtime.as_deref(), Some("{}"));

        let root = tempfile::tempdir().unwrap();
        let database = Database::at(root.path().join("state.sqlite"));
        let blocked = format!("{LYRIC_OFFSET}{}", song('b'));
        database
            .open()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse BEFORE INSERT ON app_state WHEN NEW.key = '{blocked}'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();
        let store = StateStore::new(database.clone());
        store.stage_offset(&song('a'), 100);
        store.stage_offset(&song('b'), 200);
        assert!(store.write_staged().is_err());
        assert!(offset_rows(&database).is_empty());

        store.stage_offset(&song('a'), 150);
        database
            .open()
            .unwrap()
            .execute_batch("DROP TRIGGER refuse;")
            .unwrap();
        store.write_staged().unwrap();
        assert_eq!(
            StateStore::new(database).load_offsets().unwrap(),
            HashMap::from([(song('a'), 150), (song('b'), 200)])
        );
    }

    #[test]
    fn unreadable_lyric_offset_rows_are_skipped_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let database = Database::at(root.path().join("state.sqlite"));
        let connection = database.open().unwrap();
        let rows = [
            (format!("{LYRIC_OFFSET}{}", song('a')), "-120"),
            (format!("{LYRIC_OFFSET}{}", song('b')), "0"),
            (format!("{LYRIC_OFFSET}{}", song('c')), "10001"),
            (format!("{LYRIC_OFFSET}{}", song('d')), "soon"),
            (format!("{LYRIC_OFFSET}short"), "100"),
            (
                format!("{LYRIC_OFFSET}{}", "a=".repeat(22)[..43].to_owned()),
                "100",
            ),
            (format!("{LYRIC_OFFSET}{}e", song('e')), "100"),
            ("lyric_offsets".to_owned(), "100"),
        ];
        for (key, value) in &rows {
            connection
                .execute(
                    "INSERT INTO app_state (key, value) VALUES (?, ?)",
                    params![key, value],
                )
                .unwrap();
        }

        let store = StateStore::new(database.clone());
        assert_eq!(
            store.load_offsets().unwrap(),
            HashMap::from([(song('a'), -120)])
        );
        assert_eq!(offset_rows(&database).len(), rows.len());
    }

    #[test]
    fn launch_closes_saved_lyrics_but_restores_other_panels() {
        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let database = Database::at(root.path().join("state.sqlite"));
        for tab in [SideTab::Lyrics, SideTab::Queue] {
            let store = StateStore::new(database.clone());
            store
                .save(&StateValues {
                    sidebar_right_open: true,
                    sidebar_right_tab: tab,
                    fullscreen_tab: Some(tab),
                    ..StateValues::default()
                })
                .unwrap();
            let settings = AppSettings::load_from(path.clone(), store);
            assert_eq!(settings.sidebar_right_open(), tab == SideTab::Queue);
            assert_eq!(
                settings.fullscreen_tab(),
                (tab == SideTab::Queue).then_some(tab)
            );
        }
    }

    fn ids(pinned: &[Held]) -> Vec<&str> {
        pinned.iter().map(|held| held.pin.id.as_str()).collect()
    }

    #[test]
    fn a_fresh_pin_lands_at_the_gap() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![held("spotify", "a"), held("spotify", "b")];

        assert!(place(&mut pinned, &spotify, pin("c"), Some(1), &scopes));
        assert_eq!(ids(&pinned), ["a", "c", "b"]);
    }

    #[test]
    fn no_gap_appends() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![held("spotify", "a")];

        assert!(place(&mut pinned, &spotify, pin("b"), None, &scopes));
        assert_eq!(ids(&pinned), ["a", "b"]);
    }

    #[test]
    fn a_gap_past_the_end_still_appends() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![held("spotify", "a")];

        assert!(place(&mut pinned, &spotify, pin("b"), Some(9), &scopes));
        assert_eq!(ids(&pinned), ["a", "b"]);
    }

    #[test]
    fn pinning_twice_moves_instead_of_duplicating() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![
            held("spotify", "a"),
            held("spotify", "b"),
            held("spotify", "c"),
        ];

        assert!(place(&mut pinned, &spotify, pin("a"), Some(3), &scopes));
        assert_eq!(ids(&pinned), ["b", "c", "a"]);
    }

    #[test]
    fn a_move_backwards_keeps_the_gap() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![
            held("spotify", "a"),
            held("spotify", "b"),
            held("spotify", "c"),
        ];

        assert!(place(&mut pinned, &spotify, pin("c"), Some(0), &scopes));
        assert_eq!(ids(&pinned), ["c", "a", "b"]);
    }

    #[test]
    fn the_gaps_around_an_item_are_no_ops() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![
            held("spotify", "a"),
            held("spotify", "b"),
            held("spotify", "c"),
        ];

        assert!(!place(&mut pinned, &spotify, pin("b"), Some(1), &scopes));
        assert!(!place(&mut pinned, &spotify, pin("b"), Some(2), &scopes));
        assert_eq!(ids(&pinned), ["a", "b", "c"]);
    }

    #[test]
    fn kinds_with_the_same_id_stay_apart() {
        let scopes = spotify_scopes();
        let spotify = PinScope::provider("spotify");
        let mut pinned = vec![held("spotify", "x")];

        assert!(place(
            &mut pinned,
            &spotify,
            Pin::new(PinKind::Song, "x", "x"),
            None,
            &scopes
        ));
        assert_eq!(pinned.len(), 2);
    }

    #[test]
    fn musicat_accounts_never_see_each_others_pins_or_legacy_ownerless_pins() {
        let acct_a = PinScope::account(music::MUSICAT_ACCOUNT, "acct-a");
        let acct_b = PinScope::account(music::MUSICAT_ACCOUNT, "acct-b");
        let local = PinScope::provider("local");
        let radio = PinScope::provider("radio");
        let scopes_a = [acct_a.clone(), local.clone(), radio.clone()];
        let scopes_b = [acct_b.clone(), local.clone(), radio.clone()];

        let legacy = Held {
            slug: music::MUSICAT_ACCOUNT.to_owned(),
            account: None,
            pin: Pin::new(PinKind::Playlist, "legacy-pl", "Legacy Private")
                .cover(Some("https://private.example/legacy.jpg".to_owned())),
        };
        let secret_a = Pin::new(PinKind::Playlist, "pl-a", "Secret A")
            .cover(Some("https://private.example/a.jpg".to_owned()));
        let secret_b = Pin::new(PinKind::Playlist, "pl-b", "Secret B")
            .cover(Some("https://private.example/b.jpg".to_owned()));
        let local_pin = Pin::new(PinKind::Playlist, "local-playlist:1", "Local Mix");
        let radio_pin = Pin::new(PinKind::Station, "station:https://radio.example", "FM");

        let mut pinned = vec![legacy];
        assert!(place(
            &mut pinned,
            &acct_a,
            secret_a.clone(),
            None,
            &scopes_a
        ));
        assert!(place(
            &mut pinned,
            &local,
            local_pin.clone(),
            None,
            &scopes_a
        ));
        assert!(place(
            &mut pinned,
            &radio,
            radio_pin.clone(),
            None,
            &scopes_a
        ));
        assert!(place(
            &mut pinned,
            &acct_b,
            secret_b.clone(),
            None,
            &scopes_b
        ));

        assert_eq!(
            gather(&pinned, &scopes_a),
            vec![secret_a, local_pin.clone(), radio_pin.clone()]
        );
        assert_eq!(
            gather(&pinned, &scopes_b),
            vec![local_pin, radio_pin, secret_b]
        );
    }

    #[test]
    fn account_scoped_pins_keep_drag_order_rearrange_unpin_and_undo_isolated() {
        let acct_a = PinScope::account(music::MUSICAT_ACCOUNT, "acct-a");
        let acct_b = PinScope::account(music::MUSICAT_ACCOUNT, "acct-b");
        let local = PinScope::provider("local");
        let scopes_a = [acct_a.clone(), local.clone()];
        let scopes_b = [acct_b.clone(), local.clone()];

        let legacy_shared = Held {
            slug: music::MUSICAT_ACCOUNT.to_owned(),
            account: None,
            pin: Pin::new(PinKind::Playlist, "shared", "Legacy Title")
                .cover(Some("https://private.example/legacy.jpg".to_owned())),
        };
        let a_shared = Pin::new(PinKind::Playlist, "shared", "Account A Title")
            .cover(Some("https://private.example/a.jpg".to_owned()));
        let b_shared = Pin::new(PinKind::Playlist, "shared", "Account B Title")
            .cover(Some("https://private.example/b.jpg".to_owned()));
        let a_liked = Pin::liked();
        let b_liked = Pin::liked();
        let local_pin = Pin::new(PinKind::Album, "local-album:1", "Local");

        let mut pinned = vec![legacy_shared];
        assert!(place(
            &mut pinned,
            &acct_a,
            a_shared.clone(),
            None,
            &scopes_a
        ));
        assert!(place(
            &mut pinned,
            &local,
            local_pin.clone(),
            None,
            &scopes_a
        ));
        assert!(place(
            &mut pinned,
            &acct_a,
            a_liked.clone(),
            None,
            &scopes_a
        ));

        // Account B pins items with the same kind/id without touching legacy or Account A.
        assert!(place(
            &mut pinned,
            &acct_b,
            b_shared.clone(),
            None,
            &scopes_b
        ));
        assert!(place(
            &mut pinned,
            &acct_b,
            b_liked.clone(),
            None,
            &scopes_b
        ));

        // Drag Account B's pin ahead of the local pin.
        assert!(place(
            &mut pinned,
            &acct_b,
            b_shared.clone(),
            Some(0),
            &scopes_b
        ));
        assert_eq!(
            gather(&pinned, &scopes_b),
            vec![b_shared.clone(), local_pin.clone(), b_liked.clone()]
        );

        // Settling a sorted order rearranges only Account B's visible slots and never pulls
        // Account A's or legacy's same-id entry into them.
        let sorted_b = vec![b_liked.clone(), b_shared.clone(), local_pin.clone()];
        assert!(rearrange(&mut pinned, &sorted_b, &scopes_b));
        assert_eq!(gather(&pinned, &scopes_b), sorted_b);

        // Unpinning and undoing in Account B leaves Account A's matching pin intact.
        assert!(take(&mut pinned, &acct_b, &b_shared));
        assert_eq!(
            gather(&pinned, &scopes_b),
            vec![b_liked.clone(), local_pin.clone()]
        );
        assert_eq!(
            gather(&pinned, &scopes_a),
            vec![a_shared.clone(), local_pin.clone(), a_liked.clone()]
        );
        assert!(place(
            &mut pinned,
            &acct_b,
            b_shared.clone(),
            Some(1),
            &scopes_b
        ));
        assert_eq!(
            gather(&pinned, &scopes_b),
            vec![b_liked, b_shared, local_pin.clone()]
        );
        assert_eq!(
            gather(&pinned, &scopes_a),
            vec![a_shared, local_pin, a_liked]
        );
    }

    #[test]
    fn account_scoped_pins_round_trip_and_legacy_json_reads_as_ownerless() {
        let legacy: Held = serde_json::from_str(
            r#"{"slug":"musicat-account","kind":"playlist","id":"p1","title":"Old","cover":"https://private.example/old.jpg"}"#,
        )
        .unwrap();
        assert_eq!(legacy.account, None);

        let spotify_legacy: Held =
            serde_json::from_str(r#"{"slug":"spotify","kind":"album","id":"a1","title":"Album"}"#)
                .unwrap();
        assert_eq!(spotify_legacy.account, None);
        assert!(
            !serde_json::to_string(&spotify_legacy)
                .unwrap()
                .contains("\"account\"")
        );

        let root = tempfile::tempdir().unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let owned = Held {
            slug: music::MUSICAT_ACCOUNT.to_owned(),
            account: Some("acct-a".to_owned()),
            pin: Pin::new(PinKind::Playlist, "p2", "Mine")
                .cover(Some("https://private.example/mine.jpg".to_owned())),
        };
        let state = StateValues {
            pinned: vec![legacy, spotify_legacy, owned.clone()],
            ..StateValues::default()
        };
        store.save(&state).expect("state saves");
        let loaded = store.load().expect("state loads").expect("state exists");

        assert_eq!(
            gather(
                &loaded.pinned,
                &[PinScope::account(music::MUSICAT_ACCOUNT, "acct-a")]
            ),
            vec![owned.pin]
        );
        assert!(
            gather(
                &loaded.pinned,
                &[PinScope::account(music::MUSICAT_ACCOUNT, "acct-b")]
            )
            .is_empty()
        );
        assert_eq!(
            gather(&loaded.pinned, &[PinScope::provider("spotify")]).len(),
            1
        );
    }

    #[test]
    fn frame_rate_reads_numbers_and_the_old_steps() {
        let read =
            |json: &str| read_frame_rate(&mut serde_json::Deserializer::from_str(json)).unwrap();
        assert_eq!(read("120"), 120);
        assert_eq!(read("\"medium\""), 60);
        assert_eq!(read("\"off\""), 0);
        assert_eq!(read("-5"), MIN_FRAME_RATE);
        assert_eq!(read("16.5"), 16);
        assert_eq!(read("0.5"), MIN_FRAME_RATE);
        assert_eq!(read("-5.5"), MIN_FRAME_RATE);
        assert_eq!(read("0"), 0);
        assert_eq!(frame_interval(0), None);
        assert_eq!(frame_interval(5), Some(Duration::from_secs(1) / 15));
    }

    #[test]
    fn interface_scale_keeps_to_its_range_and_two_decimals() {
        assert_eq!(interface_scale(1.), 1.);
        assert_eq!(interface_scale(1. + ui::SCALE_STEP), 1.1);
        assert_eq!(interface_scale(0.7 + ui::SCALE_STEP), 0.8);
        assert_eq!(interface_scale(1.234), 1.23);
        assert_eq!(interface_scale(0.), ui::MIN_SCALE);
        assert_eq!(interface_scale(9.), ui::MAX_SCALE);
        assert_eq!(interface_scale(f32::NAN), 1.);
        assert_eq!(interface_scale(f32::INFINITY), 1.);

        let read = |scale: &str| {
            let saved = format!(r#"{{"appearance":{{"interface_scale":{scale}}}}}"#);
            let values: Values = serde_json::from_str(&saved).unwrap();
            interface_scale(values.appearance.interface_scale)
        };
        assert_eq!(read("1.5"), 1.5);
        assert_eq!(read("2"), 2.);
        assert_eq!(read("0.1"), ui::MIN_SCALE);
        assert_eq!(Values::default().appearance.interface_scale, 1.);
    }

    #[test]
    fn a_scale_that_is_no_number_keeps_the_rest_of_the_settings_file() {
        for scale in ["nan", "+nan", "-nan", "inf", "+inf", "-inf"] {
            let text = format!(
                "[appearance]\ninterface_scale = {scale}\nfont_size = 16\n\n[general]\nstartup = \"songs\"\n"
            );
            assert_eq!(check_settings(text.as_bytes()), Ok(()), "{scale}");
            let values = file::read(&text).unwrap();
            assert_eq!(interface_scale(values.appearance.interface_scale), 1.);
            assert_eq!(values.appearance.font_size, 16.);
            assert_eq!(values.startup, "songs");

            // the file still reads after the next save, with the other settings as they were
            let saved = file::write(&values, &text).unwrap();
            let again = file::read(&saved).unwrap();
            assert_eq!(again.appearance.interface_scale, 1.);
            assert_eq!(again.appearance.font_size, 16.);
            assert_eq!(again.startup, "songs");
        }

        // a scale the file does hold survives the same round trip
        let text = "[appearance]\ninterface_scale = 1.5\n";
        let values = file::read(text).unwrap();
        assert_eq!(values.appearance.interface_scale, 1.5);
        let saved = file::write(&values, text).unwrap();
        assert!(saved.contains("interface_scale = 1.5"), "{saved}");

        // a value of the wrong kind is refused with its line, like any other setting
        let wrong = "[appearance]\ninterface_scale = \"big\"\n";
        assert_eq!(check_settings(wrong.as_bytes()), Err(2));
    }

    #[test]
    fn musicat_and_guest_sources_start_enabled() {
        let values: Values = serde_json::from_str("{}").unwrap();

        assert!(source_on(&values.sources, MUSICAT_SOURCE));
        assert!(source_on(&values.sources, YOUTUBE_SOURCE));
        assert!(source_on(&values.sources, music::SOUNDCLOUD));
        assert!(!source_on(&values.sources, "spotify"));
        assert!(!source_on(&values.sources, "apple"));
    }

    #[test]
    fn a_saved_off_never_drops_musicat_or_youtube_music() {
        let values: Values = serde_json::from_str(
            r#"{"outside_search": false, "sources": {"musicat": false, "youtube": false}}"#,
        )
        .unwrap();

        assert!(source_on(&values.sources, MUSICAT_SOURCE));
        assert!(source_on(&values.sources, YOUTUBE_SOURCE));
    }

    #[test]
    fn picked_sources_round_trip_through_settings_toml() {
        let mut values: Values = serde_json::from_str("{}").unwrap();
        values.sources.insert("spotify".to_owned(), true);
        values.sources.insert("tidal".to_owned(), true);
        values.sources.insert("tidal".to_owned(), false);

        let encoded = file::write(&values, "").unwrap();
        assert!(
            encoded.contains("[services]\nspotify = true\ntidal = false"),
            "{encoded}"
        );
        let loaded = file::read(&encoded).unwrap();

        assert!(source_on(&loaded.sources, "spotify"));
        assert!(!source_on(&loaded.sources, "tidal"));
        assert!(!source_on(&loaded.sources, "apple"));
    }

    #[test]
    fn playback_sync_defaults_on_and_persists_off_across_restarts() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert!(values.playback_sync);

        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let fresh = AppSettings::load_from(path.clone(), store);
        assert!(fresh.playback_sync());

        fs::write(&path, "[account]\nsync_playback = false\n").unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let before = AppSettings::load_from(path.clone(), store);
        assert!(!before.playback_sync());

        save(&path, &before.values);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let after = AppSettings::load_from(path, store);
        assert!(!after.playback_sync());
    }

    #[test]
    fn the_connected_account_rows_default_as_liner_has_them_and_persist() {
        let values: Values = serde_json::from_str("{}").unwrap();
        assert!(values.linked_library);
        assert!(!values.linked_sign_out);

        let root = tempfile::tempdir().unwrap();
        let path = settings_file(&root);
        fs::write(
            &path,
            "[youtube]\nshow_library = false\nsign_out_with_musicat = true\n",
        )
        .unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let before = AppSettings::load_from(path.clone(), store);
        assert!(!before.linked_library());
        assert!(before.linked_sign_out());

        save(&path, &before.values);
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let after = AppSettings::load_from(path, store);
        assert!(!after.linked_library());
        assert!(after.linked_sign_out());
    }

    #[test]
    fn sync_device_id_generates_random_uuid_v4_and_persists_across_restarts() {
        let root = tempfile::tempdir().unwrap();
        let settings_path = settings_file(&root);
        let db_path = root.path().join("state.sqlite");

        let store = StateStore::new(Database::at(db_path.clone()));
        let mut before = AppSettings::load_from(settings_path.clone(), store);
        assert!(before.state.sync_device_id.is_none());

        let (id, created) = ensure_sync_device_id(&mut before.state.sync_device_id);
        assert!(created);
        let parsed = Uuid::parse_str(&id).expect("sync device id is a valid UUID");
        assert_eq!(parsed.get_version(), Some(uuid::Version::Random));

        let (again, created_again) = ensure_sync_device_id(&mut before.state.sync_device_id);
        assert!(!created_again);
        assert_eq!(again, id);

        before.store.save(&before.state).expect("state saves");

        let store = StateStore::new(Database::at(db_path));
        let mut after = AppSettings::load_from(settings_path, store);
        assert_eq!(after.state.sync_device_id.as_deref(), Some(id.as_str()));
        let (reloaded, created_after) = ensure_sync_device_id(&mut after.state.sync_device_id);
        assert!(!created_after);
        assert_eq!(reloaded, id);

        let mut other = None;
        let (other_id, other_created) = ensure_sync_device_id(&mut other);
        assert!(other_created);
        assert_ne!(other_id, id);
    }

    #[test]
    fn sync_device_id_replaces_blank_or_invalid_stored_values() {
        for stored in [
            Some(String::new()),
            Some("not-a-uuid".to_owned()),
            Some(Uuid::nil().to_string()),
        ] {
            let mut slot = stored;
            let (id, created) = ensure_sync_device_id(&mut slot);
            assert!(created);
            let parsed = Uuid::parse_str(&id).expect("replacement is a valid UUID");
            assert_eq!(parsed.get_version(), Some(uuid::Version::Random));
            assert_eq!(slot.as_deref(), Some(id.as_str()));
        }
    }

    #[test]
    fn a_retired_station_pick_does_not_reset_saved_state() {
        let state: StateValues = serde_json::from_str(r#"{
            "provider":"musicat",
            "picks":[{"slug":"radio","hit":{"Station":{"name":"Old Station"}}},
                     {"slug":"youtube","hit":{"Artist":{"name":"Artist","id":null,"cover":null,"saved":0}}}]
        }"#).unwrap();
        assert_eq!(state.provider, "musicat");
        assert_eq!(state.picks.len(), 1);
        assert_eq!(state.picks[0].slug, "youtube");
    }

    #[test]
    fn clearing_recent_searches_reaches_older_picks_and_preserves_inactive_providers() {
        let pick = |slug: &str, id| Picked {
            account: None,
            slug: slug.to_owned(),
            hit: Hit::Artist(crate::ArtistHit {
                name: String::from("Artist"),
                id: Some(id),
                cover: None,
                saved: 0,
            }),
        };
        let root = tempfile::tempdir().unwrap();
        let store = StateStore::new(Database::at(root.path().join("state.sqlite")));
        let mut state = StateValues::default();
        for index in 0..PICKS - 2 {
            state
                .picks
                .push(pick("youtube", music::ItemId::provider(index.to_string())));
        }
        state
            .picks
            .push(pick("spotify", music::ItemId::provider("saved")));
        state
            .picks
            .push(pick("local", music::ItemId::local("last")));

        let owner = PinScope::account("musicat-account", "a");
        let mut row = pick("musicat-account", music::ItemId::soundcloud("123"));
        assert!(!row.belongs_to(&owner));
        row.account = Some("a".into());
        let mut history = vec![row];
        assert!(!clear_picks(
            &mut history,
            &[PinScope::account("musicat-account", "b")]
        ));
        assert!(clear_picks(&mut history, &[owner]));
        let active = [PinScope::provider("youtube"), PinScope::provider("local")];
        assert!(clear_picks(&mut state.picks, &active));
        assert!(!clear_picks(&mut state.picks, &active));
        store.save(&state).unwrap();
        let saved = store.load().unwrap().unwrap();
        assert_eq!(saved.picks.len(), 1);
        assert_eq!(saved.picks[0].slug, "spotify");
    }

    #[test]
    fn clearing_an_accounts_searches_drops_the_unscoped_picks_it_hides() {
        let pick = |slug: &str, account: Option<&str>| Picked {
            account: account.map(str::to_owned),
            slug: slug.to_owned(),
            hit: Hit::Artist(crate::ArtistHit {
                name: String::from("Artist"),
                id: Some(music::ItemId::provider("artist")),
                cover: None,
                saved: 0,
            }),
        };
        let mut history = vec![
            pick("musicat-account", None),
            pick("musicat-account", Some("b")),
            pick("youtube", None),
        ];
        assert!(clear_picks(
            &mut history,
            &[PinScope::account("musicat-account", "a")]
        ));
        let left: Vec<_> = history
            .iter()
            .map(|picked| (picked.slug.as_str(), picked.account.as_deref()))
            .collect();
        assert_eq!(left, [("musicat-account", Some("b")), ("youtube", None)]);
    }

    #[test]
    fn an_account_signing_in_lets_go_only_the_unscoped_picks_no_scope_shows() {
        let pick = |slug: &str, account: Option<&str>| Picked {
            account: account.map(str::to_owned),
            slug: slug.to_owned(),
            hit: Hit::Artist(crate::ArtistHit {
                name: String::from("Artist"),
                id: Some(music::ItemId::provider("artist")),
                cover: None,
                saved: 0,
            }),
        };
        let mut history = vec![
            pick("musicat-account", None),
            pick("musicat-account", Some("b")),
            pick("youtube", None),
            pick("local", None),
        ];
        assert!(!drop_hidden_picks(
            &mut history,
            &PinScope::provider("youtube")
        ));
        assert!(drop_hidden_picks(
            &mut history,
            &PinScope::account("musicat-account", "a")
        ));
        let left: Vec<_> = history
            .iter()
            .map(|picked| (picked.slug.as_str(), picked.account.as_deref()))
            .collect();
        assert_eq!(
            left,
            [
                ("musicat-account", Some("b")),
                ("youtube", None),
                ("local", None)
            ]
        );
    }
}
