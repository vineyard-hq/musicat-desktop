//! What the app draws of a playlist import: the card in the New playlist dialog, the quiet
//! progress line of an importing playlist, the notice of an import that was stopped, and the
//! optional review of the songs that were not added to the playlist, beside what the matcher
//! found for them. The review's elements work over plain display data, and the page that places
//! them maps the import job onto that data and its handlers.

mod candidate;
mod card;
mod doubt;
mod entry;
mod find;
mod playlist;
mod progress;
mod reveal;
mod row;
mod section;
mod stopped;

pub use candidate::{CandidateLine, SongLine};
pub(crate) use card::{ImportCard, ImportCardLoading, ImportTrouble};
pub use doubt::Doubt;
pub use entry::{Candidate, EntryId, ReviewEntry, ReviewHandlers, Search, Song};
pub use find::FindAnother;
pub(crate) use playlist::PlaylistReview;
pub(crate) use progress::ImportLine;
pub(crate) use reveal::reveal_again;
pub use row::ReviewRow;
pub use section::ImportReview;
