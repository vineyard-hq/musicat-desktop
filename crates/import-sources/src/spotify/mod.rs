//! Spotify playlists, albums and songs, read as an anonymous visitor of its web player.
//!
//! The embed page hands every visitor an anonymous token and the first 100 rows. With that
//! token the web player's own paged query reads the whole list, 100 rows a request, each row
//! with its title, artists, album, length in seconds and explicit flag. The query's id is read
//! from the web player's script at run time. When the query cannot be used, the embed and the
//! server-rendered page still give the first 100 rows and the list's length, and the read says
//! it is partial.
//!
//! A song's own metadata adds its ISRC, exact length and credits with roles, at a request per
//! song. A read never asks for it; [`Details`] does, for the few songs an import could not decide
//! from the list alone.

mod links;
mod parse;

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use music::import::{
    Details, Explicit, ListKind, Preview, Recognised, RetrieveError, Retrieved, Shortfall, Source,
    SourceKind, SourceRecording, SourceRef,
};
use reqwest::{StatusCode, Url};
use serde::Deserialize;

use crate::http::Http;
use crate::read;
use parse::{Embed, Listing};

const OPEN: &str = "https://open.spotify.com";
const QUERY: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const METADATA: &str = "https://spclient.wg.spotify.com/metadata/4/track";
/// Requests start at least this far apart: about five a second.
const GAP: Duration = Duration::from_millis(200);
/// Rows asked for per page of the web player's query.
const PAGE: u32 = 100;

/// Reads Spotify as an anonymous web-player visitor.
pub struct Spotify {
    http: Http,
    /// The web player's query ids, read once from its script and kept for the process.
    queries: Mutex<Option<Queries>>,
    /// The anonymous token the last embed page handed out, kept for [`Details`].
    token: Mutex<Option<String>>,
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
            token: Mutex::new(None),
        }
    }

    /// How many requests this reader sent, retries included.
    pub fn sent(&self) -> u64 {
        self.http.sent()
    }

    /// The embed page of `source`, keeping the token it hands out. Nothing is sent once `stop`
    /// is set.
    async fn embed(
        &self,
        source: &SourceRef,
        stop: Option<&AtomicBool>,
    ) -> Result<Embed, RetrieveError> {
        let url = format!("{OPEN}/embed/{}/{}", kind(source.list), source.id);
        let answer = self.http.get_until(&url, &[], stop).await?;
        let embed = match answer.status {
            StatusCode::NOT_FOUND => Err(RetrieveError::NotFound),
            status if !status.is_success() => Err(refused(status)),
            _ => parse::embed(&answer.body),
        }?;
        if let (Some(token), Ok(mut kept)) = (&embed.token, self.token.lock()) {
            *kept = Some(token.clone());
        }
        Ok(embed)
    }

    /// The anonymous token, from the last embed page read, or from the embed page of the song
    /// `id` when none was read yet, unless `stop` is set.
    async fn token(&self, id: &str, stop: &AtomicBool) -> Result<String, RetrieveError> {
        if let Some(token) = self.token.lock().ok().and_then(|kept| kept.clone()) {
            return Ok(token);
        }
        let song = SourceRef {
            kind: SourceKind::Spotify,
            list: ListKind::Track,
            id: id.to_owned(),
            region: None,
        };
        self.embed(&song, Some(stop))
            .await?
            .token
            .ok_or(RetrieveError::Changed)
    }

    fn forget_token(&self) {
        if let Ok(mut kept) = self.token.lock() {
            *kept = None;
        }
    }

    /// The server-rendered page of a list, which names the web player's script and holds the
    /// list's length and first rows. Nothing is sent once `stop` is set.
    async fn page(
        &self,
        source: &SourceRef,
        stop: Option<&AtomicBool>,
    ) -> Result<String, RetrieveError> {
        let url = format!("{OPEN}/{}/{}", kind(source.list), source.id);
        let answer = self.http.get_until(&url, &[], stop).await?;
        match answer.status {
            StatusCode::NOT_FOUND => Err(RetrieveError::NotFound),
            status if !status.is_success() => Err(refused(status)),
            _ => Ok(answer.body),
        }
    }

    /// The web player's query ids, read from the script `page` names unless already known.
    /// Nothing is sent once `stop` is set.
    async fn queries(&self, page: &str, stop: &AtomicBool) -> Result<Queries, RetrieveError> {
        if let Some(known) = self.queries.lock().ok().and_then(|known| known.clone()) {
            return Ok(known);
        }
        let script = parse::script(page).ok_or(RetrieveError::Changed)?;
        let answer = self.http.get_until(&script, &[], Some(stop)).await?;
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

    /// Asks the web player's query for one page of `source` from `offset`, unless `stop` is set.
    async fn query(
        &self,
        source: &SourceRef,
        queries: &Queries,
        token: &str,
        offset: u32,
        stop: &AtomicBool,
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
            .post_json(QUERY, &[("Authorization", &bearer)], &body, Some(stop))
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
    /// page names no next one, at [`read::MAX_SONGS`] with more to come, which the answer's flag
    /// says, or on an error, which comes back with the rows read before it. Nothing more is sent
    /// once `stop` is set.
    async fn full(
        &self,
        source: &SourceRef,
        page: &str,
        token: &str,
        stop: &AtomicBool,
    ) -> Result<(Listing, Vec<SourceRecording>, bool), Stopped> {
        let stopped = |rows, total, error| Stopped { rows, total, error };
        let mut queries = self
            .queries(page, stop)
            .await
            .map_err(|error| stopped(Vec::new(), None, error))?;
        let mut rows = Vec::new();
        let mut total = None;
        let mut head: Option<Listing> = None;
        let mut renewed = false;
        let mut offset = 0;
        let mut pages = 0;
        let cut = loop {
            // a list that keeps naming pages past what any read takes is not one Spotify serves
            pages += 1;
            if pages > read::max_pages(PAGE as usize) {
                return Err(stopped(rows, total, RetrieveError::Changed));
            }
            let listing = match self.query(source, &queries, token, offset, stop).await {
                Ok(listing) => listing,
                // the ids rotate with Spotify's releases, so a stale one is read again once
                Err(RetrieveError::Changed) if !renewed && rows.is_empty() => {
                    renewed = true;
                    self.forget_queries();
                    queries = self
                        .queries(page, stop)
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
            let served = listing.rows.len();
            let mut listing = listing;
            rows.append(&mut listing.rows);
            head.get_or_insert(listing);
            match next {
                None => break false,
                // the next page starts right after this one: a gap would skip songs unseen and
                // an overlap read them twice, and either could end in a read that looks whole
                Some(next) if next as usize != offset as usize + served => {
                    return Err(stopped(rows, total, RetrieveError::Changed));
                }
                Some(_) if rows.len() >= read::MAX_SONGS => break true,
                Some(next) => offset = next,
            }
        };
        let mut head = head.ok_or_else(|| stopped(Vec::new(), None, RetrieveError::Changed))?;
        head.total = total;
        Ok((head, rows, cut))
    }

    async fn list(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError> {
        let embed = self.embed(source, Some(stop)).await?;
        let page = self.page(source, Some(stop)).await;
        let token = embed.token.clone();
        let full = match (&page, &token) {
            (Ok(page), Some(token)) => Some(self.full(source, page, token, stop).await),
            _ => None,
        };
        let embedded = embed.rows;
        let (name, owner, artwork, expected, mut rows, (stopped, gap)) = match full {
            Some(Ok((head, mut rows, cut))) => {
                refine(&mut rows, &embedded);
                let stopped = cut.then_some(Shortfall::SourceLimit);
                // a loop that ended on the list's own end read all of it, so without a length the
                // query or the public page states the rows are it
                let stated = page
                    .as_ref()
                    .ok()
                    .and_then(|page| parse::page(page, &uri(source)).ok())
                    .and_then(|listing| listing.total);
                let total = head.total.or(stated).or_else(|| match stopped {
                    Some(_) => None,
                    None => u32::try_from(rows.len()).ok(),
                });
                (
                    head.name,
                    head.owner.or(embed.owner),
                    head.artwork.or(embed.artwork),
                    total,
                    rows,
                    (stopped, Shortfall::PageFailed),
                )
            }
            failed => {
                // a throttled public page is waited out as a throttled query is
                let mut limited = match &page {
                    Err(error @ RetrieveError::RateLimited { .. }) => Some(*error),
                    _ => None,
                };
                let (got, total, why, cut) = match failed {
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
                        if let RetrieveError::RateLimited { .. } = stopped.error {
                            limited = Some(stopped.error);
                        }
                        (stopped.rows, stopped.total, why, true)
                    }
                    _ => (Vec::new(), None, Shortfall::SourceLimit, false),
                };
                let listing = page
                    .as_ref()
                    .ok()
                    .and_then(|page| parse::page(page, &uri(source)).ok());
                let total = total.or_else(|| listing.as_ref().and_then(|listing| listing.total));
                let queried = got.len();
                let rows = longest(got, listing.map(|listing| listing.rows), embedded);
                // the query's rows, cut where it stopped, stay partial however many they are, none
                // included, unless a fallback read more
                let stopped = (cut && rows.len() == queried).then_some(why);
                // a refusal to go on is waited out rather than taken as the list's end, unless a
                // fallback read all the list states it holds
                if let Some(limited) = limited
                    && total.is_none_or(|total| rows.len() < total as usize)
                {
                    return Err(limited);
                }
                // only a count the list states shows a fallback read holds all of it: an embed
                // shorter than its limit may be a list cut short, or one the query had begun
                if total.is_none() {
                    return Err(RetrieveError::Changed);
                }
                (
                    embed.name,
                    embed.owner,
                    embed.artwork,
                    total,
                    rows,
                    (stopped, why),
                )
            }
        };
        for (at, row) in rows.iter_mut().enumerate() {
            row.position = at as u32;
        }
        Ok(Retrieved {
            completeness: read::completeness(rows.len(), expected, stopped, gap),
            name,
            owner,
            artwork,
            expected,
            entries: rows,
        })
    }

    async fn track(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError> {
        let embed = self.embed(source, Some(stop)).await?;
        let rows = embed.rows;
        if rows.len() != 1 {
            return Err(RetrieveError::Changed);
        }
        let song = &rows[0];
        Ok(Retrieved {
            name: song.title.clone(),
            owner: song.primary().map(str::to_owned),
            artwork: song.artwork.clone().or(embed.artwork),
            expected: Some(1),
            completeness: read::completeness(1, Some(1), None, Shortfall::SourceLimit),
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
                .page(source, None)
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

    async fn retrieve(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError> {
        match source.list {
            ListKind::Playlist | ListKind::Album => self.list(source, stop).await,
            ListKind::Track => self.track(source, stop).await,
            ListKind::Likes => Err(RetrieveError::NotFound),
        }
    }

    fn details(&self) -> Option<&dyn Details> {
        Some(self)
    }
}

#[async_trait]
impl Details for Spotify {
    /// The song's own metadata: its ISRC, its length to the millisecond, its credits with their
    /// roles and its album. One request with the token already held; the embed page of the song
    /// first when none is, and once more when the token ran out.
    async fn detail(
        &self,
        recording: &mut SourceRecording,
        stop: &AtomicBool,
    ) -> Result<bool, RetrieveError> {
        let Some(id) = recording
            .id
            .as_ref()
            .filter(|id| id.kind == SourceKind::Spotify)
            .map(|id| id.id.clone())
        else {
            return Ok(false);
        };
        let Some(gid) = parse::gid(&id) else {
            return Ok(false);
        };
        let url = format!("{METADATA}/{gid}?market=from_token");
        let mut renewed = false;
        loop {
            let bearer = format!("Bearer {}", self.token(&id, stop).await?);
            let headers = [
                ("Authorization", bearer.as_str()),
                ("Accept", "application/json"),
            ];
            let answer = self.http.get_until(&url, &headers, Some(stop)).await?;
            match answer.status {
                // an anonymous token lasts about an hour
                StatusCode::UNAUTHORIZED if !renewed => {
                    renewed = true;
                    self.forget_token();
                }
                status if !status.is_success() => return Err(refused(status)),
                _ => return Ok(parse::enrich(recording, &answer.body, &gid)),
            }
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

/// Gives the paged query's rows what the embed knows better of the same songs: the length to the
/// millisecond where the query gives whole seconds, and the explicit flag where the query gives
/// none. Rows are paired by place and kept only when they name the same song.
fn refine(rows: &mut [SourceRecording], embedded: &[SourceRecording]) {
    for (row, embedded) in rows.iter_mut().zip(embedded) {
        if row.id.is_none() || row.id != embedded.id {
            continue;
        }
        if embedded.duration.is_some() {
            row.duration = embedded.duration;
        }
        if row.explicit == Explicit::Unknown {
            row.explicit = embedded.explicit;
        }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::import::Completeness;
    use serde_json::{Value, json};

    use super::*;
    use crate::http::Reply;
    use crate::http::tests::reply;

    const ID: &str = "37i9dQZF1DX4UtSsGT1Sbe";
    /// The most rows an embed page lists.
    const EMBED_LIMIT: usize = 100;

    fn fixture(name: &str) -> String {
        let path = format!("{}/fixtures/spotify/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    /// The embed page of the playlist, listing `count` songs.
    fn embed(count: usize) -> String {
        let html = fixture("embed_playlist.html");
        let marker = r#"type="application/json">"#;
        let start = html.find(marker).unwrap() + marker.len();
        let end = start + html[start..].find("</script>").unwrap();
        let mut data: Value = serde_json::from_str(&html[start..end]).unwrap();
        let list = &mut data["props"]["pageProps"]["state"]["data"]["entity"]["trackList"];
        let first = list[0].clone();
        *list = Value::Array(
            (0..count)
                .map(|at| {
                    let mut row = first.clone();
                    row["uri"] = json!(format!("spotify:track:{at:0>22}"));
                    row
                })
                .collect(),
        );
        format!("{}{}{}", &html[..start], data, &html[end..])
    }

    /// The server-rendered page of the playlist, stating `total` songs or none.
    fn page_counting(total: Option<u32>) -> String {
        page_listing(total, true)
    }

    /// Like [`page_counting`], with the fixture's rows or none.
    fn page_listing(total: Option<u32>, rows: bool) -> String {
        use base64::Engine as _;
        let html = fixture("page_playlist.html");
        let marker = r#"<script id="initialState" type="text/plain">"#;
        let start = html.find(marker).unwrap() + marker.len();
        let end = start + html[start..].find("</script>").unwrap();
        let engine = base64::engine::general_purpose::STANDARD;
        let mut state: Value =
            serde_json::from_slice(&engine.decode(html[start..end].trim()).unwrap()).unwrap();
        let uri = format!("spotify:playlist:{ID}");
        let content = &mut state["entities"]["items"][uri]["content"];
        content["totalCount"] = json!(total);
        if !rows {
            content["items"] = json!([]);
        }
        let state = engine.encode(state.to_string());
        format!("{}{}{}", &html[..start], state, &html[end..])
    }

    /// A page of the web player's query stating `total` songs, with the fixture's three rows or
    /// none, naming the page from `next` when given.
    fn query(total: u32, rows: bool, next: Option<u32>) -> Result<Reply, ()> {
        query_counting(Some(total), rows, next)
    }

    /// Like [`query`], stating no count when `total` is `None`.
    fn query_counting(total: Option<u32>, rows: bool, next: Option<u32>) -> Result<Reply, ()> {
        let mut answer: Value = serde_json::from_str(&fixture("pathfinder_playlist.json")).unwrap();
        let content = &mut answer["data"]["playlistV2"]["content"];
        content["totalCount"] = json!(total);
        content["pagingInfo"]["nextOffset"] = json!(next);
        if !rows {
            content["items"] = json!([]);
        }
        reply(200, &answer.to_string())
    }

    /// A reader whose embed lists `embedded` songs, whose page answers when `page`, and whose
    /// query answers `pages` by offset.
    fn reading(
        embedded: usize,
        page: bool,
        pages: impl Fn(u64) -> Result<Reply, ()> + Send + Sync + 'static,
    ) -> Spotify {
        reading_page(embedded, page.then(|| fixture("page_playlist.html")), pages)
    }

    /// Like [`reading`], with the server-rendered page `page`, or none.
    fn reading_page(
        embedded: usize,
        page: Option<String>,
        pages: impl Fn(u64) -> Result<Reply, ()> + Send + Sync + 'static,
    ) -> Spotify {
        let script = format!(
            r#"a("queryPlaylist","query","{0}"),b("queryAlbum","query","{0}")"#,
            "ab".repeat(32)
        );
        Spotify {
            http: Http::fake(move |asked| {
                let url = asked.url.as_str();
                if url.starts_with(QUERY) {
                    let body: Value = serde_json::from_str(asked.body.as_deref().unwrap()).unwrap();
                    return pages(body["variables"]["offset"].as_u64().unwrap());
                }
                if url.ends_with(".js") {
                    return reply(200, &script);
                }
                if url.contains("/embed/") {
                    return reply(200, &embed(embedded));
                }
                match &page {
                    Some(page) => reply(200, page),
                    None => reply(404, ""),
                }
            }),
            queries: Mutex::new(None),
            token: Mutex::new(None),
        }
    }

    fn playlist() -> SourceRef {
        SourceRef {
            kind: SourceKind::Spotify,
            list: ListKind::Playlist,
            id: ID.to_owned(),
            region: None,
        }
    }

    fn partial(read: &Retrieved) -> bool {
        matches!(read.completeness, Completeness::Partial { .. })
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_through_the_query_is_whole_only_when_every_page_came() {
        let spotify = reading(3, true, |offset| match offset {
            0 => query(6, true, Some(3)),
            _ => query(6, true, None),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert_eq!(read.completeness, Completeness::Whole);
        assert_eq!(read.entries.len(), 6);

        // the last page keeps failing
        let spotify = reading(3, true, |offset| match offset {
            0 => query(6, true, Some(3)),
            _ => reply(500, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);

        // an empty page that names another
        let spotify = reading(3, true, |offset| match offset {
            0 => query(6, true, Some(3)),
            _ => query(6, false, Some(6)),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);

        // an empty first page that names another, stating no songs, while the page and the embed
        // list none either: the list is not read as empty
        let spotify = reading_page(0, Some(page_listing(Some(0), false)), |_| {
            query(0, false, Some(100))
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert!(read.entries.is_empty());

        // the pages end before the count the list states
        let spotify = reading(3, true, |_| query(50, true, None));
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.expected, Some(50));
    }

    #[tokio::test(start_paused = true)]
    async fn a_query_stating_no_count_is_held_to_the_count_the_page_states() {
        let spotify = reading_page(3, Some(page_counting(Some(5))), |_| {
            query_counting(None, true, None)
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.expected, Some(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_next_page_that_skips_or_repeats_rows_is_never_whole() {
        // three rows from offset 0, then a page named at 5 (a gap) or at 2 (an overlap); no count
        // is stated anywhere, so a read taken as whole would hide the skipped or repeated rows
        for next in [5, 2] {
            let spotify = reading_page(3, Some(page_counting(None)), move |offset| match offset {
                0 => query_counting(None, true, Some(next)),
                _ => query_counting(None, true, None),
            });
            let read = spotify.retrieve(&playlist(), &AtomicBool::new(false)).await;
            assert!(
                !matches!(&read, Ok(read) if read.completeness == Completeness::Whole),
                "{next}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_throttled_later_page_is_waited_out_rather_than_read_as_partial() {
        let spotify = reading(3, true, |offset| match offset {
            0 => query(6, true, Some(3)),
            _ => reply(429, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert!(
            matches!(read, Some(RetrieveError::RateLimited { .. })),
            "{read:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_throttle_is_waited_out_when_no_count_shows_the_list_whole() {
        // a later page is throttled and nothing states how many songs the list holds
        let spotify = reading_page(3, Some(page_counting(None)), |offset| match offset {
            0 => query_counting(None, true, Some(3)),
            _ => reply(429, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert!(
            matches!(read, Some(RetrieveError::RateLimited { .. })),
            "{read:?}"
        );

        // the public page itself is throttled, so only the embed's rows are in hand
        let spotify = Spotify {
            http: Http::fake(|asked| {
                let url = asked.url.as_str();
                if url.contains("/embed/") {
                    return reply(200, &embed(3));
                }
                reply(429, "")
            }),
            queries: Mutex::new(None),
            token: Mutex::new(None),
        };
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert!(
            matches!(read, Some(RetrieveError::RateLimited { .. })),
            "{read:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_embed_alone_is_never_whole_without_a_stated_count() {
        // neither the page nor the query can be read, so nothing states how long the list is,
        // below the embed's limit or at it
        for embedded in [99, EMBED_LIMIT] {
            let spotify = reading(embedded, false, |_| reply(500, ""));
            let read = spotify
                .retrieve(&playlist(), &AtomicBool::new(false))
                .await
                .err();
            assert_eq!(read, Some(RetrieveError::Changed), "{embedded}");
        }

        // the query fails before its first page and the page states no count
        let spotify = reading_page(99, Some(page_counting(None)), |_| reply(500, ""));
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert_eq!(read, Some(RetrieveError::Changed));

        // the same with a count the page states: the embed's rows are partial, out of that count
        let spotify = reading_page(99, Some(page_counting(Some(150))), |_| reply(500, ""));
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.expected, Some(150));

        // and whole when the embed's rows meet the count the page states
        let spotify = reading_page(99, Some(page_counting(Some(99))), |_| reply(500, ""));
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert_eq!(read.completeness, Completeness::Whole);
        assert_eq!(read.entries.len(), 99);
    }

    #[tokio::test(start_paused = true)]
    async fn an_embed_longer_than_a_failed_query_is_whole_only_against_a_stated_count() {
        // the query's first page states no count, then the query fails; the embed holds more
        let spotify = reading_page(50, Some(page_counting(None)), |offset| match offset {
            0 => query_counting(None, true, Some(3)),
            _ => reply(500, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert_eq!(read, Some(RetrieveError::Changed));

        // with a count stated, the embed's rows are partial short of it and whole once they meet it
        let spotify = reading_page(50, Some(page_counting(None)), |offset| match offset {
            0 => query(60, true, Some(3)),
            _ => reply(500, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.expected, Some(60));
        assert_eq!(read.entries.len(), 50);
        let spotify = reading_page(50, Some(page_counting(None)), |offset| match offset {
            0 => query(50, true, Some(3)),
            _ => reply(500, ""),
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert_eq!(read.completeness, Completeness::Whole);
    }

    #[tokio::test(start_paused = true)]
    async fn a_song_s_details_send_nothing_once_stop_is_pressed() {
        let stop = Arc::new(AtomicBool::new(false));
        let pressed = stop.clone();
        // the metadata keeps failing for a passing reason, and Stop is pressed meanwhile
        let spotify = Spotify {
            http: Http::fake(move |_| {
                pressed.store(true, std::sync::atomic::Ordering::Relaxed);
                reply(500, "")
            }),
            queries: Mutex::new(None),
            token: Mutex::new(Some("token".to_owned())),
        };
        let mut song = SourceRecording::new(0, "Song");
        song.id = Some(music::import::RecordingId::new(SourceKind::Spotify, ID));
        let answer = spotify.detail(&mut song, &stop).await;
        assert_eq!(answer, Err(RetrieveError::Offline));
        // the first attempt went, and no retry followed it
        assert_eq!(spotify.sent(), 1);
        // with Stop already pressed, not even the token's embed page is asked for
        let spotify = reading(3, true, |_| reply(500, ""));
        let answer = spotify.detail(&mut song, &stop).await;
        assert_eq!(answer, Err(RetrieveError::Offline));
        assert_eq!(spotify.sent(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_read_sends_no_page_once_stop_is_pressed() {
        let stop = Arc::new(AtomicBool::new(false));
        let pressed = stop.clone();
        // Stop is pressed while the first page comes in, and the page names another
        let spotify = reading(3, true, move |offset| {
            pressed.store(true, std::sync::atomic::Ordering::Relaxed);
            query(6, true, Some(u32::try_from(offset).unwrap() + 3))
        });
        let _ = spotify.retrieve(&playlist(), &stop).await;
        // the embed, the page, the script and the first page, and no page after it
        assert_eq!(spotify.sent(), 4);
        // with Stop already pressed, nothing at all is asked for
        let spotify = reading(3, true, |_| query(6, true, None));
        let read = spotify.retrieve(&playlist(), &stop).await.err();
        assert_eq!(read, Some(RetrieveError::Offline));
        assert_eq!(spotify.sent(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_never_stops_naming_pages_stops_at_the_page_cap() {
        let spotify = reading(3, true, |offset| {
            query(u32::MAX, true, Some(u32::try_from(offset).unwrap() + 3))
        });
        let read = spotify
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        // the embed, the page, the script and the capped pages
        assert_eq!(spotify.sent(), 3 + read::max_pages(PAGE as usize) as u64);
    }
}
