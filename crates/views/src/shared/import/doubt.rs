//! Why a proposal was held back for review, in the plain words a row shows under it.

use std::time::Duration;

use gpui::SharedString;
use i18n::t;
use music::Version;
use ui::clock;

/// Why the most likely match was not added on its own. It mirrors the matcher's reasons in the
/// terms a listener would use, with no score or rule behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doubt {
    /// The match names a version the original does not, such as a live recording or a remix.
    Version(Version),
    /// The two lengths are further apart than a sure match allows.
    Length { original: Duration, found: Duration },
    /// The original is explicit and only a clean version was found.
    CleanOnly,
    /// The original is clean and only an explicit version was found.
    ExplicitOnly,
    /// Only a music video was found, which can carry an intro or another cut.
    VideoOnly,
    /// Only a SoundCloud upload was found.
    SoundCloudOnly,
    /// The names agree only once written in the same script.
    CrossScript,
    /// Another song is nearly as likely.
    CloseSecond,
    /// Another song of this playlist was already matched to the same track.
    SameSongTaken,
    /// The artists do not quite agree.
    Artists,
}

impl Doubt {
    /// The doubt as one line of plain words. Called in `render`, since it reads Fluent.
    pub(super) fn words(self) -> SharedString {
        match self {
            Self::Version(version) => t!("import-doubt-version", version = selector(version)),
            Self::Length { original, found } => {
                let (original, found) = (clock(original), clock(found));
                t!(
                    "import-doubt-length",
                    original = original.as_ref(),
                    found = found.as_ref()
                )
            }
            Self::CleanOnly => t!("import-doubt-clean-only"),
            Self::ExplicitOnly => t!("import-doubt-explicit-only"),
            Self::VideoOnly => t!("import-doubt-video-only"),
            Self::SoundCloudOnly => t!("import-doubt-soundcloud-only"),
            Self::CrossScript => t!("import-doubt-cross-script"),
            Self::CloseSecond => t!("import-doubt-close-second"),
            Self::SameSongTaken => t!("import-doubt-same-song"),
            Self::Artists => t!("import-doubt-artists"),
        }
    }
}

/// The variant the Fluent selector of `import-doubt-version` picks for a version.
fn selector(version: Version) -> &'static str {
    match version {
        Version::Live => "live",
        Version::Session => "session",
        Version::Acoustic => "acoustic",
        Version::Edit => "edit",
        Version::Alternate => "alternate",
        Version::Clean => "clean",
        Version::Remaster => "remaster",
        Version::Remix => "remix",
        Version::Demo => "demo",
        Version::Instrumental => "instrumental",
        Version::Video => "video",
        Version::Album => "album",
        Version::Rerecorded => "rerecorded",
        Version::Cover => "cover",
        Version::Karaoke => "karaoke",
        Version::SpedUp => "sped-up",
        Version::Slowed => "slowed",
        Version::Nightcore => "nightcore",
        Version::Extended => "extended",
        Version::Acappella => "acappella",
        Version::Language => "language",
        Version::Arranged => "arranged",
        Version::Reprise => "reprise",
        Version::Altered => "altered",
    }
}
