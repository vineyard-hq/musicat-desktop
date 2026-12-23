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
    /// A song, with the day its description names when it names a whole one.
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
    /// A row that names no year is placed by its song's day alone.
    async fn take<F, Fut>(&mut self, page: Vec<ytmusic::Album>, mut day: F) -> Result<bool>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<(Option<ReleaseDate>, bool)>>,
    {
        let first_year = i32::from(self.since.year());
        for release in page {
            let (year, playlist) = (
                release.year.unwrap_or_default(),
                release.playlist_id.clone(),
            );
            let yearless = year == 0;
            if (!yearless && year < first_year) || self.asked == DAYS_PER_READ {
                self.older = true;
                return Ok(false);
            }
            let mut album = wire::album(release);
            if let Some(playlist) = playlist {
                let (found, took_a_request) = day(playlist).await?;
                self.asked += usize::from(took_a_request);
                if let Some(found) =
                    found.filter(|found| yearless || i64::from(found.year()) == i64::from(year))
                {
                    album.release_date = Some(found);
                    album.year = i32::try_from(found.year()).unwrap_or(album.year);
                }
            }
            let released = album.release_date.and_then(ReleaseDate::full_day);
            if yearless && released.is_none() {
                continue;
            }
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
/// it when there is one. `None` is an answer that cannot be taken for the whole page: a row
/// that should be a release and cannot be read as one, or a page with neither a grid nor the
/// notice YouTube shows for a channel with no discography. Neither may pass for an artist who
/// released less than they did.
fn listed(page: &Value) -> Option<(Vec<ytmusic::Album>, Option<String>)> {
    let grids: Vec<&Value> = parse::find_renderers(page, "gridRenderer")
        .into_iter()
        .chain(parse::find_renderers(page, "gridContinuation"))
        .collect();
    if grids.is_empty() {
        return no_discography(page).then(|| (Vec::new(), None));
    }
    let mut releases = Vec::new();
    let mut next = None;
    for grid in grids {
        for row in grid.items(&["items"]) {
            match parse::two_row_album(row) {
                Some(release) => releases.push(release),
                None if opens_another_page(row) => {}
                None => return None,
            }
        }
        next = next.or_else(|| parse::shelf_continuation(grid));
    }
    Some((releases, next))
}

/// Whether a grid row is one known not to be a release: it opens a page of another kind, such
/// as a playlist. A row that opens a release's page, or one of no kind this knows, is not.
fn opens_another_page(row: &Value) -> bool {
    row.str_at(&[
        "musicTwoRowItemRenderer",
        "navigationEndpoint",
        "browseEndpoint",
        "browseId",
    ])
    .is_some_and(|id| !id.starts_with("MPR"))
}

/// Whether `page` is the one YouTube gives for a channel with no discography, which shows a
/// notice where the grid would be.
fn no_discography(page: &Value) -> bool {
    parse::find_renderer(page, "sectionListRenderer").is_some_and(|list| {
        list.items(&["contents"])
            .iter()
            .flat_map(|section| section.items(&["itemSectionRenderer", "contents"]))
            .any(|item| item.at(&["messageRenderer"]).is_some())
    })
}

/// What a watch page shows of a release's first song, or `None` for an answer that is neither
/// a song's page nor the notice YouTube shows in place of a playlist it cannot play. Whatever
/// else is missing from a page says nothing about the release.
fn watched(watch: &Value) -> Option<Watched> {
    if let Some(info) = parse::find_renderer(watch, "videoSecondaryInfoRenderer") {
        let description = info
            .str_at(&["attributedDescription", "content"])
            .unwrap_or_default();
        return Some(Watched::Song(release_day(description)));
    }
    let notice = watch
        .items(&[
            "contents",
            "twoColumnWatchNextResults",
            "results",
            "results",
            "contents",
        ])
        .iter()
        .flat_map(|section| section.items(&["itemSectionRenderer", "contents"]))
        .any(|item| item.at(&["backgroundPromoRenderer"]).is_some());
    (notice && watch.at(&["currentVideoEndpoint"]).is_none()).then_some(Watched::Nothing)
}

/// The release day an auto-generated song description names, if it names a whole one.
fn release_day(description: &str) -> Option<ReleaseDate> {
    description
        .lines()
        .find_map(|line| line.trim().strip_prefix(RELEASED_ON))
        .and_then(ReleaseDate::parse)
        .filter(|day| day.full_day().is_some())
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
            release_day(description),
            ReleaseDate::from_parts(2026, 10, 16)
        );
        assert_eq!(
            release_day("  Released on: 2026-02-28  "),
            ReleaseDate::from_parts(2026, 2, 28)
        );
    }

    #[test]
    fn ignores_a_description_without_a_whole_day() {
        assert_eq!(release_day("Official music video\n\nOut now"), None);
        assert_eq!(release_day("Released on: 2026"), None);
        assert_eq!(release_day("Released on: 2026-10"), None);
        assert_eq!(release_day("Released on: 2026-02-30"), None);
        assert_eq!(release_day("Released on: soon"), None);
        assert_eq!(release_day("released on: 2026-10-16"), None);
        assert_eq!(release_day(""), None);
    }

    /// The description sits a few levels into the watch page, among the page's other panels,
    /// and a song without one is still a song.
    #[test]
    fn reads_the_song_a_watch_page_shows() {
        let watch = json!({
            "contents": { "twoColumnWatchNextResults": {
                "results": { "results": { "contents": [
                    { "videoPrimaryInfoRenderer": { "title": { "runs": [{ "text": "Night Bus" }] } } },
                    { "videoSecondaryInfoRenderer": {
                        "owner": { "videoOwnerRenderer": {
                            "title": { "runs": [{ "text": "The Lanterns - Topic" }] }
                        } },
                        "attributedDescription": { "content": "Provided to YouTube by Example \
                            Records\n\nReleased on: 2026-10-16\n\nAuto-generated by YouTube." }
                    } }
                ] } },
                "playlist": { "playlist": { "title": "Night Bus", "contents": [] } }
            } },
            "currentVideoEndpoint": { "watchEndpoint": { "videoId": "aaaaaaaaaaa" } }
        });
        assert_eq!(
            watched(&watch),
            Some(Watched::Song(ReleaseDate::from_parts(2026, 10, 16)))
        );

        let undescribed = json!({ "contents": { "twoColumnWatchNextResults": {
            "results": { "results": { "contents": [
                { "videoSecondaryInfoRenderer": { "owner": {} } }
            ] } }
        } } });
        assert_eq!(watched(&undescribed), Some(Watched::Song(None)));
    }

    /// A playlist YouTube cannot play answers a watch page holding a notice, which is an answer
    /// about the release. Only that notice counts: a page that merely lacks the song, in
    /// whatever way, says nothing about the release and must not pass for one without a day.
    #[test]
    fn tells_the_unplayable_notice_from_an_answer_it_cannot_read() {
        let page = |shown: Value| {
            json!({
                "contents": { "twoColumnWatchNextResults": {
                    "results": { "results": { "contents": shown } }
                } },
                "responseContext": {}
            })
        };
        let on = json!({ "watchEndpoint": { "videoId": "aaaaaaaaaaa" } });
        let notice = json!([{ "itemSectionRenderer": { "contents": [{
            "backgroundPromoRenderer": {
                "title": { "runs": [{ "text": "This video isn't available anymore" }] }
            }
        }] } }]);
        assert_eq!(watched(&page(notice.clone())), Some(Watched::Nothing));

        let title_only = json!([{
            "videoPrimaryInfoRenderer": { "title": { "runs": [{ "text": "Night Bus" }] } }
        }]);
        assert_eq!(watched(&page(title_only.clone())), None);
        let mut cut_short = page(title_only);
        cut_short["currentVideoEndpoint"] = on.clone();
        assert_eq!(watched(&cut_short), None);
        let mut playing = page(notice);
        playing["currentVideoEndpoint"] = on;
        assert_eq!(watched(&playing), None);

        assert_eq!(watched(&page(json!([]))), None);
        let other_section = json!([{ "itemSectionRenderer": { "contents": [{
            "messageRenderer": {}
        }] } }]);
        assert_eq!(watched(&page(other_section)), None);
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
    /// a row that is not a release is left out.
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

        let last = json!({ "continuationContents": { "gridContinuation": {
            "items": [row("z", "Early Days", "EP", "2019")]
        } } });
        let (releases, next) = listed(&last).unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].kind, AlbumKind::Ep);
        assert_eq!(next, None);
    }

    /// A channel with no discography answers a page with a notice in place of the grid, which
    /// lists no release. Only that notice counts: a page with something unfamiliar where the
    /// grid would be, or with no such place at all, cannot be read.
    #[test]
    fn tells_the_no_discography_notice_from_an_answer_it_cannot_read() {
        let page = |sections: Value| {
            json!({ "contents": { "singleColumnBrowseResultsRenderer": { "tabs": [{
                "tabRenderer": { "content": { "sectionListRenderer": { "contents": sections } } }
            }] } } })
        };
        let notice = json!([{ "itemSectionRenderer": { "contents": [{
            "messageRenderer": { "subtext": { "messageSubtextRenderer": { "text": {} } } }
        }] } }]);
        let (releases, next) = listed(&page(notice)).unwrap();
        assert!(releases.is_empty() && next.is_none());

        let replaced = json!([{
            "someNewShelfRenderer": { "items": [row("a", "First Light", "Album", "2026")] }
        }]);
        assert!(listed(&page(replaced)).is_none());
        let other_notice = json!([{ "itemSectionRenderer": { "contents": [{
            "backgroundPromoRenderer": {}
        }] } }]);
        assert!(listed(&page(other_notice)).is_none());
        assert!(listed(&page(json!([]))).is_none());
        assert!(listed(&json!({ "contents": {} })).is_none());
        assert!(listed(&json!({ "responseContext": {} })).is_none());
    }

    /// A row that should be a release and cannot be read as one fails the page, however many
    /// rows beside it read well, so a shortened list is never taken for the whole one. A row
    /// that opens another kind of page is no release and is passed over.
    #[test]
    fn a_release_row_it_cannot_read_fails_the_whole_page() {
        let grid = |rows: Value| json!({ "continuationContents": { "gridContinuation": { "items": rows } } });
        let untitled = json!({ "musicTwoRowItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_untitled" } },
            "subtitle": { "runs": [{ "text": "Single" }, { "text": " - " }, { "text": "2026" }] }
        } });
        let playlist = json!({ "musicTwoRowItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": "VLPLmix" } },
            "title": { "runs": [{ "text": "A playlist" }] }
        } });
        let unfamiliar = json!({ "someNewRenderer": {
            "title": { "runs": [{ "text": "Early Days" }] }
        } });
        let good = || row("a", "First Light", "Album", "2026");

        assert!(listed(&grid(json!([good(), untitled]))).is_none());
        assert!(listed(&grid(json!([untitled]))).is_none());
        assert!(listed(&grid(json!([good(), unfamiliar]))).is_none());
        let (releases, _) = listed(&grid(json!([playlist, good()]))).unwrap();
        assert_eq!(releases.len(), 1);
        let (releases, next) = listed(&grid(json!([]))).unwrap();
        assert!(releases.is_empty() && next.is_none());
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
        let mut unlisted = release("no-playlist", AlbumKind::Single, 2026);
        unlisted.playlist_id = None;
        let mut yearless = release("no-year", AlbumKind::Single, 2026);
        yearless.year = None;
        let mut placed = release("no-year-dated", AlbumKind::Single, 2026);
        placed.year = None;
        let discography = vec![
            release("reissue", AlbumKind::Album, 2026),
            release("silent", AlbumKind::Single, 2026),
            unlisted,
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
                ("no-playlist", "2026"),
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
