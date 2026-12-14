use anyhow::{Context as _, Result, bail};

/// Public sets that hold songs a guest cannot play. SoundCloud answers a guest's
/// `/playlists/{id}?representation=full` with a `track_count` equal to the rows in `tracks`: a
/// deleted or private song is left out of both, and shows only as a set `duration` longer than
/// its listed songs. A region-blocked or preview-only song stays listed with a `BLOCK` or `SNIP`
/// policy and is dropped when the rows become tracks. The second column is what was missing as
/// of December 2026.
const SETS: &[(&str, &str)] = &[
    // the-best-of-2012 by i-D: 13 listed songs, about 170 minutes of the set hidden
    ("3026923", "hidden songs"),
    // ukf-dubstep-2011: 7 listed songs, about 63 minutes hidden
    ("2748421", "hidden songs"),
    // deep-house-2012: 19 listed, 2 region-blocked
    ("142561667", "blocked songs"),
    // best-of-2012-pop-hits: 18 listed, 12 preview-only
    ("1371623665", "preview-only songs"),
    // insane-projects-best-of-2012: 62 listed, 4 blocked, 5 preview-only and about 98 minutes hidden
    ("3217510", "hidden, blocked and preview-only songs"),
];

/// Opens each set as a guest and checks it loads with its playable songs rather than being
/// refused as an incomplete listing. Which songs are blocked depends on the region the probe
/// runs from.
#[tokio::test]
#[ignore = "reads public SoundCloud sets as a guest, with no credentials"]
async fn soundcloud_guest_opens_sets_with_unavailable_songs() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let guest = soundcloud::guest();
    for &(id, holds) in SETS {
        let detail = guest
            .playlist(id)
            .await
            .with_context(|| format!("cannot open the set {id} with {holds}"))?;
        let playable = detail
            .tracks
            .iter()
            .filter(|track| {
                track.playable
                    && track.id.as_ref().and_then(music::TrackId::service)
                        == Some(music::SOUNDCLOUD)
            })
            .count();
        println!(
            "set {id} with {holds}: {} tracks, {playable} playable",
            detail.tracks.len()
        );
        if playable == 0 || playable != detail.tracks.len() {
            bail!(
                "the set {id} opened with {playable} playable of {} tracks",
                detail.tracks.len()
            );
        }
    }
    Ok(())
}
