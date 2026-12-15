//! The public catalogs an imported recording's missing details are looked up in, so the matcher
//! has more to go on: Deezer for a length, an ISRC, an album and a year, MusicBrainz for a
//! canonical title and the other names an artist goes by.

use std::sync::Arc;

use music::import::enrich::Enricher;

use crate::deezer::Deezer;

mod musicbrainz;

pub use crate::deezer::enrich::DeezerEnricher;
pub use musicbrainz::MusicBrainzEnricher;

/// Every enrichment catalog, in the order they are to be asked: Deezer first, since it answers
/// quickly and fills the most, then MusicBrainz, which allows one request a second. Requests go
/// through `client`, which the app shares between its outside lookups.
pub fn all(client: reqwest::Client) -> Vec<Arc<dyn Enricher>> {
    vec![
        Arc::new(DeezerEnricher::new(Arc::new(Deezer::new(client.clone())))),
        Arc::new(MusicBrainzEnricher::new(client)),
    ]
}
