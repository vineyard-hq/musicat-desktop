//! The services Musicat imports lists from without playing them: Spotify, Deezer and Apple
//! Music. Each is a `music::import::Source` that reads public lists with no account. Only
//! `musicat-desktop` names this crate, so a change to how a service is read rebuilds this crate and the
//! binary alone. Tidal offers no whole list without an account, so [`tidal::recognise`] only
//! tells its links apart, for the import dialog to ask for an exported file instead.

use std::sync::Arc;

use music::import::{FileOnly, Readers, SourceKind};

pub mod apple;
pub mod deezer;
pub mod enrich;
mod http;
mod read;
pub mod spotify;
pub mod tidal;

/// Every reader this crate holds: the import sources, the enrichment catalogs in the order they
/// are asked, and Tidal, whose lists come in as files. Requests go through `client`, which the
/// app shares between its outside lookups, and Deezer's reader and enricher share one pace.
pub fn all(client: reqwest::Client) -> Readers {
    let deezer = Arc::new(deezer::Deezer::new(client.clone()));
    Readers {
        sources: vec![
            Arc::new(spotify::Spotify::new(client.clone())),
            deezer.clone(),
            Arc::new(apple::AppleMusic::new(client.clone())),
        ],
        enrichers: enrich::with(deezer, client),
        file_only: vec![FileOnly {
            kind: SourceKind::Tidal,
            recognise: tidal::recognise,
        }],
    }
}
