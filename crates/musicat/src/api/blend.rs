//! Compare the first page from each service on the same scale. Only the search
//! result is deduplicated. Queue entries and saved recordings keep their own ids.

use music::TrackId;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use music::{Found, ItemId, Track};

/// Include the guest catalogue if it is ready by the time the primary one answers.
/// Only wait longer when the primary returned no matches or failed altogether.
pub(super) async fn interactive(
    query: &str,
    primary: impl Future<Output = Found>,
    guest: impl Future<Output = Found>,
) -> Found {
    tokio::pin!(primary, guest);
    tokio::select! {
        biased;
        extra = &mut guest => merge(query, primary.await, extra),
        found = &mut primary => {
            if found.tracks.as_ref().is_ok_and(|rows| !rows.is_empty())
                || found.artists.as_ref().is_ok_and(|rows| !rows.is_empty())
                || found.albums.as_ref().is_ok_and(|rows| !rows.is_empty())
                || found.playlists.as_ref().is_ok_and(|rows| !rows.is_empty())
            {
                return found;
            }
            merge(query, found, guest.await)
        }
    }
}

pub(super) fn merge(query: &str, primary: Found, guest: Found) -> Found {
    let query = words(query);
    let query: Vec<_> = query.split_whitespace().collect();
    Found {
        tracks: ranked(primary.tracks, guest.tracks, |track, rank| {
            (
                track.playable,
                relevance(&query, &track.name, &track.artists, rank),
            )
        })
        .map(unique_tracks),
        artists: collections(&query, primary.artists, guest.artists, |a| {
            (&a.id, &a.name, "")
        }),
        albums: collections(&query, primary.albums, guest.albums, |a| {
            (&a.id, &a.name, &a.artists)
        }),
        playlists: collections(&query, primary.playlists, guest.playlists, |p| {
            (&p.id, &p.name, &p.owner)
        }),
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
        // matches. Keep the query retryable without marking both services offline.
        (Ok(rows), Err(_)) | (Err(_), Ok(rows)) if rows.is_empty() => {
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

/// Equally named artists and collections can lead to different catalogues.
fn collections<T>(
    query: &[&str],
    left: Result<Vec<T>>,
    right: Result<Vec<T>>,
    fields: impl Fn(&T) -> (&ItemId, &str, &str),
) -> Result<Vec<T>> {
    let mut rows = ranked(left, right, |row, rank| {
        let (_, name, extra) = fields(row);
        relevance(query, name, extra, rank)
    })?;
    let mut seen = HashSet::new();
    rows.retain(|row| {
        let id = fields(row).0;
        !id.is_empty() && id.soundcloud_id() != Some("") && seen.insert(id.clone())
    });
    Ok(rows)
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
    use music::{Album, ArtistRef, Playlist, SavedArtist};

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
    async fn interactive_search_never_waits_for_guest_when_primary_has_matches() {
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            interactive("song", primary, std::future::pending()),
        )
        .await
        .expect("a stalled guest held up the primary answer");
        assert_eq!(result.tracks.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn interactive_search_keeps_ready_guest_hits_and_waits_when_primary_is_empty() {
        let guest = || tracks_only(vec![sc_track("sc", "Song", "Artist", 180)]);
        let primary = async { tracks_only(vec![yt_track("yt", "Song", "Artist", 180)]) };
        let both = interactive("song", primary, async { guest() }).await;
        assert_eq!(both.tracks.unwrap().len(), 2);

        let fallback = interactive("song", async { tracks_only(vec![]) }, async {
            tokio::task::yield_now().await;
            guest()
        })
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
        let guest = tracks_only(vec![sc_track(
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
    fn dedups_same_recording_and_keeps_stronger_or_playable_source() {
        // SoundCloud at rank 0 beats a buried YouTube duplicate of the same recording.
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
            tracks_only(guest_tracks),
        )
        .tracks
        .unwrap();
        let lucky: Vec<&Track> = tracks
            .iter()
            .filter(|track| track.name == "Get Lucky")
            .collect();
        assert_eq!(lucky.len(), 1);
        assert_eq!(lucky[0].id, Some(TrackId::outside("soundcloud", "sc-top")));
        assert_eq!(tracks[0].id, Some(TrackId::outside("soundcloud", "sc-top")));

        // Playable SoundCloud copy beats an unplayable YouTube copy at the same rank.
        let mut unplayable_yt = with_isrc(
            yt_track("yt-dead", "Latch", "Disclosure", 255),
            "GBUM71206129",
        );
        unplayable_yt.playable = false;
        let tracks = merge(
            "latch disclosure",
            tracks_only(vec![unplayable_yt]),
            tracks_only(vec![with_isrc(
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
        let guest = tracks_only(vec![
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
        let guest = tracks_only(vec![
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
            tracks_only(vec![sc_isrc]),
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
            tracks_only(vec![sc.clone()]),
        )
        .tracks
        .unwrap();
        assert_eq!(
            asked_remix[0].id,
            Some(TrackId::outside("soundcloud", "sc-prydz"))
        );

        let asked_plain = merge(
            "midnight city m83",
            tracks_only(vec![yt]),
            tracks_only(vec![sc]),
        )
        .tracks
        .unwrap();
        assert_eq!(
            asked_plain[0].id,
            Some(TrackId::Provider("yt-orig".to_owned()))
        );
    }

    #[test]
    fn merges_artists_albums_and_playlists_keeping_distinct_routable_ids() {
        let primary = found(
            Ok(Vec::new()),
            Ok(vec![
                Album {
                    id: ItemId::provider("yt-alb-1"),
                    name: "Other Album".to_owned(),
                    artists: "Someone".to_owned(),
                    ..Album::default()
                },
                Album {
                    id: ItemId::default(),
                    name: "Unroutable Album".to_owned(),
                    ..Album::default()
                },
            ]),
            Ok(vec![Playlist {
                id: ItemId::provider("yt-pl-1"),
                name: "Chill Mix".to_owned(),
                owner: "YouTube".to_owned(),
                ..Playlist::default()
            }]),
            Ok(vec![
                SavedArtist {
                    id: ItemId::provider("yt-art-1"),
                    name: "Daft Punk".to_owned(),
                    cover: Some("https://img.example/yt.jpg".to_owned()),
                    added_at: None,
                },
                SavedArtist {
                    id: ItemId::provider("yt-art-1"),
                    name: "Daft Punk Duplicate".to_owned(),
                    cover: None,
                    added_at: None,
                },
            ]),
        );
        let guest = found(
            Ok(Vec::new()),
            Ok(vec![
                Album {
                    id: ItemId::soundcloud("42"),
                    name: "Discovery".to_owned(),
                    artists: "Daft Punk".to_owned(),
                    cover: Some("https://img.example/sc.jpg".to_owned()),
                    ..Album::default()
                },
                Album {
                    id: ItemId::soundcloud(""),
                    name: "Empty SoundCloud Album".to_owned(),
                    ..Album::default()
                },
            ]),
            Ok(vec![Playlist {
                id: ItemId::soundcloud("99"),
                name: "Daft Punk Essentials".to_owned(),
                owner: "Daft Punk".to_owned(),
                ..Playlist::default()
            }]),
            Ok(vec![SavedArtist {
                id: ItemId::soundcloud("7"),
                name: "Daft Punk".to_owned(),
                cover: Some("https://img.example/sc.jpg".to_owned()),
                added_at: None,
            }]),
        );

        let merged = merge("daft punk discovery", primary, guest);

        let artists = merged.artists.unwrap();
        assert_eq!(artists.len(), 2);
        assert!(
            artists
                .iter()
                .any(|artist| artist.id == ItemId::provider("yt-art-1"))
        );
        assert!(
            artists
                .iter()
                .any(|artist| artist.id == ItemId::soundcloud("7"))
        );

        let albums = merged.albums.unwrap();
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].id, ItemId::soundcloud("42"));

        let playlists = merged.playlists.unwrap();
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].id, ItemId::soundcloud("99"));
    }

    #[test]
    fn preserves_partial_successes_and_retries_empty_incomplete_results() {
        let incomplete = merge(
            "song",
            tracks_only(Vec::new()),
            Found::failed(anyhow!("timed out")),
        );
        assert!(incomplete.is_failed());
        assert!(!music::trouble::offline(
            &incomplete.tracks.unwrap_err().to_string()
        ));
        assert!(
            merge(
                "song",
                Found::failed(anyhow!("unavailable")),
                tracks_only(Vec::new())
            )
            .is_failed()
        );
        let primary = found(
            Ok(vec![yt_track("yt-1", "Song", "Artist", 200)]),
            Err(anyhow!("yt albums failed")),
            Err(anyhow!("yt playlists failed")),
            Ok(vec![SavedArtist {
                id: ItemId::provider("yt-art"),
                name: "Artist".to_owned(),
                ..SavedArtist::default()
            }]),
        );
        let guest = found(
            Err(anyhow!("sc tracks failed")),
            Ok(vec![Album {
                id: ItemId::soundcloud("1"),
                name: "Album".to_owned(),
                ..Album::default()
            }]),
            Err(anyhow!("sc playlists failed")),
            Err(anyhow!("sc artists failed")),
        );

        let merged = merge("song", primary, guest);
        assert_eq!(merged.tracks.unwrap().len(), 1);
        assert_eq!(merged.albums.unwrap().len(), 1);
        assert!(merged.playlists.is_err());
        assert_eq!(merged.artists.unwrap().len(), 1);

        assert!(
            merge(
                "song",
                Found::failed(anyhow!("yt down")),
                Found::failed(anyhow!("sc down"))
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
        let guest = tracks_only(vec![sc_track("sc-jp", "夜に駆ける", "YOASOBI", 261)]);
        assert_eq!(
            merge("hikaru utada", primary, guest).tracks.unwrap().len(),
            2
        );

        let empty = merge(
            "   ",
            tracks_only(vec![yt_track("yt-1", "One", "A", 180)]),
            tracks_only(vec![sc_track("sc-1", "Two", "B", 190)]),
        )
        .tracks
        .unwrap();
        assert_eq!(empty.len(), 2);
    }
}
