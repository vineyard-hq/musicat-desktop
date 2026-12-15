//! Asks the recording searches the import matcher uses for one well-known recording, as a guest
//! of YouTube Music and SoundCloud, and prints what each answers: songs, videos with their kinds,
//! albums, an album's tracks, availability by id and SoundCloud uploads. About a dozen requests,
//! one at a time through the hosts' shared pace.
//!
//! ```sh
//! cargo run -p probe --example recording_search
//! QUERY="Bohemian Rhapsody Queen" ALBUM="A Night at the Opera Queen" cargo run -p probe --example recording_search
//! ```

use anyhow::{Context as _, Result};
use music::Track;
use music::features::{RecordingHit, RecordingSearch, UploadSearch};
use music::pace::Host;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let query = std::env::var("QUERY").unwrap_or_else(|_| "Bohemian Rhapsody Queen".into());
    let album = std::env::var("ALBUM").unwrap_or_else(|_| "A Night at the Opera Queen".into());
    let session = youtube::YouTubeProvider::new().public_session();
    let search = session
        .features
        .get::<dyn RecordingSearch>()
        .context("the guest session offers no recording search")?;
    let youtube = Host::YouTubeMusic.pace();

    let turn = youtube.turn().await;
    let songs = search.songs(&query).await?;
    turn.succeeded();
    show("songs", &songs);

    let turn = youtube.turn().await;
    let videos = search.videos(&query).await?;
    turn.succeeded();
    show("videos", &videos);

    let turn = youtube.turn().await;
    let albums = search.albums(&album).await?;
    turn.succeeded();
    println!("albums: {}", albums.len());
    for found in albums.iter().take(3) {
        println!(
            "  {} | {} | {:?}",
            found.id.as_str(),
            found.name,
            found.year
        );
    }

    if let Some(first) = albums.first() {
        let turn = youtube.turn().await;
        let tracks = search.album_tracks(first.id.as_str()).await?;
        turn.succeeded();
        show("album tracks", &tracks);
    }

    let ids: Vec<&str> = songs
        .iter()
        .chain(&videos)
        .take(4)
        .filter_map(|hit| hit.track.id.as_ref()?.provider())
        .chain(
            std::env::var("MISSING")
                .ok()
                .as_deref()
                .map(|_| "xxxxxxxxxxx"),
        )
        .collect();
    let turn = youtube.turn().await;
    let known = search.tracks(&ids).await?;
    turn.succeeded();
    println!("tracks by id: asked {}, listed {}", ids.len(), known.len());
    for track in &known {
        line(track);
    }

    let mut guest = music::Features::default();
    guest = soundcloud::register(guest);
    let uploads = guest
        .get::<dyn UploadSearch>()
        .context("no upload search registered")?;
    let pace = Host::SoundCloud.pace();
    let turn = pace.turn().await;
    let found = uploads.uploads(&query).await?;
    turn.succeeded();
    println!("soundcloud uploads: {}", found.len());
    for hit in found.iter().take(5) {
        println!(
            "  uploader {:?} credited {:?} isrc {:?}",
            hit.uploader, hit.credited, hit.track.meta.isrc
        );
        line(&hit.track);
    }
    let ids: Vec<String> = found
        .iter()
        .take(3)
        .filter_map(|hit| hit.track.id.as_ref()?.inside()?.into_provider())
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let turn = pace.turn().await;
    let known = uploads.uploads_by_id(&ids).await?;
    turn.succeeded();
    println!(
        "soundcloud by id: asked {}, listed {}",
        ids.len(),
        known.len()
    );
    Ok(())
}

fn show(label: &str, hits: &[RecordingHit]) {
    println!("{label}: {}", hits.len());
    for hit in hits.iter().take(5) {
        print!("  {:?} ", hit.kind);
        line(&hit.track);
    }
}

fn line(track: &Track) {
    println!(
        "{} | {} | {} | {} | {:?} | playable {}",
        track
            .id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        track.name,
        track.artists,
        track.album,
        track.duration,
        track.playable
    );
}
