//! A Musicat track's lyrics are asked of Musicat alone, with the real Musicat source deciding.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use logic::lyrics::{allowed, gather, sole};
use music::{LyricsHit, LyricsProvider, LyricsQuery, TrackKey};

/// An outside source that counts how often it is asked.
struct Outside(&'static str, AtomicUsize);

#[async_trait]
impl LyricsProvider for Outside {
    fn name(&self) -> &'static str {
        self.0
    }

    async fn search(&self, _query: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }
}

const UPLOAD: &str = "00000000-0000-4000-8000-000000000000";
const VIDEO: &str = "abcdefghijk";

/// A lookup for a track of the account `provider`, run the way the app runs one. Returns how
/// often the outside sources were asked.
fn outside_calls(provider: &'static str, kind: &'static str, id: &str) -> usize {
    let outside = [
        Arc::new(Outside("LrcLib", AtomicUsize::new(0))),
        Arc::new(Outside("Kugou", AtomicUsize::new(0))),
        Arc::new(Outside("Apple Music", AtomicUsize::new(0))),
    ];
    let mut every: Vec<Arc<dyn LyricsProvider>> = vec![Arc::new(musicat::MusicatLyrics::new())];
    every.extend(
        outside
            .iter()
            .map(|source| source.clone() as Arc<dyn LyricsProvider>),
    );
    let query = LyricsQuery {
        title: "Song".to_owned(),
        artist: "Singer".to_owned(),
        track: Some(TrackKey {
            provider,
            kind,
            id: id.to_owned(),
        }),
        ..LyricsQuery::default()
    };
    let only = sole(&every, query.track.as_ref());
    let asked = allowed(every.clone(), only.as_deref(), |source| source.name());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let (sender, _incoming) = tokio::sync::mpsc::unbounded_channel();
        gather(asked, query, sender).await.expect("the lookup");
    });
    outside
        .iter()
        .map(|source| source.1.load(Ordering::SeqCst))
        .sum()
}

/// The account slug has no sign-in kept, so the Musicat source answers nothing without the
/// network, which is the empty answer an outside source must still not be asked after.
#[test]
fn a_musicat_track_reaches_no_outside_source() {
    assert_eq!(outside_calls("musicat-unused0", "musicat", UPLOAD), 0);
    assert_eq!(outside_calls("musicat-unused0", music::YOUTUBE, VIDEO), 0);
}

#[test]
fn a_track_of_another_provider_reaches_every_outside_source() {
    assert_eq!(outside_calls("jellyfin", "jellyfin", UPLOAD), 3);
}

/// The browser account plays the public catalog. Its downloads can ask for online lyrics.
#[test]
fn the_browser_accounts_public_catalog_can_get_lyrics() {
    assert_eq!(
        outside_calls(music::MUSICAT_ACCOUNT, music::YOUTUBE, UPLOAD),
        0
    );
    assert_eq!(
        outside_calls(music::MUSICAT_ACCOUNT, music::YOUTUBE, VIDEO),
        3
    );
}
