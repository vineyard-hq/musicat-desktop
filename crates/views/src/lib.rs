mod chrome;
mod mini_lyrics;
mod mini_player;
mod page_spots;
mod root;
mod screens;
mod shared;
mod shells;

pub use chrome::ToastStack;
#[cfg(target_os = "macos")]
pub use chrome::traffic_lights;
pub use mini_player::MiniPlayer;
pub use root::Root;
use screens::artist::ArtistView;
use screens::detail::DetailView;
use screens::equalizer::EqualizerView;
use screens::folder::FolderView;
use screens::genre::GenreView;
use screens::history::HistoryView;
use screens::home::HomeView;
pub use screens::library::LibraryView;
pub use screens::login::LoginView;
use screens::profile::ProfileView;
use screens::releases::ReleasesView;
pub use screens::settings::SettingsView;
use screens::song::SongView;
use screens::user::UserView;
pub use screens::welcome::WelcomeView;
use shared::adaptive::Adaptive;
pub use shared::import::{
    Candidate, CandidateLine, Doubt, EntryId, FindAnother, ImportReview, ReviewEntry,
    ReviewHandlers, ReviewRow, Search, Song, SongLine,
};
use shells::fullscreen::FullscreenView;
