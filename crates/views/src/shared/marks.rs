//! The marks of the services Musicat signs in to, read once from the slug or id that names them.

use gpui::{App, Hsla, rgb};
use ui::ActiveTheme as _;

/// The brand colours of the providers' marks.
const YOUTUBE: u32 = 0xff0033;
/// The brand colours of the scrobbling services' marks. ListenBrainz's mark is navy and orange
/// and Libre.fm's orange with a red dot, so each takes the colour that holds on a dark page.
const LASTFM: u32 = 0xd51007;
const LIBREFM: u32 = 0xf57900;
const LISTENBRAINZ: u32 = 0xeb743b;
const MALOJA: u32 = 0xdec329;
const TEALFM: u32 = 0x14b8a6;

/// A streaming provider as its mark draws it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderMark {
    YouTube,
    /// A provider without a mark of its own, local files among them.
    Other,
}

/// A scrobbling service as its mark draws it, as `assets/icons/common/LICENSE` credits them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrobblerMark {
    LastFm,
    LibreFm,
    ListenBrainz,
    Maloja,
    TealFm,
    Other,
}

impl ProviderMark {
    /// The mark of the provider an account slug belongs to, whichever of its accounts it is.
    pub(crate) fn of(slug: &str) -> Self {
        match music::credentials::kind(slug) {
            "youtube" => Self::YouTube,
            _ => Self::Other,
        }
    }

    pub(crate) fn logo(self) -> &'static str {
        match self {
            Self::YouTube => "icons/youtubemusic.svg",
            Self::Other => "icons/music.svg",
        }
    }

    /// Use the theme foreground when the provider has no dedicated brand color.
    pub(crate) fn brand(self, cx: &App) -> Hsla {
        match self {
            Self::YouTube => rgb(YOUTUBE).into(),
            Self::Other => cx.theme().foreground,
        }
    }
}

impl ScrobblerMark {
    /// The mark of the scrobbling service `id`.
    pub(crate) fn of(id: &str) -> Self {
        match id {
            "lastfm" => Self::LastFm,
            "librefm" => Self::LibreFm,
            "listenbrainz" => Self::ListenBrainz,
            "maloja" => Self::Maloja,
            "tealfm" => Self::TealFm,
            _ => Self::Other,
        }
    }

    pub(crate) fn logo(self) -> &'static str {
        match self {
            Self::LastFm => "icons/lastfm.svg",
            Self::LibreFm => "icons/librefm.svg",
            Self::ListenBrainz => "icons/listenbrainz.svg",
            Self::Maloja => "icons/maloja.svg",
            Self::TealFm => "icons/tealfm.svg",
            Self::Other => "icons/music.svg",
        }
    }

    /// The brand colour of the mark, or the accent for a service without one.
    pub(crate) fn brand(self, cx: &App) -> Hsla {
        match self {
            Self::LastFm => rgb(LASTFM).into(),
            Self::LibreFm => rgb(LIBREFM).into(),
            Self::ListenBrainz => rgb(LISTENBRAINZ).into(),
            Self::Maloja => rgb(MALOJA).into(),
            Self::TealFm => rgb(TEALFM).into(),
            Self::Other => cx.theme().primary,
        }
    }
}
