//! Deezer as an enrichment catalog: the length of a recording by its ISRC, or the length, album
//! and year of the one search hit whose artist, title and length agree with the source. A
//! request is sent only when its answer could fill something the source left out.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use music::import::enrich::{
    self, Catalog, EnrichError, Enricher, Enrichment, Found, How, LENGTH_SLACK,
};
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
/// User-Agent: for a recording with an ISRC and no length, that ISRC alone
/// (`/track/isrc:<code>`); for one without an ISRC that lacks a length, an album or a year, its
/// title and main artist (`/search/track?q=artist:"…" track:"…"`), then, when the source gives
/// no year, the Deezer id of the hit taken (`/track/<id>`) for its release year. Nothing about
/// the list, its name or the person importing it is sent.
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
    async fn by_isrc(&self, isrc: &Isrc, stop: &AtomicBool) -> Result<Found, EnrichError> {
        let row: Row = self
            .deezer
            .fetch_until(&format!("/track/isrc:{isrc}"), Some(stop))
            .await
            .map_err(failure)?;
        Ok(Found {
            how: How::Isrc,
            id: row.id.to_string(),
            duration: length(&row),
            isrc: row.isrc.as_deref().and_then(Isrc::new),
            album: None,
            year: None,
        })
    }

    /// The one search hit that [`enrich::agrees`] with `source`, closest in length when several
    /// do, with its year read from the song itself when the source gives none. Without a length
    /// of the source's, hits that agree on title and artist but not on length are takes that
    /// cannot be told apart, so nothing is taken.
    async fn by_search(
        &self,
        source: &SourceRecording,
        stop: &AtomicBool,
    ) -> Result<Found, EnrichError> {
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
        let page: Page = self
            .deezer
            .fetch_until(&path, Some(stop))
            .await
            .map_err(failure)?;
        let hit = pick(source, page.data).ok_or(EnrichError::NotFound)?;
        let year = match source.year.is_none() && self::year(&hit).is_none() {
            true => match self
                .deezer
                .fetch_until::<Row>(&format!("/track/{}", hit.id), Some(stop))
                .await
            {
                Ok(detail) => year(&detail),
                Err(RetrieveError::NotFound) => None,
                Err(error) => return Err(failure(error)),
            },
            false => None,
        };
        Ok(Found {
            how: How::Search,
            id: hit.id.to_string(),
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

    async fn enrich(
        &self,
        recording: &SourceRecording,
        _names: bool,
        stop: &AtomicBool,
    ) -> Result<Enrichment, EnrichError> {
        let found = match ask(recording) {
            Ask::Isrc(isrc) => self.by_isrc(isrc, stop).await?,
            Ask::Search => self.by_search(recording, stop).await?,
            Ask::Nothing => return Err(EnrichError::NotFound),
        };
        Ok(Enrichment {
            catalog: Catalog::Deezer,
            recording: Some(found),
            artist: None,
        })
    }
}

/// What Deezer is asked about a recording: what could fill a gap the source left.
#[derive(Debug, PartialEq, Eq)]
enum Ask<'a> {
    /// By its ISRC, which gives a length alone.
    Isrc(&'a Isrc),
    /// By title and artist, which gives a length, an album and a year.
    Search,
    /// Nothing Deezer could say would add to the source.
    Nothing,
}

/// What to ask Deezer about `source`. The answer by ISRC gives a length alone, so a source with
/// an ISRC and a length is not asked about; one without an ISRC is searched for only while it
/// lacks a length, an album or a year.
fn ask(source: &SourceRecording) -> Ask<'_> {
    let length = source.duration.is_some_and(|length| !length.is_zero());
    match &source.isrc {
        Some(_) if length => Ask::Nothing,
        Some(isrc) => Ask::Isrc(isrc),
        None if length && source.album.is_some() && source.year.is_some() => Ask::Nothing,
        None => Ask::Search,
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
        RetrieveError::Private | RetrieveError::LinkDead => EnrichError::Refused,
    }
}

/// The hit that agrees with `source`, the closest in length when several do and the first
/// Deezer ranks among equals. A source without a length takes a hit only when every hit that
/// agrees is within [`LENGTH_SLACK`] of the others, since one title can name a studio and a
/// live take whose lengths, albums and years differ.
fn pick(source: &SourceRecording, hits: Vec<Row>) -> Option<Row> {
    let agreeing: Vec<Row> = hits
        .into_iter()
        .filter(|hit| enrich::agrees(source, &hit.title, &hit.artist.name, length(hit)))
        .collect();
    if source.duration.is_none() {
        let lengths: Vec<Duration> = agreeing.iter().filter_map(length).collect();
        let one = lengths.iter().max()?.abs_diff(*lengths.iter().min()?) <= LENGTH_SLACK;
        if !one || lengths.len() < agreeing.len() {
            return None;
        }
    }
    agreeing
        .into_iter()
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

/// The year a song came out, from its own date or, when that says none, such as
/// `0000-00-00`, its album's.
fn year(row: &Row) -> Option<i32> {
    row.release_date
        .as_deref()
        .and_then(read::year)
        .or_else(|| {
            row.album
                .as_ref()
                .and_then(|album| album.release_date.as_deref())
                .and_then(read::year)
        })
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
    fn a_song_dated_with_no_year_takes_its_albums() {
        let row: Row = serde_json::from_str(
            r#"{"id":3,"title":"One More Time","release_date":"0000-00-00",
                "artist":{"id":27,"name":"Daft Punk"},
                "album":{"id":302,"title":"Discovery","release_date":"2001-03-07"}}"#,
        )
        .unwrap();
        assert_eq!(year(&row), Some(2001));
    }

    #[test]
    fn without_a_length_takes_of_different_lengths_give_nothing() {
        // the live take on Alive 2007 and the studio take on Discovery both agree
        assert!(pick(&source(None), hits(SEARCH)).is_none());
        let mut other = source(None);
        other.artists = vec![Credit::primary("Someone Else")];
        assert!(pick(&other, hits(SEARCH)).is_none());
        // one take on two releases is still taken, the first Deezer ranks
        let one_take = r#"{"data":[
            {"id":3,"title":"One More Time","duration":320,
             "artist":{"id":27,"name":"Daft Punk"},"album":{"id":302,"title":"Discovery"}},
            {"id":5,"title":"One More Time","duration":321,
             "artist":{"id":27,"name":"Daft Punk"},"album":{"id":303,"title":"Musique Vol. 1"}}
        ],"total":2}"#;
        assert_eq!(pick(&source(None), hits(one_take)).unwrap().id, 3);
        // a hit with no length cannot show it is the same take
        let unknown = r#"{"data":[
            {"id":3,"title":"One More Time","duration":320,
             "artist":{"id":27,"name":"Daft Punk"},"album":{"id":302,"title":"Discovery"}},
            {"id":6,"title":"One More Time","duration":0,
             "artist":{"id":27,"name":"Daft Punk"},"album":{"id":8,"title":"Alive 2007"}}
        ],"total":2}"#;
        assert!(pick(&source(None), hits(unknown)).is_none());
    }

    #[test]
    fn deezer_is_asked_only_for_what_could_fill_a_gap() {
        let isrc = Isrc::new("GBDUW0000053").unwrap();
        let mut timed = source(Some(320));
        timed.isrc = Some(isrc.clone());
        // a length is all an isrc lookup gives, and the source has one
        assert_eq!(ask(&timed), Ask::Nothing);
        let mut untimed = source(None);
        untimed.isrc = Some(isrc.clone());
        assert_eq!(ask(&untimed), Ask::Isrc(&isrc));
        let mut full = source(Some(320));
        assert_eq!(ask(&full), Ask::Search);
        full.album = Some("Discovery".to_owned());
        assert_eq!(ask(&full), Ask::Search);
        full.year = Some(2001);
        assert_eq!(ask(&full), Ask::Nothing);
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
