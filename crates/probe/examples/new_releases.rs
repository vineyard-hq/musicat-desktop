//! Asks the guest YouTube Music catalogue for the new releases of a few artists, the way the
//! New Releases feed asks it for the artists a Musicat account follows, and prints what came
//! back with how many requests and how long each read took. The second read of the same artists
//! shows what a later refresh costs once their release days are remembered.
//!
//! ```sh
//! cargo run -p probe --example new_releases
//! ARTISTS="UCPC0L1d253x-KuMNwa05TpA,UCiMhD4jzUqG-IgPzUmmytRQ" SINCE=2026-06-22 cargo run -p probe --example new_releases
//! ```

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context as _, Result};
use music::ReleaseDate;
use music::features::NewReleases;

/// The channels of a few artists who release often, asked about when `ARTISTS` names none.
const ARTISTS: &str = "UCPC0L1d253x-KuMNwa05TpA,UCiMhD4jzUqG-IgPzUmmytRQ";
/// How many requests `ytmusic` has logged sending.
static REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// Counts the requests `ytmusic` logs, one line for each answer it gets.
struct Counter;

impl log::Log for Counter {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("ytmusic")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) && record.args().to_string().contains(" via ") {
            REQUESTS.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {}
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    log::set_logger(&Counter).ok();
    log::set_max_level(log::LevelFilter::Debug);

    let artists: Vec<String> = std::env::var("ARTISTS")
        .unwrap_or_else(|_| ARTISTS.into())
        .split(',')
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    let since = std::env::var("SINCE").unwrap_or_else(|_| "2026-06-22".into());
    let since = ReleaseDate::parse(&since)
        .and_then(ReleaseDate::full_day)
        .context("SINCE is not a day such as 2026-06-22")?;
    let session = youtube::YouTubeProvider::new().public_session();
    let releases = session
        .features
        .get::<dyn NewReleases>()
        .context("the guest session offers no new releases")?;

    for read in ["first read", "second read"] {
        let (before, started) = (REQUESTS.load(Ordering::Relaxed), Instant::now());
        let answers = releases.releases_since(&artists, since, false).await?;
        let requests = REQUESTS.load(Ordering::Relaxed) - before;
        println!(
            "{read}: {} artists, {requests} requests, {:.1}s",
            artists.len(),
            started.elapsed().as_secs_f64()
        );
        for (artist, answer) in artists.iter().zip(answers) {
            match answer {
                Ok((catalogue, older)) => {
                    println!(
                        "  {artist}: {} releases, older {older}",
                        catalogue.albums.len()
                    );
                    for album in &catalogue.albums {
                        let day = album
                            .release_date
                            .map_or_else(|| "undated".to_owned(), |day| day.to_string());
                        println!(
                            "    {day} | {:?} | {} | {}",
                            album.release_type, album.name, album.artists
                        );
                    }
                }
                Err(error) => println!("  {artist}: failed: {error:#}"),
            }
        }
    }
    Ok(())
}
