use super::*;

#[test]
fn exact_artist_crowding_and_variants() {
    let (dp_id, dp) = artist("daft-punk", "Daft Punk");
    let (_, ptx) = artist("pentatonix", "Pentatonix");
    let ptx_song = TrackId::Provider("ptx-dp".into());
    let s = |id, name, alb, pop| song(id, name, &dp, alb, pop);
    let catalog = Catalog {
        artists: vec![saved(&dp_id, &dp)],
        albums: vec![album("Discovery", &dp)],
        playlists: playlists("Daft Punk", 3),
        tracks: vec![
            song("ptx-dp", "Daft Punk", &ptx, "PTX", 70),
            s("dp-lucky-ram", "Get Lucky", "Random Access Memories", 95),
            s(
                "dp-lucky-ram10",
                "Get Lucky",
                "Random Access Memories (10th Anniversary)",
                92,
            ),
            s(
                "dp-lucky-edit",
                "Get Lucky (Radio Edit)",
                "Get Lucky (Radio Edit)",
                88,
            ),
            s("dp-omt", "One More Time", "Discovery", 94),
            s("dp-atw-live", "Around the World (Live)", "Alive 2007", 90),
            s("dp-crush", "Instant Crush", "", 80),
            s("dp-atw", "Around the World", "Homework", 75),
        ],
    };
    let (picks, target, credited) = replay(
        "daft punk",
        &[],
        &catalog,
        Some(&dp_id),
        |h| matches!(h, Hit::Artist(a) if a.id.as_ref() == Some(&dp_id)),
    );
    assert_eq!(
        (
            target,
            count(&picks, Kind::Playlist),
            song_pos(&picks, &ptx_song)
        ),
        (Some(1), 0, None)
    );
    assert!(credited >= 5);
}

#[test]
fn saved_exact_title_beats_catalog_artist_and_playlists() {
    let (_, coldplay) = artist("coldplay", "Coldplay");
    let (mid_id, mid) = artist("midnight", "Midnight");
    let saved_id = TrackId::Provider("saved-midnight".into());
    let library = [song(
        "saved-midnight",
        "Midnight",
        &coldplay,
        "Ghost Stories",
        60,
    )];
    let catalog = Catalog {
        artists: vec![saved(&mid_id, &mid)],
        playlists: playlists("Midnight", 2),
        tracks: vec![
            song("cat-midnight", "Midnight", &mid, "Satanic Royalty", 95),
            song(
                "cat-night",
                "Black Rock'n'Roll",
                &mid,
                "Satanic Royalty",
                80,
            ),
        ],
        ..Catalog::default()
    };
    let (picks, target, _) = replay(
        "midnight",
        &library,
        &catalog,
        None,
        |h| matches!(h, Hit::Song(t) if t.id.as_ref() == Some(&saved_id)),
    );
    assert_eq!(target, Some(1));
    // Five music results leave two spare rows for playlist backfill.
    assert_eq!(count(&picks, Kind::Playlist), 2);
}

#[test]
fn homonym_artists_keep_both_and_do_not_hijack_exact_title() {
    let (uk_id, uk) = artist("echo-uk", "Echo");
    let (jp_id, jp) = artist("echo-jp", "Echo");
    let (_, starset) = artist("starset", "Starset");
    let (starset_song, uk_song) = (
        TrackId::Provider("starset-echo".into()),
        TrackId::Provider("echo-uk-1".into()),
    );
    let catalog = Catalog {
        artists: vec![saved(&uk_id, &uk), saved(&jp_id, &jp)],
        playlists: playlists("Echo", 2),
        tracks: vec![
            song("starset-echo", "Echo", &starset, "Divisions", 85),
            song("echo-uk-1", "Neon", &uk, "Signal", 90),
            song("echo-jp-1", "Glass", &jp, "Mirror", 80),
            song("echo-uk-2", "Drift", &uk, "Static", 70),
        ],
        ..Catalog::default()
    };
    let (picks, target, _) = replay(
        "echo",
        &[],
        &catalog,
        Some(&uk_id),
        |h| matches!(h, Hit::Artist(a) if a.id.as_ref() == Some(&uk_id)),
    );
    assert_eq!(target, Some(1));
    assert!(
        picks
            .iter()
            .any(|h| matches!(h, Hit::Artist(a) if a.id.as_ref() == Some(&jp_id)))
    );
    assert!(
        song_pos(&picks, &starset_song).expect("title song")
            < song_pos(&picks, &uk_song).expect("credited song")
    );
    assert!(count(&picks, Kind::Playlist) <= 1);
}

#[test]
fn exact_album_ranks_ahead_of_playlists() {
    let (_, dp) = artist("daft-punk", "Daft Punk");
    let ram = "Random Access Memories";
    let ram_id = ItemId::provider(ram);
    let catalog = Catalog {
        albums: vec![
            album(ram, &dp),
            album("Random Access Memories (10th Anniversary)", &dp),
        ],
        playlists: playlists(ram, 2),
        tracks: vec![
            song("ram-1", "Give Life Back to Music", &dp, ram, 90),
            song("ram-2", "Giorgio by Moroder", &dp, ram, 85),
            song("ram-3", "Instant Crush", &dp, ram, 88),
        ],
        ..Catalog::default()
    };
    let (picks, target, _) = replay(
        "random access memories",
        &[],
        &catalog,
        None,
        |h| matches!(h, Hit::Album(a) if a.id == ram_id),
    );
    assert_eq!(target, Some(1));
    assert!(count(&picks, Kind::Playlist) <= 1);
}

#[test]
fn accented_artist_album_concentration() {
    let (bey_id, bey) = artist("beyonce", "Beyoncé");
    let (_, tribute) = artist("tribute", "Tribute Band");
    let s = |id, name, alb, pop| song(id, name, &bey, alb, pop);
    let catalog = Catalog {
        artists: vec![saved(&bey_id, &bey)],
        playlists: playlists("Beyoncé", 2),
        tracks: vec![
            song("trib-bey", "Beyonce", &tribute, "Covers", 60),
            s("bey-1", "CUFF IT", "RENAISSANCE", 96),
            s("bey-2", "BREAK MY SOUL", "RENAISSANCE", 92),
            s("bey-3", "ALIEN SUPERSTAR", "RENAISSANCE", 90),
            s("bey-4", "VIRGO'S GROOVE", "RENAISSANCE", 85),
            s("bey-5", "Formation", "Lemonade", 88),
            s("bey-6", "Halo (Live)", "", 80),
        ],
        ..Catalog::default()
    };
    let (picks, target, credited) = replay(
        "beyonce",
        &[],
        &catalog,
        Some(&bey_id),
        |h| matches!(h, Hit::Artist(a) if a.id.as_ref() == Some(&bey_id)),
    );
    assert_eq!((target, count(&picks, Kind::Playlist)), (Some(1), 0));
    assert!(credited >= 5);
}

/// Runs `rank` and `shortlist(7)`, prints target position and shortlist rows (plus credited
/// diversity for `focus`), and returns picks, 1-based target position, and credited song count.
fn replay(
    query: &str,
    library: &[Track],
    catalog: &Catalog,
    focus: Option<&ItemId>,
    is_target: impl Fn(&Hit) -> bool,
) -> (Vec<Hit>, Option<usize>, usize) {
    let ranked = super::super::rank(&[library], &[], &[], &[], catalog, &HashMap::new(), query);
    let picks = shortlist(&ranked, 7, query, &catalog.albums, |hit| match hit {
        Hit::Song(t) => {
            t.id.as_ref()
                .is_some_and(|id| library.iter().any(|k| k.id.as_ref() == Some(id)))
        }
        Hit::Artist(a) => a.saved > 0,
        Hit::Station(_) => true,
        Hit::Album(_) | Hit::Playlist(_) => false,
    });
    let target = picks.iter().position(is_target).map(|i| i + 1);
    let (credited, albums) = focus.map_or((0, 0), |id| {
        let (mut songs, mut albums) = (0, HashSet::new());
        for hit in &picks {
            if let Hit::Song(t) = hit
                && t.playable
                && has_artist(&t.artist_refs, id)
            {
                songs += 1;
                albums.extend(t.album_id.as_ref());
            }
        }
        (songs, albums.len())
    });
    match focus {
        Some(_) => {
            println!("[replay] {query:?} target={target:?} credited={credited} albums={albums}")
        }
        None => println!("[replay] {query:?} target={target:?}"),
    }
    for (i, hit) in picks.iter().enumerate() {
        println!("  {}. {} ({})", i + 1, hit.key(), hit_name(hit));
    }
    (picks, target, credited)
}

fn song_pos(hits: &[Hit], id: &TrackId) -> Option<usize> {
    hits.iter()
        .position(|h| matches!(h, Hit::Song(t) if t.id.as_ref() == Some(id)))
        .map(|i| i + 1)
}

fn artist(id: &str, name: &str) -> (ItemId, ArtistRef) {
    let id = ItemId::provider(id);
    (
        id.clone(),
        ArtistRef {
            name: name.into(),
            id: Some(id),
            channel: false,
        },
    )
}

fn saved(id: &ItemId, artist: &ArtistRef) -> SavedArtist {
    SavedArtist {
        id: id.clone(),
        name: artist.name.clone(),
        cover: None,
        added_at: None,
    }
}

fn album(name: &str, artist: &ArtistRef) -> Album {
    Album {
        id: ItemId::provider(name),
        name: name.into(),
        artists: artist.name.clone(),
        artist_refs: vec![artist.clone()],
        ..Album::default()
    }
}

fn playlists(name: &str, count: usize) -> Vec<Playlist> {
    (1..=count)
        .map(|i| Playlist {
            id: ItemId::provider(format!("pl:{name}:{i}")),
            name: name.into(),
            owner: "Curator".into(),
            ..Playlist::default()
        })
        .collect()
}

fn song(id: &str, name: &str, artist: &ArtistRef, album: &str, pop: u32) -> Track {
    Track {
        id: Some(TrackId::Provider(id.into())),
        artist_refs: Arc::from([artist.clone()]),
        album_id: (!album.is_empty()).then(|| ItemId::provider(album)),
        ..liked(name, &artist.name, album, pop)
    }
}
