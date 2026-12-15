use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use import_sources::apple::AppleMusic;
use import_sources::deezer::Deezer;
use import_sources::spotify::Spotify;
use music::import::{
    Availability, Completeness, Explicit, ListKind, RetrieveError, Retrieved, Role, Source,
    SourceKind, SourceRef,
};

/// The slowest pace a live check asks of a service: two requests a second.
const PACE: Duration = Duration::from_millis(500);

fn client() -> reqwest::Client {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    music::tls::client()
}

fn list(kind: SourceKind, list: ListKind, id: &str, region: Option<&str>) -> SourceRef {
    SourceRef {
        kind,
        list,
        id: id.to_owned(),
        region: region.map(str::to_owned),
    }
}

/// Prints what a read gave and fails unless it is whole, every row has a title and an artist,
/// and at least `isrc_share` of the rows carry an ISRC.
fn check(what: &str, read: &Retrieved, isrc_share: f32) -> Result<()> {
    let rows = read.entries.len();
    let isrc = read.entries.iter().filter(|row| row.isrc.is_some()).count();
    let unavailable = read
        .entries
        .iter()
        .filter(|row| row.availability == Availability::Unavailable)
        .count();
    let albums = read
        .entries
        .iter()
        .filter(|row| row.album.is_some())
        .count();
    let lengths = read
        .entries
        .iter()
        .filter(|row| row.duration.is_some())
        .count();
    eprintln!(
        "{what}: '{}' read {rows} of {:?}, {:?}; isrc {isrc}, album {albums}, length {lengths}, unavailable {unavailable}",
        read.name, read.expected, read.completeness
    );
    if read.completeness != Completeness::Whole {
        bail!("{what} was not read whole: {:?}", read.completeness);
    }
    if let Some(row) = read.entries.iter().find(|row| {
        row.availability != Availability::Unavailable
            && (row.title.is_empty() || row.primary().is_none())
    }) {
        bail!("{what} has a row without a title or an artist: {row:?}");
    }
    if (isrc as f32) < rows as f32 * isrc_share {
        bail!("{what} has an ISRC on only {isrc} of {rows} rows");
    }
    Ok(())
}

/// Fails when a read of `rows` rows took more than `budget` requests.
fn within(what: &str, sent: u64, budget: u64) -> Result<()> {
    eprintln!("{what}: {sent} requests, budget {budget}");
    if sent > budget {
        bail!("{what} took {sent} requests, more than its budget of {budget}");
    }
    Ok(())
}

/// What each row of a read carries, counted over the rows.
fn fields(what: &str, read: &Retrieved) {
    let rows = &read.entries;
    let explicit = rows
        .iter()
        .filter(|row| row.explicit != Explicit::Unknown)
        .count();
    let guests = rows
        .iter()
        .filter(|row| {
            row.artists
                .iter()
                .any(|credit| credit.role == Role::Featured)
        })
        .count();
    let several = rows.iter().filter(|row| row.artists.len() > 1).count();
    let exact = rows
        .iter()
        .filter(|row| {
            row.duration
                .is_some_and(|length| length.subsec_millis() != 0)
        })
        .count();
    eprintln!(
        "{what}: of {} rows, explicit known {explicit}, several artists {several}, guests apart {guests}, length to the ms {exact}",
        rows.len()
    );
    if let Some(row) = rows.get(rows.len().saturating_sub(1)) {
        eprintln!("{what}: last row {row:?}");
    }
}

#[tokio::test]
#[ignore = "reads a public Spotify playlist of several hundred songs as an anonymous visitor"]
async fn spotify_reads_a_long_playlist_whole_within_its_budget() -> Result<()> {
    let spotify = Spotify::paced(client(), PACE);
    // Deep Focus, an editorial playlist of about 265 songs
    let source = list(
        SourceKind::Spotify,
        ListKind::Playlist,
        "37i9dQZF1DWZeKCadgRdKQ",
        None,
    );
    let read = spotify
        .retrieve(&source, &AtomicBool::new(false))
        .await
        .context("cannot read the playlist")?;
    if read.expected.unwrap_or(0) <= 100 {
        bail!("the playlist is no longer longer than the embed's 100 rows");
    }
    fields("spotify playlist", &read);
    // the embed, the page, the script and a query a hundred rows
    let pages = read.entries.len().div_ceil(100) as u64;
    within("spotify playlist", spotify.sent(), 3 + pages)?;
    check("spotify playlist", &read, 0.0)?;
    // one song's own metadata, as an import asks for a song it could not decide
    let mut song = read.entries[read.entries.len() - 1].clone();
    let before = spotify.sent();
    let details = spotify.details().context("spotify has no song details")?;
    let added = details
        .detail(&mut song, &std::sync::atomic::AtomicBool::new(false))
        .await
        .context("no song details")?;
    eprintln!("spotify song details: added {added}, {song:?}");
    within("spotify song details", spotify.sent() - before, 1)?;
    if song.isrc.is_none() {
        bail!("the song details gave no ISRC");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "reads a public Spotify album and song as an anonymous visitor"]
async fn spotify_reads_an_album_and_a_song() -> Result<()> {
    let spotify = Spotify::paced(client(), PACE);
    // Abbey Road (Remastered 2009)
    let album = list(
        SourceKind::Spotify,
        ListKind::Album,
        "0ETFjACtuP2ADo6LFhL6HN",
        None,
    );
    let read = spotify
        .retrieve(&album, &AtomicBool::new(false))
        .await
        .context("cannot read the album")?;
    // a list read carries no ISRC; a song's own details do, and only an import's undecided songs
    // ask for them
    check("spotify album", &read, 0.0)?;
    let preview = spotify
        .preview(&album)
        .await
        .context("cannot preview the album")?;
    eprintln!("spotify album preview: {preview:?}");
    let song = list(
        SourceKind::Spotify,
        ListKind::Track,
        "2EqlS6tkEnglzr7tkKAAYD",
        None,
    );
    let read = spotify
        .retrieve(&song, &AtomicBool::new(false))
        .await
        .context("cannot read the song")?;
    check("spotify song", &read, 0.0)?;
    eprintln!("spotify song: {:?}", read.entries[0]);
    Ok(())
}

#[tokio::test]
#[ignore = "reads a public Apple Music playlist longer than 100 songs as an anonymous visitor"]
async fn apple_music_reads_a_long_playlist_whole_within_its_budget() -> Result<()> {
    let apple = AppleMusic::paced(client(), PACE);
    // Baby Sleep, the longest editorial playlist found, 148 songs
    let source = list(
        SourceKind::AppleMusic,
        ListKind::Playlist,
        "pl.1a781a94089a474bbf7efdddc4cf6c94",
        Some("us"),
    );
    let preview = apple
        .preview(&source)
        .await
        .context("cannot preview the playlist")?;
    eprintln!("apple music preview: {preview:?}");
    let read = apple
        .retrieve(&source, &AtomicBool::new(false))
        .await
        .context("cannot read the playlist")?;
    if read.expected.unwrap_or(0) <= 100 {
        bail!("the playlist is no longer longer than 100 songs");
    }
    fields("apple music playlist", &read);
    // the preview's page, then the page, the script and a catalog page a hundred rows
    let pages = read.entries.len().div_ceil(100) as u64;
    within("apple music playlist", apple.sent(), 3 + pages)?;
    check("apple music playlist", &read, 0.95)
}

#[tokio::test]
#[ignore = "reads a public Apple Music album and song as an anonymous visitor"]
async fn apple_music_reads_an_album_and_a_song() -> Result<()> {
    let apple = AppleMusic::paced(client(), PACE);
    // Abbey Road (Remastered), and Come Together on it
    let album = list(
        SourceKind::AppleMusic,
        ListKind::Album,
        "1441164426",
        Some("us"),
    );
    let read = apple
        .retrieve(&album, &AtomicBool::new(false))
        .await
        .context("cannot read the album")?;
    check("apple music album", &read, 1.0)?;
    let song = list(
        SourceKind::AppleMusic,
        ListKind::Track,
        "1441164430",
        Some("us"),
    );
    let read = apple
        .retrieve(&song, &AtomicBool::new(false))
        .await
        .context("cannot read the song")?;
    check("apple music song", &read, 1.0)?;
    eprintln!("apple music song: {:?}", read.entries[0]);
    Ok(())
}

#[tokio::test]
#[ignore = "reads a public Deezer playlist of over a thousand songs through the public API"]
async fn deezer_reads_a_long_playlist_whole_within_its_budget() -> Result<()> {
    let deezer = Deezer::paced(client(), PACE);
    // a public playlist of over 1,000 songs, found by the API's own playlist search
    let source = list(SourceKind::Deezer, ListKind::Playlist, "10280007642", None);
    let read = deezer
        .retrieve(&source, &AtomicBool::new(false))
        .await
        .context("cannot read the playlist")?;
    if read.expected.unwrap_or(0) <= 1000 {
        bail!("the playlist no longer spans more than one page");
    }
    fields("deezer playlist", &read);
    // the playlist, then a page a thousand rows
    let pages = read.entries.len().div_ceil(1000) as u64;
    within("deezer playlist", deezer.sent(), 1 + pages)?;
    check("deezer playlist", &read, 0.95)
}

#[tokio::test]
#[ignore = "reads a public Deezer album and song through the public API"]
async fn deezer_reads_an_album_and_a_song() -> Result<()> {
    let deezer = Deezer::paced(client(), PACE);
    // Discovery, and Harder, Better, Faster, Stronger on it
    let album = list(SourceKind::Deezer, ListKind::Album, "302127", None);
    let read = deezer
        .retrieve(&album, &AtomicBool::new(false))
        .await
        .context("cannot read the album")?;
    fields("deezer album", &read);
    within("deezer album", deezer.sent(), 2)?;
    check("deezer album", &read, 0.0)?;
    let song = list(SourceKind::Deezer, ListKind::Track, "3135556", None);
    let read = deezer
        .retrieve(&song, &AtomicBool::new(false))
        .await
        .context("cannot read the song")?;
    check("deezer song", &read, 1.0)?;
    let missing = list(SourceKind::Deezer, ListKind::Playlist, "1", None);
    match deezer.retrieve(&missing, &AtomicBool::new(false)).await {
        Err(RetrieveError::NotFound) => Ok(()),
        other => bail!("a missing playlist answered {other:?}"),
    }
}
