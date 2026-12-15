//! Spotify playlists, albums and songs, read as an anonymous visitor of its web player.
//!
//! The embed page hands every visitor an anonymous token and the first 100 rows. With that
//! token the web player's own paged query reads the whole list, and its per-song metadata adds
//! the ISRC, exact length and credits with roles. The query's id is read from the web player's
//! script at run time. When the query cannot be used, the embed and the server-rendered page
//! still give the first 100 rows and the list's length, and the read says it is partial.

mod links;
mod parse;

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use music::import::{
    ListKind, Preview, Recognised, RetrieveError, Retrieved, Shortfall, Source, SourceKind,
    SourceRecording, SourceRef,
};
use reqwest::{StatusCode, Url};
use serde::Deserialize;

use crate::http::{Answer, Http};
use crate::read;
use parse::{Embed, Listing};

const OPEN: &str = "https://open.spotify.com";
const QUERY: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const METADATA: &str = "https://spclient.wg.spotify.com/metadata/4/track";
/// Requests start at least this far apart: about five a second.
const GAP: Duration = Duration::from_millis(200);
/// Rows asked for per page of the web player's query.
const PAGE: u32 = 100;
/// Metadata requests in flight at once. They still start [`GAP`] apart.
const IN_FLIGHT: usize = 4;
/// The most rows an embed page lists.
const EMBED_LIMIT: usize = 100;
/// Metadata failures in a row after which the rest of a list is left without it.
const METADATA_GIVE_UP: usize = 8;

/// Reads Spotify as an anonymous web-player visitor.
pub struct Spotify {
    http: Http,
    /// The web player's query ids, read once from its script and kept for the process.
    queries: Mutex<Option<Queries>>,
}

/// The persisted-query ids of the web player's list queries.
#[derive(Clone)]
struct Queries {
    playlist: String,
    album: String,
}

/// Why the full route stopped, and what it read before it did.
struct Stopped {
    rows: Vec<SourceRecording>,
    total: Option<u32>,
    error: RetrieveError,
}

/// What Spotify's oEmbed answers: the list's name and cover.
#[derive(Deserialize)]
struct Card {
    title: String,
    #[serde(default)]
    thumbnail_url: Option<String>,
}

impl Spotify {
    /// Sends every request through `client`, about five a second.
    pub fn new(client: reqwest::Client) -> Self {
        Self::paced(client, GAP)
    }

    /// Like [`Spotify::new`], with requests at least `gap` apart, for checks that must go slower.
    pub fn paced(client: reqwest::Client, gap: Duration) -> Self {
        Self {
            http: Http::new(client, gap.max(GAP)),
            queries: Mutex::new(None),
        }
    }

    async fn embed(&self, source: &SourceRef) -> Result<Embed, RetrieveError> {
        let url = format!("{OPEN}/embed/{}/{}", kind(source.list), source.id);
        let answer = self.http.get(&url, &[]).await?;
        match answer.status {
            StatusCode::NOT_FOUND => Err(RetrieveError::NotFound),
            status if !status.is_success() => Err(refused(status)),
            _ => parse::embed(&answer.body),
        }
    }

    /// The server-rendered page of a list, which names the web player's script and holds the
    /// list's length and first rows.
    async fn page(&self, source: &SourceRef) -> Result<String, RetrieveError> {
        let url = format!("{OPEN}/{}/{}", kind(source.list), source.id);
        let answer = self.http.get(&url, &[]).await?;
        match answer.status {
            StatusCode::NOT_FOUND => Err(RetrieveError::NotFound),
            status if !status.is_success() => Err(refused(status)),
            _ => Ok(answer.body),
        }
    }

    /// The web player's query ids, read from the script `page` names unless already known.
    async fn queries(&self, page: &str) -> Result<Queries, RetrieveError> {
        if let Some(known) = self.queries.lock().ok().and_then(|known| known.clone()) {
            return Ok(known);
        }
        let script = parse::script(page).ok_or(RetrieveError::Changed)?;
        let answer = self.http.get(&script, &[]).await?;
        if !answer.status.is_success() {
            return Err(refused(answer.status));
        }
        let queries = Queries {
            playlist: parse::query_id(&answer.body, "queryPlaylist")
                .ok_or(RetrieveError::Changed)?,
            album: parse::query_id(&answer.body, "queryAlbum").ok_or(RetrieveError::Changed)?,
        };
        if let Ok(mut known) = self.queries.lock() {
            *known = Some(queries.clone());
        }
        Ok(queries)
    }

    fn forget_queries(&self) {
        if let Ok(mut known) = self.queries.lock() {
            *known = None;
        }
    }

    /// Asks the web player's query for one page of `source` from `offset`.
    async fn query(
        &self,
        source: &SourceRef,
        queries: &Queries,
        token: &str,
        offset: u32,
    ) -> Result<Listing, RetrieveError> {
        let (operation, id) = match source.list {
            ListKind::Album => ("queryAlbum", &queries.album),
            _ => ("queryPlaylist", &queries.playlist),
        };
        let body = serde_json::json!({
            "operationName": operation,
            "variables": {
                "uri": format!("spotify:{}:{}", kind(source.list), source.id),
                "offset": offset,
                "limit": PAGE,
            },
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": id } },
        });
        let bearer = format!("Bearer {token}");
        let answer = self
            .http
            .post_json(QUERY, &[("Authorization", &bearer)], &body)
            .await?;
        match answer.status {
            // a query id Spotify no longer knows
            StatusCode::PRECONDITION_FAILED => Err(RetrieveError::Changed),
            status if !status.is_success() => Err(refused(status)),
            _ => match source.list {
                ListKind::Album => parse::album_query(&answer.body),
                _ => parse::playlist_query(&answer.body),
            },
        }
    }

    /// Reads every page of `source` through the web player's query. The loop ends only when a
    /// page names no next one, or on an error, which comes back with the rows read before it.
    async fn full(
        &self,
        source: &SourceRef,
        page: &str,
        token: &str,
    ) -> Result<(Listing, Vec<SourceRecording>), Stopped> {
        let stopped = |rows, total, error| Stopped { rows, total, error };
        let mut queries = self
            .queries(page)
            .await
            .map_err(|error| stopped(Vec::new(), None, error))?;
        let mut rows = Vec::new();
        let mut total = None;
        let mut head: Option<Listing> = None;
        let mut renewed = false;
        let mut offset = 0;
        loop {
            let listing = match self.query(source, &queries, token, offset).await {
                Ok(listing) => listing,
                // the ids rotate with Spotify's releases, so a stale one is read again once
                Err(RetrieveError::Changed) if !renewed && rows.is_empty() => {
                    renewed = true;
                    self.forget_queries();
                    queries = self
                        .queries(page)
                        .await
                        .map_err(|error| stopped(Vec::new(), None, error))?;
                    continue;
                }
                Err(error) => return Err(stopped(rows, total, error)),
            };
            total = listing.total.or(total);
            let next = listing.next;
            if listing.rows.is_empty() && next.is_some() {
                return Err(stopped(rows, total, RetrieveError::Changed));
            }
            let mut listing = listing;
            rows.append(&mut listing.rows);
            head.get_or_insert(listing);
            match next {
                None => break,
                Some(_) if rows.len() >= read::MAX_SONGS => break,
                // the next page must start past this one, or the loop could never end
                Some(next) if next <= offset => {
                    return Err(stopped(rows, total, RetrieveError::Changed));
                }
                Some(next) => offset = next,
            }
        }
        let mut head = head.ok_or_else(|| stopped(Vec::new(), None, RetrieveError::Changed))?;
        head.total = total;
        Ok((head, rows))
    }

    /// Adds each song's metadata, its ISRC above all, to `rows`. A song whose metadata cannot be
    /// read keeps what the list gave; after many failures in a row the rest is left as it is.
    async fn enrich(&self, rows: &mut [SourceRecording], token: &str) {
        let bearer = format!("Bearer {token}");
        let headers = [
            ("Authorization", bearer.as_str()),
            ("Accept", "application/json"),
        ];
        let wanted: Vec<(usize, String)> = rows
            .iter()
            .enumerate()
            .filter_map(|(at, row)| {
                let id = row.id.as_ref()?;
                Some((
                    at,
                    format!("{METADATA}/{}?market=from_token", parse::gid(&id.id)?),
                ))
            })
            .collect();
        let mut answers = futures::stream::iter(wanted)
            .map(|(at, url)| {
                let headers = &headers;
                async move { (at, self.http.get(&url, headers).await) }
            })
            .buffered(IN_FLIGHT);
        let mut failures = 0;
        while let Some((at, answer)) = answers.next().await {
            let read = match answer {
                Ok(Answer { status, body }) if status.is_success() => {
                    parse::enrich(&mut rows[at], &body)
                }
                Ok(Answer { status, .. }) => {
                    log::warn!("import: spotify metadata answered {status}");
                    false
                }
                Err(error) => {
                    log::warn!("import: spotify metadata failed: {error}");
                    false
                }
            };
            failures = match read {
                true => 0,
                false => failures + 1,
            };
            if failures >= METADATA_GIVE_UP {
                log::warn!("import: spotify metadata keeps failing, leaving the rest without it");
                break;
            }
        }
    }

    async fn list(&self, source: &SourceRef) -> Result<Retrieved, RetrieveError> {
        let embed = self.embed(source).await?;
        let page = self.page(source).await;
        let token = embed.token.clone();
        let full = match (&page, &token) {
            (Ok(page), Some(token)) => Some(self.full(source, page, token).await),
            _ => None,
        };
        let (name, owner, artwork, expected, mut rows, short) = match full {
            Some(Ok((head, rows))) => {
                let short = match rows.len() >= read::MAX_SONGS {
                    true => Shortfall::SourceLimit,
                    false => Shortfall::PageFailed,
                };
                // the loop ended on the list's own end, so without a stated length the rows are it
                let total = head.total.or_else(|| u32::try_from(rows.len()).ok());
                (
                    head.name,
                    head.owner.or(embed.owner),
                    head.artwork.or(embed.artwork),
                    total,
                    rows,
                    short,
                )
            }
            failed => {
                let (got, total, why) = match failed {
                    Some(Err(stopped)) => {
                        log::warn!("import: spotify's full route stopped: {}", stopped.error);
                        if let RetrieveError::RateLimited { .. } | RetrieveError::NotFound =
                            stopped.error
                            && stopped.rows.is_empty()
                        {
                            return Err(stopped.error);
                        }
                        let why = match stopped.error {
                            RetrieveError::Changed => Shortfall::Changed,
                            _ => Shortfall::PageFailed,
                        };
                        (stopped.rows, stopped.total, why)
                    }
                    _ => (Vec::new(), None, Shortfall::SourceLimit),
                };
                let listing = page
                    .as_ref()
                    .ok()
                    .and_then(|page| parse::page(page, &uri(source)).ok());
                let total = total.or_else(|| listing.as_ref().and_then(|listing| listing.total));
                let rows = longest(got, listing.map(|listing| listing.rows), embed.rows);
                // an embed shorter than its limit is the whole list; at the limit with no stated
                // length, nothing can tell a whole list from a cut one
                let total = total.or_else(|| {
                    (rows.len() < EMBED_LIMIT).then(|| u32::try_from(rows.len()).ok())?
                });
                if total.is_none() {
                    return Err(RetrieveError::Changed);
                }
                (embed.name, embed.owner, embed.artwork, total, rows, why)
            }
        };
        for (at, row) in rows.iter_mut().enumerate() {
            row.position = at as u32;
        }
        if let Some(token) = &token {
            self.enrich(&mut rows, token).await;
        }
        Ok(Retrieved {
            completeness: read::completeness(rows.len(), expected, short),
            name,
            owner,
            artwork,
            expected,
            entries: rows,
        })
    }

    async fn track(&self, source: &SourceRef) -> Result<Retrieved, RetrieveError> {
        let embed = self.embed(source).await?;
        let mut rows = embed.rows;
        if rows.len() != 1 {
            return Err(RetrieveError::Changed);
        }
        if let Some(token) = &embed.token {
            self.enrich(&mut rows, token).await;
        }
        let song = &rows[0];
        Ok(Retrieved {
            name: song.title.clone(),
            owner: song.primary().map(str::to_owned),
            artwork: song.artwork.clone().or(embed.artwork),
            expected: Some(1),
            completeness: read::completeness(1, Some(1), Shortfall::SourceLimit),
            entries: rows,
        })
    }
}

#[async_trait]
impl Source for Spotify {
    fn kind(&self) -> SourceKind {
        SourceKind::Spotify
    }

    fn recognise(&self, url: &Url) -> Option<Recognised> {
        links::recognise(url)
    }

    /// The name and cover from oEmbed, Spotify's published card, and the owner and length from
    /// the server-rendered page when it can be read.
    async fn preview(&self, source: &SourceRef) -> Result<Preview, RetrieveError> {
        let target = format!("{OPEN}/{}/{}", kind(source.list), source.id);
        let url = Url::parse_with_params(&format!("{OPEN}/oembed"), [("url", target)])
            .map_err(|_| RetrieveError::Changed)?;
        let answer = self.http.get(url.as_str(), &[]).await?;
        let card: Card = match answer.status {
            StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => return Err(RetrieveError::NotFound),
            status if !status.is_success() => return Err(refused(status)),
            _ => serde_json::from_str(&answer.body).map_err(|_| RetrieveError::Changed)?,
        };
        let (owner, expected) = match source.list {
            ListKind::Track => (None, Some(1)),
            _ => match self
                .page(source)
                .await
                .and_then(|page| parse::page(&page, &uri(source)))
            {
                Ok(listing) => (listing.owner, listing.total),
                Err(error) => {
                    log::warn!("import: no spotify page for the preview: {error}");
                    (None, None)
                }
            },
        };
        Ok(Preview {
            kind: SourceKind::Spotify,
            list: source.list,
            name: card.title,
            owner,
            artwork: card.thumbnail_url,
            expected,
        })
    }

    async fn retrieve(&self, source: &SourceRef) -> Result<Retrieved, RetrieveError> {
        match source.list {
            ListKind::Playlist | ListKind::Album => self.list(source).await,
            ListKind::Track => self.track(source).await,
            ListKind::Likes => Err(RetrieveError::NotFound),
        }
    }
}

/// The word Spotify's addresses use for a kind of list.
fn kind(list: ListKind) -> &'static str {
    match list {
        ListKind::Album => "album",
        ListKind::Track => "track",
        ListKind::Playlist | ListKind::Likes => "playlist",
    }
}

fn uri(source: &SourceRef) -> String {
    format!("spotify:{}:{}", kind(source.list), source.id)
}

/// The error a refusing status stands for.
fn refused(status: StatusCode) -> RetrieveError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => RetrieveError::Changed,
        StatusCode::NOT_FOUND => RetrieveError::NotFound,
        _ => RetrieveError::Offline,
    }
}

/// The longest run of rows the routes read, each extended by the next where it stops: the
/// paged query's, then the page's first 30 with albums, then the embed's up to 100. Rows of
/// the same place name the same song, so a shorter list only fills in past the longer's end.
fn longest(
    query: Vec<SourceRecording>,
    page: Option<Vec<SourceRecording>>,
    embed: Vec<SourceRecording>,
) -> Vec<SourceRecording> {
    let mut rows = query;
    for more in [page.unwrap_or_default(), embed] {
        if more.len() > rows.len() {
            // the embed knows exact lengths and explicit flags, the page knows albums, so a row
            // both have keeps the album the page gave
            let mut more = more;
            for (row, extra) in rows.iter().zip(more.iter_mut()) {
                if row.id == extra.id && extra.album.is_none() {
                    extra.album.clone_from(&row.album);
                }
            }
            rows = more;
        }
    }
    rows
}
