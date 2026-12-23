//! The new releases of the artists a listener follows, read from the public catalogue. The caller
//! names the artists, so who is followed may be kept by another account than YouTube's, as the
//! Musicat account keeps it, and nothing here is asked on an account's behalf.
//!
//! YouTube Music dates a release by its year alone. The day comes from the description YouTube
//! writes for the release's first song, one request for each release, so a day read once is
//! remembered for as long as the session lasts, an artist's read stops after a set number of
//! them, and every request waits its turn at the pace the app keeps with YouTube Music.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use jiff::civil::Date;
use music::features::NewReleases;
use music::pace::Host;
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
/// read ends on the page that holds the first release from before its cutoff, so only one that
/// was widened again and again gets past the first.
const PAGES: usize = 50;

/// The releases of followed artists as anyone can read them, for a session that is told who is
/// followed rather than asking YouTube.
pub(crate) struct Releases {
    api: Arc<YtMusic>,
    /// The day each release came out, under its playlist id. `None` is a release whose first
    /// song was read and names no day, which is not asked about again while the session lasts.
    days: Mutex<HashMap<String, Option<ReleaseDate>>>,
}

/// One read of an artist's discography from `since` onwards, fed a page at a time.
struct Reading {
    since: Date,
    /// How many song pages the read has asked for.
    asked: usize,
    /// Whether releases were left unread: ones from before `since`, or ones past the last song
    /// page the read may ask for.
    older: bool,
    albums: Vec<Album>,
}

impl Releases {
    /// A reader over `api` with no day remembered yet, shared the way a session offers it.
    pub(crate) fn new(api: Arc<YtMusic>) -> Arc<Self> {
        Arc::new(Self {
            api,
            days: Mutex::default(),
        })
    }

    /// One artist's releases from `since` onwards, unless YouTube already refused another artist
    /// of the same call, which this one then fails with unasked.
    async fn read(
        &self,
        artist_id: &str,
        since: Date,
        refused: &OnceLock<String>,
    ) -> Result<(ArtistCatalogue, bool)> {
        if let Some(reason) = refused.get() {
            return Err(anyhow!(reason.clone()));
        }
        let answer = self.since(artist_id, since).await;
        if let Err(error) = &answer {
            let reason = format!("{error:#}");
            if trouble::busy(&reason) || trouble::blocked(&reason) {
                refused.get_or_init(|| reason);
            }
        }
        answer
    }

    /// Reads the artist's discography a page at a time, newest first, for as long as its
    /// releases are recent enough.
    async fn since(&self, artist_id: &str, since: Date) -> Result<(ArtistCatalogue, bool)> {
        let mut reading = Reading::new(since);
        let mut request = json!({ "browseId": format!("MPAD{artist_id}") });
        for _ in 0..PAGES {
            let page = paced(
                self.api
                    .execute_with("browse", Client::Music, request, false),
            )
            .await
            .with_context(|| format!("cannot load the discography of artist {artist_id}"))?;
            let (releases, next) = listed(&page);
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

    /// The day the release behind `playlist_id` came out and whether finding it took a request.
    /// An answer that shows no song is not remembered, so a later read asks again.
    async fn day(&self, playlist_id: String) -> Result<(Option<ReleaseDate>, bool)> {
        if let Some(day) = self.days().get(&playlist_id) {
            return Ok((*day, false));
        }
        let Some(day) = released_on(&self.api, &playlist_id).await? else {
            return Ok((None, true));
        };
        self.days().insert(playlist_id, day);
        Ok((day, true))
    }

    fn days(&self) -> MutexGuard<'_, HashMap<String, Option<ReleaseDate>>> {
        self.days.lock().unwrap_or_else(PoisonError::into_inner)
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
        let refused = OnceLock::new();
        let reads: Vec<_> = artist_ids
            .iter()
            .map(|id| self.read(id, since, &refused))
            .collect();
        Ok(stream::iter(reads).buffered(AT_ONCE).collect().await)
    }
}

impl Reading {
    fn new(since: Date) -> Self {
        Self {
            since,
            asked: 0,
            older: false,
            albums: Vec::new(),
        }
    }

    /// Takes in the next page of the discography and answers whether the read goes on to the
    /// page after it. YouTube lists a discography newest first, so each release from the year
    /// of the cutoff on is dated by `day`, which answers with the release's day and whether it
    /// had to ask for it, until one turns out older than the cutoff or `DAYS_PER_READ` song
    /// pages were asked for. A release whose song names no day, or a day in another year than
    /// the release's own, keeps its year, which the feed leaves out.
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
            if year == 0 {
                continue;
            }
            if year < first_year || self.asked == DAYS_PER_READ {
                self.older = true;
                return Ok(false);
            }
            let mut album = wire::album(release);
            if let Some(playlist) = playlist {
                let (found, took_a_request) = day(playlist).await?;
                self.asked += usize::from(took_a_request);
                if let Some(found) =
                    found.filter(|found| i64::from(found.year()) == i64::from(year))
                {
                    album.release_date = Some(found);
                }
            }
            if album
                .release_date
                .and_then(ReleaseDate::full_day)
                .is_some_and(|day| day < self.since)
            {
                self.older = true;
                return Ok(false);
            }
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
/// it when there is one.
fn listed(page: &Value) -> (Vec<ytmusic::Album>, Option<String>) {
    let grids = parse::find_renderers(page, "gridRenderer")
        .into_iter()
        .chain(parse::find_renderers(page, "gridContinuation"));
    let mut releases = Vec::new();
    let mut next = None;
    for grid in grids {
        releases.extend(
            grid.items(&["items"])
                .iter()
                .filter_map(parse::two_row_album),
        );
        next = next.or_else(|| parse::shelf_continuation(grid));
    }
    (releases, next)
}

/// The day the release behind `playlist_id` came out, from its first song's watch page: `None`
/// when the answer shows no song, and `Some(None)` for a song that names no day. The request
/// goes out signed out.
async fn released_on(api: &YtMusic, playlist_id: &str) -> Result<Option<Option<ReleaseDate>>> {
    let watch = paced(api.execute_with(
        "next",
        Client::Web,
        json!({ "playlistId": playlist_id }),
        false,
    ))
    .await
    .with_context(|| format!("cannot read the first song of release {playlist_id}"))?;
    Ok(description(&watch).map(release_day))
}

/// The description of the song a watch page shows, empty for a song without one, or `None`
/// for an answer that shows no song at all.
fn description(watch: &Value) -> Option<&str> {
    let info = parse::find_renderer(watch, "videoSecondaryInfoRenderer")?;
    Some(
        info.str_at(&["attributedDescription", "content"])
            .unwrap_or_default(),
    )
}

/// The release day an auto-generated song description names, if it names a whole one.
fn release_day(description: &str) -> Option<ReleaseDate> {
    description
        .lines()
        .find_map(|line| line.trim().strip_prefix(RELEASED_ON))
        .and_then(ReleaseDate::parse)
        .filter(|day| day.full_day().is_some())
}

/// Sends one request to YouTube once the pace the whole app shares for it gives it a turn, and
/// tells the pace how it went, so a refusal slows every bulk read of the host down.
async fn paced<T>(request: impl Future<Output = Result<T>>) -> Result<T> {
    let pace = Host::YouTubeMusic.pace();
    let turn = pace.turn().await;
    let answer = request.await;
    match &answer {
        Ok(_) => turn.succeeded(),
        Err(error) => {
            let reason = format!("{error:#}");
            if trouble::busy(&reason) || trouble::blocked(&reason) {
                turn.throttled(None);
            }
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;

    use jiff::civil::date;
    use ytmusic::AlbumKind;

    use super::*;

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

    /// The description sits a few levels into the watch page, among the page's other panels. A
    /// song without one still reads as a song, and an answer with no song on it does not.
    #[test]
    fn finds_the_description_on_a_watch_page() {
        let watch = json!({ "contents": { "twoColumnWatchNextResults": {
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
        } } });
        assert_eq!(
            description(&watch).and_then(release_day),
            ReleaseDate::from_parts(2026, 10, 16)
        );

        let undescribed = json!({ "contents": { "twoColumnWatchNextResults": {
            "results": { "results": { "contents": [
                { "videoSecondaryInfoRenderer": { "owner": {} } }
            ] } }
        } } });
        assert_eq!(description(&undescribed), Some(""));
        assert_eq!(description(&json!({ "responseContext": {} })), None);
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
        let (releases, next) = listed(&first);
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
        let (releases, next) = listed(&last);
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].kind, AlbumKind::Ep);
        assert_eq!(next, None);

        let (releases, next) = listed(&json!({ "contents": {} }));
        assert!(releases.is_empty() && next.is_none());
    }

    /// Releases keep the order YouTube lists them in, newest first, each with the day its song
    /// names, and the read ends at the first one from before the cutoff without asking further.
    #[tokio::test]
    async fn dates_releases_until_one_is_older_than_the_cutoff() {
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
        assert_eq!(asked, ["OLAK5uy_album", "OLAK5uy_single", "OLAK5uy_spring"]);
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
    /// with its year, and the read carries on past it.
    #[tokio::test]
    async fn keeps_reading_past_an_undated_or_misdated_release() {
        let mut unlisted = release("no-playlist", AlbumKind::Single, 2026);
        unlisted.playlist_id = None;
        let mut yearless = release("no-year", AlbumKind::Single, 2026);
        yearless.year = None;
        let discography = vec![
            release("reissue", AlbumKind::Album, 2026),
            release("silent", AlbumKind::Single, 2026),
            unlisted,
            yearless,
            release("dated", AlbumKind::Single, 2026),
        ];
        let days = [("reissue", "1999-03-01"), ("dated", "2026-07-03")];
        let (listed, older, asked, _) =
            read(vec![discography], date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[
                ("reissue", "2026"),
                ("silent", "2026"),
                ("no-playlist", "2026"),
                ("dated", "2026-07-03"),
            ])
        );
        assert!(!older);
        assert_eq!(
            asked,
            ["OLAK5uy_reissue", "OLAK5uy_silent", "OLAK5uy_dated"]
        );
    }

    /// The page after is read only while every release so far is recent enough, and the read
    /// then carries on across it in the same order.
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
        let (listed, older, _, taken) = read(pages(), date(2026, 6, 22), &days, &[]).await;
        assert_eq!(
            listed,
            pairs(&[
                ("newest", "2026-12-04"),
                ("newer", "2026-10-30"),
                ("new", "2026-08-14"),
            ])
        );
        assert!(older);
        assert_eq!(taken, 2);

        let (listed, older, _, taken) = read(pages(), date(2026, 11, 1), &days, &[]).await;
        assert_eq!(listed, pairs(&[("newest", "2026-12-04")]));
        assert!(older);
        assert_eq!(taken, 1);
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

    /// A discography with more pages than a read follows says so, as releases left unread.
    #[test]
    fn a_read_cut_short_of_the_last_page_leaves_older_releases() {
        let (catalogue, older) = Reading::new(date(2026, 6, 22)).finish(true);
        assert!(catalogue.albums.is_empty() && older);
        assert!(!Reading::new(date(2026, 6, 22)).finish(false).1);
    }
}
