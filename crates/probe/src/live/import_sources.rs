use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use import_sources::spotify::Spotify;
use music::import::{
    Availability, Completeness, ListKind, Retrieved, Source, SourceKind, SourceRef,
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

#[tokio::test]
#[ignore = "reads a public Spotify playlist of several hundred songs as an anonymous visitor"]
async fn spotify_reads_a_long_playlist_whole_with_isrcs() -> Result<()> {
    let spotify = Spotify::paced(client(), PACE);
    // Deep Focus, an editorial playlist of about 265 songs
    let source = list(
        SourceKind::Spotify,
        ListKind::Playlist,
        "37i9dQZF1DWZeKCadgRdKQ",
        None,
    );
    let read = spotify
        .retrieve(&source)
        .await
        .context("cannot read the playlist")?;
    if read.expected.unwrap_or(0) <= 100 {
        bail!("the playlist is no longer longer than the embed's 100 rows");
    }
    check("spotify playlist", &read, 0.95)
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
        .retrieve(&album)
        .await
        .context("cannot read the album")?;
    check("spotify album", &read, 1.0)?;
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
        .retrieve(&song)
        .await
        .context("cannot read the song")?;
    check("spotify song", &read, 1.0)?;
    eprintln!("spotify song: {:?}", read.entries[0]);
    Ok(())
}
