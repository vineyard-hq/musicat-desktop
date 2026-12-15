//! The services Musicat imports lists from without playing them: Spotify, Deezer and Apple
//! Music. Each is a `music::import::Source` that reads public lists with no account. Only
//! `musicat-desktop` names this crate, so a change to how a service is read rebuilds this crate and the
//! binary alone. Tidal offers no whole list without an account, so [`tidal::recognise`] only
//! tells its links apart, for the import dialog to ask for an exported file instead.

use std::sync::Arc;

use music::import::Source;

pub mod apple;
pub mod deezer;
pub mod enrich;
mod http;
mod read;
pub mod spotify;
pub mod tidal;

/// Every import source this crate holds, sending their requests through `client`, which the
/// app shares between its outside lookups.
pub fn all(client: reqwest::Client) -> Vec<Arc<dyn Source>> {
    vec![
        Arc::new(spotify::Spotify::new(client.clone())),
        Arc::new(deezer::Deezer::new(client.clone())),
        Arc::new(apple::AppleMusic::new(client)),
    ]
}
