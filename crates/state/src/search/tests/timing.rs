use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use music::{Album, ArtistRef, ItemId, Track, TrackId};

use super::super::Catalog;

const SIZES: [usize; 2] = [10_000, 50_000];
const WARMUP: usize = 2;
const SAMPLES: usize = 21;
const TRACKS_PER_ALBUM: usize = 10;
const ALBUMS_PER_ARTIST: usize = 4;
const FEATURED_STRIDE: usize = 30;
const RARE_STRIDE: usize = 100;
const RARE_PHRASE: &str = "Midnight Harbor";
const QUERIES: [(&str, bool); 5] = [
    ("a", true),
    ("daft punk", false),
    ("beyonce", true),
    ("acdc", true),
    ("midnight harbor", true),
];
const FEATURED_ARTISTS: &[&str] = &["Beyoncé", "AC/DC", "Björk", "St. Vincent"];
const ARTIST_ROOTS: &[&str] = &[
    "Amber Circuit",
    "Signal North",
    "Velvet Atlas",
    "Solar Echo",
    "Café Aurora",
    "Kōji Wave",
    "Ночной Свет",
];
const PHRASES: &[&str] = &[
    "Silver Echoes",
    "Velvet Signal",
    "Quiet Lantern",
    "Glass Horizon",
    "Northern Drift",
];
const MULTILINGUAL: &[&str] = &[
    "Déjà Vu",
    "Café Nocturne",
    "Ágætis Echo",
    "Rosé Horizon",
    "Ночная Дорога",
    "夜の信号",
];

#[test]
#[ignore = "local rank timing benchmark; run with -- --ignored --nocapture"]
fn local_rank_timing() {
    let (catalog, portraits) = (Catalog::default(), HashMap::new());

    for size in SIZES {
        let (tracks, albums) = build_library(size);
        let (track_slices, album_slices) = ([tracks.as_slice()], [albums.as_slice()]);
        let run = |query: &str| {
            black_box(super::super::rank(
                black_box(track_slices.as_slice()),
                black_box(album_slices.as_slice()),
                &[],
                &[],
                &catalog,
                &portraits,
                black_box(query),
            ))
        };

        for (query, expect_hit) in QUERIES {
            let hit_count = (0..WARMUP).fold(0, |_, _| run(query).len());
            assert_eq!(
                hit_count > 0,
                expect_hit,
                "size={size} query={query:?} hits={hit_count}"
            );

            let mut samples = [Duration::ZERO; SAMPLES];
            for sample in &mut samples {
                let started = Instant::now();
                let hits = run(query);
                *sample = started.elapsed();
                assert_eq!(hits.len(), hit_count);
            }

            samples.sort_unstable();
            let p50_ms = percentile(&samples, 50).as_secs_f64() * 1_000.0;
            let p95_ms = percentile(&samples, 95).as_secs_f64() * 1_000.0;
            println!(
                "rank_timing size={size} query={query:?} samples={SAMPLES} \
                 p50_ms={p50_ms:.3} p95_ms={p95_ms:.3} hits={hit_count}"
            );
        }
    }
}

/// Builds a deterministic mixed ASCII, accented, punctuated, multilingual, and multi-artist
/// synthetic library with varied numbered artists and sparse recurring featured names.
fn build_library(track_count: usize) -> (Vec<Track>, Vec<Album>) {
    let album_count = track_count.div_ceil(TRACKS_PER_ALBUM);
    let artist_pool = artist_pool_size(album_count);
    let mut tracks = Vec::with_capacity(track_count);
    let mut albums = Vec::with_capacity(album_count);

    for album_idx in 0..album_count {
        let primary_slot = album_artist_slot(album_idx);
        let primary = artist_ref(primary_slot);
        let primary_artists: Arc<str> = Arc::from(primary.name.as_str());
        let primary_refs: Arc<[ArtistRef]> = Arc::from([primary.clone()]);
        let album_id = ItemId::provider(format!("synth-album-{album_idx}"));
        let album_name = if album_idx % RARE_STRIDE == 37 {
            format!("{RARE_PHRASE} {}", album_idx / RARE_STRIDE + 1)
        } else if album_idx % 11 == 0 {
            format!(
                "{} Vol. {}",
                MULTILINGUAL[(album_idx / 11) % MULTILINGUAL.len()],
                album_idx + 1,
            )
        } else {
            format!("{} {}", PHRASES[album_idx % PHRASES.len()], album_idx + 1)
        };
        let album_text: Arc<str> = Arc::from(album_name.as_str());

        albums.push(Album {
            id: album_id.clone(),
            name: album_name,
            artists: primary.name.clone(),
            artist_refs: vec![primary.clone()],
            year: 1980 + (album_idx % 45) as i32,
            ..Default::default()
        });

        let start = album_idx * TRACKS_PER_ALBUM;
        let end = (start + TRACKS_PER_ALBUM).min(track_count);
        for index in start..end {
            let guest_slot = (index % 5 == 0).then(|| {
                let candidate = (primary_slot + 1 + (index / 5) * 7) % artist_pool;
                match candidate == primary_slot {
                    true => (candidate + 1) % artist_pool,
                    false => candidate,
                }
            });
            let (artists, artist_refs): (Arc<str>, Arc<[ArtistRef]>) =
                match guest_slot.map(artist_ref) {
                    Some(guest) => (
                        Arc::from(format!("{}, {}", primary.name, guest.name)),
                        Arc::from([primary.clone(), guest]),
                    ),
                    None => (Arc::clone(&primary_artists), Arc::clone(&primary_refs)),
                };
            let phrase = PHRASES[(index * 3) % PHRASES.len()];
            let title = if index % RARE_STRIDE == 7 {
                format!("{RARE_PHRASE} {}", index / RARE_STRIDE + 1)
            } else {
                match index % 17 {
                    0 => format!(
                        "{} {}",
                        MULTILINGUAL[(index / 17) % MULTILINGUAL.len()],
                        index % 97,
                    ),
                    1 | 6 | 11 => format!("{phrase} ({} Mix)", index % 100),
                    2 | 9 => format!("{phrase} — {}", PHRASES[(index * 3 + 1) % PHRASES.len()]),
                    _ => format!("{phrase} {}", index % 100),
                }
            };

            tracks.push(Track {
                id: Some(TrackId::Provider(format!("synth-track-{index}"))),
                name: title,
                playable: true,
                artists,
                artist_refs,
                album: Arc::clone(&album_text),
                album_id: Some(album_id.clone()),
                popularity: (index as u32 * 37) % 100,
                ..Default::default()
            });
        }
    }

    (tracks, albums)
}

/// Returns the total number of distinct artist slots referenced across `album_count` albums.
fn artist_pool_size(album_count: usize) -> usize {
    let full_blocks = album_count / FEATURED_STRIDE;
    let rem = album_count % FEATURED_STRIDE;
    let featured = full_blocks * FEATURED_ARTISTS.len() + rem.min(FEATURED_ARTISTS.len());
    FEATURED_ARTISTS.len() + (album_count - featured).div_ceil(ALBUMS_PER_ARTIST)
}

/// Maps an album index to its primary artist slot, assigning recurring featured artists every
/// `FEATURED_STRIDE` albums and sharing numbered artists across `ALBUMS_PER_ARTIST` albums.
fn album_artist_slot(album_idx: usize) -> usize {
    let bucket = album_idx % FEATURED_STRIDE;
    if bucket < FEATURED_ARTISTS.len() {
        return bucket;
    }
    let featured_before =
        (album_idx / FEATURED_STRIDE) * FEATURED_ARTISTS.len() + FEATURED_ARTISTS.len();
    FEATURED_ARTISTS.len() + (album_idx - featured_before) / ALBUMS_PER_ARTIST
}

/// Builds the canonical `(name, id)` artist credit for `slot` so primary and guest credits stay
/// paired across albums and tracks.
fn artist_ref(slot: usize) -> ArtistRef {
    let name = match FEATURED_ARTISTS.get(slot) {
        Some(&featured) => featured.to_owned(),
        None => {
            let numbered = slot - FEATURED_ARTISTS.len();
            format!(
                "{} {}",
                ARTIST_ROOTS[numbered % ARTIST_ROOTS.len()],
                numbered + 1
            )
        }
    };
    ArtistRef {
        name,
        id: Some(ItemId::provider(format!("synth-artist-{slot}"))),
        channel: false,
    }
}

/// Returns the nearest-rank percentile duration from a non-empty sorted slice.
fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    let idx = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}
