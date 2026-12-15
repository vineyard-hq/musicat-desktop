//! Deezer playlists, albums and songs, read through the public `api.deezer.com` without an
//! account, a page of up to 1,000 rows a request. Rows carry their ISRC, but no row says which
//! artists are guests. A song's own lookup does, at a request per song, so a read never asks for
//! it; [`Details`] does, for the few songs an import could not decide from the list alone.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use music::import::{
    Availability, Credit, Details, Explicit, Isrc, ListKind, Preview, Recognised, RecordingId,
    RetrieveError, Retrieved, Shortfall, Source, SourceKind, SourceRecording, SourceRef,
};
use music::link;
use reqwest::Url;
use serde::Deserialize;

use crate::http::Http;
use crate::read::{self, Raw};

pub mod enrich;

const API: &str = "https://api.deezer.com";
/// Deezer allows 50 requests in 5 seconds from one address. One every 150 ms keeps a third of
/// that free for the cover lookups that share the address.
const GAP: Duration = Duration::from_millis(150);
/// Rows asked for per page. Deezer serves up to 1,000.
const PAGE: usize = 1000;
/// How long to wait when Deezer says its quota is spent, and how often to try again.
const QUOTA_WAIT: Duration = Duration::from_secs(5);
const QUOTA_TRIES: u32 = 3;
/// Short-link hosts. The Firebase ones have been dead since August 2025, and following them
/// answers 404, which the caller reports as a dead link.
const SHORT_HOSTS: [&str; 3] = ["link.deezer.com", "deezer.page.link", "dzr.page.link"];

/// Reads Deezer through its public API.
pub struct Deezer {
    http: Http,
}

/// An error Deezer sends inside a body whose status is 200.
#[derive(Deserialize)]
struct Failure {
    error: Fault,
}

#[derive(Deserialize)]
struct Fault {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Playlist {
    title: String,
    nb_tracks: u32,
    #[serde(default)]
    picture_xl: Option<String>,
    #[serde(default)]
    creator: Option<Named>,
}

#[derive(Deserialize)]
struct Album {
    id: u64,
    title: String,
    nb_tracks: u32,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    upc: Option<String>,
    #[serde(default)]
    label: Option<String>,
    artist: Named,
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Row>,
    #[serde(default)]
    total: Option<u32>,
    #[serde(default)]
    next: Option<String>,
}

/// One song as a playlist page, an album page or a song lookup gives it. A song lookup adds
/// the credits, the release date and the place on its album.
#[derive(Deserialize)]
struct Row {
    id: i64,
    title: String,
    #[serde(default)]
    title_version: Option<String>,
    #[serde(default)]
    readable: Option<bool>,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    duration: Option<u64>,
    #[serde(default)]
    explicit_lyrics: Option<bool>,
    #[serde(default)]
    explicit_content_lyrics: Option<i64>,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    time_add: Option<i64>,
    #[serde(default)]
    rank: Option<i64>,
    artist: Named,
    #[serde(default)]
    album: Option<RowAlbum>,
    #[serde(default)]
    contributors: Vec<Contributor>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    track_position: Option<u32>,
    #[serde(default)]
    disk_number: Option<u32>,
}

#[derive(Deserialize)]
struct RowAlbum {
    id: Option<u64>,
    title: Option<String>,
    #[serde(default)]
    cover_xl: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
}

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    id: Option<i64>,
    name: String,
}

#[derive(Deserialize)]
struct Contributor {
    name: String,
    #[serde(default)]
    role: Option<String>,
}

impl Deezer {
    /// Sends every request through `client`, paced to Deezer's published limit.
    pub fn new(client: reqwest::Client) -> Self {
        Self::paced(client, GAP)
    }

    /// Like [`Deezer::new`], with requests at least `gap` apart, for checks that must go slower.
    pub fn paced(client: reqwest::Client, gap: Duration) -> Self {
        Self {
            http: Http::new(client, gap.max(GAP)),
        }
    }

    /// How many requests this reader sent, retries included.
    pub fn sent(&self) -> u64 {
        self.http.sent()
    }

    /// Fetches `path` from the API and reads it as `T`, after checking the body for the error
    /// shape Deezer sends with status 200. A spent quota is waited out a few times first.
    async fn fetch<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, RetrieveError> {
        self.fetch_until(path, None).await
    }

    /// Like [`Deezer::fetch`], sending nothing more, a retry included, once `stop` is set: the
    /// call then ends as `Offline`.
    async fn fetch_until<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        stop: Option<&AtomicBool>,
    ) -> Result<T, RetrieveError> {
        let url = format!("{API}{path}");
        for attempt in 1..=QUOTA_TRIES {
            let answer = self.http.get_until(&url, &[], stop).await?;
            if answer.status == reqwest::StatusCode::NOT_FOUND {
                return Err(RetrieveError::NotFound);
            }
            match parse::<T>(&answer.body) {
                Err(Refusal::Busy) if attempt < QUOTA_TRIES => {
                    log::warn!("import: deezer quota spent, waiting");
                    tokio::time::sleep(QUOTA_WAIT * attempt).await;
                }
                Err(Refusal::Busy) => {
                    return Err(RetrieveError::RateLimited {
                        retry_after: Some(QUOTA_WAIT),
                    });
                }
                Err(Refusal::Error(error)) => return Err(error),
                Ok(value) => return Ok(value),
            }
        }
        Err(RetrieveError::RateLimited {
            retry_after: Some(QUOTA_WAIT),
        })
    }

    /// Reads every page of a list's songs from `path`, which takes `index` and `limit`. The
    /// loop ends on a page without a `next`, on a typed error, or at the most pages or rows a
    /// read takes; a page that fails once the first has been read ends the read as partial for
    /// that reason. Nothing more is sent once `stop` is set.
    async fn rows(
        &self,
        path: &str,
        stop: &AtomicBool,
    ) -> Result<(Vec<Row>, Option<u32>, Option<Shortfall>), RetrieveError> {
        let mut rows = Vec::new();
        let mut total = None;
        for _ in 0..read::max_pages(PAGE) {
            let page = match self
                .fetch_until::<Page>(
                    &format!("{path}?index={}&limit={PAGE}", rows.len()),
                    Some(stop),
                )
                .await
            {
                Ok(page) => page,
                Err(error @ RetrieveError::RateLimited { .. }) => return Err(error),
                Err(error) if rows.is_empty() => return Err(error),
                Err(error) => {
                    log::warn!(
                        "import: a deezer page failed after {} rows: {error}",
                        rows.len()
                    );
                    return Ok((rows, total, Some(shortfall(error))));
                }
            };
            total = page.total.or(total);
            let ended = page.next.is_none();
            if page.data.is_empty() && !ended {
                log::warn!("import: deezer sent an empty page with more to come");
                return Ok((rows, total, Some(Shortfall::Changed)));
            }
            rows.extend(page.data);
            if ended {
                return Ok((rows, total, None));
            }
            if rows.len() >= read::MAX_SONGS {
                return Ok((rows, total, Some(Shortfall::SourceLimit)));
            }
        }
        log::warn!("import: deezer kept naming more pages past any list's end");
        Ok((rows, total, Some(Shortfall::Changed)))
    }

    async fn playlist(&self, id: &str, stop: &AtomicBool) -> Result<Retrieved, RetrieveError> {
        let playlist: Playlist = self
            .fetch_until(&format!("/playlist/{id}"), Some(stop))
            .await?;
        let (rows, total, short) = self.rows(&format!("/playlist/{id}/tracks"), stop).await?;
        let expected = Some(total.unwrap_or(playlist.nb_tracks).max(playlist.nb_tracks));
        let entries: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(at, row)| recording(at, row, None))
            .collect();
        Ok(Retrieved {
            completeness: read::completeness(
                entries.len(),
                expected,
                short,
                Shortfall::SourceLimit,
            ),
            name: playlist.title,
            owner: playlist.creator.map(|creator| creator.name),
            artwork: playlist.picture_xl,
            expected,
            entries,
        })
    }

    async fn album(&self, id: &str, stop: &AtomicBool) -> Result<Retrieved, RetrieveError> {
        let album: Album = self
            .fetch_until(&format!("/album/{id}"), Some(stop))
            .await?;
        let (rows, total, short) = self.rows(&format!("/album/{id}/tracks"), stop).await?;
        let entries: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(at, row)| recording(at, row, Some(&album)))
            .collect();
        let expected = Some(total.unwrap_or(album.nb_tracks).max(album.nb_tracks));
        Ok(Retrieved {
            completeness: read::completeness(
                entries.len(),
                expected,
                short,
                Shortfall::SourceLimit,
            ),
            name: album.title,
            owner: Some(album.artist.name),
            artwork: album.cover_xl,
            expected,
            entries,
        })
    }

    async fn track(&self, id: &str, stop: &AtomicBool) -> Result<Retrieved, RetrieveError> {
        let row: Row = self
            .fetch_until(&format!("/track/{id}"), Some(stop))
            .await?;
        let entry = recording(0, row, None);
        Ok(Retrieved {
            name: entry.title.clone(),
            owner: entry.primary().map(str::to_owned),
            artwork: entry.artwork.clone(),
            expected: Some(1),
            completeness: read::completeness(1, Some(1), None, Shortfall::SourceLimit),
            entries: vec![entry],
        })
    }
}

#[async_trait]
impl Source for Deezer {
    fn kind(&self) -> SourceKind {
        SourceKind::Deezer
    }

    fn recognise(&self, url: &Url) -> Option<Recognised> {
        recognise(url)
    }

    async fn preview(&self, source: &SourceRef) -> Result<Preview, RetrieveError> {
        let id = &source.id;
        let (name, owner, artwork, expected) = match source.list {
            ListKind::Playlist => {
                let list: Playlist = self.fetch(&format!("/playlist/{id}")).await?;
                (
                    list.title,
                    list.creator.map(|creator| creator.name),
                    list.picture_xl,
                    list.nb_tracks,
                )
            }
            ListKind::Album => {
                let album: Album = self.fetch(&format!("/album/{id}")).await?;
                (
                    album.title,
                    Some(album.artist.name),
                    album.cover_xl,
                    album.nb_tracks,
                )
            }
            ListKind::Track => {
                let row: Row = self.fetch(&format!("/track/{id}")).await?;
                let artwork = row.album.as_ref().and_then(|album| album.cover_xl.clone());
                (row.title, Some(row.artist.name), artwork, 1)
            }
            ListKind::Likes => return Err(RetrieveError::NotFound),
        };
        Ok(Preview {
            kind: SourceKind::Deezer,
            list: source.list,
            name,
            owner,
            artwork,
            expected: Some(expected),
        })
    }

    async fn retrieve(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError> {
        match source.list {
            ListKind::Playlist => self.playlist(&source.id, stop).await,
            ListKind::Album => self.album(&source.id, stop).await,
            ListKind::Track => self.track(&source.id, stop).await,
            ListKind::Likes => Err(RetrieveError::NotFound),
        }
    }

    fn details(&self) -> Option<&dyn Details> {
        Some(self)
    }
}

#[async_trait]
impl Details for Deezer {
    /// The song's own lookup: its ISRC, its credits with guests apart, and its release date.
    async fn detail(
        &self,
        recording: &mut SourceRecording,
        stop: &AtomicBool,
    ) -> Result<bool, RetrieveError> {
        let Some(id) = recording
            .id
            .as_ref()
            .filter(|id| id.kind == SourceKind::Deezer)
            .map(|id| id.id.clone())
        else {
            return Ok(false);
        };
        let row: Row = self
            .fetch_until(&format!("/track/{id}"), Some(stop))
            .await?;
        let found = self::recording(recording.position as usize, row, None);
        Ok(fill(recording, found))
    }
}

/// Fills what `recording`, a list row, leaves out from `found`, the same song's own lookup:
/// both are Deezer's word, so the lookup's credits, which tell guests apart, take the row's
/// place. A lookup that answered with another song adds nothing, since its ISRC would match the
/// wrong recording. Answers whether anything was added.
fn fill(recording: &mut SourceRecording, found: SourceRecording) -> bool {
    if found.id != recording.id {
        log::warn!("import: deezer answered a song lookup with another song");
        return false;
    }
    let before = (
        recording.isrc.clone(),
        recording.artists.clone(),
        recording.year,
        recording.duration,
        recording.explicit,
    );
    if recording.isrc.is_none() {
        recording.isrc = found.isrc;
    }
    if found.artists.len() > 1 || recording.artists.is_empty() {
        recording.artists = found.artists;
    }
    recording.year = recording.year.or(found.year);
    recording.duration = recording.duration.or(found.duration);
    if recording.explicit == Explicit::Unknown {
        recording.explicit = found.explicit;
    }
    let changed = before
        != (
            recording.isrc.clone(),
            recording.artists.clone(),
            recording.year,
            recording.duration,
            recording.explicit,
        );
    if changed {
        recording.raw.extend(
            found
                .raw
                .into_iter()
                .map(|(key, value)| (format!("track.{key}"), value)),
        );
    }
    changed
}

/// Why a body could not be read as what was asked for.
enum Refusal {
    /// Deezer's quota is spent for now.
    Busy,
    Error(RetrieveError),
}

/// What a Deezer link names. Paths may start with a language (`/en/playlist/…`); ids are
/// numbers. Short links answer `Follow`.
fn recognise(url: &Url) -> Option<Recognised> {
    let host = link::host(url)?;
    if SHORT_HOSTS.contains(&host) {
        return Some(Recognised::Follow);
    }
    if host != "deezer.com" {
        return None;
    }
    let parts = link::segments(url);
    let at = parts
        .iter()
        .take(2)
        .position(|part| matches!(*part, "playlist" | "album" | "track"))?;
    let list = match parts[at] {
        "playlist" => ListKind::Playlist,
        "album" => ListKind::Album,
        _ => ListKind::Track,
    };
    let id = parts.get(at + 1)?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| {
        Recognised::Ref(SourceRef {
            kind: SourceKind::Deezer,
            list,
            id: (*id).to_owned(),
            region: None,
        })
    })
}

/// Reads `body` as `T`, unless it is the error shape Deezer sends with status 200.
fn parse<T: for<'de> Deserialize<'de>>(body: &str) -> Result<T, Refusal> {
    if let Ok(Failure { error }) = serde_json::from_str::<Failure>(body) {
        log::warn!(
            "import: deezer refused: {} {:?} {}",
            error.kind,
            error.code,
            error.message
        );
        return Err(match (error.code, error.kind.as_str()) {
            (Some(4 | 700), _) => Refusal::Busy,
            (Some(800), _) | (_, "DataException") => Refusal::Error(RetrieveError::NotFound),
            (Some(200 | 300), _) | (_, "OAuthException" | "PermissionException") => {
                Refusal::Error(RetrieveError::Private)
            }
            _ => Refusal::Error(RetrieveError::Changed),
        });
    }
    serde_json::from_str(body).map_err(|error| {
        log::warn!("import: deezer answered in an unknown shape: {error}");
        Refusal::Error(RetrieveError::Changed)
    })
}

/// The reason a read that had begun stopped early, from the error that stopped it.
fn shortfall(error: RetrieveError) -> Shortfall {
    match error {
        RetrieveError::Changed => Shortfall::Changed,
        _ => Shortfall::PageFailed,
    }
}

/// One Deezer row as a recording at `at`. A row of an album page takes the album's own name,
/// artist, date and cover, which its row leaves out.
fn recording(at: usize, row: Row, album: Option<&Album>) -> SourceRecording {
    let mut raw = Raw::default();
    raw.put("id", row.id);
    raw.put("title", &row.title);
    raw.maybe("title_version", row.title_version.as_deref());
    raw.maybe("isrc", row.isrc.as_deref());
    raw.maybe("duration", row.duration);
    raw.maybe("readable", row.readable);
    raw.maybe("explicit_lyrics", row.explicit_lyrics);
    raw.maybe("explicit_content_lyrics", row.explicit_content_lyrics);
    raw.maybe("artist_id", row.artist.id);
    raw.put("artist", &row.artist.name);
    raw.maybe("rank", row.rank);
    raw.maybe("time_add", row.time_add);
    raw.maybe("track_position", row.track_position);
    raw.maybe("disk_number", row.disk_number);
    raw.maybe("release_date", row.release_date.as_deref());
    for contributor in &row.contributors {
        raw.put(
            "contributor",
            format!(
                "{} ({})",
                contributor.name,
                contributor.role.as_deref().unwrap_or("?")
            ),
        );
    }
    if let Some(found) = &row.album {
        raw.maybe("album_id", found.id);
        raw.maybe("album", found.title.as_deref());
    }
    if let Some(album) = album {
        raw.put("album_id", album.id);
        raw.maybe("upc", album.upc.as_deref());
        raw.maybe("label", album.label.as_deref());
    }

    let mut recording = SourceRecording::new(at as u32, row.title);
    recording.id = Some(RecordingId::new(SourceKind::Deezer, row.id.to_string()));
    recording.artists = credits(&row.artist.name, &row.contributors);
    recording.album = album
        .map(|album| album.title.clone())
        .or_else(|| row.album.as_ref().and_then(|found| found.title.clone()));
    recording.album_artist = album.map(|album| album.artist.name.clone());
    recording.duration = row
        .duration
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);
    recording.year = row
        .release_date
        .as_deref()
        .or_else(|| {
            row.album
                .as_ref()
                .and_then(|found| found.release_date.as_deref())
        })
        .or_else(|| album.and_then(|album| album.release_date.as_deref()))
        .and_then(read::year);
    recording.isrc = row.isrc.as_deref().and_then(Isrc::new);
    recording.explicit = match (row.explicit_lyrics, row.explicit_content_lyrics) {
        (Some(true), _) => Explicit::Yes,
        // 0 is clean, 3 an edited version; the other codes say nothing either way
        (_, Some(0 | 3)) => Explicit::No,
        _ => Explicit::Unknown,
    };
    recording.artwork = row
        .album
        .as_ref()
        .and_then(|found| found.cover_xl.clone())
        .or_else(|| album.and_then(|album| album.cover_xl.clone()));
    recording.availability = match row.readable {
        Some(true) => Availability::Available,
        Some(false) => Availability::Unavailable,
        None => Availability::Unknown,
    };
    recording.link = row.link;
    recording.raw = raw.done();
    recording
}

/// The credits of a song: its contributors in Deezer's order with their roles when a lookup
/// gave them, otherwise the one main artist a list row names.
fn credits(artist: &str, contributors: &[Contributor]) -> Vec<Credit> {
    let named: Vec<_> = contributors
        .iter()
        .filter_map(|contributor| match contributor.role.as_deref() {
            Some("Main") | None => Some(Credit::primary(&contributor.name)),
            Some("Featured") => Some(Credit::featured(&contributor.name)),
            Some(_) => None,
        })
        .collect();
    match named.is_empty() {
        true => vec![Credit::primary(artist)],
        false => named,
    }
}

#[cfg(test)]
mod tests {
    use music::import::Completeness;

    use super::*;
    use crate::http::tests::reply;

    /// A reader of a playlist of `stated` songs whose pages `page` answers by their index.
    fn reading(
        stated: u32,
        page: impl Fn(usize) -> Result<crate::http::Reply, ()> + Send + Sync + 'static,
    ) -> Deezer {
        Deezer {
            http: Http::fake(move |asked| {
                let url = Url::parse(&asked.url).unwrap();
                match url.path() {
                    "/playlist/1" => {
                        reply(200, &format!(r#"{{"title":"P","nb_tracks":{stated}}}"#))
                    }
                    "/playlist/1/tracks" => {
                        let index = link::query(&url, "index").unwrap_or_default();
                        page(index.parse().unwrap())
                    }
                    _ => reply(404, ""),
                }
            }),
        }
    }

    /// A page of `count` songs from `from`, naming the next page when `more`.
    fn page(from: usize, count: usize, total: u32, more: bool) -> Result<crate::http::Reply, ()> {
        let rows: Vec<String> = (from..from + count)
            .map(|id| {
                format!(
                    r#"{{"id":{},"title":"Song {id}","artist":{{"name":"A"}}}}"#,
                    id + 1
                )
            })
            .collect();
        let next = match more {
            true => format!(
                r#","next":"https://api.deezer.com/playlist/1/tracks?index={}""#,
                from + count
            ),
            false => String::new(),
        };
        reply(
            200,
            &format!(r#"{{"data":[{}],"total":{total}{next}}}"#, rows.join(",")),
        )
    }

    fn playlist() -> SourceRef {
        SourceRef {
            kind: SourceKind::Deezer,
            list: ListKind::Playlist,
            id: "1".to_owned(),
            region: None,
        }
    }

    fn partial(read: &Retrieved) -> bool {
        matches!(read.completeness, Completeness::Partial { .. })
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_is_whole_only_when_every_page_came_and_matches_the_count() {
        let deezer = reading(4, |index| page(index, 2, 4, index == 0));
        let read = deezer
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert_eq!(read.completeness, Completeness::Whole);
        assert_eq!(read.entries.len(), 4);
        assert_eq!(deezer.sent(), 3);

        // the last page keeps failing
        let deezer = reading(4, |index| match index {
            0 => page(0, 2, 4, true),
            _ => reply(500, ""),
        });
        let read = deezer
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.entries.len(), 2);

        // an empty page that names another
        let deezer = reading(4, |index| match index {
            0 => page(0, 2, 4, true),
            _ => page(2, 0, 4, true),
        });
        let read = deezer
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);

        // the pages end before the count the list states
        let deezer = reading(5, |_| page(0, 2, 5, false));
        let read = deezer
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_read_sends_no_page_nor_retry_once_stop_is_pressed() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        let stop = Arc::new(AtomicBool::new(false));
        let pressed = stop.clone();
        // the second page fails for a passing reason, and Stop is pressed meanwhile
        let deezer = reading(6, move |index| match index {
            0 => page(0, 2, 6, true),
            _ => {
                pressed.store(true, Ordering::Relaxed);
                reply(500, "")
            }
        });
        let read = deezer.retrieve(&playlist(), &stop).await.unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        // the list, its first page and one attempt at the second: no retry, no third page
        assert_eq!(deezer.sent(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_never_stops_naming_pages_stops_at_the_page_cap() {
        let deezer = reading(u32::MAX, |index| page(index, 1, u32::MAX, true));
        let read = deezer
            .retrieve(&playlist(), &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(partial(&read), "{:?}", read.completeness);
        assert_eq!(read.entries.len(), read::max_pages(PAGE));
        assert_eq!(deezer.sent(), 1 + read::max_pages(PAGE) as u64);
    }

    fn fixture(name: &str) -> String {
        let path = format!("{}/fixtures/deezer/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    fn named(url: &str) -> Option<Recognised> {
        recognise(&Url::parse(url).unwrap())
    }

    fn reference(list: ListKind, id: &str) -> Option<Recognised> {
        Some(Recognised::Ref(SourceRef {
            kind: SourceKind::Deezer,
            list,
            id: id.to_owned(),
            region: None,
        }))
    }

    #[test]
    fn every_link_shape_is_recognised() {
        assert_eq!(
            named("https://www.deezer.com/en/playlist/908622995?utm_source=x"),
            reference(ListKind::Playlist, "908622995")
        );
        assert_eq!(
            named("https://deezer.com/album/302127"),
            reference(ListKind::Album, "302127")
        );
        assert_eq!(
            named("https://www.deezer.com/pt-br/track/3135556"),
            reference(ListKind::Track, "3135556")
        );
        assert_eq!(
            named("https://link.deezer.com/s/31abc"),
            Some(Recognised::Follow)
        );
        assert_eq!(
            named("https://deezer.page.link/xyz"),
            Some(Recognised::Follow)
        );
        assert_eq!(named("https://www.deezer.com/deezer-links-404"), None);
        assert_eq!(named("https://www.deezer.com/en/playlist/abc"), None);
        assert_eq!(named("https://www.deezer.com/en/artist/27"), None);
        assert_eq!(named("https://example.com/playlist/1"), None);
    }

    #[test]
    fn an_error_in_a_success_body_is_typed() {
        assert!(matches!(
            parse::<Playlist>(&fixture("no_data.json")),
            Err(Refusal::Error(RetrieveError::NotFound))
        ));
        assert!(matches!(
            parse::<Playlist>(
                r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#
            ),
            Err(Refusal::Busy)
        ));
        assert!(matches!(
            parse::<Playlist>(r#"{"error":{"type":"OAuthException","message":"x","code":200}}"#),
            Err(Refusal::Error(RetrieveError::Private))
        ));
    }

    #[test]
    fn a_changed_shape_is_changed_not_empty() {
        assert!(matches!(
            parse::<Page>(r#"{"items":[{"id":1}]}"#),
            Err(Refusal::Error(RetrieveError::Changed))
        ));
        assert!(matches!(
            parse::<Playlist>("<html>maintenance</html>"),
            Err(Refusal::Error(RetrieveError::Changed))
        ));
    }

    #[test]
    fn playlist_rows_keep_isrc_order_and_unreadable_songs() {
        let first = parse::<Page>(&fixture("tracks_1.json")).ok().unwrap();
        let second = parse::<Page>(&fixture("tracks_2.json")).ok().unwrap();
        assert_eq!(first.total, Some(3));
        assert!(first.next.is_some() && second.next.is_none());
        let rows: Vec<_> = first
            .data
            .into_iter()
            .chain(second.data)
            .enumerate()
            .map(|(at, row)| recording(at, row, None))
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "All I Want for Christmas Is You");
        assert_eq!(rows[0].isrc.as_ref().unwrap().as_str(), "USSM19400325");
        assert_eq!(rows[0].primary(), Some("Mariah Carey"));
        assert_eq!(rows[0].album.as_deref(), Some("Merry Christmas"));
        assert_eq!(rows[0].duration, Some(Duration::from_secs(241)));
        assert_eq!(rows[0].explicit, Explicit::No);
        assert_eq!(rows[0].availability, Availability::Available);
        assert_eq!(rows[1].availability, Availability::Unavailable);
        assert_eq!(rows[1].title, "Christmas All Over Again (Album Version)");
        assert_eq!(rows[1].explicit, Explicit::Unknown);
        assert_eq!(rows[2].position, 2);
        assert!(
            rows[1]
                .raw
                .iter()
                .any(|(key, value)| key == "readable" && value == "false")
        );
        assert_eq!(
            read::completeness(rows.len(), Some(3), None, Shortfall::SourceLimit),
            Completeness::Whole
        );
        assert!(read::completeness(2, Some(3), None, Shortfall::PageFailed).is_short());
    }

    #[test]
    fn a_song_lookup_gives_credits_with_roles_and_a_year() {
        let row = parse::<Row>(&fixture("track.json")).ok().unwrap();
        let song = recording(0, row, None);
        assert_eq!(song.title, "Harder, Better, Faster, Stronger");
        assert_eq!(song.artists, vec![Credit::primary("Daft Punk")]);
        assert_eq!(song.year, Some(2001));
        assert_eq!(song.isrc.as_ref().unwrap().as_str(), "GBDUW0000059");
    }

    #[test]
    fn an_album_row_takes_the_album_it_came_from() {
        let album = parse::<Album>(&fixture("album.json")).ok().unwrap();
        let page: serde_json::Value = serde_json::from_str(&fixture("album.json")).unwrap();
        let rows: Page = serde_json::from_value(page["tracks"].clone()).unwrap();
        let song = recording(0, rows.data.into_iter().next().unwrap(), Some(&album));
        assert_eq!(song.album.as_deref(), Some("Discovery"));
        assert_eq!(song.album_artist.as_deref(), Some("Daft Punk"));
        assert_eq!(song.year, Some(2001));
        assert!(song.artwork.is_some());
    }

    #[test]
    fn a_song_lookup_fills_an_album_row_without_dropping_what_it_said() {
        let album = parse::<Album>(&fixture("album.json")).ok().unwrap();
        let page: serde_json::Value = serde_json::from_str(&fixture("album.json")).unwrap();
        let rows: Page = serde_json::from_value(page["tracks"].clone()).unwrap();
        let mut row = recording(3, rows.data.into_iter().next().unwrap(), Some(&album));
        row.isrc = None;
        let detail = parse::<Row>(&fixture("track.json")).ok().unwrap();
        let found = recording(0, detail, None);
        // the lookup of another song is never merged into this one
        assert_ne!(row.id, found.id);
        assert!(!fill(&mut row.clone(), found.clone()));
        row.id.clone_from(&found.id);
        let album_name = row.album.clone();
        assert!(fill(&mut row, found.clone()));
        assert_eq!(row.position, 3);
        assert_eq!(row.album, album_name);
        assert_eq!(row.isrc, found.isrc);
        // a second lookup has nothing left to add
        assert!(!fill(&mut row, found));
    }

    #[test]
    fn a_comma_in_a_name_stays_whole() {
        let credits = credits(
            "Earth, Wind & Fire",
            &[Contributor {
                name: "Earth, Wind & Fire".to_owned(),
                role: Some("Main".to_owned()),
            }],
        );
        assert_eq!(credits, vec![Credit::primary("Earth, Wind & Fire")]);
    }
}
