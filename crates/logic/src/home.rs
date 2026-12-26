//! Home page shelf composition and what Quick picks are made of when the provider picks nothing
//! itself: a mix of the library, songs like it that are not in it and albums of both.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;

use music::features::Radio;
use music::{
    Album, GenreDetail, GenreItem, GenreSection, ItemId, ReleaseType, SectionLink, Track, TrackId,
};

use crate::station;

/// How many rows Quick picks holds at most: the provider's own recent items first, then its
/// picks up to here.
pub const PICKS_LIMIT: usize = 30;

/// How many of the provider's recent items lead Quick picks at most, whatever the provider lists.
pub const RECENT_LIMIT: usize = 10;

/// How many cards a shelf holds that Musicat adds to the provider's feed.
pub const ADDED_LIMIT: usize = 20;

/// The Fluent keys the added shelves are titled with, the names of the pages they open.
pub const RELEASES_TITLE: &str = "nav-releases";
pub const EDITORS_TITLE: &str = "nav-new";

/// The Fluent key over the shelf of what was played lately. A provider that puts it over a shelf of
/// its own vouches that the shelf holds what Musicat played too.
pub const PLAYED_TITLE: &str = "home-recently-played";

/// The Fluent key over the newest releases a provider has, whoever they are by.
pub const NEWEST_TITLE: &str = "home-newest-releases";

/// What services call a shelf of what was played lately. Musicat reads every feed in English.
const PLAYED_NAMES: [&str; 3] = [
    "recently played",
    "continue streaming",
    "continue listening",
];
/// What services call a shelf of new releases.
const RELEASES_NAMES: [&str; 3] = ["new releases", "new releases for you", "newest releases"];

/// The shelves every home page opens with, in this order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lead {
    Played,
    Releases,
    Picks,
}

impl Lead {
    /// Which of them `section` is, whether Musicat made it or the provider did.
    fn of(section: &GenreSection) -> Option<Self> {
        match (&section.more, section.title.as_str()) {
            (Some(SectionLink::Releases), _) | (_, NEWEST_TITLE) => return Some(Self::Releases),
            (Some(SectionLink::Picks), _) => return Some(Self::Picks),
            (_, PLAYED_TITLE) => return Some(Self::Played),
            _ => {}
        }
        let name = section.title.trim().to_lowercase();
        if PLAYED_NAMES.contains(&name.as_str()) {
            return Some(Self::Played);
        }
        RELEASES_NAMES
            .contains(&name.as_str())
            .then_some(Self::Releases)
    }

    /// Takes the provider's shelves of this kind off `page` and answers with the one shelf that
    /// stands for them: `added`, unless the provider's own is known to say more, or whatever the
    /// provider had when there is nothing to add.
    fn taken(
        self,
        page: &mut Vec<GenreSection>,
        added: Option<GenreSection>,
    ) -> Option<GenreSection> {
        let own = page
            .extract_if(.., |section| Self::of(section) == Some(self))
            .reduce(|first, _| first);
        match own {
            Some(own) if own.more.is_some() || own.title == PLAYED_TITLE => Some(own),
            own => added.or(own),
        }
    }
}

/// How many rows a mix of the library has at most.
const LIMIT: usize = PICKS_LIMIT;
/// How many rows of a mix share one album, which is a column of the deck.
const ALBUM_EVERY: usize = 5;
/// How many of a mix's rows are albums.
const ALBUM_COUNT: usize = LIMIT / ALBUM_EVERY;
/// How many of a mix's rows are set aside for songs the library does not have, while the library
/// can fill the rest. It is their share and no cap: a library with fewer songs than its own share
/// leaves those rows to them too, so a mix of a small library holds more of them. The radio is
/// read until it has brought this many.
const SIMILAR_COUNT: usize = 12;
/// How many stretches of radio a mix reads at most to find songs the library does not have.
const SIMILAR_STRETCHES: usize = 3;
/// How long a mix waits for the radio before it makes do with what came.
const SIMILAR_WAIT: Duration = Duration::from_secs(6);

/// Whether a card has nothing to show yet, as a playlist does that came without its name.
pub fn blank(item: &GenreItem) -> bool {
    match item {
        GenreItem::Playlist(playlist) => playlist.name.is_empty(),
        _ => false,
    }
}

/// Drops unnamed placeholder cards and any shelf they leave empty.
pub fn pruned(sections: &[GenreSection]) -> Vec<GenreSection> {
    sections
        .iter()
        .filter_map(|section| {
            let items: Vec<GenreItem> = section
                .items
                .iter()
                .filter(|item| !blank(item))
                .cloned()
                .collect();

            (!items.is_empty()).then(|| GenreSection {
                title: section.title.clone(),
                items,
                more: section.more.clone(),
            })
        })
        .collect()
}

/// The shelf of editors' picks a provider's page of them makes: what the page leads with, or
/// its first shelf when it leads with nothing. `None` for a page with neither.
pub fn editors_shelf(detail: GenreDetail) -> Option<GenreSection> {
    let mut items: Vec<GenreItem> = detail
        .featured
        .into_iter()
        .map(|featured| featured.item)
        .collect();
    if items.is_empty() {
        items = detail
            .sections
            .into_iter()
            .find(|section| !section.items.is_empty())?
            .items;
    }
    items.truncate(ADDED_LIMIT);

    Some(GenreSection {
        title: EDITORS_TITLE.to_owned(),
        items,
        more: Some(SectionLink::Picks),
    })
}

/// The shelf of what `plays` came from, the newest play first: each album once, and the song itself
/// where it names no album. `None` when nothing was played.
pub fn played_shelf(plays: &[Track]) -> Option<GenreSection> {
    let mut albums = HashSet::new();
    let mut songs = HashSet::new();
    let items: Vec<GenreItem> = plays
        .iter()
        .filter_map(|track| match record_of(track) {
            Some(album) => albums
                .insert(album.id.clone())
                .then_some(GenreItem::Album(album)),
            None => songs
                .insert(track.id.clone()?)
                .then(|| GenreItem::Track(track.clone())),
        })
        .take(ADDED_LIMIT)
        .collect();

    (!items.is_empty()).then(|| GenreSection {
        title: PLAYED_TITLE.to_owned(),
        items,
        more: None,
    })
}

/// The page made of the provider's `sections`, opened by what was `played` lately, the new releases
/// and the editors' picks. A shelf the provider has of one of these gives way to Musicat's, so none
/// is there twice, and leads the page itself where Musicat has none. `drawn` is the page the
/// listener looks at. A shelf already drawn there stays where it is with the cards it has, and one
/// that only arrives now goes to the end, so nothing moves under their eyes.
pub fn composed(
    sections: &[GenreSection],
    played: Option<&GenreSection>,
    released: &[Album],
    editors: Option<&GenreSection>,
    drawn: Option<&[GenreSection]>,
) -> Vec<GenreSection> {
    let mut page = sections.to_vec();
    let releases = (!released.is_empty()).then(|| GenreSection {
        title: RELEASES_TITLE.to_owned(),
        items: released
            .iter()
            .take(ADDED_LIMIT)
            .cloned()
            .map(GenreItem::Album)
            .collect(),
        more: Some(SectionLink::Releases),
    });
    let leads = [
        (Lead::Played, played.cloned()),
        (Lead::Releases, releases),
        (Lead::Picks, editors.cloned()),
    ]
    .map(|(lead, added)| (lead, lead.taken(&mut page, added)));

    let Some(drawn) = drawn else {
        let leads = leads.into_iter().filter_map(|(_, shelf)| shelf);
        return leads.chain(page).collect();
    };
    let mut leads = leads.map(|(lead, shelf)| {
        let place = drawn
            .iter()
            .position(|section| Lead::of(section) == Some(lead));
        (place, shelf)
    });
    // The drawn ones go back first and from the top down, so each lands where it was.
    leads.sort_by_key(|(place, _)| place.unwrap_or(usize::MAX));
    for (place, shelf) in leads {
        match place {
            Some(at) => page.insert(at.min(page.len()), drawn[at].clone()),
            None => page.extend(shelf),
        }
    }
    page
}

/// A mix for a provider that picks nothing itself: songs of the library, songs like them that are
/// not in it, and albums of both. What is not in the library comes from the radios of a few of its
/// `songs`. Without a `radio`, or when it fails or brings nothing within [`SIMILAR_WAIT`], the
/// library fills the mix alone. The other way round, a library too small to fill its share
/// leaves the rest of the rows to the songs like it, rather than a short mix.
///
/// What the radio brings is held to what a station plays: no videos unless `include_videos`, no
/// song whose kind the provider could not tell, nothing unplayable, and only what `sift` hands
/// back of each stretch, which is where the app leaves out what the listener asked not to hear.
pub async fn library_mix<F, Fut>(
    songs: &[Track],
    albums: &[Album],
    radio: Option<&dyn Radio>,
    include_videos: bool,
    sift: F,
) -> Vec<GenreItem>
where
    F: Fn(Vec<Track>) -> Fut,
    Fut: Future<Output = Vec<Track>>,
{
    let similar = match radio {
        Some(radio) => similar(radio, songs, include_videos, sift).await,
        None => Vec::new(),
    };
    mixed(songs, albums, &similar, fastrand::u64(..))
}

/// Whether a mix of `songs` and `albums` would hold anything at all: a song that can play, or a
/// saved album a mix takes. It answers from the library itself, so a caller asks it of the
/// library it has now rather than remember what an earlier one gave, and spares making a mix
/// that would come out empty.
pub fn mixable(songs: &[Track], albums: &[Album]) -> bool {
    songs.iter().any(plays) || albums.iter().any(fits)
}

/// What Quick picks shows: the recent items, then the picks that are not among them already, up to
/// [`PICKS_LIMIT`].
pub fn quick_picks<'a>(
    recent: &'a [GenreItem],
    picks: impl IntoIterator<Item = &'a GenreItem>,
) -> Vec<GenreItem> {
    let fresh = picks.into_iter().filter(|pick| {
        !recent.iter().any(|item| match (item, pick) {
            (GenreItem::Track(played), GenreItem::Track(pick)) => {
                pick.id.is_some() && played.id == pick.id
            }
            (GenreItem::Album(played), GenreItem::Album(pick)) => played.id == pick.id,
            _ => false,
        })
    });
    recent
        .iter()
        .chain(fresh)
        .take(PICKS_LIMIT)
        .cloned()
        .collect()
}

/// Songs from the radios of a few of `songs` that are not among them, by their ids or by their
/// names. A stretch the wait cuts short brings nothing, so no song reaches a mix unsifted.
async fn similar<F, Fut>(
    radio: &dyn Radio,
    songs: &[Track],
    include_videos: bool,
    sift: F,
) -> Vec<Track>
where
    F: Fn(Vec<Track>) -> Fut,
    Fut: Future<Output = Vec<Track>>,
{
    let mut known: HashSet<TrackId> = songs
        .iter()
        .filter_map(|song| song.id.as_ref())
        .flat_map(|id| [id.clone(), id.membership_key().into_owned()])
        .collect();
    let mut titles: HashSet<(String, String)> = songs.iter().map(title_key).collect();
    let mut found = Vec::new();
    let search = async {
        let mut from = None;
        for _ in 0..SIMILAR_STRETCHES {
            let (mut tracks, next) = match station::songs_radio(radio, songs, from.as_ref()).await {
                Ok(stretch) => stretch,
                Err(error) => {
                    log::warn!(
                        "home: no radio to mix from: {}",
                        music::trouble::log_category(&error)
                    );
                    return;
                }
            };
            // a song whose kind is still unknown may be a video, so a mix leaves it out as the
            // song page does rather than look it up
            station::recommendations(&mut tracks, include_videos);
            station::unheard(&mut tracks, &known);
            tracks.retain(|track| titles.insert(title_key(track)));
            let tracks = sift(tracks).await;
            known.extend(tracks.iter().filter_map(|track| track.id.clone()));
            found.extend(tracks);
            if found.len() >= SIMILAR_COUNT || next.is_none() {
                return;
            }
            from = next;
        }
    };
    if tokio::time::timeout(SIMILAR_WAIT, search).await.is_err() {
        log::warn!("home: the radio took too long, mixing with what it brought");
    }
    found
}

/// The mix of the library's `songs` and `albums` with the songs `similar` to them. Every five rows
/// hold an album as long as there are any. Of the rows left, [`SIMILAR_COUNT`] go to the songs
/// like the library's and the rest to its own, and whichever of the two is short of its share
/// leaves the rows it cannot fill to the other. The same `seed` gives the same mix.
fn mixed(songs: &[Track], albums: &[Album], similar: &[Track], seed: u64) -> Vec<GenreItem> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut songs: Vec<&Track> = songs.iter().filter(|track| plays(track)).collect();
    // A list without dates comes newest first and stays as it is.
    songs.sort_by_key(|track| Reverse(track.added_at));
    let mut similar: Vec<&Track> = similar.iter().collect();
    random.shuffle(&mut similar);

    let albums = mixed_albums(albums, &similar, &songs, &mut random);
    let room = LIMIT - albums.len();
    let mut artists = HashSet::new();
    let mut tracks = own_tracks(
        &songs,
        room - SIMILAR_COUNT.min(similar.len()),
        &mut artists,
        &mut random,
    );
    let left = room - tracks.len();
    tracks.extend(varied(similar, left, &mut artists));
    random.shuffle(&mut tracks);

    let mut tracks = tracks.into_iter().cloned().map(GenreItem::Track);
    let mut mix = Vec::with_capacity(LIMIT);
    for album in albums {
        let mut rows: Vec<GenreItem> = tracks.by_ref().take(ALBUM_EVERY - 1).collect();
        rows.insert(random.usize(..=rows.len()), GenreItem::Album(album));
        mix.append(&mut rows);
    }
    mix.extend(tracks);
    mix
}

/// Up to `count` of the library's songs: a third the latest, a third at random and the rest by
/// artists not among them yet.
fn own_tracks<'a>(
    songs: &[&'a Track],
    count: usize,
    artists: &mut HashSet<&'a str>,
    random: &mut fastrand::Rng,
) -> Vec<&'a Track> {
    let group = count.div_ceil(3);
    let (latest, rest) = songs.split_at(group.min(songs.len()));
    let mut rest = rest.to_vec();
    random.shuffle(&mut rest);
    let mut selected = latest.to_vec();
    selected.extend(rest.drain(..group.min(rest.len())));
    selected.truncate(count);
    artists.extend(selected.iter().map(|track| artist_key(track)));
    let left = count - selected.len();
    selected.extend(varied(rest, left, artists));
    selected
}

/// Up to `count` tracks of `pool`, the ones by artists not among `artists` first. The artists of
/// those are added to `artists`.
fn varied<'a>(
    pool: Vec<&'a Track>,
    count: usize,
    artists: &mut HashSet<&'a str>,
) -> Vec<&'a Track> {
    let mut selected = Vec::new();
    let mut others = Vec::new();
    for track in pool {
        match selected.len() < count && artists.insert(artist_key(track)) {
            true => selected.push(track),
            false => others.push(track),
        }
    }
    others.truncate(count - selected.len());
    selected.extend(others);
    selected
}

/// Up to [`ALBUM_COUNT`] albums, half of them saved ones other than singles and half the albums
/// `similar` songs are on. Where one half is short the other fills it, and the albums of the
/// library's own songs come last.
fn mixed_albums(
    saved: &[Album],
    similar: &[&Track],
    songs: &[&Track],
    random: &mut fastrand::Rng,
) -> Vec<Album> {
    let mut seen: HashSet<ItemId> = HashSet::new();
    let mut kept: Vec<Album> = random
        .choose_multiple(saved.iter().filter(|album| fits(album)), ALBUM_COUNT)
        .into_iter()
        .filter(|album| seen.insert(album.id.clone()))
        .cloned()
        .collect();
    random.shuffle(&mut kept);
    let owned: HashSet<&ItemId> = saved.iter().map(|album| &album.id).collect();
    let fresh = similar
        .iter()
        .filter_map(|track| album_of(track))
        .filter(|album| !owned.contains(&album.id));

    let mut spare = kept.split_off(kept.len().min(ALBUM_COUNT / 2)).into_iter();
    let mut albums = kept;
    for album in fresh {
        if albums.len() == ALBUM_COUNT {
            break;
        }
        if seen.insert(album.id.clone()) {
            albums.push(album);
        }
    }
    while albums.len() < ALBUM_COUNT
        && let Some(album) = spare.next()
    {
        albums.push(album);
    }
    if albums.len() < ALBUM_COUNT {
        let mut own: Vec<Album> = songs.iter().filter_map(|track| album_of(track)).collect();
        random.shuffle(&mut own);
        own.retain(|album| seen.insert(album.id.clone()));
        own.truncate(ALBUM_COUNT - albums.len());
        albums.append(&mut own);
    }
    random.shuffle(&mut albums);
    albums
}

/// Whether a mix may hold the library's `song`: it can play and has an id to play by.
fn plays(song: &Track) -> bool {
    song.playable && song.id.is_some()
}

/// Whether a mix takes the saved `album`: a release with more to it than one song.
fn fits(album: &Album) -> bool {
    matches!(
        album.release_type,
        ReleaseType::Album | ReleaseType::Ep | ReleaseType::Compilation
    )
}

/// The album `track` is on, unless it is called like the song, since that is mostly a single.
fn album_of(track: &Track) -> Option<Album> {
    let (title, _) = track.title_parts();
    let (name, title) = (music::text::key(&track.album), music::text::key(title));
    if name.is_empty() || (!title.is_empty() && leads(&name, &title)) {
        return None;
    }
    record_of(track)
}

/// The release `track` is on, as far as the track tells. `None` when it names none.
fn record_of(track: &Track) -> Option<Album> {
    let id = track.album_id.clone()?;
    if id.is_empty() || track.album.trim().is_empty() {
        return None;
    }
    let credited = !track.album_artist.is_empty() && track.album_artist != track.artists;
    Some(Album {
        id,
        name: track.album.to_string(),
        artists: match credited {
            true => track.album_artist.to_string(),
            false => track.artists.to_string(),
        },
        artist_refs: match credited {
            true => Vec::new(),
            false => track.artist_refs.to_vec(),
        },
        cover: track.cover.as_deref().map(str::to_owned),
        year: track.release_date.map_or(0, |date| date.year() as i32),
        release_date: track.release_date,
        ..Album::default()
    })
}

/// Whether the folded `name` is `title` or goes on from it with another word, as "Song - Single"
/// does from "Song" and "Songbook" does not.
fn leads(name: &str, title: &str) -> bool {
    name.strip_prefix(title)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// What tells a song by its name: the same song often has one id in the library and another in the
/// catalog a radio draws from.
fn title_key(track: &Track) -> (String, String) {
    let artist = track
        .artist_refs
        .first()
        .map_or(&*track.artists, |artist| &artist.name);
    (music::text::key(&track.name), music::text::key(artist))
}

fn artist_key(track: &Track) -> &str {
    track
        .artist_refs
        .first()
        .map(|artist| {
            artist
                .id
                .as_ref()
                .map(ItemId::as_str)
                .unwrap_or(&artist.name)
        })
        .unwrap_or(&track.artists)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::future::ready;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::Result;
    use async_trait::async_trait;
    use music::features::Radio;
    use music::{
        Album, ArtistRef, ContentKind, Featured, GenreDetail, GenreItem, GenreSection, ItemId,
        Playlist, ReleaseType, SectionLink, Track, TrackId,
    };

    use super::{
        ADDED_LIMIT, ALBUM_COUNT, ALBUM_EVERY, EDITORS_TITLE, LIMIT, NEWEST_TITLE, PLAYED_TITLE,
        RELEASES_TITLE, SIMILAR_COUNT, SIMILAR_STRETCHES, SIMILAR_WAIT, composed, editors_shelf,
        library_mix, mixable, mixed, played_shelf, pruned, quick_picks,
    };

    /// How many songs seed one stretch of a blended radio, as `station` sets it.
    const WIDTH: usize = 3;

    fn track(name: &str, index: usize, artist: usize) -> Track {
        Track {
            id: Some(TrackId::from(format!("{name}-{index}"))),
            name: format!("{name} {index}"),
            playable: true,
            artists: format!("Artist {artist}").into(),
            artist_refs: Arc::from([ArtistRef {
                name: format!("Artist {artist}"),
                id: Some(ItemId::provider(format!("artist-{artist}"))),
                channel: false,
            }]),
            album: format!("Record of {name} {index}").into(),
            album_id: Some(ItemId::provider(format!("album-{name}-{index}"))),
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    fn tracks(name: &str, count: usize) -> Vec<Track> {
        (0..count).map(|index| track(name, index, index)).collect()
    }

    fn albums(count: usize) -> Vec<Album> {
        (0..count)
            .map(|index| Album {
                id: ItemId::provider(format!("saved-{index}")),
                name: format!("Saved {index}"),
                ..Album::default()
            })
            .collect()
    }

    /// How many songs named after `name` the mix holds.
    fn songs(mix: &[GenreItem], name: &str) -> usize {
        let name = format!("{name} ");
        mix.iter()
            .filter(|item| match item {
                GenreItem::Track(track) => track.name.starts_with(&name),
                _ => false,
            })
            .count()
    }

    fn album_names(mix: &[GenreItem]) -> HashSet<&str> {
        mix.iter()
            .filter_map(|item| match item {
                GenreItem::Album(album) => Some(album.name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Hands a stretch back as it came, for a mix nothing is left out of.
    fn whole(tracks: Vec<Track>) -> std::future::Ready<Vec<Track>> {
        ready(tracks)
    }

    #[test]
    fn a_mix_holds_the_library_songs_like_it_and_albums_of_both() {
        let (own, like) = (tracks("own", 60), tracks("like", 40));
        let mix = mixed(&own, &albums(20), &like, 42);

        assert_eq!(mix, mixed(&own, &albums(20), &like, 42));
        assert_eq!(mix.len(), LIMIT);
        assert_eq!(songs(&mix, "like"), SIMILAR_COUNT);
        assert_eq!(songs(&mix, "own"), LIMIT - SIMILAR_COUNT - ALBUM_COUNT);
        let names = album_names(&mix);
        assert_eq!(names.len(), ALBUM_COUNT);
        let saved = names
            .iter()
            .filter(|name| name.starts_with("Saved"))
            .count();
        assert_eq!(saved, ALBUM_COUNT / 2);
        for rows in mix.chunks(ALBUM_EVERY) {
            assert_eq!(album_names(rows).len(), 1, "every column has an album");
        }
        for latest in own.into_iter().take(4) {
            assert!(
                mix.contains(&GenreItem::Track(latest)),
                "the latest songs are always there"
            );
        }
    }

    #[test]
    fn the_library_fills_the_rows_no_song_like_it_came_for() {
        let alone = mixed(&tracks("own", 60), &[], &[], 7);
        assert_eq!(alone.len(), LIMIT);
        assert_eq!(album_names(&alone).len(), ALBUM_COUNT);
        assert_eq!(songs(&alone, "own"), LIMIT - ALBUM_COUNT);

        assert!(mixed(&[], &[], &[], 7).is_empty());
        assert_eq!(mixed(&[], &albums(2), &[], 7).len(), 2);
    }

    #[test]
    fn songs_like_a_small_library_fill_the_rows_it_cannot() {
        // three songs where the library's share is twelve: the nine rows it leaves go to songs
        // like it, beyond the twelve set aside for them
        let few = mixed(&tracks("own", 3), &albums(6), &tracks("like", 40), 7);
        assert_eq!(few.len(), LIMIT);
        assert_eq!(album_names(&few).len(), ALBUM_COUNT);
        assert_eq!(songs(&few, "own"), 3);
        assert_eq!(songs(&few, "like"), LIMIT - ALBUM_COUNT - 3);
        assert!(songs(&few, "like") > SIMILAR_COUNT);
    }

    #[test]
    fn songs_like_the_library_come_from_as_many_artists_as_they_can() {
        let own = tracks("own", 60);
        // Two songs each by artists 30 to 53, whom the library knows but the mix may not show.
        let like: Vec<Track> = (0..48)
            .map(|index| track("like", index, 30 + index / 2))
            .collect();
        for seed in 0..20 {
            let mix = mixed(&own, &[], &like, seed);
            let artists: Vec<&str> = mix
                .iter()
                .filter_map(|item| match item {
                    GenreItem::Track(track) => Some(&*track.artists),
                    _ => None,
                })
                .collect();
            let unique: HashSet<&str> = artists.iter().copied().collect();
            assert_eq!(unique.len(), artists.len());
        }
    }

    #[test]
    fn the_latest_songs_are_told_by_their_dates() {
        let mut own = tracks("own", 60);
        for (index, song) in own.iter_mut().enumerate() {
            song.added_at = Some(index as i64);
        }
        let mix = mixed(&own, &[], &[], 7);
        for latest in own.into_iter().rev().take(LIMIT.div_ceil(3) - 2) {
            assert!(mix.contains(&GenreItem::Track(latest)));
        }
    }

    #[test]
    fn unplayable_songs_and_singles_stay_out() {
        let mut own = tracks("own", 40);
        for (index, song) in own.iter_mut().enumerate() {
            song.playable = index % 2 == 0;
            song.album = format!("{} - Single", song.name).into();
        }
        let mut saved = albums(3);
        for album in &mut saved {
            album.release_type = ReleaseType::Single;
        }
        let mix = mixed(&own, &saved, &[], 7);
        assert_eq!(songs(&mix, "own"), 20);
        assert!(album_names(&mix).is_empty());
    }

    #[test]
    fn a_library_is_mixable_exactly_when_its_mix_holds_something() {
        let kind = |release_type| Album {
            release_type,
            ..albums(1).remove(0)
        };
        let unplayable = Track {
            playable: false,
            ..track("own", 1, 1)
        };
        let nameless = Track {
            id: None,
            ..track("own", 2, 2)
        };
        let libraries: [(Vec<Track>, Vec<Album>, bool); 9] = [
            (vec![], vec![], false),
            (vec![unplayable.clone(), nameless.clone()], vec![], false),
            (vec![], vec![kind(ReleaseType::Single)], false),
            (vec![], vec![kind(ReleaseType::Podcast)], false),
            (
                vec![unplayable, nameless],
                vec![kind(ReleaseType::Single)],
                false,
            ),
            (vec![], vec![kind(ReleaseType::Album)], true),
            (
                vec![],
                vec![kind(ReleaseType::Single), kind(ReleaseType::Ep)],
                true,
            ),
            (vec![], vec![kind(ReleaseType::Compilation)], true),
            (
                vec![track("own", 3, 3)],
                vec![kind(ReleaseType::Single)],
                true,
            ),
        ];
        for (songs, saved, holds) in libraries {
            assert_eq!(mixable(&songs, &saved), holds);
            for seed in 0..4 {
                assert_eq!(!mixed(&songs, &saved, &[], seed).is_empty(), holds);
            }
        }
    }

    #[test]
    fn an_album_that_only_starts_like_its_song_is_still_an_album() {
        let mut own = tracks("own", 10);
        for song in &mut own {
            song.album = format!("{}th Symphony", song.name).into();
        }
        let mix = mixed(&own, &[], &[], 7);
        assert_eq!(album_names(&mix).len(), ALBUM_COUNT);
    }

    /// What a made-up radio does when it is asked.
    enum Answer {
        /// The same songs whatever it is seeded with.
        Songs(Vec<Track>),
        Fails,
        /// Never answers.
        Hangs,
    }

    /// A radio that answers every seed alike and counts how often it was asked.
    struct Fake {
        answer: Answer,
        asked: AtomicUsize,
    }

    impl Fake {
        fn new(answer: Answer) -> Self {
            Self {
                answer,
                asked: AtomicUsize::new(0),
            }
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Radio for Fake {
        async fn track_radio(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<(Vec<Track>, Option<String>)> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            match &self.answer {
                Answer::Songs(tracks) => Ok((tracks.clone(), None)),
                Answer::Fails => anyhow::bail!("the radio is off the air"),
                Answer::Hangs => std::future::pending().await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_radio_brings_no_song_the_library_has() {
        let own = tracks("own", 30);
        let mut heard = own[..10].to_vec();
        // The catalog's copy of a song in the library, under an id of its own.
        heard.push(Track {
            id: Some(TrackId::from("like-twin".to_owned())),
            ..own[20].clone()
        });
        heard.extend(tracks("like", 2));
        let radio = Fake::new(Answer::Songs(heard));

        let mix = library_mix(&own, &[], Some(&radio), true, whole).await;
        assert_eq!(songs(&mix, "like"), 2);
        assert_eq!(songs(&mix, "own"), LIMIT - ALBUM_COUNT - 2);
        assert_eq!(mix.len(), LIMIT);
        // the twin is named like the library's song, so only its id tells that it stayed out
        let ids: Vec<&TrackId> = mix
            .iter()
            .filter_map(|item| match item {
                GenreItem::Track(track) => track.id.as_ref(),
                _ => None,
            })
            .collect();
        assert!(!ids.contains(&&TrackId::from("like-twin")));
        let once: HashSet<&TrackId> = ids.iter().copied().collect();
        assert_eq!(once.len(), ids.len(), "no song of the library comes twice");
    }

    #[tokio::test(start_paused = true)]
    async fn the_radio_is_held_to_what_a_station_plays() {
        let own = tracks("own", 30);
        let kind = |index: usize, content_kind| Track {
            content_kind,
            ..track("like", index, 100 + index)
        };
        let heard = vec![
            kind(0, ContentKind::Song),
            kind(1, ContentKind::Video),
            kind(2, ContentKind::Unknown),
            Track {
                playable: false,
                ..kind(3, ContentKind::Song)
            },
            Track {
                id: None,
                ..kind(4, ContentKind::Song)
            },
            kind(5, ContentKind::Song),
        ];
        let named = |mix: &[GenreItem]| -> HashSet<String> {
            mix.iter()
                .filter_map(|item| match item {
                    GenreItem::Track(track) if track.name.starts_with("like ") => {
                        Some(track.name.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        let names = |kept: &[&str]| -> HashSet<String> {
            kept.iter().map(|name| (*name).to_owned()).collect()
        };

        let radio = Fake::new(Answer::Songs(heard.clone()));
        let songs_only = library_mix(&own, &[], Some(&radio), false, whole).await;
        assert_eq!(named(&songs_only), names(&["like 0", "like 5"]));

        let radio = Fake::new(Answer::Songs(heard.clone()));
        let with_videos = library_mix(&own, &[], Some(&radio), true, whole).await;
        assert_eq!(
            named(&with_videos),
            names(&["like 0", "like 1", "like 2", "like 5"])
        );

        // what the app sifts out, as it does songs made by AI, reaches no mix
        let radio = Fake::new(Answer::Songs(heard));
        let sifted = library_mix(&own, &[], Some(&radio), false, |mut tracks: Vec<Track>| {
            tracks.retain(|track| track.name != "like 5");
            ready(tracks)
        })
        .await;
        assert_eq!(named(&sifted), names(&["like 0"]));
        assert!(
            sifted.iter().all(|item| match item {
                GenreItem::Track(track) => track.playable && track.id.is_some(),
                _ => true,
            }),
            "nothing unplayable"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_library_fills_in_for_a_radio_that_fails_or_never_answers() {
        let own = tracks("own", 30);

        let failing = Fake::new(Answer::Fails);
        let mix = library_mix(&own, &[], Some(&failing), false, whole).await;
        assert_eq!(songs(&mix, "own"), LIMIT - ALBUM_COUNT);
        assert_eq!(failing.asked(), WIDTH, "a stretch that fails is the last");

        let silent = Fake::new(Answer::Hangs);
        let started = tokio::time::Instant::now();
        let mix = library_mix(&own, &[], Some(&silent), false, whole).await;
        assert_eq!(songs(&mix, "own"), LIMIT - ALBUM_COUNT);
        assert_eq!(mix.len(), LIMIT);
        assert_eq!(started.elapsed(), SIMILAR_WAIT);

        let none = library_mix(&own, &[], None, false, whole).await;
        assert_eq!(songs(&none, "own"), LIMIT - ALBUM_COUNT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_radio_with_nothing_new_is_asked_three_stretches_at_most() {
        let own = tracks("own", 30);
        // every stretch brings the library back
        let stale = Fake::new(Answer::Songs(own.clone()));
        let mix = library_mix(&own, &[], Some(&stale), false, whole).await;
        assert_eq!(songs(&mix, "own"), LIMIT - ALBUM_COUNT);
        assert_eq!(stale.asked(), SIMILAR_STRETCHES * WIDTH);

        // one stretch is enough once it brought a mix's share
        let rich = Fake::new(Answer::Songs(tracks("like", 40)));
        let mix = library_mix(&own, &[], Some(&rich), false, whole).await;
        assert_eq!(songs(&mix, "like"), SIMILAR_COUNT);
        assert_eq!(rich.asked(), WIDTH);
    }

    #[tokio::test(start_paused = true)]
    async fn a_sift_the_wait_cuts_short_lets_nothing_through() {
        let own = tracks("own", 30);
        let radio = Fake::new(Answer::Songs(tracks("like", 40)));
        let mix = library_mix(&own, &[], Some(&radio), false, |_| {
            std::future::pending::<Vec<Track>>()
        })
        .await;
        assert_eq!(songs(&mix, "like"), 0);
        assert_eq!(mix.len(), LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn files_seed_no_radio() {
        let mut own = tracks("own", 30);
        for (index, song) in own.iter_mut().enumerate() {
            song.id = Some(TrackId::Local(format!("/music/{index}.flac").into()));
        }
        let radio = Fake::new(Answer::Songs(tracks("like", 40)));
        let mix = library_mix(&own, &[], Some(&radio), false, whole).await;
        assert_eq!(radio.asked(), 0);
        assert_eq!(songs(&mix, "own"), LIMIT - ALBUM_COUNT);
    }

    #[test]
    fn picks_leave_out_what_was_played_lately() {
        let song = GenreItem::Track(track("own", 1, 1));
        let album = GenreItem::Album(albums(1).remove(0));
        let other = GenreItem::Track(track("own", 2, 2));
        let picks = [song.clone(), other.clone(), album.clone()];
        let shown = quick_picks(&[album.clone(), song.clone()], &picks);
        assert_eq!(shown, [album, song, other]);
    }

    fn shelf(title: &str, id: usize) -> GenreSection {
        GenreSection {
            title: title.to_owned(),
            items: vec![GenreItem::Track(track(title, id, id))],
            more: None,
        }
    }

    fn titles(page: &[GenreSection]) -> Vec<&str> {
        page.iter().map(|section| section.title.as_str()).collect()
    }

    #[test]
    fn what_was_played_and_what_is_new_lead_every_page_once() {
        let played = shelf(PLAYED_TITLE, 1);
        let editors = GenreSection {
            more: Some(SectionLink::Picks),
            ..shelf(EDITORS_TITLE, 1)
        };
        let feed = [
            shelf("Mixes", 2),
            shelf("Recently Played", 2),
            shelf("New releases for you", 2),
        ];
        let page = composed(&feed, Some(&played), &albums(1), Some(&editors), None);
        assert_eq!(
            titles(&page),
            [PLAYED_TITLE, RELEASES_TITLE, EDITORS_TITLE, "Mixes"]
        );

        // With nothing to put in their place the service's own lead.
        let page = composed(&feed, None, &[], None, None);
        assert_eq!(
            titles(&page),
            ["Recently Played", "New releases for you", "Mixes"]
        );

        // A shelf the provider names by the key is its own live one.
        let own = [
            shelf("Mixes", 2),
            shelf(NEWEST_TITLE, 2),
            shelf(PLAYED_TITLE, 2),
        ];
        let page = composed(&own, Some(&played), &[], None, None);
        assert_eq!(titles(&page), [PLAYED_TITLE, NEWEST_TITLE, "Mixes"]);
        assert_eq!(page[0], own[2]);

        // A provider's linked releases shelf wins over Musicat's, and duplicate release shelves
        // collapse into one.
        let own_releases = GenreSection {
            more: Some(SectionLink::Releases),
            ..shelf("Provider Releases", 3)
        };
        let dup_feed = [
            shelf("Mixes", 2),
            own_releases.clone(),
            shelf("New releases", 4),
        ];
        let page = composed(&dup_feed, Some(&played), &albums(1), Some(&editors), None);
        assert_eq!(
            titles(&page),
            [PLAYED_TITLE, "Provider Releases", EDITORS_TITLE, "Mixes"]
        );
        assert_eq!(page[1], own_releases);
    }

    #[test]
    fn a_drawn_page_keeps_its_shelves_in_place() {
        let feed = [shelf("Mixes", 2), shelf("New releases", 2)];
        let drawn = composed(&feed, None, &[], None, None);
        let played = shelf(PLAYED_TITLE, 1);
        let page = composed(&feed, Some(&played), &albums(1), None, Some(&drawn));
        assert_eq!(titles(&page), ["New releases", "Mixes", PLAYED_TITLE]);

        // Once Recently played is drawn, newer plays or clearing history leave it untouched in view
        // and update it once the page is out of sight.
        let later = shelf(PLAYED_TITLE, 9);
        let steady = composed(&feed, Some(&later), &albums(2), None, Some(&page));
        assert_eq!(steady, page);
        let cleared = composed(&feed, None, &albums(2), None, Some(&page));
        assert_eq!(cleared, page);

        let settled = composed(&feed, Some(&later), &albums(2), None, None);
        assert_eq!(titles(&settled), [PLAYED_TITLE, RELEASES_TITLE, "Mixes"]);
        assert_eq!(settled[0], later);
    }

    #[test]
    fn a_shelf_of_plays_holds_each_album_once() {
        let loose = Track {
            album_id: None,
            ..track("loose", 0, 0)
        };
        let blank_album = Track {
            album: "   ".into(),
            ..track("blank", 4, 4)
        };
        let empty_id = Track {
            album_id: Some(ItemId::default()),
            ..track("empty", 5, 5)
        };
        let again = Track {
            id: Some(TrackId::from("another")),
            ..track("song", 1, 1)
        };
        let plays = [
            track("song", 1, 1),
            loose.clone(),
            again,
            track("song", 2, 2),
            loose,
            blank_album,
            empty_id,
        ];
        let shelf = played_shelf(&plays).unwrap();
        let ids: Vec<&str> = shelf
            .items
            .iter()
            .map(|item| match item {
                GenreItem::Album(album) => album.id.as_str(),
                GenreItem::Track(track) => track.provider_id().unwrap(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            ids,
            [
                "album-song-1",
                "loose-0",
                "album-song-2",
                "blank-4",
                "empty-5"
            ]
        );
        assert!(played_shelf(&[]).is_none());
        let many = played_shelf(&tracks("song", ADDED_LIMIT + 5)).unwrap();
        assert_eq!(many.items.len(), ADDED_LIMIT);
    }

    #[test]
    fn pruned_drops_unnamed_playlists_and_empty_shelves() {
        let blank_playlist = GenreItem::Playlist(Playlist {
            id: ItemId::provider("blank"),
            ..Playlist::default()
        });
        let named_playlist = GenreItem::Playlist(Playlist {
            id: ItemId::provider("named"),
            name: "Named".to_owned(),
            ..Playlist::default()
        });
        let sections = [
            GenreSection {
                title: "Empty".to_owned(),
                items: vec![blank_playlist.clone()],
                more: None,
            },
            GenreSection {
                title: "Mixed".to_owned(),
                items: vec![blank_playlist, named_playlist.clone()],
                more: None,
            },
        ];

        let kept = pruned(&sections);
        assert_eq!(titles(&kept), ["Mixed"]);
        assert_eq!(kept[0].items, [named_playlist]);
    }

    #[test]
    fn editors_shelf_prefers_featured_and_falls_back_to_first_section() {
        let detail = GenreDetail {
            name: "New".to_owned(),
            featured: (0..ADDED_LIMIT + 3)
                .map(|index| Featured {
                    badge: String::new(),
                    item: GenreItem::Track(track("feat", index, index)),
                })
                .collect(),
            sections: vec![shelf("Fallback", 1)],
        };
        let shelf_from_featured = editors_shelf(detail).unwrap();
        assert_eq!(shelf_from_featured.title, EDITORS_TITLE);
        assert_eq!(shelf_from_featured.more, Some(SectionLink::Picks));
        assert_eq!(shelf_from_featured.items.len(), ADDED_LIMIT);

        let fallback = GenreDetail {
            name: "New".to_owned(),
            featured: Vec::new(),
            sections: vec![
                GenreSection {
                    title: "Empty".to_owned(),
                    items: Vec::new(),
                    more: None,
                },
                shelf("First", 1),
            ],
        };
        let shelf_from_section = editors_shelf(fallback).unwrap();
        assert_eq!(shelf_from_section.items.len(), 1);
    }
}
