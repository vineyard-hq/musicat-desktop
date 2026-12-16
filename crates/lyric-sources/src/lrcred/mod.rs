use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde::Deserialize;
use tokio::time::{Instant, timeout_at};

use lyrics::ttml;
use music::{LyricsHit, LyricsProvider, LyricsQuery};

const SOURCE: &str = lyrics::LRC_RED;
const SEARCH: &str = "https://lrc.red/api/v1";
const TRUST: u32 = 180;
/// A catalogue page or an individual TTML sheet, after HTTP decompression.
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// The most matching sheets one lookup opens, so an unusable or cut-short first sheet falls back
/// to the next match without walking the whole catalogue answer.
const TRIES: usize = 3;
/// lrc.red asks every client to name itself with a link and a contact email.
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop; musicat@vinn.network)"
);

/// The lrc.red catalogue of Apple Music lyrics. Its terms ask every client to name itself with a
/// link and a contact email in the User-Agent.
pub struct LrcRed {
    http: reqwest::Client,
}

impl LrcRed {
    /// Sends every request through `http`, which the app shares between its lyrics sources.
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    /// Searches the catalogue by title, artist and length, narrowed to `album` when given. The
    /// catalogue may name an album edition differently, so a caller can retry without it.
    async fn find(&self, query: &LyricsQuery, album: Option<&str>) -> Result<Vec<Match>> {
        let duration = query.duration.as_secs().to_string();
        let mut params = vec![
            ("track", query.title.as_str()),
            ("artist", query.artist.as_str()),
        ];
        if let Some(album) = album {
            params.push(("album", album));
        }
        if !query.duration.is_zero() {
            params.push(("duration", duration.as_str()));
        }

        let response = self
            .http
            .get(SEARCH)
            .query(&params)
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the apple lyrics catalogue")?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            anyhow::bail!("the apple lyrics catalogue answered with status {status}");
        }
        let found: Found = serde_json::from_slice(&crate::read_limited(response, MAX_BYTES).await?)
            .context("cannot read the apple lyrics catalogue response")?;
        Ok(found.results)
    }

    async fn sheet(&self, url: reqwest::Url) -> Result<String> {
        let response = self
            .http
            .get(url)
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the apple lyrics sheet")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the apple lyrics sheet answered with status {status}");
        }
        let bytes = crate::read_limited(response, MAX_BYTES).await?;
        String::from_utf8(bytes).context("cannot read the apple lyrics sheet")
    }
}

#[derive(Deserialize)]
struct Found {
    #[serde(default)]
    results: Vec<Match>,
}

#[derive(Deserialize)]
struct Match {
    #[serde(default)]
    track_name: String,
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    album_name: String,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    timing_type: String,
    #[serde(rename = "lyricsUrl")]
    lyrics_url: Option<String>,
}

impl Match {
    fn worded(&self) -> bool {
        self.timing_type == "word" || self.timing_type == "syllable"
    }

    /// Whether this is the queried track, judged as the lookup judges the hit built from it,
    /// album included.
    fn is(&self, query: &LyricsQuery) -> bool {
        let album = (!self.album_name.is_empty()).then_some(self.album_name.as_str());
        lyrics::released(
            query,
            &self.track_name,
            &self.artist_name,
            album,
            self.length(),
        )
    }

    fn length(&self) -> Option<Duration> {
        (self.duration > 0).then(|| Duration::from_secs(self.duration))
    }

    /// The hit this match's parsed sheet makes, or `None` when the sheet holds no lyrics.
    fn hit(&self, sheet: ttml::Sheet) -> Option<LyricsHit> {
        if sheet.lyrics.is_empty() {
            return None;
        }
        Some(LyricsHit {
            source: SOURCE,
            trust: TRUST,
            lyrics: sheet.lyrics,
            instrumental: false,
            title: self.track_name.clone(),
            artist: self.artist_name.clone(),
            album: (!self.album_name.is_empty()).then(|| self.album_name.clone()),
            duration: self.length(),
            writers: sheet.writers,
            candidate: None,
        })
    }
}

#[async_trait]
impl LyricsProvider for LrcRed {
    fn name(&self) -> &'static str {
        SOURCE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        self.lookup(query, None).await
    }

    async fn search_until(&self, query: &LyricsQuery, deadline: Instant) -> Result<Vec<LyricsHit>> {
        self.lookup(query, Some(deadline)).await
    }
}

impl LrcRed {
    /// Try further sheets while leaving time for the worker to return a usable fallback.
    async fn lookup(
        &self,
        query: &LyricsQuery,
        deadline: Option<Instant>,
    ) -> Result<Vec<LyricsHit>> {
        let album = query.album.as_deref().filter(|album| !album.is_empty());
        let mut found = openable(query, self.find(query, album).await?);
        if found.is_empty() && album.is_some() {
            log::debug!("lyrics: apple catalogue found no album match, retrying without the album");
            found = openable(query, self.find(query, None).await?);
        }

        // Keep the fallbacks, but stop downloading as soon as an excellent sheet is in hand.
        let mut hits = Vec::new();
        let mut failure = None;
        let mut improve_until = None;
        for (found, url) in found {
            let fetch = self.sheet(url);
            let result = match improve_until {
                Some(end) => match timeout_at(end, fetch).await {
                    Ok(result) => result,
                    Err(_) => break,
                },
                None => fetch.await,
            };
            let sheet = match result.and_then(|xml| ttml::parse(&xml)) {
                Ok(sheet) => sheet,
                Err(error) => {
                    log::warn!("lyrics: an apple catalogue sheet could not be read");
                    failure = Some(error);
                    continue;
                }
            };
            let Some(hit) = found.hit(sheet) else {
                continue;
            };
            let complete = lyrics::excellent(query, &hit);
            hits.push(hit);
            if complete {
                break;
            }
            if improve_until.is_none()
                && let Some(limit) = deadline
            {
                let Some(end) = improvement_deadline(Instant::now(), limit) else {
                    break;
                };
                improve_until = Some(end);
            }
        }
        match (hits.is_empty(), failure) {
            (true, Some(error)) => Err(error),
            _ => Ok(hits),
        }
    }
}

/// The catalogue matches that are the queried track and carry a sheet, worded ones first and at
/// most [`TRIES`] of them. Mismatches are dropped before the cap so they never take a place.
fn openable(query: &LyricsQuery, found: Vec<Match>) -> Vec<(Match, reqwest::Url)> {
    let mut found: Vec<_> = found
        .into_iter()
        .filter(|found| found.is(query))
        .filter_map(|found| {
            let url = sheet_url(found.lyrics_url.as_deref()?)?;
            Some((found, url))
        })
        .collect();
    found.sort_by_key(|(found, _)| !found.worded());
    found.truncate(TRIES);
    found
}

/// Spend at most half a second improving a fallback, including all remaining candidates.
fn improvement_deadline(now: Instant, limit: Instant) -> Option<Instant> {
    let last = limit.checked_sub(Duration::from_millis(50))?;
    (now < last).then(|| last.min(now + Duration::from_millis(500)))
}

/// The catalogue supplies links, but only its own sheet endpoint is a valid destination.
fn sheet_url(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("lrc.red")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path().starts_with("/s/"))
    .then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn improvement_leaves_time_to_return_the_fallback() {
        let now = Instant::now();
        let later = |ms| now + Duration::from_millis(ms);
        assert_eq!(improvement_deadline(now, later(8000)), Some(later(500)));
        assert_eq!(improvement_deadline(now, later(200)), Some(later(150)));
        assert_eq!(improvement_deadline(now, later(45)), None);
    }

    #[test]
    fn catalogue_cannot_choose_another_destination() {
        for url in [
            "https://example.org/s/a",
            "https://lrc.red.example.org/s/a",
            "https://lrc.red@example.org/s/a",
            "https://user@lrc.red/s/a",
            "https://lrc.red:8443/s/a",
            "http://lrc.red/s/a",
            "https://lrc.red/s/../api/v1",
        ] {
            assert!(sheet_url(url).is_none());
        }
        assert!(sheet_url("https://lrc.red/s/ABC.ttml").is_some());
    }

    fn found(track: &str, artist: &str, timing: &str, url: Option<&str>) -> Match {
        Match {
            track_name: track.to_owned(),
            artist_name: artist.to_owned(),
            album_name: String::new(),
            duration: 200,
            timing_type: timing.to_owned(),
            lyrics_url: url.map(str::to_owned),
        }
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        }
    }

    #[test]
    fn only_matching_sheets_are_opened_worded_first() {
        let picked = openable(
            &query(),
            vec![
                found("Other Song", "Someone", "word", Some("https://lrc.red/s/a")),
                found(
                    "Blinding Lights",
                    "The Weeknd",
                    "line",
                    Some("https://lrc.red/s/b"),
                ),
                found("Blinding Lights", "The Weeknd", "word", None),
                found(
                    "Blinding Lights",
                    "The Weeknd",
                    "syllable",
                    Some("https://lrc.red/s/c"),
                ),
            ],
        );
        let urls: Vec<&str> = picked.iter().map(|(_, url)| url.as_str()).collect();
        assert_eq!(urls, vec!["https://lrc.red/s/c", "https://lrc.red/s/b"]);
    }

    #[test]
    fn a_live_album_match_never_takes_a_place() {
        let on = |album: &str, url: String| Match {
            album_name: album.to_owned(),
            ..found("Blinding Lights", "The Weeknd", "word", Some(&url))
        };
        let many = (0..TRIES)
            .map(|index| {
                on(
                    "Live at SoFi Stadium",
                    format!("https://lrc.red/s/live{index}"),
                )
            })
            .chain([on("After Hours", "https://lrc.red/s/right".to_owned())])
            .collect();
        let picked = openable(&query(), many);
        let urls: Vec<&str> = picked.iter().map(|(_, url)| url.as_str()).collect();
        assert_eq!(urls, vec!["https://lrc.red/s/right"]);
    }

    #[test]
    fn the_fallback_is_bounded() {
        let many = (0..TRIES + 2)
            .map(|index| {
                found(
                    "Blinding Lights",
                    "The Weeknd",
                    "line",
                    Some(&format!("https://lrc.red/s/{index}")),
                )
            })
            .collect();
        assert_eq!(openable(&query(), many).len(), TRIES);
    }

    #[test]
    fn a_native_ttml_sheet_keeps_its_timing_and_credits() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:itunes="http://music.apple.com/lyric-ttml-internal"><head><metadata><iTunesMetadata xmlns="http://music.apple.com/lyric-ttml-internal"><songwriters><songwriter>Abel Tesfaye</songwriter></songwriters></iTunesMetadata></metadata></head><body><div><p begin="10.000" end="12.000"><span begin="10.000" end="10.500">I</span> <span begin="10.500" end="12.000">said</span></p></div></body></tt>"#;
        let sheet = ttml::parse(xml).expect("the sheet parses");
        let hit = found(
            "Blinding Lights",
            "The Weeknd",
            "word",
            Some("https://lrc.red/s/a"),
        )
        .hit(sheet)
        .expect("the sheet holds lyrics");

        assert_eq!(hit.source, SOURCE);
        assert_eq!(hit.trust, TRUST);
        assert!(hit.lyrics.worded());
        assert_eq!(hit.writers, vec!["Abel Tesfaye".to_owned()]);
        assert!(!lyrics::excellent(&query(), &hit));
    }
}
