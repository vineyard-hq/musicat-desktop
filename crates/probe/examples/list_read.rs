//! Reads one public YouTube or YouTube Music playlist as a guest, the way an import reads it,
//! and prints what the list says it holds beside what was read: its stated count, the rows read,
//! the rows that cannot be played or carry no id, and the rows that repeat an earlier one. One
//! request for the list and one for each further page, at most `PAGES`.
//!
//! ```sh
//! LIST=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI cargo run -p probe --example list_read
//! ```

use std::collections::HashMap;

use anyhow::{Context as _, Result};
use music::pace::Host;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let list = std::env::var("LIST").context("LIST names the playlist to read")?;
    let pages: usize = std::env::var("PAGES")
        .ok()
        .and_then(|pages| pages.parse().ok())
        .unwrap_or(10);
    let session = youtube::YouTubeProvider::new().public_session();
    let pace = Host::YouTubeMusic.pace();
    let mut sent = 1;
    let turn = pace.turn().await;
    let detail = session.api.playlist(&list).await?;
    turn.succeeded();
    println!(
        "{:?}: stated {:?} songs, first page {} rows",
        detail.playlist.name,
        detail.playlist.track_count,
        detail.tracks.len()
    );
    let mut tracks = detail.tracks;
    let mut next = detail.continuation;
    while let Some(token) = next.take() {
        if sent > pages {
            println!("stopped after {pages} pages");
            break;
        }
        sent += 1;
        let turn = pace.turn().await;
        let (rows, more) = session.api.playlist_continuation(&token).await?;
        turn.succeeded();
        tracks.extend(rows);
        next = more;
    }
    println!("read {} rows in {sent} requests", tracks.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (at, track) in tracks.iter().enumerate() {
        let id = track
            .id
            .as_ref()
            .and_then(|id| id.provider())
            .map(str::to_owned);
        let repeat = id.as_ref().and_then(|id| seen.get(id).copied());
        if let Some(id) = &id {
            seen.entry(id.clone()).or_insert(at + 1);
        }
        let odd = !track.playable || id.is_none() || repeat.is_some();
        if odd {
            println!(
                "row {:>3}: {:?} by {:?} {}s id {:?} playable {} content {:?}{}",
                at + 1,
                track.name,
                track.artists.to_string(),
                track.duration.as_secs(),
                id,
                track.playable,
                track.content_kind,
                repeat.map_or(String::new(), |of| format!(", repeats row {of}"))
            );
        }
    }
    Ok(())
}
