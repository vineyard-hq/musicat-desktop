//! Apple Music playlists, albums and songs, read as an anonymous visitor of its web player.
//!
//! The public page of a list names the web player's script, which carries the anonymous token
//! the web player calls Apple's catalog with. Through that catalog a list is read to its end
//! with ISRCs. When the catalog cannot be used, the page itself still lists its rows and their
//! number, and the read says when that is not the whole list.

mod parse;

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use music::import::{
    ListKind, Preview, Recognised, RetrieveError, Retrieved, Shortfall, Source, SourceKind,
    SourceRecording, SourceRef,
};
use music::link;
use reqwest::{StatusCode, Url};

use crate::http::Http;
use crate::read;
use parse::{Catalog, Resource};

const SITE: &str = "https://music.apple.com";
const CATALOG: &str = "https://amp-api.music.apple.com";
/// What every catalog request adds so each song comes with its artists by name.
const WITH_ARTISTS: &str = "include[songs]=artists&fields[artists]=name";
/// The storefront read when a link names none.
const STOREFRONT: &str = "us";
/// Requests start at least this far apart.
const GAP: Duration = Duration::from_millis(250);
/// A token this close to running out is read again.
const TOKEN_MARGIN: u64 = 600;
/// The fewest characters after `pl.` a playlist id has: a user's `u-` and twelve more, an
/// editorial one 32. A shorter one is still being typed and is not asked about.
const PLAYLIST_ID: usize = 12;
/// Rows the catalog serves a page.
const PAGE: usize = 100;
/// What every catalog path starts with. A `next` the catalog names is followed only when it
/// does, so the token is never sent to another host.
const CATALOG_PATH: &str = "/v1/";
/// Hosts whose links name Apple Music lists.
const HOSTS: [&str; 4] = [
    "music.apple.com",
    "geo.music.apple.com",
    "embed.music.apple.com",
    "itunes.apple.com",
];

/// Reads Apple Music as an anonymous web-player visitor.
pub struct AppleMusic {
    http: Http,
    /// The catalog token read from the web player's script, with when it runs out.
    token: Mutex<Option<(String, u64)>>,
}

impl AppleMusic {
    /// Sends every request through `client`, four a second at most.
    pub fn new(client: reqwest::Client) -> Self {
        Self::paced(client, GAP)
    }

    /// Like [`AppleMusic::new`], with requests at least `gap` apart, for checks that go slower.
    pub fn paced(client: reqwest::Client, gap: Duration) -> Self {
        Self {
            http: Http::new(client, gap.max(GAP)),
            token: Mutex::new(None),
        }
    }

    /// How many requests this reader sent, retries included.
    pub fn sent(&self) -> u64 {
        self.http.sent()
    }

    /// The public page of `source`, as the text of its HTML. Nothing is sent once `stop` is set.
    async fn html(
        &self,
        source: &SourceRef,
        stop: Option<&AtomicBool>,
    ) -> Result<String, RetrieveError> {
        let url = format!(
            "{SITE}/{}/{}/{}",
            storefront(source),
            kind(source.list),
            source.id
        );
        let answer = self.http.get_until(&url, &[], stop).await?;
        match answer.status {
            StatusCode::NOT_FOUND | StatusCode::GONE => Err(RetrieveError::NotFound),
            status if !status.is_success() => Err(RetrieveError::Offline),
            _ => Ok(answer.body),
        }
    }

    /// The catalog token, read from the web player's `script` unless a fresh one is known.
    /// Nothing is sent once `stop` is set.
    async fn token(
        &self,
        script: Option<&str>,
        stop: Option<&AtomicBool>,
    ) -> Result<String, RetrieveError> {
        let now = now();
        if let Some((token, expires)) = self.token.lock().ok().and_then(|known| known.clone())
            && expires > now + TOKEN_MARGIN
        {
            return Ok(token);
        }
        let script = script.ok_or(RetrieveError::Changed)?;
        let answer = self.http.get_until(script, &[], stop).await?;
        if !answer.status.is_success() {
            return Err(RetrieveError::Changed);
        }
        let (token, expires) = parse::token(&answer.body, now).ok_or_else(|| {
            log::warn!("import: no apple music token in the web player's script");
            RetrieveError::Changed
        })?;
        if let Ok(mut known) = self.token.lock() {
            *known = Some((token.clone(), expires));
        }
        Ok(token)
    }

    fn forget_token(&self) {
        if let Ok(mut known) = self.token.lock() {
            *known = None;
        }
    }

    /// One catalog request for `path`, which starts with `/v1/`. Nothing is sent once `stop` is
    /// set.
    async fn catalog(
        &self,
        path: &str,
        token: &str,
        stop: Option<&AtomicBool>,
    ) -> Result<Catalog, RetrieveError> {
        let bearer = format!("Bearer {token}");
        let headers = [("Authorization", bearer.as_str()), ("Origin", SITE)];
        let answer = self
            .http
            .get_until(&format!("{CATALOG}{path}"), &headers, stop)
            .await?;
        match answer.status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(RetrieveError::Changed),
            status if status.is_server_error() => Err(RetrieveError::Offline),
            _ => parse::catalog(&answer.body),
        }
    }

    /// Reads the whole of `source` through the catalog, following each page's `next` until a
    /// page names none, or until the most pages a read takes. A `next` that is not a catalog
    /// path is not followed. The flag says the read stopped at [`read::MAX_SONGS`] with more to
    /// come. An error comes back with the songs read before it.
    async fn full(
        &self,
        source: &SourceRef,
        token: &str,
        stop: Option<&AtomicBool>,
    ) -> Result<(Resource, Vec<SourceRecording>, bool), (Vec<SourceRecording>, RetrieveError)> {
        let store = storefront(source);
        let path = match source.list {
            ListKind::Album => format!(
                "/v1/catalog/{store}/albums/{}?include=tracks&{WITH_ARTISTS}",
                source.id
            ),
            ListKind::Track => format!(
                "/v1/catalog/{store}/songs/{}?include=artists&fields[artists]=name",
                source.id
            ),
            _ => format!(
                "/v1/catalog/{store}/playlists/{}?extend=trackCount&include=tracks&{WITH_ARTISTS}",
                source.id
            ),
        };
        let mut head = self
            .catalog(&path, token, stop)
            .await
            .map_err(|error| (Vec::new(), error))?
            .data
            .into_iter()
            .next()
            .ok_or((Vec::new(), RetrieveError::NotFound))?;
        if source.list == ListKind::Track {
            let song = parse::song(&head);
            return Ok((head, vec![song], false));
        }
        let tracks = head
            .relationships
            .tracks
            .take()
            .ok_or((Vec::new(), RetrieveError::Changed))?;
        let mut rows: Vec<SourceRecording> = tracks.data.iter().map(parse::song).collect();
        let mut next = tracks.next;
        let mut pages = 1;
        while let Some(path) = next.take() {
            if rows.len() >= read::MAX_SONGS {
                return Ok((head, rows, true));
            }
            pages += 1;
            if pages > read::max_pages(PAGE) || !path.starts_with(CATALOG_PATH) {
                log::warn!("import: apple music named a next page it does not serve");
                return Err((rows, RetrieveError::Changed));
            }
            let join = match path.contains('?') {
                true => '&',
                false => '?',
            };
            let page = match self
                .catalog(&format!("{path}{join}{WITH_ARTISTS}"), token, stop)
                .await
            {
                Ok(page) => page,
                Err(error) => return Err((rows, error)),
            };
            if page.data.is_empty() && page.next.is_some() {
                return Err((rows, RetrieveError::Changed));
            }
            rows.extend(page.data.iter().map(parse::song));
            next = page.next;
        }
        Ok((head, rows, false))
    }

    /// Reads `source` whole, through the catalog when it can. Nothing is sent once `stop` is set.
    async fn read(
        &self,
        source: &SourceRef,
        stop: Option<&AtomicBool>,
    ) -> Result<Retrieved, RetrieveError> {
        let html = self.html(source, stop).await?;
        let script = parse::script(&html);
        // a song's page lists no rows, so only a list's page stands in when the catalog fails
        let page = match source.list {
            ListKind::Track => None,
            _ => parse::page(&html)
                .inspect_err(|error| log::warn!("import: apple music page unread: {error}"))
                .ok(),
        };
        let token = self.token(script.as_deref(), stop).await;
        let mut full = match &token {
            Ok(token) => Some(self.full(source, token, stop).await),
            Err(error) => {
                log::warn!("import: no apple music catalog token: {error}");
                None
            }
        };
        // a refusal to hand out the replacement token is waited out like any other
        let mut renewal = None;
        if let Some(Err((rows, RetrieveError::Changed))) = &full
            && rows.is_empty()
        {
            // the token may have been withdrawn before it ran out, so it is read once more
            self.forget_token();
            match self.token(script.as_deref(), stop).await {
                Ok(token) => full = Some(self.full(source, &token, stop).await),
                Err(error) => renewal = Some(error),
            }
        }
        let expected_from_page = page.as_ref().and_then(|page| page.total);
        match (full, page) {
            (Some(Ok((head, rows, cut))), page) => {
                let attributes = head.attributes;
                let stated = attributes.track_count.or(expected_from_page);
                let stopped = cut.then_some(Shortfall::SourceLimit);
                let expected = match (source.list, stopped) {
                    (ListKind::Track, _) => Some(1),
                    (_, Some(_)) => stated,
                    // the catalog's pages ended on their own, so without a count the rows are it
                    (_, None) => stated.or_else(|| u32::try_from(rows.len()).ok()),
                };
                let name = attributes
                    .name
                    .or_else(|| page.as_ref().map(|page| page.name.clone()))
                    .unwrap_or_default();
                Ok(retrieved(
                    name,
                    attributes.curator_name.or(attributes.artist_name),
                    page.and_then(|page| page.artwork),
                    expected,
                    rows,
                    (stopped, Shortfall::SourceLimit),
                ))
            }
            (Some(Err((_, error))), None) => Err(error),
            (None, None) => Err(token.err().unwrap_or(RetrieveError::Changed)),
            (full, Some(page)) => {
                // a throttled catalog, or its throttled token, is waited out unless the page
                // holds the whole list anyway
                let refused = match (&full, renewal) {
                    (_, Some(limited @ RetrieveError::RateLimited { .. })) => Some(limited),
                    (Some(Err((_, error))), _) => Some(*error),
                    _ => token.as_ref().err().copied(),
                };
                let (read, why) = match full {
                    Some(Err((rows, error))) => (rows, shortfall(error)),
                    _ => (Vec::new(), Shortfall::SourceLimit),
                };
                // the catalog's rows, cut where it stopped, stay partial however many they are
                let (rows, stopped) = match read.len() > page.rows.len() {
                    true => (read, Some(why)),
                    false => (page.rows, None),
                };
                // a throttle is waited out unless the page shows it holds the whole list
                if let Some(limited @ RetrieveError::RateLimited { .. }) = refused
                    && page.total.is_none_or(|total| rows.len() < total as usize)
                {
                    return Err(limited);
                }
                // a page that states no count cannot show whether its rows are all of them
                if page.total.is_none() {
                    return Err(RetrieveError::Changed);
                }
                Ok(retrieved(
                    page.name,
                    page.owner,
                    page.artwork,
                    page.total,
                    rows,
                    (stopped, why),
                ))
            }
        }
    }
}

#[async_trait]
impl Source for AppleMusic {
    fn kind(&self) -> SourceKind {
        SourceKind::AppleMusic
    }

    fn recognise(&self, url: &Url) -> Option<Recognised> {
        recognise(url)
    }

    /// The name, curator, cover and length from the public page alone.
    async fn preview(&self, source: &SourceRef) -> Result<Preview, RetrieveError> {
        if source.list == ListKind::Track {
            let read = self.read(source, None).await?;
            return Ok(Preview {
                kind: SourceKind::AppleMusic,
                list: ListKind::Track,
                name: read.name,
                owner: read.owner,
                artwork: read.entries.first().and_then(|song| song.artwork.clone()),
                expected: Some(1),
            });
        }
        let page = parse::page(&self.html(source, None).await?)?;
        Ok(Preview {
            kind: SourceKind::AppleMusic,
            list: source.list,
            name: page.name,
            owner: page.owner,
            artwork: page.artwork,
            expected: page.total,
        })
    }

    async fn retrieve(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError> {
        match source.list {
            ListKind::Likes => Err(RetrieveError::NotFound),
            _ => self.read(source, Some(stop)).await,
        }
    }
}

/// What an Apple Music link names. The storefront comes first in the path; a playlist id
/// starts with `pl.`, an album or song id is a number, and `?i=` on an album names one song.
/// `apple.co` short links answer `Follow`.
fn recognise(url: &Url) -> Option<Recognised> {
    let host = link::host(url)?;
    if host == "apple.co" {
        return Some(Recognised::Follow);
    }
    if !HOSTS.contains(&host) {
        return None;
    }
    let parts = link::segments(url);
    let (region, rest) = match parts.split_first() {
        Some((first, rest))
            if first.len() == 2 && first.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            (Some(first.to_ascii_lowercase()), rest)
        }
        _ => (None, parts.as_slice()),
    };
    let kind = *rest.first()?;
    let id = *rest.last()?;
    let id = id.strip_prefix("id").unwrap_or(id);
    let number = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    let (list, id) = match kind {
        "playlist" if playlist_id(id) => (ListKind::Playlist, id.to_owned()),
        "album" => match link::query(url, "i") {
            Some(song) if number(&song) => (ListKind::Track, song),
            _ if number(id) => (ListKind::Album, id.to_owned()),
            _ => return None,
        },
        "song" if number(id) => (ListKind::Track, id.to_owned()),
        _ => return None,
    };
    Some(Recognised::Ref(SourceRef {
        kind: SourceKind::AppleMusic,
        list,
        id,
        region,
    }))
}

/// Whether `id` has the shape of a whole playlist id: `pl.` and at least [`PLAYLIST_ID`]
/// letters, digits or dashes.
fn playlist_id(id: &str) -> bool {
    id.strip_prefix("pl.").is_some_and(|rest| {
        rest.len() >= PLAYLIST_ID
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// The page address word for a kind of list.
fn kind(list: ListKind) -> &'static str {
    match list {
        ListKind::Album => "album",
        ListKind::Track => "song",
        ListKind::Playlist | ListKind::Likes => "playlist",
    }
}

fn storefront(source: &SourceRef) -> &str {
    source.region.as_deref().unwrap_or(STOREFRONT)
}

/// A list read from `rows`, numbered in order. `stopped` says why the read ended early when it
/// did, and `gap` why a read that ran to its end still falls short of `expected`.
fn retrieved(
    name: String,
    owner: Option<String>,
    artwork: Option<String>,
    expected: Option<u32>,
    mut rows: Vec<SourceRecording>,
    (stopped, gap): (Option<Shortfall>, Shortfall),
) -> Retrieved {
    for (at, row) in rows.iter_mut().enumerate() {
        row.position = at as u32;
    }
    Retrieved {
        completeness: read::completeness(rows.len(), expected, stopped, gap),
        name,
        owner,
        artwork,
        expected,
        entries: rows,
    }
}

/// The reason a read that began through the catalog stopped early.
fn shortfall(error: RetrieveError) -> Shortfall {
    match error {
        RetrieveError::Changed => Shortfall::Changed,
        _ => Shortfall::PageFailed,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::import::Completeness;
    use serde_json::{Value, json};

    use super::*;
    use crate::http::Reply;
    use crate::http::tests::reply;

    fn fixture(name: &str) -> String {
        let path = format!("{}/fixtures/apple/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    /// The catalog's first answer for the playlist: its three songs stated, two of them listed,
    /// and `next` as the path of the rest.
    fn head(next: &str) -> Result<Reply, ()> {
        let mut answer: Value = serde_json::from_str(&fixture("amp_playlist.json")).unwrap();
        answer["data"][0]["relationships"]["tracks"]["next"] = json!(next);
        reply(200, &answer.to_string())
    }

    /// A later page of the catalog, with the fixture's song or none, naming `next` when given.
    fn tracks(song: bool, next: Option<&str>) -> Result<Reply, ()> {
        let mut answer: Value = serde_json::from_str(&fixture("amp_tracks.json")).unwrap();
        if !song {
            answer["data"] = json!([]);
        }
        answer["next"] = json!(next);
        reply(200, &answer.to_string())
    }

    /// A reader whose catalog answers `head` first and `rest` for every later page, keeping
    /// every address it was asked for in `asked`.
    fn reading(
        first: impl Fn() -> Result<Reply, ()> + Send + Sync + 'static,
        rest: impl Fn(&str) -> Result<Reply, ()> + Send + Sync + 'static,
        asked: Arc<Mutex<Vec<String>>>,
    ) -> AppleMusic {
        AppleMusic {
            http: Http::fake(move |request| {
                let url = request.url.as_str();
                asked.lock().unwrap().push(url.to_owned());
                if url.starts_with(SITE) && url.ends_with(".js") {
                    return reply(200, &fixture("script.js"));
                }
                if url.starts_with(SITE) {
                    return reply(200, &fixture("page_playlist.html"));
                }
                match url.contains("/tracks") {
                    true => rest(url),
                    false => first(),
                }
            }),
            token: Mutex::new(None),
        }
    }

    fn playlist() -> SourceRef {
        SourceRef {
            kind: SourceKind::AppleMusic,
            list: ListKind::Playlist,
            id: "pl.1a781a94089a474bbf7efdddc4cf6c94".to_owned(),
            region: None,
        }
    }

    const NEXT: &str =
        "/v1/catalog/us/playlists/pl.1a781a94089a474bbf7efdddc4cf6c94/tracks?offset=100";

    fn partial(read: &Retrieved) -> bool {
        matches!(read.completeness, Completeness::Partial { .. })
    }

    fn asked() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_through_the_catalog_is_whole_only_when_every_page_came() {
        let apple = reading(|| head(NEXT), |_| tracks(true, None), asked());
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert_eq!(read.completeness, Completeness::Whole);
        assert_eq!(read.entries.len(), 3);

        // the last page keeps failing
        let apple = reading(|| head(NEXT), |_| reply(500, ""), asked());
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);

        // an empty page that names another
        let more = format!("{NEXT}0");
        let apple = reading(|| head(NEXT), move |_| tracks(false, Some(&more)), asked());
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);

        // the pages end before the count the playlist states
        let apple = reading(|| head(NEXT), |_| tracks(false, None), asked());
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.entries.len(), 2);

        // a later page that is throttled, while the public page lists 3 of 4: waited out
        let apple = reading(|| head(NEXT), |_| reply(429, ""), asked());
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .err();
        assert!(
            matches!(read, Some(RetrieveError::RateLimited { .. })),
            "{read:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_throttled_replacement_token_is_waited_out() {
        // the cached token is turned away, and the request for another is throttled, while the
        // public page lists 3 of 4, or 3 with no count at all
        let page = fixture("page_playlist.html");
        let uncounted = page.replace(", \"trackCount\": 4", "");
        assert_ne!(page, uncounted);
        for page in [page, uncounted] {
            let scripts = Arc::new(Mutex::new(0));
            let apple = AppleMusic {
                http: Http::fake(move |request| {
                    let url = request.url.as_str();
                    if url.starts_with(SITE) && url.ends_with(".js") {
                        let mut asked = scripts.lock().unwrap();
                        *asked += 1;
                        return match *asked {
                            1 => reply(200, &fixture("script.js")),
                            _ => reply(429, ""),
                        };
                    }
                    if url.starts_with(SITE) {
                        return reply(200, &page);
                    }
                    reply(401, "")
                }),
                token: Mutex::new(None),
            };
            let read = apple
                .retrieve(&playlist(), &AtomicBool::new(false))
                .await
                .err();
            assert!(
                matches!(read, Some(RetrieveError::RateLimited { .. })),
                "{read:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_next_page_off_the_catalog_is_never_asked_for() {
        let seen = asked();
        let apple = reading(
            || head("@elsewhere.example/v1/steal"),
            |_| tracks(true, None),
            seen.clone(),
        );
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().all(|url| !url.contains("elsewhere")),
            "{seen:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_never_stops_naming_pages_stops_at_the_page_cap() {
        let seen = asked();
        let apple = reading(
            || head(NEXT),
            |url| {
                let offset: usize = url
                    .split("offset=")
                    .nth(1)
                    .and_then(|rest| rest.split('&').next())
                    .unwrap()
                    .parse()
                    .unwrap();
                let next = format!("{}{}", &NEXT[..NEXT.len() - 3], offset + 100);
                tracks(true, Some(&next))
            },
            seen.clone(),
        );
        let read = apple
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|url| url.starts_with(CATALOG))
            .count();
        assert_eq!(pages, read::max_pages(PAGE));
    }

    fn named(text: &str) -> Option<Recognised> {
        recognise(&link::pasted(text).unwrap())
    }

    fn reference(list: ListKind, id: &str, region: Option<&str>) -> Option<Recognised> {
        Some(Recognised::Ref(SourceRef {
            kind: SourceKind::AppleMusic,
            list,
            id: id.to_owned(),
            region: region.map(str::to_owned),
        }))
    }

    #[test]
    fn every_link_shape_is_recognised() {
        assert_eq!(
            named(
                "https://music.apple.com/us/playlist/top-100-global/pl.d25f5d1181894928af76c85c967f8f31"
            ),
            reference(
                ListKind::Playlist,
                "pl.d25f5d1181894928af76c85c967f8f31",
                Some("us")
            )
        );
        assert_eq!(
            named("https://music.apple.com/gb/playlist/pl.u-AkAmPlyUxXzE?l=en-GB"),
            reference(ListKind::Playlist, "pl.u-AkAmPlyUxXzE", Some("gb"))
        );
        assert_eq!(
            named("https://music.apple.com/de/album/abbey-road-remastered/1441164426?l=en"),
            reference(ListKind::Album, "1441164426", Some("de"))
        );
        assert_eq!(
            named("https://music.apple.com/us/album/come-together/1441164426?i=1441164430"),
            reference(ListKind::Track, "1441164430", Some("us"))
        );
        assert_eq!(
            named("https://music.apple.com/jp/song/come-together/1441164430"),
            reference(ListKind::Track, "1441164430", Some("jp"))
        );
        assert_eq!(
            named("https://geo.music.apple.com/us/album/_/1441164426?uo=4&app=music"),
            reference(ListKind::Album, "1441164426", Some("us"))
        );
        assert_eq!(
            named("https://itunes.apple.com/us/album/abbey-road/id1441164426"),
            reference(ListKind::Album, "1441164426", Some("us"))
        );
        assert_eq!(
            named("https://embed.music.apple.com/us/album/abbey-road/1441164426"),
            reference(ListKind::Album, "1441164426", Some("us"))
        );
        assert_eq!(
            named("https://music.apple.com/album/abbey-road/1441164426"),
            reference(ListKind::Album, "1441164426", None)
        );
        assert_eq!(named("https://apple.co/3xYzAbC"), Some(Recognised::Follow));
    }

    #[test]
    fn other_apple_pages_are_not_lists() {
        assert_eq!(
            named("https://music.apple.com/us/artist/the-beatles/136975"),
            None
        );
        assert_eq!(named("https://music.apple.com/us/browse"), None);
        // a playlist id still being typed names nothing yet
        assert_eq!(named("https://music.apple.com/gb/playlist/pl.u-AkAm"), None);
        assert_eq!(
            named("https://music.apple.com/us/playlist/name/notanid"),
            None
        );
        assert_eq!(named("https://www.apple.com/us/album/x/1441164426"), None);
    }
}
