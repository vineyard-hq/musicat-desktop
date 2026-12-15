//! Why a proposal was held back for review, in the plain words a row shows under it.

use std::time::Duration;

use gpui::SharedString;
use i18n::t;
use logic::matching::Doubt as Reason;
use music::Version;
use ui::clock;

/// Why a song was not added on its own: one of the matcher's reasons in the terms a listener
/// would use, with no score or rule behind it, or what kept a matched song out of the playlist.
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
    /// One side names a main artist the other does not.
    ExtraArtists,
    /// The original names no artist, so only the title could be compared.
    NoArtist,
    /// The titles are spelled a little differently.
    NearTitle,
    /// One title has words the other lacks, such as a version nobody named.
    Qualifier,
    /// The length of one of the two is unknown.
    UnknownLength,
    /// The two carry different recording codes, so they may be different recordings.
    OtherRecording,
    /// The song the list named is gone from the service, or cannot be played there.
    Unavailable,
    /// The service would not put the song into the playlist.
    Refused,
    /// The playlist had no room left when the song came up.
    Full,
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
            Self::ExtraArtists => t!("import-doubt-extra-artists"),
            Self::NoArtist => t!("import-doubt-no-artist"),
            Self::NearTitle => t!("import-doubt-near-title"),
            Self::Qualifier => t!("import-doubt-qualifier"),
            Self::UnknownLength => t!("import-doubt-unknown-length"),
            Self::OtherRecording => t!("import-doubt-other-recording"),
            Self::Unavailable => t!("import-doubt-unavailable"),
            Self::Refused => t!("import-doubt-refused"),
            Self::Full => t!("import-doubt-full"),
        }
    }

    /// The one doubt a row shows of all the matcher's reasons: the one that tells the listener
    /// most about what they would get, such as another version, before the vaguer ones, such
    /// as another close match. `None` when there is no reason to give.
    pub fn shown(reasons: &[Reason]) -> Option<Self> {
        reasons
            .iter()
            .min_by_key(|reason| rank(reason))
            .map(|reason| Self::of(*reason))
    }

    /// The doubt in the listener's terms for one of the matcher's reasons.
    fn of(reason: Reason) -> Self {
        match reason {
            Reason::Version(version) => Self::Version(version),
            Reason::Length { source, found } => Self::Length {
                original: source,
                found,
            },
            Reason::UnknownLength => Self::UnknownLength,
            Reason::CleanOnly => Self::CleanOnly,
            Reason::NotClean => Self::ExplicitOnly,
            Reason::NoArtist => Self::NoArtist,
            Reason::Credits => Self::Artists,
            Reason::ExtraArtists => Self::ExtraArtists,
            Reason::NearTitle => Self::NearTitle,
            Reason::Qualifier => Self::Qualifier,
            Reason::VideoOnly => Self::VideoOnly,
            Reason::SoundCloudOnly => Self::SoundCloudOnly,
            Reason::CrossScript => Self::CrossScript,
            Reason::CloseSecond => Self::CloseSecond,
            Reason::SameSongTaken => Self::SameSongTaken,
            Reason::OtherIsrc => Self::OtherRecording,
        }
    }
}

/// How much a reason tells the listener, lowest first: what the song is, then how it differs,
/// then how sure the names are, then that something else came close.
fn rank(reason: &Reason) -> u8 {
    match reason {
        Reason::SameSongTaken => 0,
        Reason::Version(_) => 1,
        Reason::OtherIsrc => 2,
        Reason::CleanOnly | Reason::NotClean => 3,
        Reason::VideoOnly => 4,
        Reason::Length { .. } => 5,
        Reason::Qualifier => 6,
        Reason::ExtraArtists => 7,
        Reason::Credits => 8,
        Reason::NearTitle => 9,
        Reason::CrossScript => 10,
        Reason::SoundCloudOnly => 11,
        Reason::NoArtist => 12,
        Reason::UnknownLength => 13,
        Reason::CloseSecond => 14,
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_doubt_that_says_most_about_the_song_is_shown() {
        let length = Reason::Length {
            source: Duration::from_secs(200),
            found: Duration::from_secs(260),
        };
        assert_eq!(Doubt::shown(&[]), None);
        assert_eq!(
            Doubt::shown(&[Reason::CloseSecond, length, Reason::Version(Version::Live)]),
            Some(Doubt::Version(Version::Live))
        );
        assert_eq!(
            Doubt::shown(&[Reason::CloseSecond, length]),
            Some(Doubt::Length {
                original: Duration::from_secs(200),
                found: Duration::from_secs(260)
            })
        );
        assert_eq!(
            Doubt::shown(&[Reason::UnknownLength, Reason::OtherIsrc, Reason::NearTitle]),
            Some(Doubt::OtherRecording)
        );
        assert_eq!(
            Doubt::shown(&[Reason::Credits, Reason::ExtraArtists]),
            Some(Doubt::ExtraArtists)
        );
        assert_eq!(Doubt::shown(&[Reason::NotClean]), Some(Doubt::ExplicitOnly));
    }
}
