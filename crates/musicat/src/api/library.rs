//! The Musicat account's library: the songs, albums and artists it saved, kept by the API.
//!
//! Each item is a YouTube Music id with the text the catalogue gave for it when it was saved, so
//! the library lists without asking the catalogue again. A song saved as shown keeps that text;
//! otherwise saving looks the item up in the guest catalogue, which is handed only the item's own
//! id, and removing sends the id alone. An
//! account whose API does not keep a library lists nothing and refuses every write unsent.

use std::time::Duration;

use anyhow::{Context as _, Result};
use music::{Album, ArtistRef, ItemId, SavedArtist, Track, TrackId};
use reqwest::Method;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::{
    AccountApi, Credited, Held, TITLE_LENGTH, YOUTUBE_MUSIC, artist_refs, artwork, credits, fit,
    native, shared, video_id,
};

/// The longest provider id the API keeps.
const ID_LENGTH: usize = 255;

/// Which shelf of the library an item sits on, as the API's path names it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Tracks,
    Albums,
    Artists,
}

/// One page of `GET /library/:kind`, newest first.
#[derive(Deserialize)]
struct Page {
    items: Vec<Entry>,
    /// The `before` of the next, older page, `None` once there is none.
    next_cursor: Option<String>,
}

/// One saved item as the API lists it.
#[derive(Debug, Deserialize)]
struct Entry {
    source: String,
    provider_id: String,
    title: String,
    #[serde(default)]
    artists: Option<String>,
    /// Who the song or album is credited to, one name and channel each. Empty for an item saved
    /// before the API kept them, which then shows `artists` alone.
    #[serde(default)]
    artist_refs: Vec<Credited>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    duration_ms: Option<u32>,
    #[serde(default)]
    artwork_url: Option<String>,
    #[serde(default)]
    added_at: Option<String>,
}

/// One YouTube Music song on the wire, in the same shape as a library track: shared between
/// library saves, listening history sync and playback sync.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(super) struct Song {
    pub(super) source: String,
    pub(super) provider_id: String,
    pub(super) title: String,
    #[serde(default)]
    pub(super) artists: Option<String>,
    #[serde(default)]
    pub(super) artist_refs: Vec<Credited>,
    #[serde(default)]
    pub(super) album: Option<String>,
    #[serde(default)]
    pub(super) duration_ms: Option<u32>,
    #[serde(default)]
    pub(super) artwork_url: Option<String>,
}

/// The body of `PUT /library/:kind`.
#[derive(Debug, PartialEq, Serialize)]
struct Item {
    source: &'static str,
    provider_id: String,
    title: String,
    artists: Option<String>,
    artist_refs: Vec<Credited>,
    album: Option<String>,
    duration_ms: Option<u32>,
    artwork_url: Option<String>,
}

/// The body of `DELETE /library/:kind`.
#[derive(Serialize)]
struct Removal<'a> {
    source: &'static str,
    provider_id: &'a str,
}

impl AccountApi {
    /// The account's saved songs, newest first, each a playable song of the catalogue.
    pub(super) async fn library_tracks(&self) -> Result<Vec<Track>> {
        saved_tracks(&self.library(Kind::Tracks).await?)
    }

    pub(super) async fn library_albums(&self) -> Result<Vec<Album>> {
        Ok(self
            .library(Kind::Albums)
            .await?
            .iter()
            .filter_map(Entry::album)
            .collect())
    }

    pub(super) async fn library_artists(&self) -> Result<Vec<SavedArtist>> {
        Ok(self
            .library(Kind::Artists)
            .await?
            .iter()
            .filter_map(Entry::artist)
            .collect())
    }

    /// Saves the catalogue's song by its video id with the text the catalogue gives for it, or
    /// removes it by that id alone.
    pub(super) async fn keep_track(&self, track_id: &str, saved: bool) -> Result<()> {
        self.library_sync()?;
        let song = native(TrackId::from(track_id));
        let Some(video) = song.provider().filter(|id| video_id(id)) else {
            anyhow::bail!("the musicat library keeps only youtube music songs by their video id");
        };
        if !saved {
            return self.forget(Kind::Tracks, video).await;
        }
        let track = self
            .0
            .catalog
            .track(video)
            .await
            .context("cannot look up the song to save")?;
        anyhow::ensure!(
            track.id.as_ref() == Some(&song),
            "the catalogue answered for another song than the one to save"
        );
        self.keep(Kind::Tracks, &Item::of_track(&track)?).await
    }

    /// Saves the catalogue's song with the text it was shown with, so a song favorited from an
    /// album keeps that album, which a lookup by its video id does not give. Only a YouTube
    /// Music video of the account's own catalogue goes; anything else is refused unsent.
    pub(super) async fn keep_song(&self, track: &Track) -> Result<()> {
        self.library_sync()?;
        self.keep(Kind::Tracks, &Item::of_track(track)?).await
    }

    pub(super) async fn keep_album(&self, album_id: &str, saved: bool) -> Result<()> {
        self.library_sync()?;
        let id = item_id(album_id)?;
        if !saved {
            return self.forget(Kind::Albums, id).await;
        }
        let detail = self
            .0
            .catalog
            .album(id)
            .await
            .context("cannot look up the album to save")?;
        self.keep(Kind::Albums, &Item::of_album(id, &detail.album)?)
            .await
    }

    pub(super) async fn keep_artist(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.library_sync()?;
        let id = item_id(artist_id)?;
        if !saved {
            return self.forget(Kind::Artists, id).await;
        }
        let artist = self
            .0
            .catalog
            .artist(id)
            .await
            .context("cannot look up the artist to save")?;
        let item = Item::named(id, &artist.name, artist.cover_large.as_deref())?;
        self.keep(Kind::Artists, &item).await
    }

    /// Refuses a write the account's API would not keep, before anything is sent.
    fn library_sync(&self) -> Result<()> {
        anyhow::ensure!(
            self.0.client.library_sync(),
            "the musicat account does not keep a library"
        );
        Ok(())
    }

    /// Every saved item of `kind`, newest first, read page by page. Nothing is asked of an API
    /// that does not keep a library.
    async fn library(&self, kind: Kind) -> Result<Vec<Entry>> {
        if !self.0.client.library_sync() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        let mut before = None;
        loop {
            let path = match before {
                Some(cursor) => format!("/library/{}?before={cursor}", kind.path()),
                None => format!("/library/{}", kind.path()),
            };
            let page: Page = self
                .get(&path)
                .await
                .context("cannot read the musicat library")?;
            entries.extend(page.items);
            match older(before, page.next_cursor.as_deref())? {
                Some(cursor) => before = Some(cursor),
                None => return Ok(entries),
            }
        }
    }

    async fn keep(&self, kind: Kind, item: &Item) -> Result<()> {
        let _: IgnoredAny = self
            .write(Method::PUT, &format!("/library/{}", kind.path()), item)
            .await
            .context("musicat did not save to the library")?;
        Ok(())
    }

    async fn forget(&self, kind: Kind, id: &str) -> Result<()> {
        let removal = Removal {
            source: YOUTUBE_MUSIC,
            provider_id: id,
        };
        let _: IgnoredAny = self
            .write(
                Method::DELETE,
                &format!("/library/{}", kind.path()),
                &removal,
            )
            .await
            .context("musicat did not remove from the library")?;
        Ok(())
    }
}

impl Kind {
    fn path(self) -> &'static str {
        match self {
            Self::Tracks => "tracks",
            Self::Albums => "albums",
            Self::Artists => "artists",
        }
    }
}

/// Ignore other catalogues, but never replace a cached library with a partial listing.
fn saved_tracks(entries: &[Entry]) -> Result<Vec<Track>> {
    entries
        .iter()
        .filter(|entry| entry.source == YOUTUBE_MUSIC)
        .map(|entry| entry.track().context("invalid saved Musicat song id"))
        .collect()
}

impl Entry {
    /// The id of a YouTube Music item, `None` for another source or an empty id.
    fn id(&self) -> Option<&str> {
        (self.source == YOUTUBE_MUSIC && !self.provider_id.is_empty())
            .then_some(self.provider_id.as_str())
    }

    fn added_at(&self) -> Option<i64> {
        music::iso_8601_to_epoch(self.added_at.as_deref())
    }

    fn cover(&self) -> Option<String> {
        self.artwork_url.clone().filter(|url| artwork(url))
    }

    /// The saved credits, and the line that names them: the joined names in full unless the
    /// kept line says more than they do, as for an item saved before credits were kept or with
    /// more artists than the API keeps. The line is never split into names.
    fn credits(&self) -> (String, Vec<ArtistRef>) {
        merged_credits(self.artists.as_deref(), &self.artist_refs)
    }

    /// The saved song as a song of the catalogue, playable by its video id. `None` for a row
    /// that is not a YouTube Music video.
    fn track(&self) -> Option<Track> {
        let id = self.id().filter(|id| video_id(id))?;
        let (artists, refs) = self.credits();
        Some(Track {
            id: Some(TrackId::Provider(id.to_owned())),
            playable: true,
            name: self.title.clone(),
            artists: artists.into(),
            artist_refs: refs.into(),
            album: self.album.clone().unwrap_or_default().into(),
            cover: self.cover().map(Into::into),
            duration: Duration::from_millis(self.duration_ms.unwrap_or(0).into()),
            added_at: self.added_at(),
            ..Track::default()
        })
    }

    fn album(&self) -> Option<Album> {
        let id = self.id()?;
        let cover = self.cover();
        let (artists, artist_refs) = self.credits();
        Some(Album {
            id: ItemId::provider(id),
            name: self.title.clone(),
            artists,
            artist_refs,
            cover_large: cover.clone(),
            cover,
            added_at: self.added_at(),
            ..Album::default()
        })
    }

    fn artist(&self) -> Option<SavedArtist> {
        let id = self.id()?;
        Some(SavedArtist {
            id: ItemId::provider(id),
            name: self.title.clone(),
            cover: self.cover(),
            added_at: self.added_at(),
        })
    }
}

impl Song {
    /// The wire song for a YouTube Music song of the account's own catalog, with its text cut to
    /// what the API keeps. Refuses local files, radio stations, outside songs, non-video ids,
    /// untitled tracks and whatever is an account's own, as [`shared`] tells.
    pub(super) fn of_track(track: &Track) -> Result<Self> {
        anyhow::ensure!(
            shared(track),
            "the musicat api keeps no song that is an account's own"
        );
        let Some(id) = track.provider_id().filter(|id| video_id(id)) else {
            anyhow::bail!("the musicat api keeps only youtube music songs by their video id");
        };
        let title = fit(&track.name, TITLE_LENGTH);
        anyhow::ensure!(!title.is_empty(), "a song needs its title to be saved");
        Ok(Self {
            source: YOUTUBE_MUSIC.to_owned(),
            provider_id: id.to_owned(),
            title,
            artists: some(fit(&track.artists, TITLE_LENGTH)),
            artist_refs: credits(&track.artist_refs),
            album: some(fit(&track.album, TITLE_LENGTH)),
            duration_ms: u32::try_from(track.duration.as_millis())
                .ok()
                .filter(|ms| (1..=i32::MAX as u32).contains(ms)),
            artwork_url: track
                .cover
                .as_deref()
                .filter(|url| artwork(url))
                .map(str::to_owned),
        })
    }

    /// Whether `track` can be encoded as a wire song without sending anything.
    pub(super) fn accepts(track: &Track) -> bool {
        shared(track)
            && track.provider_id().is_some_and(video_id)
            && !fit(&track.name, TITLE_LENGTH).is_empty()
    }

    /// The wire song as a playable catalog [`Track`], setting `added_at` when given. `None` for
    /// any source other than `youtube_music` or a non-video id.
    pub(super) fn track(&self, added_at: Option<i64>) -> Option<Track> {
        if self.source != YOUTUBE_MUSIC || !video_id(&self.provider_id) {
            return None;
        }
        let (artists, refs) = merged_credits(self.artists.as_deref(), &self.artist_refs);
        let cover = self.artwork_url.clone().filter(|url| artwork(url));
        Some(Track {
            id: Some(TrackId::Provider(self.provider_id.clone())),
            playable: true,
            name: self.title.clone(),
            artists: artists.into(),
            artist_refs: refs.into(),
            album: self.album.clone().unwrap_or_default().into(),
            cover: cover.map(Into::into),
            duration: Duration::from_millis(self.duration_ms.unwrap_or(0).into()),
            added_at,
            ..Track::default()
        })
    }
}

impl Item {
    /// The item for a song of the catalogue, with its text cut to what the API keeps.
    fn of_track(track: &Track) -> Result<Self> {
        let song = Song::of_track(track)?;
        Ok(Self {
            source: YOUTUBE_MUSIC,
            provider_id: song.provider_id,
            title: song.title,
            artists: song.artists,
            artist_refs: song.artist_refs,
            album: song.album,
            duration_ms: song.duration_ms,
            artwork_url: song.artwork_url,
        })
    }

    fn of_album(id: &str, album: &Album) -> Result<Self> {
        let cover = album.cover_large.as_deref().or(album.cover.as_deref());
        let mut item = Self::named(id, &album.name, cover)?;
        item.artists = some(fit(&album.artists, TITLE_LENGTH));
        item.artist_refs = credits(&album.artist_refs);
        Ok(item)
    }

    /// An item with its id, its title and a cover the API takes, and nothing else, so a followed
    /// artist carries no credits. A cover the
    /// API would refuse is left out rather than the item.
    fn named(id: &str, title: &str, cover: Option<&str>) -> Result<Self> {
        let title = fit(title, TITLE_LENGTH);
        anyhow::ensure!(!title.is_empty(), "an item needs its title to be saved");
        Ok(Self {
            source: YOUTUBE_MUSIC,
            provider_id: id.to_owned(),
            title,
            artists: None,
            artist_refs: Vec::new(),
            album: None,
            duration_ms: None,
            artwork_url: cover.filter(|url| artwork(url)).map(str::to_owned),
        })
    }
}

/// An album or artist id the API takes, refusing a Musicat playlist id so the account's own
/// ids never reach the catalogue.
fn item_id(id: &str) -> Result<&str> {
    anyhow::ensure!(
        !id.trim().is_empty()
            && id.encode_utf16().count() <= ID_LENGTH
            && !id.chars().any(char::is_control),
        "not an id the musicat library keeps"
    );
    anyhow::ensure!(
        matches!(Held::read(id), Held::Catalog(_)) && ItemId::read(id).soundcloud_id().is_none(),
        "a musicat playlist cannot be saved to the library"
    );
    Ok(id)
}

/// The cursor of the next, older page after the one read `before`, or `None` once the list is
/// done. A cursor that is not a positive 64-bit number, or does not go further back than the
/// last one, is refused so a misbehaving API cannot loop the read forever.
fn older(before: Option<i64>, next: Option<&str>) -> Result<Option<i64>> {
    let Some(next) = next else {
        return Ok(None);
    };
    let cursor = next
        .parse::<i64>()
        .ok()
        .filter(|cursor| *cursor > 0 && next.bytes().all(|b| b.is_ascii_digit()))
        .context("the musicat api sent an unreadable library cursor")?;
    anyhow::ensure!(
        before.is_none_or(|before| cursor < before),
        "the musicat api sent a library cursor that does not go back"
    );
    Ok(Some(cursor))
}

/// The saved credits, and the line that names them: the joined names in full unless the kept
/// line says more than they do, as for an item saved before credits were kept or with more
/// artists than the API keeps. The line is never split into names.
fn merged_credits(kept: Option<&str>, stored: &[Credited]) -> (String, Vec<ArtistRef>) {
    let refs = artist_refs(stored);
    let kept = kept.unwrap_or_default();
    let joined = refs
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match !refs.is_empty() && joined.starts_with(kept) {
        true => (joined, refs),
        false => (kept.to_owned(), refs),
    }
}

/// `text`, or `None` when it is empty.
fn some(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CHANNEL, credit, song};
    use super::*;

    #[test]
    fn desktop_contract_round_trips_a_library_track() {
        let contract = super::super::tests::desktop_contract();
        let entry: Entry = serde_json::from_value(contract["track"].clone()).unwrap();
        let saved = Item::of_track(&entry.track().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(saved).unwrap(), contract["track"]);
    }

    fn entry(source: &str, id: &str) -> Entry {
        Entry {
            source: source.to_owned(),
            provider_id: id.to_owned(),
            title: "Title".to_owned(),
            artists: Some("Someone, Else".to_owned()),
            artist_refs: Vec::new(),
            album: Some("Record".to_owned()),
            duration_ms: Some(200_000),
            artwork_url: Some("https://i.ytimg.com/a.jpg".to_owned()),
            added_at: Some("2026-12-01T00:00:00.000Z".to_owned()),
        }
    }

    /// A saved song lists as the catalogue's playable song, with when it was saved, and only a
    /// YouTube Music video does.
    #[test]
    fn a_saved_song_lists_as_a_playable_catalogue_song() {
        let track = entry(YOUTUBE_MUSIC, "aaaaaaaaaaa").track().unwrap();
        assert_eq!(track.id, Some(TrackId::Provider("aaaaaaaaaaa".to_owned())));
        assert!(track.playable);
        assert_eq!(&*track.artists, "Someone, Else");
        assert_eq!(&*track.album, "Record");
        assert_eq!(track.duration, Duration::from_secs(200));
        assert_eq!(track.added_at, Some(1_796_083_200));
        assert!(entry(YOUTUBE_MUSIC, "not a video").track().is_none());
        assert!(entry("soundcloud", "aaaaaaaaaaa").track().is_none());

        let album = entry(YOUTUBE_MUSIC, "MPREb_x").album().unwrap();
        assert_eq!(album.id, ItemId::provider("MPREb_x"));
        assert_eq!(album.cover.as_deref(), Some("https://i.ytimg.com/a.jpg"));
        assert_eq!(album.added_at, Some(1_796_083_200));
        let mut odd = entry(YOUTUBE_MUSIC, "UCx");
        odd.artwork_url = Some("http://example.com/a.jpg".to_owned());
        let artist = odd.artist().unwrap();
        assert_eq!(artist.id, ItemId::provider("UCx"));
        assert_eq!(artist.cover, None);
    }

    #[test]
    fn malformed_catalogue_songs_do_not_look_like_a_successful_refresh() {
        assert!(
            saved_tracks(&[entry("other", "unknown")])
                .unwrap()
                .is_empty()
        );
        assert!(
            saved_tracks(&[
                entry(YOUTUBE_MUSIC, "aaaaaaaaaaa"),
                entry(YOUTUBE_MUSIC, "")
            ])
            .is_err()
        );
    }

    /// A page reads on only while its cursor goes further back, so the read always ends.
    #[test]
    fn pages_read_back_until_the_cursor_ends() {
        assert_eq!(older(None, None).unwrap(), None);
        assert_eq!(older(None, Some("120")).unwrap(), Some(120));
        assert_eq!(older(Some(120), Some("20")).unwrap(), Some(20));
        assert!(older(Some(120), Some("120")).is_err());
        assert!(older(Some(120), Some("121")).is_err());
        for bad in ["0", "-5", "+5", "1e3", "", "9223372036854775808", "12 "] {
            assert!(older(None, Some(bad)).is_err(), "{bad}");
        }
    }

    /// A saved song carries only what the API keeps, cut to its limits, and nulls for the rest.
    #[test]
    fn a_saved_song_sends_what_the_api_keeps() {
        let track = Track {
            id: Some(TrackId::Provider("aaaaaaaaaaa".to_owned())),
            name: " Song ".to_owned(),
            artists: "Someone".into(),
            cover: Some("http://example.com/a.jpg".into()),
            duration: Duration::from_secs(3),
            ..Track::default()
        };
        let sent = serde_json::to_value(Item::of_track(&track).unwrap()).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "source": "youtube_music",
                "provider_id": "aaaaaaaaaaa",
                "title": "Song",
                "artists": "Someone",
                "artist_refs": [],
                "album": null,
                "duration_ms": 3000,
                "artwork_url": null,
            })
        );
        let other = Track {
            id: Some(TrackId::Provider("4uLU6hMCjMI75M1A2tKUQC".to_owned())),
            ..track.clone()
        };
        assert!(Item::of_track(&other).is_err());
        let untitled = Track {
            name: " ".to_owned(),
            ..track
        };
        assert!(Item::of_track(&untitled).is_err());
    }

    /// An album or artist id goes to the catalogue and the API only when it is one they take,
    /// and a Musicat playlist id never does.
    #[test]
    fn only_a_catalogue_id_is_saved() {
        assert_eq!(item_id("MPREb_x").unwrap(), "MPREb_x");
        for bad in [
            "",
            " ",
            "a\u{0}b",
            &"x".repeat(ID_LENGTH + 1),
            "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11",
        ] {
            assert!(item_id(bad).is_err());
        }
    }

    /// What the API would list back for `item`, read as it reads a page.
    fn listed(item: &Item) -> Entry {
        serde_json::from_value(serde_json::to_value(item).unwrap()).unwrap()
    }

    /// A saved song and album list back with each credit whole, a comma inside a name included,
    /// and a line the API cut, or no line at all, gives way to the credited names in full.
    #[test]
    fn saved_credits_list_back_whole() {
        let refs = vec![
            credit("Tyler, The Creator", Some(ItemId::provider(CHANNEL))),
            credit("Someone", None),
        ];
        let track = Track {
            artists: "Tyler, The Creator & Someone".into(),
            ..song(refs.clone())
        };
        let read = listed(&Item::of_track(&track).unwrap()).track().unwrap();
        assert_eq!(&*read.artists, "Tyler, The Creator & Someone");
        assert_eq!(&*read.artist_refs, refs.as_slice());
        let bare = listed(&Item::of_track(&song(refs)).unwrap());
        assert_eq!(
            &*bare.track().unwrap().artists,
            "Tyler, The Creator, Someone"
        );

        let names = ["a", "b", "c"].map(|c| c.repeat(190)).join(", ");
        let long: Vec<_> = names
            .split(", ")
            .map(|name| credit(name, Some(ItemId::provider(CHANNEL))))
            .collect();
        let album = Album {
            name: "Record".to_owned(),
            artists: names.clone(),
            artist_refs: long.clone(),
            ..Album::default()
        };
        let read = listed(&Item::of_album("MPREb_x", &album).unwrap())
            .album()
            .unwrap();
        assert_eq!((read.artists, read.artist_refs), (names, long));
    }

    /// An item saved before credits were kept shows its line unsplit and makes up no credits.
    #[test]
    fn a_line_alone_stays_a_line() {
        let old: Entry = serde_json::from_value(serde_json::json!({
            "source": "youtube_music",
            "provider_id": "MPREb_x",
            "title": "Record",
            "artists": "Tyler, The Creator",
        }))
        .unwrap();
        let album = old.album().unwrap();
        assert_eq!(album.artists, "Tyler, The Creator");
        assert!(album.artist_refs.is_empty());
    }
}
