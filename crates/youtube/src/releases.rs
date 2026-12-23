//! The new releases of the artists a listener follows, read from the public catalogue. The caller
//! names the artists, so who is followed may be kept by another account than YouTube's, as the
//! Musicat account keeps it, and nothing here is asked on an account's behalf.
//!
//! YouTube Music dates a release by its year alone. The day comes from the description YouTube
//! writes for the release's first song, one request for each release, so a day read once is
//! remembered for as long as the session lasts, an artist's read stops after a set number of
//! them, and every request waits its turn at the pace the app keeps with YouTube Music. Once
//! YouTube refuses a request, nothing more is asked for a while, whoever asks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use jiff::civil::Date;
use music::features::NewReleases;
use music::pace::{Host, Pace};
use music::{Album, ArtistCatalogue, ReleaseDate, trouble};
use serde_json::{Value, json};
use ytmusic::nav::Nav as _;
use ytmusic::{Client, YtMusic, parse};

use crate::wire;

/// What YouTube's auto-generated song descriptions put before the day a release came out. It
/// stays in English whatever language the page is asked in.
const RELEASED_ON: &str = "Released on:";
/// How many artists of one call are read at once. Each reads a discography and a song page for
/// every recent release it has no day for yet, and Google answers a burst by blocking the
/// network.
const AT_ONCE: usize = 2;
/// The most song pages one read of an artist asks for. An artist with more undated releases
/// than this is flagged as having older ones, and the read after it carries on from the days
/// this one remembered.
const DAYS_PER_READ: usize = 24;
/// The most pages of one discography a read follows, matching what `ytmusic` itself reads. A
/// read ends where the releases turn older than its cutoff, so only one that was widened again
/// and again gets past the first page.
const PAGES: usize = 50;
/// How long nothing more is asked after YouTube refused a request. The feed reads its artists
/// a few at a time, so this is what keeps the ones still waiting from starting it over.
const REFUSED_FOR: Duration = Duration::from_secs(60);
/// The most release days remembered at once. A session that reads more starts over.
const REMEMBERED: usize = 10_000;
/// What the browse id of a release's page starts with, in the catalogue and in a library.
const RELEASE_PAGES: [&str; 2] = ["MPR", "FEmusic_library"];

/// The releases of followed artists as anyone can read them, for a session that is told who is
/// followed rather than asking YouTube.
pub(crate) struct Releases {
    api: Arc<YtMusic>,
    /// The pace every request waits its turn at, the one the whole app shares for the host.
    pace: Arc<Pace>,
    /// The day each release came out, under its playlist id. `None` is a release whose first
    /// song was read and names no day, which is not asked about again while the session lasts.
    days: Mutex<HashMap<String, Option<ReleaseDate>>>,
    refusal: Mutex<Option<Refusal>>,
}

/// YouTube's latest refusal: what it said, and until when nothing more is asked of it.
struct Refusal {
    reason: String,
    until: Instant,
}

/// One read of an artist's discography from `since` onwards, fed a page at a time.
struct Reading {
    since: Date,
    /// How many song pages the read has asked for.
    asked: usize,
    /// Whether the dated release before this one came out before `since`. A song may come out
    /// months ahead of the release it opens, so one such date alone does not end the read.
    stale: bool,
    /// Whether releases were left unread: ones from before `since`, or ones past the last song
    /// page the read may ask for.
    older: bool,
    albums: Vec<Album>,
}

/// What the watch page of a release's first song shows.
#[derive(Debug, PartialEq)]
enum Watched {
    /// A song, with the day its description names, or none for a description with no release
    /// line in it.
    Song(Option<ReleaseDate>),
    /// The notice YouTube shows in place of a playlist it cannot play.
    Nothing,
}

impl Releases {
    /// A reader over `api` with no day remembered yet, shared the way a session offers it.
    pub(crate) fn new(api: Arc<YtMusic>) -> Arc<Self> {
        Arc::new(Self::at(api, Host::YouTubeMusic.pace()))
    }

    /// A reader whose requests wait their turn at `pace`.
    fn at(api: Arc<YtMusic>, pace: Arc<Pace>) -> Self {
        Self {
            api,
            pace,
            days: Mutex::default(),
            refusal: Mutex::default(),
        }
    }

    /// Reads the artist's discography a page at a time, newest first, for as long as its
    /// releases are recent enough.
    async fn since(&self, artist_id: &str, since: Date) -> Result<(ArtistCatalogue, bool)> {
        let mut reading = Reading::new(since);
        let mut request = json!({ "browseId": format!("MPAD{artist_id}") });
        for _ in 0..PAGES {
            let page = self
                .ask(
                    self.api
                        .execute_with("browse", Client::Music, request, false),
                )
                .await
                .with_context(|| format!("cannot load the discography of artist {artist_id}"))?;
            let (releases, next) = listed(&page).with_context(|| {
                format!("youtube answered for the discography of artist {artist_id} with a page that lists nothing")
            })?;
            let goes_on = reading
                .take(releases, |playlist| self.day(playlist))
                .await?;
            match next.filter(|_| goes_on) {
                Some(token) => request = json!({ "continuation": token }),
                None => return Ok(reading.finish(false)),
            }
        }
        Ok(reading.finish(true))
    }

    /// The day the release behind `playlist_id` came out and whether finding it took a request,
    /// from its first song's watch page, asked for signed out. Only a song's answer is
    /// remembered. A playlist YouTube cannot play has no day and is asked about again by the
    /// next read, and an answer that shows neither fails the read, so an artist is never taken
    /// to have released nothing because a page came back unreadable.
    async fn day(&self, playlist_id: String) -> Result<(Option<ReleaseDate>, bool)> {
        if let Some(day) = self.days().get(&playlist_id) {
            return Ok((*day, false));
        }
        let watch = self
            .ask(self.api.execute_with(
                "next",
                Client::Web,
                json!({ "playlistId": playlist_id }),
                false,
            ))
            .await
            .with_context(|| format!("cannot read the first song of release {playlist_id}"))?;
        match watched(&watch) {
            Some(Watched::Song(day)) => {
                let mut days = self.days();
                if days.len() >= REMEMBERED {
                    days.clear();
                }
                days.insert(playlist_id, day);
                Ok((day, true))
            }
            Some(Watched::Nothing) => Ok((None, true)),
            None => Err(anyhow!(
                "youtube answered for release {playlist_id} with a page that shows no song"
            )),
        }
    }

    /// Sends one request once the pace gives it a turn and tells the pace how it went, so a
    /// refusal slows every bulk read of the host down. A request asked for while a refusal
    /// stands, or still waiting for its turn when one comes, fails with it unsent.
    async fn ask<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        self.unrefused(Instant::now())?;
        let turn = self.pace.turn().await;
        self.unrefused(Instant::now())?;
        let answer = request.await;
        match &answer {
            Ok(_) => turn.succeeded(),
            Err(error) => {
                let reason = format!("{error:#}");
                if trouble::busy(&reason) || trouble::blocked(&reason) {
                    turn.throttled(None);
                    self.refused(reason, Instant::now());
                }
            }
        }
        answer
    }

    /// Fails with YouTube's latest refusal while it still stands at `now`.
    fn unrefused(&self, now: Instant) -> Result<()> {
        match &*self.refusal() {
            Some(refusal) if now < refusal.until => Err(anyhow!(
                "not asked, youtube refused a request a moment ago: {}",
                refusal.reason
            )),
            _ => Ok(()),
        }
    }

    /// Notes that YouTube refused a request at `now`, saying `reason`.
    fn refused(&self, reason: String, now: Instant) {
        *self.refusal() = Some(Refusal {
            reason,
            until: now + REFUSED_FOR,
        });
    }

    fn days(&self) -> MutexGuard<'_, HashMap<String, Option<ReleaseDate>>> {
        self.days.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn refusal(&self) -> MutexGuard<'_, Option<Refusal>> {
        self.refusal.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl NewReleases for Releases {
    /// YouTube Music lists no appearances on other artists' releases, only playlists they are
    /// featured on, so `appearances` reads nothing.
    async fn releases_since(
        &self,
        artist_ids: &[String],
        since: Date,
        _appearances: bool,
    ) -> Result<Vec<Result<(ArtistCatalogue, bool)>>> {
        let reads: Vec<_> = artist_ids.iter().map(|id| self.since(id, since)).collect();
        Ok(stream::iter(reads).buffered(AT_ONCE).collect().await)
    }
}

impl Reading {
    fn new(since: Date) -> Self {
        Self {
            since,
            asked: 0,
            stale: false,
            older: false,
            albums: Vec::new(),
        }
    }

    /// Takes in the next page of the discography and answers whether the read goes on to the
    /// page after it. YouTube lists a discography newest first, so each release from the year
    /// of the cutoff on is dated by `day`, which answers with the release's day and whether it
    /// had to ask for it, until two in a row turn out older than the cutoff or `DAYS_PER_READ`
    /// song pages were asked for. One older date alone is left out and read past, since it may
    /// be a song that came out ahead of its release. A release whose song names no day, or a
    /// day in another year than the release's own, keeps its year, which the feed leaves out.
    /// A row that names no year is placed by its song's day alone, and has no place in the feed
    /// when the song names none either. With no year to hold the day against, such a row's day
    /// counts towards the two older ones even when it is a reissue's old song, which is safe
    /// enough: YouTube was never seen to list a row without its year, `listed` refuses one
    /// whose subtitle cannot be read, and it still takes two in a row to end the read. A row
    /// without the playlist of its songs cannot be dated at all, which no row YouTube lists
    /// is, so it fails the read.
    async fn take<F, Fut>(&mut self, page: Vec<ytmusic::Album>, mut day: F) -> Result<bool>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<(Option<ReleaseDate>, bool)>>,
    {
        let first_year = i32::from(self.since.year());
        for release in page {
            let year = release.year;
            if year.is_some_and(|year| year < first_year) || self.asked == DAYS_PER_READ {
                self.older = true;
                return Ok(false);
            }
            let playlist = release.playlist_id.clone().filter(|id| named(id));
            let playlist = playlist.with_context(|| {
                let id = &release.browse_id;
                format!("youtube lists release {id} without the playlist of its songs")
            })?;
            let mut album = wire::album(release);
            let (found, took_a_request) = day(playlist).await?;
            self.asked += usize::from(took_a_request);
            match (year, found) {
                (Some(year), Some(found)) if i64::from(found.year()) == i64::from(year) => {
                    album.release_date = Some(found);
                }
                (None, Some(found)) => {
                    album.release_date = Some(found);
                    album.year = i32::try_from(found.year()).unwrap_or_default();
                }
                (None, None) => continue,
                (Some(_), _) => {}
            }
            let released = album.release_date.and_then(ReleaseDate::full_day);
            if released.is_some_and(|day| day < self.since) {
                self.older = true;
                if std::mem::replace(&mut self.stale, true) {
                    return Ok(false);
                }
                continue;
            }
            self.stale &= released.is_none();
            self.albums.push(album);
        }
        Ok(true)
    }

    /// What the read found, flagged when releases were left unread, as they also are when the
    /// discography has `more` pages than the read followed.
    fn finish(self, more: bool) -> (ArtistCatalogue, bool) {
        (
            ArtistCatalogue {
                albums: self.albums,
                ..ArtistCatalogue::default()
            },
            self.older || more,
        )
    }
}

/// The releases one page of a discography lists, in its order, and the token of the page after
/// it when there is one. `None` is an answer that cannot be taken for the whole page, so that
/// nothing unreadable passes for an artist who released less than they did. A page is read
/// only as what YouTube was seen to answer: one grid whose rows are an array, each a release
/// or a row that opens another kind of page, or else the notice it shows for a channel with no
/// discography.
fn listed(page: &Value) -> Option<(Vec<ytmusic::Album>, Option<String>)> {
    let grids: Vec<&Value> = parse::find_renderers(page, "gridRenderer")
        .into_iter()
        .chain(parse::find_renderers(page, "gridContinuation"))
        .collect();
    let grid = match grids.as_slice() {
        [] => return no_discography(page).then(|| (Vec::new(), None)),
        [grid] => *grid,
        _ => return None,
    };
    let mut releases = Vec::new();
    for row in array(grid, &["items"])? {
        match parse::two_row_album(row) {
            Some(release) if release.year.is_some() || subtitled(row) => releases.push(release),
            Some(_) => return None,
            None if opens_another_page(row) => {}
            None => return None,
        }
    }
    Some((releases, continuation(grid)?))
}

/// Whether a release row's subtitle, where its kind and year stand, is one that can be read:
/// a list of runs, each with its text. A row that names no year is then one that has none to
/// name, rather than one whose year was lost with a subtitle that came in another shape.
fn subtitled(row: &Value) -> bool {
    let row = row.get("musicTwoRowItemRenderer").unwrap_or(row);
    array(row, &["subtitle", "runs"])
        .is_some_and(|runs| runs.iter().all(|run| run.str_at(&["text"]).is_some()))
}

/// The token of the page after `grid`'s. The last page names no continuation at all, which is
/// `Some(None)`. One that names a continuation without a token to follow cannot be told from a
/// page cut short, which is `None`.
fn continuation(grid: &Value) -> Option<Option<String>> {
    let Some(continuations) = grid.get("continuations") else {
        return Some(None);
    };
    let token = continuations
        .str_at(&["0", "nextContinuationData", "continuation"])
        .filter(|token| named(token))?;
    Some(Some(token.to_owned()))
}

/// Whether a grid row is one known not to be a release: it opens a page of another kind, such
/// as a playlist. A row that opens a release's page, one of no kind this knows, or one whose
/// page has a blank id and so names no page at all, is not.
fn opens_another_page(row: &Value) -> bool {
    row.str_at(&[
        "musicTwoRowItemRenderer",
        "navigationEndpoint",
        "browseEndpoint",
        "browseId",
    ])
    .is_some_and(|id| named(id) && !RELEASE_PAGES.iter().any(|prefix| id.starts_with(prefix)))
}

/// Whether `page` is the one YouTube gives for a channel with no discography: its only section
/// list holds one section, with one notice in it, where the grid would be.
fn no_discography(page: &Value) -> bool {
    let [list] = parse::find_renderers(page, "sectionListRenderer")[..] else {
        return false;
    };
    let Some([section]) = array(list, &["contents"]) else {
        return false;
    };
    let Some([notice]) = array(section, &["itemSectionRenderer", "contents"]) else {
        return false;
    };
    notice.get("messageRenderer").is_some_and(Value::is_object)
}

/// What a watch page shows of a release's first song, or `None` for an answer that is neither
/// a song's page nor the notice YouTube shows in place of a playlist it cannot play. A song's
/// page has a video on and a description block with the description in it. The notice is the
/// only thing on its page, with no video on. Whatever else is missing from a page says nothing
/// about the release.
fn watched(watch: &Value) -> Option<Watched> {
    if let Some(info) = parse::find_renderer(watch, "videoSecondaryInfoRenderer") {
        watch
            .str_at(&["currentVideoEndpoint", "watchEndpoint", "videoId"])
            .filter(|video| named(video))?;
        return song(info.str_at(&["attributedDescription", "content"])?);
    }
    if watch.get("currentVideoEndpoint").is_some() {
        return None;
    }
    let shown = array(
        watch,
        &[
            "contents",
            "twoColumnWatchNextResults",
            "results",
            "results",
            "contents",
        ],
    )?;
    let [section] = shown else {
        return None;
    };
    let [notice] = array(section, &["itemSectionRenderer", "contents"])? else {
        return None;
    };
    notice
        .get("backgroundPromoRenderer")
        .is_some_and(Value::is_object)
        .then_some(Watched::Nothing)
}

/// What a song's description says of the day its release came out: the day its `Released on:`
/// line names, or no day when it has no such line, as a description that was not generated
/// for a release has none. `None` is a line that does not name a whole day, which is a
/// description this cannot read rather than a release without a day.
fn song(description: &str) -> Option<Watched> {
    let line = description
        .lines()
        .find_map(|line| line.trim().strip_prefix(RELEASED_ON));
    let Some(line) = line else {
        return Some(Watched::Song(None));
    };
    let day = ReleaseDate::parse(line).filter(|day| day.full_day().is_some())?;
    Some(Watched::Song(Some(day)))
}

/// Whether an id or a token from an answer names anything. A blank one is there and names
/// nothing, so it is read as one that is missing.
fn named(text: &str) -> bool {
    !text.trim().is_empty()
}

/// The array at `path` in an answer. `None` when nothing is there or what is there is not an
/// array, so a list that went missing is never read as an empty one.
fn array<'a>(node: &'a Value, path: &[&str]) -> Option<&'a [Value]> {
    node.at(path)?.as_array().map(Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;

    use jiff::civil::date;
    use music::pace::Limits;
    use tokio::sync::oneshot;
    use ytmusic::AlbumKind;

    use super::*;

    /// A reader that asks nothing of YouTube by itself, at a pace of its own with one request
    /// in flight at a time.
    fn reader() -> Releases {
        let pace = Pace::new(Limits {
            in_flight: 1,
            per_second: 1000.0,
        });
        Releases::at(Arc::new(YtMusic::anonymous()), Arc::new(pace))
    }

    /// What YouTube's refusal to go faster reads like once `ytmusic` has worded it.
    fn too_many() -> anyhow::Error {
        anyhow!("browse failed with status 429 Too Many Requests")
    }

    /// A discography row as YouTube lists it: a name, a year and the playlist its songs are in.
    fn release(id: &str, kind: AlbumKind, year: i32) -> ytmusic::Album {
        ytmusic::Album {
            browse_id: format!("MPREb_{id}"),
            playlist_id: Some(format!("OLAK5uy_{id}")),
            title: id.to_owned(),
            artists: Vec::new(),
            kind,
            year: Some(year),
            track_count: None,
            thumbnails: Vec::new(),
        }
    }

    /// What a read from `since` finds in the `pages` of a discography when the song pages name
    /// the days in `days`: each release with its date, whether older ones were left, the
    /// playlists asked about in order and how many pages were taken in. A playlist in
    /// `remembered` costs no request.
    async fn read(
        pages: Vec<Vec<ytmusic::Album>>,
        since: Date,
        days: &[(&str, &str)],
        remembered: &[&str],
    ) -> (Vec<(String, String)>, bool, Vec<String>, usize) {
        let asked = RefCell::new(Vec::new());
        let remembered: HashSet<String> = remembered
            .iter()
            .map(|id| format!("OLAK5uy_{id}"))
            .collect();
        let mut reading = Reading::new(since);
        let mut taken = 0;
        for page in pages {
            taken += 1;
            let goes_on = reading
                .take(page, |playlist| {
                    let day = days
                        .iter()
                        .find(|(id, _)| playlist == format!("OLAK5uy_{id}"))
                        .and_then(|(_, day)| ReleaseDate::parse(day));
                    let known = remembered.contains(&playlist);
                    if !known {
                        asked.borrow_mut().push(playlist);
                    }
                    async move { Ok((day, !known)) }
                })
                .await
                .unwrap();
            if !goes_on {
                break;
            }
        }
        let (catalogue, older) = reading.finish(false);
        let listed = catalogue
            .albums
            .iter()
            .map(|album| {
                let day = album.release_date.map(|day| day.to_string());
                (album.name.clone(), day.unwrap_or_default())
            })
            .collect();
        (listed, older, asked.into_inner(), taken)
    }

    fn pairs(listed: &[(&str, &str)]) -> Vec<(String, String)> {
        listed
            .iter()
            .map(|(name, day)| ((*name).to_owned(), (*day).to_owned()))
            .collect()
    }

    /// A row of a discography grid as the browse answer spells it.
    fn row(id: &str, title: &str, kind: &str, year: &str) -> Value {
        json!({ "musicTwoRowItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": format!("MPREb_{id}") } },
            "title": { "runs": [{ "text": title }] },
            "subtitle": { "runs": [{ "text": kind }, { "text": " • " }, { "text": year }] },
            "thumbnailOverlay": { "musicItemThumbnailOverlayRenderer": { "content": {
                "musicPlayButtonRenderer": { "playNavigationEndpoint": {
                    "watchPlaylistEndpoint": { "playlistId": format!("OLAK5uy_{id}") }
                } }
            } } }
        } })
    }

    #[test]
    fn reads_the_day_from_an_auto_generated_description() {
        let description = "Provided to YouTube by Example Records\n\nNight Bus · The Lanterns\n\n\
            Night Bus\n\n℗ 2026 Example Records\n\nReleased on: 2026-10-16\n\nProducer: A. \
            Nother\n\nAuto-generated by YouTube.";
        assert_eq!(
            song(description),
            Some(Watched::Song(ReleaseDate::from_parts(2026, 10, 16)))
        );
        assert_eq!(
            song("  Released on: 2026-02-28  "),
            Some(Watched::Song(ReleaseDate::from_parts(2026, 2, 28)))
        );
    }

    /// A description with no release line belongs to a song with no day. One whose release
    /// line does not name a whole day is a line this cannot read, not a song with no day.
    #[test]
    fn tells_a_description_without_a_day_from_a_day_it_cannot_read() {
        for dayless in [
            "Official music video\n\nOut now",
            "released on: 2026-10-16",
            "",
        ] {
            assert_eq!(song(dayless), Some(Watched::Song(None)), "{dayless:?}");
        }
        for unreadable in [
            "Released on: 2026",
            "Released on: 2026-10",
            "Released on: 2026-02-30",
            "Released on: Oct 16, 2026",
            "Released on:",
        ] {
            assert_eq!(song(unreadable), None, "{unreadable:?}");
        }
    }

    /// A watch page showing `shown` in its main column, with a video on when `video` names one.
    fn watch_page(shown: Value, video: Option<&str>) -> Value {
        let mut page = json!({
            "contents": { "twoColumnWatchNextResults": {
                "results": { "results": { "contents": shown } }
            } },
            "responseContext": {}
        });
        if let Some(video) = video {
            page["currentVideoEndpoint"] = json!({ "watchEndpoint": { "videoId": video } });
        }
        page
    }

    /// The description block of a song's page, holding `description` when there is one.
    fn described(description: Option<&str>) -> Value {
        let mut info = json!({ "videoSecondaryInfoRenderer": {
            "owner": { "videoOwnerRenderer": {
                "title": { "runs": [{ "text": "The Lanterns - Topic" }] }
            } }
        } });
        if let Some(description) = description {
            info["videoSecondaryInfoRenderer"]["attributedDescription"] =
                json!({ "content": description });
        }
        json!([
            { "videoPrimaryInfoRenderer": { "title": { "runs": [{ "text": "Night Bus" }] } } },
            info
        ])
    }

    /// The description sits a few levels into the watch page, among the page's other panels.
    #[test]
    fn reads_the_song_a_watch_page_shows() {
        let dated = "Provided to YouTube by Example Records\n\nReleased on: 2026-10-16\n\n\
            Auto-generated by YouTube.";
        assert_eq!(
            watched(&watch_page(described(Some(dated)), Some("aaaaaaaaaaa"))),
            Some(Watched::Song(ReleaseDate::from_parts(2026, 10, 16)))
        );
        let plain = "Official music video";
        assert_eq!(
            watched(&watch_page(described(Some(plain)), Some("aaaaaaaaaaa"))),
            Some(Watched::Song(None))
        );
    }

    /// A page is a song's only with a video on and a description to read. A description block
    /// that is empty, null or without its text, or one on a page with no video, tells nothing
    /// about the release and must not be remembered as a song with no day.
    #[test]
    fn a_song_page_it_cannot_read_is_no_song_without_a_day() {
        let dated = "Released on: 2026-10-16";
        assert_eq!(watched(&watch_page(described(Some(dated)), None)), None);
        assert_eq!(watched(&watch_page(described(Some(dated)), Some(""))), None);
        assert_eq!(
            watched(&watch_page(described(Some(dated)), Some(" "))),
            None
        );
        assert_eq!(
            watched(&watch_page(described(None), Some("aaaaaaaaaaa"))),
            None
        );
        let null = json!([{ "videoSecondaryInfoRenderer": null }]);
        assert_eq!(
            watched(&watch_page(null.clone(), Some("aaaaaaaaaaa"))),
            None
        );
        assert_eq!(watched(&watch_page(null, None)), None);
        let reshaped = json!([{ "videoSecondaryInfoRenderer": {
            "attributedDescription": { "content": { "runs": [{ "text": dated }] } }
        } }]);
        assert_eq!(watched(&watch_page(reshaped, Some("aaaaaaaaaaa"))), None);
        let unreadable = "Released on: Oct 16, 2026";
        assert_eq!(
            watched(&watch_page(
                described(Some(unreadable)),
                Some("aaaaaaaaaaa")
            )),
            None
        );
    }

    /// A playlist YouTube cannot play answers a watch page holding a notice, which is an answer
    /// about the release. Only that notice counts: a page that merely lacks the song, in
    /// whatever way, says nothing about the release and must not pass for one without a day.
    #[test]
    fn tells_the_unplayable_notice_from_an_answer_it_cannot_read() {
        let notice = || {
            json!({ "itemSectionRenderer": { "contents": [{ "backgroundPromoRenderer": {
                "title": { "runs": [{ "text": "This video isn't available anymore" }] }
            } }] } })
        };
        assert_eq!(
            watched(&watch_page(json!([notice()]), None)),
            Some(Watched::Nothing)
        );
        assert_eq!(
            watched(&watch_page(json!([notice()]), Some("aaaaaaaaaaa"))),
            None
        );
        assert_eq!(
            watched(&watch_page(json!([notice(), notice()]), None)),
            None
        );

        let title_only = json!([{
            "videoPrimaryInfoRenderer": { "title": { "runs": [{ "text": "Night Bus" }] } }
        }]);
        assert_eq!(watched(&watch_page(title_only.clone(), None)), None);
        assert_eq!(watched(&watch_page(title_only, Some("aaaaaaaaaaa"))), None);
        for shown in [
            json!([]),
            json!(null),
            json!({}),
            json!([{ "itemSectionRenderer": { "contents": [] } }]),
            json!([{ "itemSectionRenderer": { "contents": [{ "messageRenderer": {} }] } }]),
            json!([{ "itemSectionRenderer": { "contents": [{ "backgroundPromoRenderer": null }] } }]),
            json!([{ "itemSectionRenderer": { "contents": [
                { "backgroundPromoRenderer": {} },
                { "messageRenderer": {} }
            ] } }]),
        ] {
            assert_eq!(watched(&watch_page(shown.clone(), None)), None, "{shown}");
        }
        let bare = json!({ "contents": { "twoColumnWatchNextResults": {} } });
        assert_eq!(watched(&bare), None);
        let queued = json!({ "contents": { "twoColumnWatchNextResults": {
            "results": { "results": { "contents": [] } },
            "playlist": { "playlist": { "title": "Night Bus", "contents": [] } }
        } } });
        assert_eq!(watched(&queued), None);
        assert_eq!(watched(&json!({ "responseContext": {} })), None);
        assert_eq!(watched(&json!({ "contents": {} })), None);
    }

    /// The first page of a discography holds its grid under the page's tabs and a later page
    /// holds a continuation of it. Either names the page after it only while there is one, and
    /// a row that opens another kind of page is left out.
    #[test]
    fn lists_the_releases_of_a_discography_page_in_order() {
        let first = json!({ "contents": { "singleColumnBrowseResultsRenderer": { "tabs": [{
            "tabRenderer": { "content": { "sectionListRenderer": { "contents": [{
                "gridRenderer": {
                    "items": [
                        row("b", "Second Light", "Single", "2026"),
                        { "musicTwoRowItemRenderer": {
                            "navigationEndpoint": { "browseEndpoint": { "browseId": "VLPLmix" } },
                            "title": { "runs": [{ "text": "A playlist" }] }
                        } },
                        row("a", "First Light", "Album", "2025"),
                    ],
                    "continuations": [{ "nextContinuationData": { "continuation": "page-2" } }]
                }
            }] } } }
        }] } } });
        let (releases, next) = listed(&first).unwrap();
        let shape: Vec<_> = releases
            .iter()
            .map(|release| {
                (
                    release.browse_id.as_str(),
                    release.title.as_str(),
                    release.kind,
                    release.year,
                    release.playlist_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (
                    "MPREb_b",
                    "Second Light",
                    AlbumKind::Single,
                    Some(2026),
                    Some("OLAK5uy_b")
                ),
                (
                    "MPREb_a",
                    "First Light",
                    AlbumKind::Album,
                    Some(2025),
                    Some("OLAK5uy_a")
                ),
            ]
        );
        assert_eq!(next.as_deref(), Some("page-2"));

        let last = later_page(json!({ "items": [row("z", "Early Days", "EP", "2019")] }));
        let (releases, next) = listed(&last).unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].kind, AlbumKind::Ep);
        assert_eq!(next, None);

        let (releases, next) = listed(&later_page(json!({ "items": [] }))).unwrap();
        assert!(releases.is_empty() && next.is_none());
    }

    /// A later page of a discography, holding `grid` as the continuation of the first one's.
    fn later_page(grid: Value) -> Value {
        json!({ "continuationContents": { "gridContinuation": grid } })
    }

    /// A grid's rows are a list. One that is missing, null or something else is a page cut
    /// short, and must not end the discography as an empty last page would.
    #[test]
    fn a_grid_without_a_list_of_rows_fails_the_page() {
        for grid in [
            json!({}),
            json!({ "items": null }),
            json!({ "items": {} }),
            json!({ "items": "none" }),
            json!(null),
            json!([]),
        ] {
            assert!(listed(&later_page(grid.clone())).is_none(), "{grid}");
        }
        let two = json!({ "contents": [
            { "gridRenderer": { "items": [row("a", "First Light", "Album", "2026")] } },
            { "gridRenderer": { "items": [row("b", "Second Light", "Single", "2026")] } }
        ] });
        assert!(listed(&two).is_none());
    }

    /// The last page names no continuation. One that names a continuation and gives no token
    /// to follow is a page whose next one cannot be reached, not the last.
    #[test]
    fn a_continuation_without_a_token_fails_the_page() {
        let rows = || json!([row("a", "First Light", "Album", "2026")]);
        for continuations in [
            json!([{ "nextContinuationData": {} }]),
            json!([{ "nextContinuationData": { "continuation": "" } }]),
            json!([{ "nextContinuationData": { "continuation": "  " } }]),
            json!([{ "nextContinuationData": { "continuation": 7 } }]),
            json!([{ "reloadContinuationData": { "continuation": "page-2" } }]),
            json!([]),
            json!(null),
            json!({}),
        ] {
            let page = later_page(json!({ "items": rows(), "continuations": continuations }));
            assert!(listed(&page).is_none(), "{continuations}");
        }
        let named = json!([{ "nextContinuationData": { "continuation": "page-3" } }]);
        let page = later_page(json!({ "items": rows(), "continuations": named }));
        assert_eq!(listed(&page).unwrap().1.as_deref(), Some("page-3"));
    }

    /// A channel with no discography answers a page with a notice in place of the grid, which
    /// lists no release. Only that notice counts: a page with something unfamiliar where the
    /// grid would be, or beside the notice, or with no such place at all, cannot be read.
    #[test]
    fn tells_the_no_discography_notice_from_an_answer_it_cannot_read() {
        let page = |sections: Value| {
            json!({ "contents": { "singleColumnBrowseResultsRenderer": { "tabs": [{
                "tabRenderer": { "content": { "sectionListRenderer": { "contents": sections } } }
            }] } } })
        };
        let notice = || {
            json!({ "itemSectionRenderer": { "contents": [{
                "messageRenderer": { "subtext": { "messageSubtextRenderer": { "text": {} } } }
            }] } })
        };
        let (releases, next) = listed(&page(json!([notice()]))).unwrap();
        assert!(releases.is_empty() && next.is_none());

        let shelf = || json!({ "someNewShelfRenderer": { "items": [row("a", "First Light", "Album", "2026")] } });
        for sections in [
            json!([shelf()]),
            json!([shelf(), notice()]),
            json!([notice(), notice()]),
            json!([{ "itemSectionRenderer": { "contents": [{ "backgroundPromoRenderer": {} }] } }]),
            json!([{ "itemSectionRenderer": { "contents": [{ "messageRenderer": null }] } }]),
            json!([{ "itemSectionRenderer": { "contents": [] } }]),
            json!([]),
            json!(null),
        ] {
            assert!(listed(&page(sections.clone())).is_none(), "{sections}");
        }
        assert!(listed(&json!({ "contents": {} })).is_none());
        assert!(listed(&json!({ "responseContext": {} })).is_none());

        // the notice counts only as the page's one section list, not beside another list
        let shelved = json!({ "contents": { "sectionListRenderer": { "contents": [shelf()] } } });
        let mut two_lists = page(json!([notice()]));
        two_lists["more"] = shelved;
        assert!(listed(&two_lists).is_none());
    }

    /// A row that should be a release and cannot be read as one fails the page, however many
    /// rows beside it read well, so a shortened list is never taken for the whole one. A row
    /// that opens another kind of page is no release and is passed over.
    #[test]
    fn a_release_row_it_cannot_read_fails_the_whole_page() {
        let grid = |rows: Value| later_page(json!({ "items": rows }));
        let untitled = |id: &str| {
            json!({ "musicTwoRowItemRenderer": {
                "navigationEndpoint": { "browseEndpoint": { "browseId": id } },
                "subtitle": { "runs": [{ "text": "Single" }, { "text": " - " }, { "text": "2026" }] }
            } })
        };
        let playlist = json!({ "musicTwoRowItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": "VLPLmix" } },
            "title": { "runs": [{ "text": "A playlist" }] }
        } });
        let unfamiliar = json!({ "someNewRenderer": {
            "title": { "runs": [{ "text": "Early Days" }] }
        } });
        let good = || row("a", "First Light", "Album", "2026");

        assert!(listed(&grid(json!([good(), untitled("MPREb_untitled")]))).is_none());
        assert!(listed(&grid(json!([untitled("MPREb_untitled")]))).is_none());
        assert!(
            listed(&grid(json!([
                good(),
                untitled("FEmusic_library_privately_owned_release_detailb")
            ])))
            .is_none()
        );
        assert!(listed(&grid(json!([good(), unfamiliar]))).is_none());
        assert!(listed(&grid(json!([good(), null]))).is_none());
        let (releases, _) = listed(&grid(json!([playlist, good()]))).unwrap();
        assert_eq!(releases.len(), 1);

        // a blank id names no page, so the row is not one that opens another kind of page
        for blank in ["", " ", "\t\n"] {
            let mut row = good();
            row["musicTwoRowItemRenderer"]["navigationEndpoint"]["browseEndpoint"]["browseId"] =
                json!(blank);
            assert!(listed(&grid(json!([row.clone()]))).is_none(), "{blank:?}");
            assert!(listed(&grid(json!([good(), row]))).is_none(), "{blank:?}");
        }
    }

    /// A release whose subtitle names no year is still a release. One whose subtitle came in a
    /// shape that cannot be read may have lost its year with it, and fails the page.
    #[test]
    fn a_release_whose_year_was_lost_with_its_subtitle_fails_the_page() {
        let grid = |rows: Value| later_page(json!({ "items": rows }));
        let with_subtitle = |subtitle: Value| {
            let mut row = row("a", "First Light", "Album", "2026");
            match subtitle.is_null() {
                true => drop(
                    row["musicTwoRowItemRenderer"]
                        .as_object_mut()
                        .unwrap()
                        .remove("subtitle"),
                ),
                false => row["musicTwoRowItemRenderer"]["subtitle"] = subtitle,
            }
            row
        };

        let yearless = with_subtitle(json!({ "runs": [{ "text": "Album" }] }));
        let (releases, _) = listed(&grid(json!([yearless]))).unwrap();
        assert_eq!(releases[0].year, None);
        let empty = with_subtitle(json!({ "runs": [] }));
        assert_eq!(listed(&grid(json!([empty]))).unwrap().0[0].year, None);

        for subtitle in [
            json!(null),
            json!({}),
            json!({ "runs": null }),
            json!({ "runs": "Album" }),
            json!({ "runs": [{ "text": "Album" }, { "text": 2026 }] }),
            json!({ "runs": [{ "text": "Album" }, {}] }),
            json!({ "simpleText": "Album - 2026" }),
        ] {
            let page = grid(json!([with_subtitle(subtitle.clone())]));
            assert!(listed(&page).is_none(), "{subtitle}");
        }
        // a year that was read stands, whatever else the subtitle holds
        let odd = with_subtitle(json!({ "runs": [{ "text": "2026" }, {}] }));
        assert_eq!(listed(&grid(json!([odd]))).unwrap().0[0].year, Some(2026));
    }

    /// Releases keep the order YouTube lists them in, newest first, each with the day its song
    /// names, and the read ends at the second one in a row from before the cutoff without
    /// asking further.
    #[tokio::test]
    async fn dates_releases_until_two_in_a_row_are_older_than_the_cutoff() {
        let discography = vec![
            release("album", AlbumKind::Album, 2026),
            release("single", AlbumKind::Single, 2026),
            release("spring", AlbumKind::Ep, 2026),
            release("winter", AlbumKind::Single, 2026),
            release("last-year", AlbumKind::Album, 2025),
        ];
        let days = [
            ("album", "2026-11-20"),
            ("single", "2026-09-04"),
            ("spring", "2026-04-10"),
            ("winter", "2026-01-09"),
            ("last-year", "2025-12-05"),
        ];
        let (listed, older, asked, _) =
            read(vec![discography], date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[("album", "2026-11-20"), ("single", "2026-09-04")])
        );
        assert!(older);
        assert_eq!(
            asked,
            [
                "OLAK5uy_album",
                "OLAK5uy_single",
                "OLAK5uy_spring",
                "OLAK5uy_winter"
            ]
        );
    }

    /// An album whose opening song came out months ahead of it is dated by that song. It is
    /// left out, and the releases listed after it are still read.
    #[tokio::test]
    async fn reads_past_one_release_dated_before_the_cutoff() {
        let discography = vec![
            release("album", AlbumKind::Album, 2026),
            release("august", AlbumKind::Single, 2026),
            release("undated", AlbumKind::Single, 2026),
            release("may", AlbumKind::Single, 2026),
            release("april", AlbumKind::Single, 2026),
            release("march", AlbumKind::Single, 2026),
        ];
        let days = [
            ("album", "2026-03-01"),
            ("august", "2026-08-21"),
            ("may", "2026-05-15"),
            ("april", "2026-04-17"),
            ("march", "2026-03-01"),
        ];
        let (listed, older, asked, _) =
            read(vec![discography], date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[("august", "2026-08-21"), ("undated", "2026")])
        );
        assert!(older);
        assert_eq!(
            asked,
            [
                "OLAK5uy_album",
                "OLAK5uy_august",
                "OLAK5uy_undated",
                "OLAK5uy_may",
                "OLAK5uy_april"
            ]
        );
    }

    /// A cutoff in the year before reads on into that year, and a year before the cutoff's ends
    /// the read with no request for it.
    #[tokio::test]
    async fn reads_into_the_year_of_the_cutoff_and_no_further() {
        let discography = vec![
            release("january", AlbumKind::Single, 2027),
            release("autumn", AlbumKind::Album, 2026),
            release("old", AlbumKind::Album, 2025),
            release("older", AlbumKind::Album, 2024),
        ];
        let days = [("january", "2027-01-08"), ("autumn", "2026-10-02")];
        let (listed, older, asked, _) =
            read(vec![discography], date(2026, 7, 15), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[("january", "2027-01-08"), ("autumn", "2026-10-02")])
        );
        assert!(older);
        assert_eq!(asked, ["OLAK5uy_january", "OLAK5uy_autumn"]);

        let whole = vec![vec![release("only", AlbumKind::Single, 2026)]];
        let (listed, older, _, _) =
            read(whole, date(2026, 6, 22), &[("only", "2026-08-01")], &[]).await;
        assert_eq!(listed, pairs(&[("only", "2026-08-01")]));
        assert!(!older);
    }

    /// A song that names no day, or a day in another year than its release, leaves the release
    /// with its year, and the read carries on past it. A row that names no year is placed by
    /// its song's day, and has no place in the feed without one.
    #[tokio::test]
    async fn keeps_reading_past_an_undated_or_misdated_release() {
        let mut yearless = release("no-year", AlbumKind::Single, 2026);
        yearless.year = None;
        let mut placed = release("no-year-dated", AlbumKind::Single, 2026);
        placed.year = None;
        let discography = vec![
            release("reissue", AlbumKind::Album, 2026),
            release("silent", AlbumKind::Single, 2026),
            yearless,
            placed,
            release("dated", AlbumKind::Single, 2026),
        ];
        let days = [
            ("reissue", "1999-03-01"),
            ("no-year-dated", "2026-07-10"),
            ("dated", "2026-07-03"),
        ];
        let (listed, older, asked, _) =
            read(vec![discography], date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[
                ("reissue", "2026"),
                ("silent", "2026"),
                ("no-year-dated", "2026-07-10"),
                ("dated", "2026-07-03"),
            ])
        );
        assert!(!older);
        assert_eq!(
            asked,
            [
                "OLAK5uy_reissue",
                "OLAK5uy_silent",
                "OLAK5uy_no-year",
                "OLAK5uy_no-year-dated",
                "OLAK5uy_dated"
            ]
        );
    }

    /// The page after is read only while the read has not ended, and the read then carries on
    /// across it in the same order, an older date at the end of a page included.
    #[tokio::test]
    async fn follows_the_next_page_only_while_releases_are_recent() {
        let pages = || {
            vec![
                vec![
                    release("newest", AlbumKind::Single, 2026),
                    release("newer", AlbumKind::Single, 2026),
                ],
                vec![
                    release("new", AlbumKind::Album, 2026),
                    release("old", AlbumKind::Album, 2026),
                ],
                vec![release("oldest", AlbumKind::Album, 2020)],
            ]
        };
        let days = [
            ("newest", "2026-12-04"),
            ("newer", "2026-10-30"),
            ("new", "2026-08-14"),
            ("old", "2026-03-06"),
        ];
        let (listed, older, asked, taken) = read(pages(), date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[
                ("newest", "2026-12-04"),
                ("newer", "2026-10-30"),
                ("new", "2026-08-14"),
            ])
        );
        assert!(older);
        assert_eq!((asked.len(), taken), (4, 3));

        let (listed, older, asked, taken) = read(pages(), date(2026, 11, 1), &days, &[]).await;
        assert_eq!(listed, pairs(&[("newest", "2026-12-04")]));
        assert!(older);
        assert_eq!((asked.len(), taken), (3, 2));

        let (listed, older, asked, taken) = read(pages(), date(2026, 12, 10), &days, &[]).await;
        assert!(listed.is_empty() && older);
        assert_eq!((asked.len(), taken), (2, 1));
    }

    /// A release listed without the playlist of its songs cannot be dated, and YouTube lists
    /// none that way, so it fails the read. One the read never reaches does not.
    #[tokio::test]
    async fn a_release_without_its_playlist_fails_the_read() {
        let unlisted = || {
            let mut release = release("no-playlist", AlbumKind::Single, 2026);
            release.playlist_id = None;
            release
        };
        let dated = |_| async { Ok((ReleaseDate::from_parts(2026, 9, 1), true)) };

        let mut reading = Reading::new(date(2026, 6, 22));
        let page = vec![release("first", AlbumKind::Single, 2026), unlisted()];
        let failed = reading.take(page, dated).await.unwrap_err();
        assert!(format!("{failed:#}").contains("MPREb_no-playlist"));

        for blank in ["", "  "] {
            let mut unnamed = release("blank-playlist", AlbumKind::Single, 2026);
            unnamed.playlist_id = Some(blank.to_owned());
            let asked = Cell::new(false);
            let mut reading = Reading::new(date(2026, 6, 22));
            let failed = reading
                .take(vec![unnamed], |_| {
                    asked.set(true);
                    async { Ok((None, true)) }
                })
                .await
                .unwrap_err();
            assert!(format!("{failed:#}").contains("MPREb_blank-playlist"));
            assert!(!asked.get(), "{blank:?}");
        }

        let mut old = unlisted();
        old.year = Some(2025);
        let mut reading = Reading::new(date(2026, 6, 22));
        let page = vec![release("first", AlbumKind::Single, 2026), old];
        assert!(!reading.take(page, dated).await.unwrap());
    }

    /// One read asks for no more than `DAYS_PER_READ` song pages and says more are left, and a
    /// later read gets further because the days already read cost it nothing.
    #[tokio::test]
    async fn stops_asking_after_a_set_number_of_song_pages() {
        let names: Vec<String> = (0..DAYS_PER_READ + 6).map(|n| format!("r{n:02}")).collect();
        let discography: Vec<_> = names
            .iter()
            .map(|name| release(name, AlbumKind::Single, 2026))
            .collect();
        let days: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), "2026-09-01"))
            .collect();
        let since = date(2026, 6, 22);

        let (listed, older, asked, _) = read(vec![discography.clone()], since, &days, &[]).await;
        assert_eq!(listed.len(), DAYS_PER_READ);
        assert_eq!(asked.len(), DAYS_PER_READ);
        assert!(older);

        let remembered: Vec<&str> = names[..DAYS_PER_READ].iter().map(String::as_str).collect();
        let (listed, older, asked, _) = read(vec![discography], since, &days, &remembered).await;
        assert_eq!(listed.len(), names.len());
        assert_eq!(asked.len(), 6);
        assert!(!older);
    }

    /// A refusal stands for a while and then lets requests through again.
    #[test]
    fn a_refusal_stands_for_a_while() {
        let releases = reader();
        let start = Instant::now();
        assert!(releases.unrefused(start).is_ok());
        releases.refused(format!("{:#}", too_many()), start);
        let held = releases
            .unrefused(start + REFUSED_FOR - Duration::from_secs(1))
            .unwrap_err();
        assert!(trouble::busy(&format!("{held:#}")));
        assert!(releases.unrefused(start + REFUSED_FOR).is_ok());
    }

    /// After a refusal nothing more is sent, for the artist it came for or any other, and what
    /// is left unsent fails saying why. Any other failure leaves the next request alone.
    #[tokio::test]
    async fn nothing_is_sent_once_a_request_was_refused() {
        let releases = reader();
        let failed = releases
            .ask(async { Err::<(), _>(anyhow!("browse failed with status 500")) })
            .await;
        assert!(failed.is_err());
        assert_eq!(releases.ask(async { Ok(1) }).await.unwrap(), 1);

        let refused = releases.ask(async { Err::<(), _>(too_many()) }).await;
        assert!(refused.is_err());
        let sent = Cell::new(false);
        let unsent = releases
            .ask(async {
                sent.set(true);
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(!sent.get());
        assert!(trouble::busy(&format!("{unsent:#}")));
        let other_artist = releases.since("UCartist", date(2026, 6, 22)).await;
        assert!(trouble::busy(&format!("{:#}", other_artist.unwrap_err())));
    }

    /// A request that was already waiting for its turn when another was refused is not sent
    /// once the turn comes.
    #[tokio::test]
    async fn a_request_waiting_for_its_turn_is_not_sent_after_a_refusal() {
        let releases = reader();
        let (answer, answered) = oneshot::channel::<()>();
        let sent = Cell::new(false);
        let first = releases.ask(async {
            answered.await.ok();
            Err::<(), _>(too_many())
        });
        let second = async {
            // the first request holds the only turn by now, and is refused while this one waits
            answer.send(()).ok();
            releases
                .ask(async {
                    sent.set(true);
                    Ok(())
                })
                .await
        };
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_err());
        assert!(trouble::busy(&format!("{:#}", second.unwrap_err())));
        assert!(!sent.get());
    }

    /// A discography with more pages than a read follows says so, as releases left unread.
    #[test]
    fn a_read_cut_short_of_the_last_page_leaves_older_releases() {
        let (catalogue, older) = Reading::new(date(2026, 6, 22)).finish(true);
        assert!(catalogue.albums.is_empty() && older);
        assert!(!Reading::new(date(2026, 6, 22)).finish(false).1);
    }
}
