//! Deezer as an enrichment catalog: the length and canonical title of a recording by its ISRC,
//! or the length, ISRC, album and year of the one search hit whose artist, title and length
//! agree with the source.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use music::import::enrich::{self, Catalog, EnrichError, Enricher, Enrichment, Found, How};
use music::import::{Isrc, RetrieveError, SourceRecording};
use reqwest::Url;

use super::{API, Deezer, Page, Row};
use crate::read;

/// How many search hits are weighed. The one wanted is nearly always among the first few.
const HITS: &str = "10";

/// Looks recordings up on Deezer's public API, through the reader's own pace, retries and
/// error handling.
///
/// What leaves the machine, as the query of a GET to `api.deezer.com` with a generic
/// User-Agent: for a recording with an ISRC, that ISRC alone (`/track/isrc:<code>`); without
/// one, the recording's title and main artist (`/search/track?q=artist:"…" track:"…"`), then
/// the Deezer id of the hit taken (`/track/<id>`) for its release year. Nothing about the list,
/// its name or the person importing it is sent.
pub struct DeezerEnricher {
    deezer: Arc<Deezer>,
}

impl DeezerEnricher {
    /// Asks Deezer through `deezer`, so lookups share its pace with the reads it makes.
    pub fn new(deezer: Arc<Deezer>) -> Self {
        Self { deezer }
    }

    /// The recording Deezer holds under `isrc`. Deezer picks one of the releases carrying the
    /// code, not necessarily the first, so its album and year are left out.
    async fn by_isrc(&self, isrc: &Isrc) -> Result<Found, EnrichError> {
        let row: Row = self
            .deezer
            .fetch(&format!("/track/isrc:{isrc}"))
            .await
            .map_err(failure)?;
        Ok(Found {
            how: How::Isrc,
            id: row.id.to_string(),
            artists: artists(&row),
            title: Some(row.title.clone()),
            duration: length(&row),
            isrc: row.isrc.as_deref().and_then(Isrc::new),
            album: None,
            year: None,
        })
    }

    /// The one search hit that [`enrich::agrees`] with `source`, closest in length when several
    /// do, with its year read from the song itself.
    async fn by_search(&self, source: &SourceRecording) -> Result<Found, EnrichError> {
        let Some(primary) = source.primary() else {
            return Err(EnrichError::NotFound);
        };
        let query = format!(
            "artist:\"{}\" track:\"{}\"",
            quoted(primary),
            quoted(&source.title)
        );
        let url = Url::parse_with_params(
            &format!("{API}/search/track"),
            &[("q", query.as_str()), ("limit", HITS)],
        )
        .map_err(|_| EnrichError::Refused)?;
        let path = format!("/search/track?{}", url.query().unwrap_or_default());
        let page: Page = self.deezer.fetch(&path).await.map_err(failure)?;
        let hit = pick(source, page.data).ok_or(EnrichError::NotFound)?;
        let year = match self
            .deezer
            .fetch::<Row>(&format!("/track/{}", hit.id))
            .await
        {
            Ok(detail) => year(&detail),
            Err(RetrieveError::NotFound) => None,
            Err(error) => return Err(failure(error)),
        };
        Ok(Found {
            how: How::Search,
            id: hit.id.to_string(),
            title: Some(hit.title.clone()),
            artists: artists(&hit),
            duration: length(&hit),
            isrc: hit.isrc.as_deref().and_then(Isrc::new),
            album: hit.album.as_ref().and_then(|album| album.title.clone()),
            year: year.or_else(|| self::year(&hit)),
        })
    }
}

#[async_trait]
impl Enricher for DeezerEnricher {
    fn catalog(&self) -> Catalog {
        Catalog::Deezer
    }

    async fn enrich(&self, recording: &SourceRecording) -> Result<Enrichment, EnrichError> {
        let found = match &recording.isrc {
            Some(isrc) => self.by_isrc(isrc).await?,
            None => self.by_search(recording).await?,
        };
        Ok(Enrichment {
            catalog: Catalog::Deezer,
            recording: Some(found),
            artist: None,
        })
    }
}

/// What a reader's error means to an enricher. A list-only kind cannot come from a song lookup,
/// so it is read as a refusal rather than as nothing found.
fn failure(error: RetrieveError) -> EnrichError {
    match error {
        RetrieveError::NotFound => EnrichError::NotFound,
        RetrieveError::RateLimited { retry_after } => EnrichError::RateLimited { retry_after },
        RetrieveError::Offline => EnrichError::Offline,
        RetrieveError::Changed => EnrichError::Changed,
        RetrieveError::Private | RetrieveError::LinkDead | RetrieveError::TooLarge { .. } => {
            EnrichError::Refused
        }
    }
}

/// The hit that agrees with `source`, the closest in length when several do and the first
/// Deezer ranks among equals.
fn pick(source: &SourceRecording, hits: Vec<Row>) -> Option<Row> {
    hits.into_iter()
        .filter(|hit| enrich::agrees(source, &hit.title, &hit.artist.name, length(hit)))
        .min_by_key(|hit| match (source.duration, length(hit)) {
            (Some(said), Some(found)) => said.abs_diff(found),
            _ => Duration::ZERO,
        })
}

/// A row's length, when Deezer gave one.
fn length(row: &Row) -> Option<Duration> {
    row.duration
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
}

/// A row's credited artists, main artist first.
fn artists(row: &Row) -> Vec<String> {
    let mut names = vec![row.artist.name.clone()];
    for contributor in &row.contributors {
        if !names.contains(&contributor.name) {
            names.push(contributor.name.clone());
        }
    }
    names
}

/// The year a song came out, from its own date or its album's.
fn year(row: &Row) -> Option<i32> {
    row.release_date
        .as_deref()
        .or_else(|| {
            row.album
                .as_ref()
                .and_then(|album| album.release_date.as_deref())
        })
        .and_then(read::year)
}

/// `text` safe inside a quoted term of Deezer's advanced search.
fn quoted(text: &str) -> String {
    text.replace('"', " ")
}

#[cfg(test)]
mod tests {
    use music::import::Credit;

    use super::*;

    fn hits(body: &str) -> Vec<Row> {
        serde_json::from_str::<Page>(body).unwrap().data
    }

    const SEARCH: &str = r#"{"data":[
        {"id":1,"title":"One More Time (Radio Edit)","duration":232,"isrc":"GBDUW0000051",
         "artist":{"id":27,"name":"Daft Punk"},"album":{"id":9,"title":"One More Time"}},
        {"id":2,"title":"One More Time","duration":330,"isrc":"GBDUW0000052",
         "artist":{"id":27,"name":"Daft Punk"},"album":{"id":8,"title":"Alive 2007"}},
        {"id":3,"title":"One More Time","duration":320,"isrc":"GBDUW0000053",
         "artist":{"id":27,"name":"Daft Punk"},"album":{"id":302,"title":"Discovery"}},
        {"id":4,"title":"One More Time","duration":320,"isrc":"XXDUW0000053",
         "artist":{"id":5,"name":"Daft Punk Tribute Band"},"album":{"id":7,"title":"Covers"}}
    ],"total":4}"#;

    fn source(duration: Option<u64>) -> SourceRecording {
        let mut source = SourceRecording::new(0, "One More Time");
        source.artists = vec![Credit::primary("Daft Punk")];
        source.duration = duration.map(Duration::from_secs);
        source
    }

    #[test]
    fn the_hit_taken_agrees_and_is_the_closest_in_length() {
        let hit = pick(&source(Some(321)), hits(SEARCH)).unwrap();
        assert_eq!(hit.id, 3);
        let hit = pick(&source(Some(331)), hits(SEARCH)).unwrap();
        assert_eq!(hit.id, 2);
        assert!(pick(&source(Some(200)), hits(SEARCH)).is_none());
    }

    #[test]
    fn without_a_length_the_first_agreeing_hit_is_taken() {
        let hit = pick(&source(None), hits(SEARCH)).unwrap();
        assert_eq!(hit.id, 2);
        let mut other = source(None);
        other.artists = vec![Credit::primary("Someone Else")];
        assert!(pick(&other, hits(SEARCH)).is_none());
    }

    #[test]
    fn a_failed_lookup_is_never_read_as_nothing_found() {
        assert_eq!(failure(RetrieveError::Offline), EnrichError::Offline);
        assert_eq!(failure(RetrieveError::Changed), EnrichError::Changed);
        assert_eq!(failure(RetrieveError::Private), EnrichError::Refused);
        assert_eq!(
            failure(RetrieveError::RateLimited { retry_after: None }),
            EnrichError::RateLimited { retry_after: None }
        );
        assert_eq!(failure(RetrieveError::NotFound), EnrichError::NotFound);
    }

    #[test]
    fn a_quote_cannot_end_a_search_term() {
        assert_eq!(quoted("Song \"Live\""), "Song  Live ");
    }
}
