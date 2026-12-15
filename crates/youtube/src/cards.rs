//! The cards the import dialog shows for a YouTube Music or YouTube link: one request for a
//! playlist's, an album's or a song's header, and no song lookups. The app's own playlist read
//! swaps every music video row for its song with a search, which a card never needs.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use music::features::{ListCard, ListCards};
use music::{Gone, MusicApi as _};

use crate::client::YouTubeClient;
use crate::wire;

/// The import cards of one YouTube session, signed in or not.
pub(crate) struct Cards {
    client: Arc<YouTubeClient>,
}

impl Cards {
    pub(crate) fn new(client: Arc<YouTubeClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl ListCards for Cards {
    /// One browse request.
    async fn playlist_card(&self, id: &str) -> Result<ListCard> {
        let page = self.client.api().playlist_page(id).await.map_err(missing)?;
        let empty = page.tracks.is_empty() && page.continuation.is_none();
        let playlist = page.playlist;
        Ok(ListCard {
            artwork: wire::cover(&playlist.thumbnails),
            name: playlist.title,
            owner: playlist.author.filter(|owner| !owner.is_empty()),
            expected: playlist.track_count.filter(|count| *count > 0),
            empty,
        })
    }

    /// One browse request.
    async fn album_card(&self, id: &str) -> Result<ListCard> {
        let detail = self.client.api().album(id).await.map_err(missing)?;
        let empty = detail.tracks.is_empty();
        let album = wire::album_detail(detail).album;
        Ok(ListCard {
            name: album.name,
            owner: Some(album.artists).filter(|artists| !artists.is_empty()),
            artwork: album.cover,
            expected: Some(album.track_count).filter(|count| *count > 0),
            empty,
        })
    }

    /// One player request.
    async fn song_card(&self, id: &str) -> Result<ListCard> {
        let track = self.client.track(id).await.map_err(missing)?;
        Ok(ListCard {
            name: track.name.to_string(),
            owner: Some(track.artists.to_string()).filter(|artists| !artists.is_empty()),
            artwork: track.cover.map(|cover| cover.to_string()),
            expected: Some(1),
            empty: false,
        })
    }
}

/// Marks an answer with no header, or a 404, as a list or song YouTube does not have for a
/// guest: it is private or missing. Any other failure stays as it was, so it can be tried again.
fn missing(error: anyhow::Error) -> anyhow::Error {
    match headless(&format!("{error:#}")) {
        true => error.context(Gone),
        false => error,
    }
}

/// Whether an error's text says YouTube answered without the page's header or details, which it
/// does for a private or missing list or video, or answered 404.
fn headless(text: &str) -> bool {
    text.contains("response has no header")
        || text.contains("has no video details")
        || text.contains("(404 Not Found)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_with_no_header_is_a_missing_list_and_anything_else_is_tried_again() {
        let headerless = missing(anyhow::anyhow!("playlist response has no header"));
        assert!(Gone::of(&headerless));
        assert!(Gone::of(&missing(anyhow::anyhow!(
            "player response has no video details"
        ))));
        assert!(!Gone::of(&missing(anyhow::anyhow!("server answered 502"))));
    }
}
