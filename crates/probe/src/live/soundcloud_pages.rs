use anyhow::{Context as _, Result, bail};
use futures::StreamExt as _;

/// Flickermood by forss, one of SoundCloud's oldest public songs, with a description, tags,
/// timed comments and listeners who played it often.
const SONG: &str = "293";
/// ODESZA, whose public profile lists a few dozen albums, EPs and singles as sets, beside
/// tracks uploaded outside them.
const ARTIST: &str = "18604897";

/// Reads what a song's own page shows beside it, as a guest: its notes, its waveform and its
/// top fans. Each is public on SoundCloud's site with no sign-in.
#[tokio::test]
#[ignore = "reads a public SoundCloud song page as a guest, with no credentials"]
async fn soundcloud_guest_reads_a_song_page() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let guest = soundcloud::guest();
    let pages = guest
        .song_pages()
        .context("the guest reads no song pages")?;
    let track = guest.track(SONG).await.context("cannot open the song")?;
    let notes = pages.notes(&track).await.context("cannot read its notes")?;
    let waveform = pages
        .waveform(&track)
        .await
        .context("cannot read its waveform")?;
    let fans = pages.fans(&track).await.context("cannot read its fans")?;
    println!(
        "song {SONG}: description {} chars, tags {:?}, {:?} comments, {} levels, {} top fans",
        notes.description.as_deref().map_or(0, str::len),
        notes.tags,
        notes.comments,
        waveform.as_ref().map_or(0, Vec::len),
        fans.as_ref().map_or(0, |fans| fans.top.len()),
    );
    if waveform.is_none_or(|levels| levels.is_empty()) {
        bail!("the song {SONG} drew no waveform");
    }
    if fans.is_none_or(|fans| fans.top.is_empty()) {
        bail!("the song {SONG} ranked no fans");
    }
    Ok(())
}

/// Reads an artist's own playlists and their releases past the first few, as a guest.
#[tokio::test]
#[ignore = "reads a public SoundCloud artist as a guest, with no credentials"]
async fn soundcloud_guest_pages_an_artists_releases() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let guest = soundcloud::guest();
    let catalogue = guest
        .artist_catalogue(ARTIST)
        .await
        .context("cannot read the artist's playlists")?;
    let mut pages = guest
        .artist_releases(ARTIST)
        .await
        .context("cannot open the artist's releases")?
        .context("the guest lists no releases past the overview")?;
    let mut releases = Vec::new();
    while let Some(page) = pages.next().await {
        releases.extend(page.context("cannot read a page of releases")?.items);
    }
    let singles: Vec<_> = releases
        .iter()
        .filter(|release| {
            release.track_count == 1 && release.release_type == music::ReleaseType::Single
        })
        .filter_map(|release| {
            release
                .id
                .soundcloud_id()
                .filter(|id| id.starts_with("tracks:"))
        })
        .collect();
    println!(
        "artist {ARTIST}: {} playlists, {} releases, {} of them loose uploads",
        catalogue.playlists.len(),
        releases.len(),
        singles.len()
    );
    if releases.is_empty() {
        bail!("the artist {ARTIST} listed no releases");
    }
    let Some(single) = singles.first() else {
        bail!("the artist {ARTIST} listed no loose uploads as singles");
    };
    let detail = guest
        .album(single)
        .await
        .context("cannot open a loose upload as a single")?;
    println!(
        "single {single}: {:?} holds {} track",
        detail.album.name,
        detail.tracks.len()
    );
    if detail.tracks.len() != 1 {
        bail!("the single {single} holds {} tracks", detail.tracks.len());
    }
    Ok(())
}
