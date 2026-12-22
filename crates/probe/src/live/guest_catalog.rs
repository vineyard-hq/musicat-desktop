use anyhow::{Context as _, Result, bail};
use std::collections::HashSet;
use std::time::{Duration, Instant};

use music::equalizer::{Curve, EqualizerWriter};
use music::features::{ShelfPicks, SongDetails};
use music::{
    GenreItem, HomeFeed, PlaybackConfig, PlaybackEvent as Event, PlaybackFactory, Track, TrackId,
};
use youtube::YouTubeProvider;

/// A query any catalogue answers with many songs.
const QUERY: &str = "love song";
/// A query the catalogue answers with a song by two artists on an album.
const DUET: &str = "Die With A Smile Lady Gaga Bruno Mars";

/// Reads the Home feed and a song search through the credential-free public session that a
/// composing provider borrows, and checks that both come back non-empty with playable ids.
/// Every lot of the feed carries the whole feed so far, so only the last one is counted. A guest
/// gets no Quick picks of its own, so Home draws them from the playable shelf songs, each once.
#[tokio::test]
#[ignore = "reads the live public YouTube Music catalog as a guest, with no credentials"]
async fn youtube_guest_reads_home_and_search() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let session = YouTubeProvider::new().public_session();
    if !session.features.has::<ShelfPicks>() {
        bail!("the public session does not let Home take Quick picks from its shelves");
    }

    let mut feed = session
        .api
        .home_paged()
        .await
        .context("cannot start the guest home feed")?;
    let mut last = None;
    while let Some(part) = feed.recv().await {
        last = Some(part.context("the guest home feed failed")?);
    }
    let HomeFeed {
        listen_again,
        quick_picks,
        sections,
    } = last.context("the guest home feed sent nothing")?;
    for section in &sections {
        let kinds = section.items.iter().fold([0; 5], |mut kinds, item| {
            kinds[match item {
                GenreItem::Track(_) => 0,
                GenreItem::Album(_) => 1,
                GenreItem::Playlist(_) => 2,
                GenreItem::Artist(_) => 3,
                _ => 4,
            }] += 1;
            kinds
        });
        println!(
            "shelf {:?}: tracks/albums/playlists/artists/other {kinds:?}",
            section.title
        );
    }
    let shelves = sections
        .iter()
        .filter(|shelf| !shelf.items.is_empty())
        .count();
    if shelves == 0 {
        bail!("the guest home feed had no non-empty shelves");
    }
    let mut seen = HashSet::new();
    let shelf_tracks = sections
        .iter()
        .flat_map(|shelf| &shelf.items)
        .filter_map(|item| match item {
            GenreItem::Track(track) if playable(track) => track.id.as_ref(),
            _ => None,
        })
        .filter(|id| seen.insert(*id))
        .count();
    let picks = quick_picks.as_deref().unwrap_or_default();
    let real_picks = picks.iter().filter(|track| playable(track)).count();
    let drawn = match real_picks {
        0 => shelf_tracks,
        real => real,
    };

    let tracks = session
        .api
        .search(QUERY)
        .await
        .context("cannot search the guest catalog")?;
    let playable_found = tracks.iter().filter(|track| playable(track)).count();
    println!(
        "guest catalog: {shelves} non-empty shelves, {} listen again, {shelf_tracks} playable shelf tracks, provider quick picks {} ({real_picks} playable), {drawn} quick picks drawn, {} search tracks ({playable_found} playable)",
        listen_again.len(),
        match quick_picks.is_some() {
            true => picks.len().to_string(),
            false => "absent".to_owned(),
        },
        tracks.len(),
    );
    if playable_found == 0 {
        bail!("the guest search found no playable track with a provider id");
    }
    if drawn == 0 {
        bail!("the guest home feed had no playable quick picks and no playable shelf songs");
    }
    Ok(())
}

/// Reads one song the way its page does through the public session. The player names one
/// author and no album, so the page has to learn the album and each artist a search row lists
/// from the song's watch panel.
#[tokio::test]
#[ignore = "reads the live public YouTube Music catalog as a guest, with no credentials"]
async fn youtube_guest_song_page_names_the_album_and_each_artist() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let session = YouTubeProvider::new().public_session();
    let details = session
        .features
        .get::<dyn SongDetails>()
        .context("the public session reads no more for a song's page")?;
    let row = session
        .api
        .search(DUET)
        .await
        .context("cannot search the guest catalog")?
        .into_iter()
        .find(|track| playable(track) && track.album_id.is_some() && track.artist_refs.len() > 1)
        .context("the guest search found no song by two artists on an album")?;
    let id = row.provider_id().context("the row has no provider id")?;

    let plain = session.api.track(id).await?;
    let page = details.song_track(id).await?;
    println!(
        "song {id}: the plain lookup names {} artists and album {:?}, the page {} artists and album {:?}",
        plain.artist_refs.len(),
        plain.album,
        page.artist_refs.len(),
        page.album,
    );
    if page.album_id != row.album_id {
        bail!("the song page did not learn the album its search row lists");
    }
    if artist_names(&page) != artist_names(&row) {
        bail!("the song page did not learn each artist its search row lists");
    }
    Ok(())
}

/// The names of the artists `track` lists, in one order whichever way they were listed.
fn artist_names(track: &Track) -> Vec<&str> {
    let mut names: Vec<&str> = track
        .artist_refs
        .iter()
        .map(|artist| artist.name.as_str())
        .collect();
    names.sort_unstable();
    names
}

fn playable(track: &Track) -> bool {
    track.playable && track.provider_id().is_some()
}

/// Plays the start of a searched song through the credential-free engine, muted, the way every
/// song plays when no Google account is signed in or connected. Requires a working audio device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "muted live playback of a public YouTube Music song as a guest, with no credentials"]
async fn youtube_guest_plays_a_song_with_no_account() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let youtube = YouTubeProvider::new().public_session();
    if youtube.authenticated {
        bail!("the public session claims an account");
    }
    let id = youtube
        .api
        .search(QUERY)
        .await?
        .into_iter()
        .filter(playable)
        .find_map(|track| track.id)
        .context("the guest search found no playable song")?;
    let eq = EqualizerWriter::new(true, false, Curve::bands(&[0.; 10]));
    let (player, mut events) = youtube.playback.start(PlaybackConfig {
        tuning: music::Tuning::default(),
        gain: 0.,
        position_interval: Duration::from_millis(100),
        equalizer: eq.reader(),
        meter: Default::default(),
        analyzer: Default::default(),
        vault: None,
    });
    let started = Instant::now();
    let request = player.load(&id, Duration::ZERO, false)?;
    tokio::time::timeout(Duration::from_secs(40), async {
        while let Some(event) = events.next().await {
            match event {
                Event::Position {
                    id: Some(heard),
                    request: reported,
                    at,
                } if heard == id && reported == request && at >= Duration::from_millis(300) => {
                    eprintln!("playing {id} at {at:?} after {:?}", started.elapsed());
                    return Ok(());
                }
                Event::Ended {
                    request: reported, ..
                }
                | Event::Unavailable {
                    request: reported, ..
                } if reported == request => bail!("guest playback stopped for {id}"),
                Event::Blocked | Event::Throttled { .. } | Event::Gated => {
                    bail!("YouTube refused guest playback of {id}")
                }
                _ => {}
            }
        }
        bail!("the engine closed before {id} played")
    })
    .await??;
    player.stop();
    Ok(())
}

/// Exercise both guest engines through the same outside-id boundary the queue uses.
/// Requires a public SoundCloud track longer than a minute and a working audio device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "muted live playback with SOUNDCLOUD_TEST_TRACK and public YouTube Music search"]
async fn guest_playback_switches_sources_and_resumes_after_a_scrub() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let youtube = YouTubeProvider::new().public_session();
    let guest = soundcloud::guest();
    let recording = TrackId::outside(music::SOUNDCLOUD, std::env::var("SOUNDCLOUD_TEST_TRACK")?);
    let mut videos = youtube
        .api
        .search(QUERY)
        .await?
        .into_iter()
        .filter(playable)
        .filter_map(|track| track.id);
    let first = videos.next().context("missing first video")?;
    let last = videos
        .find(|id| id != &first)
        .context("missing second video")?;
    let outside = music::outside::route(music::SOUNDCLOUD, guest.playback());
    let eq = EqualizerWriter::new(true, false, Curve::bands(&[0.; 10]));
    let start = |factory: &dyn PlaybackFactory| {
        factory.start(PlaybackConfig {
            tuning: music::Tuning {
                normalisation: true,
                ..Default::default()
            },
            gain: 0.,
            position_interval: Duration::from_millis(100),
            equalizer: eq.reader(),
            meter: Default::default(),
            analyzer: Default::default(),
            vault: None,
        })
    };
    let mut primary = start(youtube.playback.as_ref());
    let mut secondary = start(outside.as_ref());
    for id in [&first, &recording, &last] {
        let (player, events) = if id == &recording {
            &mut secondary
        } else {
            &mut primary
        };
        let started = Instant::now();
        let request = player.load(id, Duration::ZERO, false)?;
        tokio::time::timeout(Duration::from_secs(40), async {
            let mut target = Duration::ZERO;
            let mut awaiting_resume = false;
            while let Some(event) = events.next().await {
                match event {
                    Event::Position {
                        id: Some(heard),
                        request: reported,
                        at,
                    } if &heard == id
                        && reported == request
                        && !awaiting_resume
                        && at >= target + Duration::from_millis(300) =>
                    {
                        eprintln!("playing {id} at {at:?} after {:?}", started.elapsed());
                        if id != &recording || target == Duration::from_secs(55) {
                            return Ok(());
                        }
                        if target.is_zero() {
                            target = Duration::from_secs(20);
                            player.seek(target);
                            continue;
                        }
                        player.pause();
                        target = Duration::from_secs(55);
                        awaiting_resume = true;
                    }
                    Event::Paused {
                        id: Some(heard),
                        request: reported,
                        ..
                    } if &heard == id && reported == request && awaiting_resume => {
                        player.seek(target);
                    }
                    Event::Seeked {
                        id: Some(heard),
                        request: reported,
                        at,
                    } if &heard == id && reported == request && awaiting_resume && at == target => {
                        awaiting_resume = false;
                        player.play();
                    }
                    Event::Ended {
                        request: reported, ..
                    }
                    | Event::Unavailable {
                        request: reported, ..
                    } if reported == request => bail!("playback stopped for {id}"),
                    Event::Blocked | Event::Throttled { .. } | Event::Gated => {
                        bail!("playback stopped for {id}")
                    }
                    _ => {}
                }
            }
            bail!("engine closed for {id}")
        })
        .await??;
        player.stop();
    }
    Ok(())
}
