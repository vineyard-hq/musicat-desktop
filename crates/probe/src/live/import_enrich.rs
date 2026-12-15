use std::time::Duration;

use anyhow::{Result, bail};
use import_sources::enrich;
use music::import::enrich::{AliasKind, Catalog, EnrichError, Enriched, Enrichment};
use music::import::{Credit, Isrc, SourceRecording};

fn client() -> reqwest::Client {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    music::tls::client()
}

fn recording(title: &str, artist: &str, seconds: u64, isrc: Option<&str>) -> SourceRecording {
    let mut recording = SourceRecording::new(0, title);
    recording.artists = vec![Credit::primary(artist)];
    recording.duration = Some(Duration::from_secs(seconds));
    recording.isrc = isrc.and_then(Isrc::new);
    recording
}

/// Asks every enricher about `source`, prints what each said and what the fold makes of it,
/// and gives the answers back by catalog.
async fn ask(source: &SourceRecording) -> Vec<(Catalog, Result<Enrichment, EnrichError>)> {
    let mut answers = Vec::new();
    let mut known = Enriched::new(source);
    for enricher in enrich::all(client()) {
        let answer = enricher
            .enrich(source, true, &std::sync::atomic::AtomicBool::new(false))
            .await;
        eprintln!(
            "{} / {:?}: {}: {answer:#?}",
            source.title,
            source.primary(),
            enricher.catalog().key()
        );
        if let Ok(enrichment) = &answer {
            known.fold(enrichment);
        }
        answers.push((enricher.catalog(), answer));
    }
    eprintln!("{} folded: {known:#?}", source.title);
    answers
}

#[tokio::test]
#[ignore = "asks Deezer and MusicBrainz about three well-known recordings, about eight requests"]
async fn both_catalogs_enrich_recordings_with_and_without_an_isrc() -> Result<()> {
    let mut with_isrc = recording(
        "Never Gonna Give You Up",
        "Rick Astley",
        213,
        Some("GBARL9300135"),
    );
    // a length is all deezer's isrc lookup gives, so it is asked only about a song without one
    with_isrc.duration = None;
    let answers = ask(&with_isrc).await;
    let Ok(deezer) = &answers[0].1 else {
        bail!("deezer knew nothing of an isrc: {:?}", answers[0].1);
    };
    if deezer
        .recording
        .as_ref()
        .and_then(|found| found.duration)
        .is_none()
    {
        bail!("deezer gave no length for an isrc");
    }
    let Ok(musicbrainz) = &answers[1].1 else {
        bail!("musicbrainz knew nothing of an isrc: {:?}", answers[1].1);
    };
    if musicbrainz.recording.is_none() {
        bail!("musicbrainz found no recording for an isrc");
    }

    let without = recording("One More Time", "Daft Punk", 320, None);
    let answers = ask(&without).await;
    let Ok(deezer) = &answers[0].1 else {
        bail!("deezer found no search hit: {:?}", answers[0].1);
    };
    if deezer
        .recording
        .as_ref()
        .and_then(|found| found.isrc.as_ref())
        .is_none()
    {
        bail!("deezer's search hit carried no isrc");
    }

    let other_script = recording("Lemon", "米津玄師", 255, None);
    let answers = ask(&other_script).await;
    let Ok(musicbrainz) = &answers[1].1 else {
        bail!(
            "musicbrainz knew no names of the artist: {:?}",
            answers[1].1
        );
    };
    let latin = musicbrainz.artist.as_ref().is_some_and(|names| {
        names
            .names
            .iter()
            .any(|alias| alias.kind != AliasKind::Sort && alias.name.is_ascii())
    });
    if !latin {
        bail!("musicbrainz gave no latin name for the artist");
    }
    Ok(())
}
