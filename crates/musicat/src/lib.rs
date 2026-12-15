//! The Musicat account, signed in through the system browser, with the playlists the Musicat API
//! keeps for it.

mod api;
mod browser;
mod lyrics;

pub use browser::BrowserProvider;
pub use lyrics::{MusicatLyrics, OnlineLyrics};

/// The name the provider and its lyrics source go by. It is saved in settings and in the lyrics
/// cache, so it must not change.
pub(crate) const NAME: &str = "Musicat";
/// The slug the retired Musicat project's tracks were kept under, which the lyrics source still
/// keeps from every other source.
pub(crate) const SLUG: &str = "musicat";
