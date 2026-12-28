//! Compare the first page from each service on the same scale. Only the search
//! result is deduplicated. Queue entries and saved recordings keep their own ids.
//!
//! The guest catalogue answers an ordinary search with songs alone, so artists, albums and
//! playlists come from the account's catalogue as it found them.

use music::TrackId;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use music::{Found, SearchPart, Track};
use tokio::sync::mpsc::Sender;

/// Desktop can display the primary answer while the same search waits for guest tracks.
/// The command line has one response, so it only waits if the primary has nothing playable.
pub(super) async fn interactive(
    query: &str,
    primary: impl Future<Output = Found>,
    guest: impl Future<Output = Result<Vec<Track>>>,
    preview: Option<&Sender<SearchPart>>,
) -> Found {
    tokio::pin!(primary, guest);
    tokio::select! {
        biased;
        extra = &mut guest => {
            if let Some(tx) = preview
                && let Ok(rows) = &extra
                && !rows.is_empty()
                && let Ok(slot) = tx.try_reserve()
            {
                slot.send(SearchPart::FallbackTracks(rows.clone()));
            }
            merge(query, primary.await, extra)
        }
        found = &mut primary => {
            if let Ok(rows) = &found.tracks
                && rows.iter().any(|track| track.playable)
            {
                let Some(tx) = preview else { return found };
                // Earlier song previews can be missing videos. Publish the full track list
                // before waiting for SoundCloud, including a possible video-only answer.
                if let Ok(slot) = tx.try_reserve() {
                    slot.send(SearchPart::Tracks(rows.clone()));
                }
                // Keep both futures owned by the query. Closing the results or replacing
                // the query must not leave a background request behind.
                let extra = tokio::select! {
                    biased;
                    () = tx.closed() => return found,
                    extra = &mut guest => extra,
                };
                return match extra {
                    Ok(rows) if !rows.is_empty() => merge(query, found, Ok(rows)),
                    _ => found,
                };
            }
            merge(query, found, guest.await)
        }
    }
}

/// Blends the guest songs into the primary answer. Every other kind stays the primary's own,
/// a failure included, since the guest was never asked for it.
fn merge(query: &str, primary: Found, guest: Result<Vec<Track>>) -> Found {
    let query = words(query);
    let query: Vec<_> = query.split_whitespace().collect();
    Found {
        tracks: ranked(primary.tracks, guest, |track, rank| {
            (
                track.playable,
                relevance(&query, &track.name, &track.artists, rank),
            )
        })
        .map(unique_tracks),
        ..primary
    }
}

/// One failed request should never hide the other service's results.
fn ranked<T, K: Ord>(
    left: Result<Vec<T>>,
    right: Result<Vec<T>>,
    score: impl Fn(&T, usize) -> K,
) -> Result<Vec<T>> {
    let (left, right) = match (left, right) {
        (Ok(a), Ok(b)) => (a, b),
        // An empty page from one service cannot prove that the other has no
        // matches. Preserve a YouTube pause, but don't mark both services offline
        // when just one timed out.
        (Ok(rows), Err(error)) | (Err(error), Ok(rows)) if rows.is_empty() => {
            if music::trouble::youtube_blocked(&format!("{error:#}")) {
                return Err(error);
            }
            anyhow::bail!("incomplete catalogue search")
        }
        (other, Err(_)) | (Err(_), other) => return other,
    };
    let mut rows: Vec<_> = [left, right]
        .into_iter()
        .flat_map(|rows| rows.into_iter().enumerate())
        .map(|(rank, row)| (Reverse(score(&row, rank)), row))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(rows.into_iter().map(|(_, item)| item).collect())
}

/// Reward covering the query, then prefer a focused title over extra qualifiers
/// such as a remix name. Each service's original order breaks close matches.
fn relevance(query: &[&str], title: &str, artist: &str, rank: usize) -> usize {
    let title = words(title);
    let artist = words(artist);
    let tokens: Vec<_> = title.split_whitespace().collect();
    let covered = query
        .iter()
        .filter(|q| tokens.contains(q) || artist.split_whitespace().any(|a| a == **q))
        .count();
    let precise = tokens.iter().filter(|t| query.contains(t)).count();
    60 * covered / query.len().max(1) + 25 * precise / tokens.len().max(1) + 75 / (5 + rank)
}

fn words(raw: &str) -> String {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn unique_tracks(rows: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut paired = HashSet::new();
    let mut kept: Vec<(Track, String, String)> = Vec::new();
    for row in rows {
        if let Some(id) = &row.id
            && !seen.insert(id.clone())
        {
            continue;
        }
        let title = words(&row.name);
        let title = title.strip_suffix(" official audio").unwrap_or(&title);
        let artist = words(&row.artists);
        // Each result can account for at most one upload on the other service, and only with
        // positive recording identity (matching nonempty ISRC) plus the variant guards below.
        if let Some(code) = isrc(&row)
            && let Some(index) =
                kept.iter()
                    .enumerate()
                    .position(|(index, (other, other_title, other_artist))| {
                        if paired.contains(&index) {
                            return false;
                        }
                        // Two uploads on the same service remain distinct even when their tags match.
                        if row.id.as_ref().and_then(TrackId::service)
                            == other.id.as_ref().and_then(TrackId::service)
                            || artist.is_empty()
                            || title.is_empty()
                            || row.duration.is_zero()
                            || other.duration.is_zero()
                            || row.duration.abs_diff(other.duration) > Duration::from_secs(3)
                            || row.explicit != other.explicit
                            || (row.album != other.album
                                && (music::version::versioned_release(&row.album)
                                    || music::version::versioned_release(&other.album)))
                            || row.versions() != other.versions()
                        {
                            return false;
                        }
                        title == other_title
                            && artist == *other_artist
                            && isrc(other).is_some_and(|other| code.eq_ignore_ascii_case(other))
                    })
        {
            // Keep the stronger rank, but never replace a playable primary result the
            // listener may have selected with another service's copy of that recording.
            if row.playable && matches!(row.id, Some(TrackId::Provider(_))) {
                kept[index].0 = row;
            }
            paired.insert(index);
            continue;
        }
        kept.push((row, title.to_owned(), artist));
    }
    kept.into_iter().map(|(row, _, _)| row).collect()
}

fn isrc(track: &Track) -> Option<&str> {
    track
        .meta
        .isrc
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::anyhow;
    use music::{Album, ArtistRef, ItemId, Playlist, SavedArtist};

    use super::*;

    fn found(
        tracks: Result<Vec<Track>>,
        albums: Result<Vec<Album>>,
        playlists: Result<Vec<Playlist>>,
        artists: Result<Vec<SavedArtist>>,
    ) -> Found {
        Found {
            tracks,
            albums,
            playlists,
            artists,
        }
    }

    fn tracks_only(tracks: Vec<Track>) -> Found {
        found(Ok(tracks), Ok(Vec::new()), Ok(Vec::new()), Ok(Vec::new()))
    }

    fn yt_track(id: &str, name: &str, artists: &str, secs: u64) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            artists: artists.into(),
            artist_refs: Arc::from([ArtistRef {
                name: artists.to_owned(),
                id: Some(ItemId::provider(format!("uc-{artists}"))),
                channel: false,
            }]),
            album: "Studio Album".into(),
            cover: Some("https://img.example/yt.jpg".into()),
            duration: Duration::from_secs(secs),
            playable: true,
            ..Track::default()
        }
    }

    fn sc_track(id: &str, name: &str, artists: &str, secs: u64) -> Track {
        Track {
            id: Some(TrackId::outside("soundcloud", id)),
            name: name.to_owned(),
            artists: artists.into(),
            artist_refs: Arc::from([ArtistRef {
                name: artists.to_owned(),
                id: None,
                channel: false,
            }]),
            cover: Some("https://img.example/sc.jpg".into()),
            duration: Duration::from_secs(secs),
            playable: true,
            ..Track::default()
        }
    }

    fn with_isrc(mut track: Track, code: &str) -> Track {
        track.meta.edit(|meta| meta.isrc = Some(code.to_owned()));
        track
    }

    #[tokio::test]
    async fn search_previews_guest_songs_before_the_primary_answers_and_merges_both() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (release, wait) = tokio::sync::oneshot::channel();
        let primary = async {
            wait.await.unwrap();
            tracks_only(vec![yt_track("yt", "Song", "Artist", 180)])
        };
        let guest = async { Ok(vec![sc_track("sc", "Remix", "Artist", 210)]) };
        let mut result = std::pin::pin!(interactive("artist", primary, guest, Some(&tx)));
        tokio::select! {
            biased;
            _ = &mut result => panic!("search finished before the primary answered"),
            () = std::future::ready(()) => {}
        }
        let SearchPart::FallbackTracks(rows) = rx.try_recv().unwrap() else {
            panic!("expected a guest preview");
        };
        assert_eq!(rows[0].name, "Remix");
        release.send(()).unwrap();
        assert_eq!(result.await.tracks.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn desktop_search_shows_primary_before_late_guest_and_keeps_both() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (release, wait) = tokio::sync::oneshot::channel();
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let guest = async {
            wait.await.unwrap();
            Ok(vec![sc_track("sc", "Song Remix", "Artist", 220)])
        };
        let mut result = std::pin::pin!(interactive("song", primary, guest, Some(&tx)));
        let preview = tokio::select! {
            biased;
            _ = &mut result => panic!("desktop dropped the guest search"),
            part = rx.recv() => part,
            () = tokio::time::sleep(Duration::from_secs(1)) => panic!("primary was held back"),
        };
        let Some(SearchPart::Tracks(rows)) = preview else {
            panic!("missing primary tracks")
        };
        assert_eq!(rows[0].id, Some(TrackId::Provider("yt".into())));
        release.send(()).unwrap();
        let tracks = result.await.tracks.unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, rows[0].id);
        assert_eq!(tracks[1].id, Some(TrackId::outside("soundcloud", "sc")));
    }

    #[tokio::test]
    async fn closing_the_preview_cancels_a_stalled_guest_without_losing_primary() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let guest = async move {
            wait.await.unwrap();
            Ok(Vec::new())
        };
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let observe = async move {
            assert!(matches!(rx.recv().await, Some(SearchPart::Tracks(_))));
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(interactive("song", primary, guest, Some(&tx)), observe)
        })
        .await
        .unwrap();
        assert!(release.is_closed());
        assert_eq!(result.tracks.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn late_guest_failure_or_empty_response_keeps_the_displayed_order() {
        for extra in [Err(anyhow!("unavailable")), Ok(Vec::new())] {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let primary = async {
                tracks_only(vec![
                    yt_track("original", "Original", "Artist", 180),
                    yt_track("other", "Other", "Artist", 200),
                ])
            };
            let guest = async {
                tokio::task::yield_now().await;
                extra
            };
            let result = interactive("other", primary, guest, Some(&tx)).await;
            assert_eq!(result.tracks.unwrap()[0].name, "Original");
        }
    }

    #[tokio::test]
    async fn search_waits_for_playable_guest_songs_if_primary_hits_are_unavailable() {
        let mut song = yt_track("yt", "Song", "Artist", 180);
        song.playable = false;
        let primary = async { tracks_only(vec![song]) };
        let guest = async {
            tokio::task::yield_now().await;
            Ok(vec![sc_track("sc", "Song", "Artist", 180)])
        };
        let tracks = interactive("song", primary, guest, None)
            .await
            .tracks
            .unwrap();
        assert!(tracks[0].playable);
    }

    #[tokio::test]
    async fn interactive_search_never_waits_for_guest_when_primary_has_songs() {
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            interactive("song", primary, std::future::pending(), None),
        )
        .await
        .expect("a stalled guest held up the primary answer");
        assert_eq!(result.tracks.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn interactive_search_keeps_guest_songs_when_only_an_artist_matched() {
        let primary = Found {
            artists: Ok(vec![SavedArtist {
                id: ItemId::provider("yt-artist"),
                name: "Artist".into(),
                ..SavedArtist::default()
            }]),
            ..tracks_only(Vec::new())
        };
        let result = interactive(
            "artist",
            async { primary },
            async {
                tokio::task::yield_now().await;
                Ok(vec![sc_track("sc", "Song", "Artist", 180)])
            },
            None,
        )
        .await;
        assert_eq!(result.artists.unwrap()[0].id, ItemId::provider("yt-artist"));
        assert_eq!(
            result.tracks.unwrap()[0].id,
            Some(TrackId::outside("soundcloud", "sc"))
        );
    }

    #[tokio::test]
    async fn interactive_search_keeps_ready_guest_hits_and_waits_when_primary_is_empty() {
        let guest = || Ok(vec![sc_track("sc", "Song", "Artist", 180)]);
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let both = interactive("song", primary, async { guest() }, None).await;
        assert_eq!(both.tracks.unwrap().len(), 2);

        let fallback = interactive(
            "song",
            async { tracks_only(vec![]) },
            async {
                tokio::task::yield_now().await;
                guest()
            },
            None,
        )
        .await;
        assert_eq!(
            fallback.tracks.unwrap()[0].id,
            Some(TrackId::outside("soundcloud", "sc"))
        );
    }

    #[test]
    fn blends_tracks_by_relevance_without_blindly_preferring_youtube() {
        let primary = tracks_only(vec![yt_track(
            "yt-loose",
            "Midnight Rain",
            "Other Artist",
            200,
        )]);
        let guest = Ok(vec![sc_track(
            "sc-exact",
            "Neon Drift",
            "Indie Producer",
            195,
        )]);

        let tracks = merge("neon drift indie producer", primary, guest)
            .tracks
            .unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            tracks[0].id,
            Some(TrackId::outside("soundcloud", "sc-exact"))
        );
        assert_eq!(tracks[1].id, Some(TrackId::Provider("yt-loose".to_owned())));
    }

    #[test]
    fn dedups_same_recording_at_the_stronger_rank_and_keeps_playable_primary_identity() {
        // The stronger SoundCloud score promotes the same playable YouTube recording.
        let mut primary_tracks: Vec<Track> = (0..8)
            .map(|i| yt_track(&format!("yt-other-{i}"), "Different Track", "Someone", 210))
            .collect();
        primary_tracks.push(with_isrc(
            yt_track("yt-buried", "Get Lucky", "Daft Punk", 248),
            "USQX91300108",
        ));
        let guest_tracks = vec![with_isrc(
            sc_track("sc-top", "Get Lucky", "Daft Punk", 248),
            "usqx91300108",
        )];

        let tracks = merge(
            "get lucky daft punk",
            tracks_only(primary_tracks),
            Ok(guest_tracks),
        )
        .tracks
        .unwrap();
        let lucky: Vec<&Track> = tracks
            .iter()
            .filter(|track| track.name == "Get Lucky")
            .collect();
        assert_eq!(lucky.len(), 1);
        assert_eq!(lucky[0].id, Some(TrackId::Provider("yt-buried".into())));
        assert_eq!(tracks[0].id, lucky[0].id);

        // Playable SoundCloud copy beats an unplayable YouTube copy at the same rank.
        let mut unplayable_yt = with_isrc(
            yt_track("yt-dead", "Latch", "Disclosure", 255),
            "GBUM71206129",
        );
        unplayable_yt.playable = false;
        let tracks = merge(
            "latch disclosure",
            tracks_only(vec![unplayable_yt]),
            Ok(vec![with_isrc(
                sc_track("sc-live", "Latch", "Disclosure", 255),
                "GBUM71206129",
            )]),
        )
        .tracks
        .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].id,
            Some(TrackId::outside("soundcloud", "sc-live"))
        );
    }

    #[test]
    fn a_channel_title_is_not_evidence_of_the_same_recording() {
        let primary = tracks_only(vec![
            yt_track("yt-1", "One More Time", "Daft Punk", 320),
            yt_track("yt-2", "Midnight City (Eric Prydz Remix)", "M83", 361),
        ]);
        let guest = Ok(vec![
            sc_track(
                "sc-1",
                "Daft Punk - One More Time (Official Audio)",
                "Archive",
                321,
            ),
            sc_track(
                "sc-2",
                "M83 - Midnight City [Eric Prydz Remix]",
                "Archive",
                362,
            ),
        ]);

        let tracks = merge("daft punk one more time", primary, guest)
            .tracks
            .unwrap();
        assert_eq!(tracks.len(), 4);
    }

    #[test]
    fn distinct_uploads_survive_even_when_their_metadata_matches() {
        // Without a matching nonempty ISRC, identical title, artist and duration across services
        // stay selectable while exact typed IDs still deduplicate.
        let bare_yt = yt_track("yt-bare", "Demo", "Artist", 180);
        let bare_sc = sc_track("sc-bare", "Demo", "Artist", 180);
        let blank_sc = with_isrc(sc_track("sc-blank", "Demo", "Artist", 180), "  ");
        let rows = unique_tracks(vec![
            bare_yt.clone(),
            bare_sc.clone(),
            bare_sc.clone(),
            blank_sc.clone(),
        ]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, bare_yt.id);
        assert_eq!(rows[1].id, bare_sc.id);
        assert_eq!(rows[2].id, blank_sc.id);

        // Matching nonempty ISRC pairs at most one cross-service upload and respects variant guards.
        let first = with_isrc(sc_track("1", "Demo", "Artist", 180), "USAAA2400001");
        let second = with_isrc(sc_track("2", "Demo", "Artist", 180), "USAAA2400001");
        let mut explicit = with_isrc(sc_track("5", "Demo", "Artist", 180), "USAAA2400001");
        explicit.explicit = true;
        let nearby = with_isrc(yt_track("3", "Demo", "Artist", 185), "USAAA2400001");
        let exact = with_isrc(yt_track("4", "Demo", "Artist", 180), "USAAA2400001");
        let rows = unique_tracks(vec![
            exact.clone(),
            first.clone(),
            first,
            second.clone(),
            explicit.clone(),
            nearby,
        ]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].id, exact.id);
        assert_eq!(rows[1].id, second.id);
        assert_eq!(rows[2].id, explicit.id);
    }

    #[test]
    fn preserves_distinct_remixes_sets_versions_durations_and_isrcs() {
        let primary = tracks_only(vec![
            yt_track("yt-orig", "Midnight City", "M83", 243),
            yt_track("yt-part1", "Suite - The Beginning", "Artist", 180),
        ]);
        let guest = Ok(vec![
            sc_track("sc-rmx-1", "Midnight City (Eric Prydz Remix)", "M83", 243),
            sc_track(
                "sc-rmx-2",
                "Midnight City (Man Without Country Remix)",
                "M83",
                244,
            ),
            sc_track("sc-vip", "Midnight City (VIP)", "M83", 243),
            sc_track("sc-bootleg", "Midnight City [Bootleg]", "M83", 243),
            sc_track("sc-set", "M83 Boiler Room DJ Set", "M83", 3600),
            sc_track("sc-long", "Midnight City", "M83", 310),
            sc_track("sc-zero", "Midnight City", "M83", 0),
            sc_track("sc-part2", "Suite - The End", "Artist", 180),
        ]);

        assert_eq!(
            merge("midnight city", primary, guest).tracks.unwrap().len(),
            10
        );

        let mut yt_isrc = yt_track("yt-a", "Strobe", "deadmau5", 637);
        yt_isrc
            .meta
            .edit(|meta| meta.isrc = Some("USUS109001".to_owned()));
        let mut sc_isrc = sc_track("sc-b", "Strobe", "deadmau5", 637);
        sc_isrc
            .meta
            .edit(|meta| meta.isrc = Some("USUS109002".to_owned()));
        let tracks = merge(
            "strobe deadmau5",
            tracks_only(vec![yt_isrc]),
            Ok(vec![sc_isrc]),
        )
        .tracks
        .unwrap();
        assert_eq!(tracks.len(), 2);
    }

    #[test]
    fn ranks_requested_remix_first_and_demotes_unasked_variants() {
        let yt = yt_track("yt-orig", "Midnight City", "M83", 243);
        let sc = sc_track(
            "sc-prydz",
            "Midnight City (Eric Prydz Private Remix)",
            "M83",
            361,
        );

        let asked_remix = merge(
            "midnight city eric prydz remix",
            tracks_only(vec![yt.clone()]),
            Ok(vec![sc.clone()]),
        )
        .tracks
        .unwrap();
        assert_eq!(
            asked_remix[0].id,
            Some(TrackId::outside("soundcloud", "sc-prydz"))
        );

        let asked_plain = merge("midnight city m83", tracks_only(vec![yt]), Ok(vec![sc]))
            .tracks
            .unwrap();
        assert_eq!(
            asked_plain[0].id,
            Some(TrackId::Provider("yt-orig".to_owned()))
        );
    }

    #[test]
    fn other_kinds_stay_the_primary_answer_failures_included() {
        let primary = found(
            Ok(vec![yt_track("yt-1", "Song", "Artist", 200)]),
            Err(anyhow!("yt albums failed")),
            Ok(vec![Playlist {
                id: ItemId::provider("yt-pl-1"),
                name: "Chill Mix".to_owned(),
                ..Playlist::default()
            }]),
            Ok(vec![SavedArtist {
                id: ItemId::provider("yt-art"),
                name: "Artist".to_owned(),
                ..SavedArtist::default()
            }]),
        );

        let merged = merge(
            "song",
            primary,
            Ok(vec![sc_track("sc-1", "Song", "Artist", 200)]),
        );
        assert_eq!(merged.tracks.unwrap().len(), 2);
        // A failed primary category keeps its own error rather than an invented guest one, so
        // the answer is never cached as complete.
        assert_eq!(merged.albums.unwrap_err().to_string(), "yt albums failed");
        assert_eq!(merged.playlists.unwrap()[0].id, ItemId::provider("yt-pl-1"));
        assert_eq!(merged.artists.unwrap()[0].id, ItemId::provider("yt-art"));
    }

    #[test]
    fn empty_guest_results_preserve_a_youtube_pause_on_tracks_alone() {
        let primary = Found {
            tracks: Err(anyhow!("YouTube refuses requests from this network").context("songs")),
            ..tracks_only(Vec::new())
        };
        let merged = merge("song", primary, Ok(Vec::new()));
        let error = merged.tracks.unwrap_err();
        assert!(music::trouble::youtube_blocked(&format!("{error:#}")));
    }

    #[test]
    fn preserves_partial_successes_and_retries_empty_incomplete_results() {
        let incomplete = merge("song", tracks_only(Vec::new()), Err(anyhow!("timed out")));
        assert!(incomplete.tracks.is_err());
        assert!(!music::trouble::offline(
            &incomplete.tracks.unwrap_err().to_string()
        ));
        assert!(
            merge(
                "song",
                Found::failed(anyhow!("unavailable")),
                Ok(Vec::new())
            )
            .tracks
            .is_err()
        );

        let merged = merge(
            "song",
            tracks_only(vec![yt_track("yt-1", "Song", "Artist", 200)]),
            Err(anyhow!("sc tracks failed")),
        );
        assert_eq!(merged.tracks.unwrap().len(), 1);
        let merged = merge(
            "song",
            Found::failed(anyhow!("yt down")),
            Ok(vec![sc_track("sc-1", "Song", "Artist", 200)]),
        );
        assert_eq!(merged.tracks.unwrap().len(), 1);
        assert!(merged.albums.is_err());

        assert!(
            merge(
                "song",
                Found::failed(anyhow!("yt down")),
                Err(anyhow!("sc down"))
            )
            .is_failed()
        );
    }

    #[test]
    fn keeps_cross_script_and_empty_queries_functional() {
        let primary = tracks_only(vec![yt_track(
            "yt-jp",
            "宇多田ヒカル - First Love",
            "宇多田ヒカル",
            258,
        )]);
        let guest = Ok(vec![sc_track("sc-jp", "夜に駆ける", "YOASOBI", 261)]);
        assert_eq!(
            merge("hikaru utada", primary, guest).tracks.unwrap().len(),
            2
        );

        let empty = merge(
            "   ",
            tracks_only(vec![yt_track("yt-1", "One", "A", 180)]),
            Ok(vec![sc_track("sc-1", "Two", "B", 190)]),
        )
        .tracks
        .unwrap();
        assert_eq!(empty.len(), 2);
    }
}
