//! Reading a list to import: what a pasted link names, the card the dialog shows for it, and the
//! whole list with how much of it came back. YouTube Music, YouTube and SoundCloud are read
//! through the signed-in account's own catalogue, every other service through its `Source`.

use std::sync::Arc;
use std::time::Duration;

use music::features::GuestCatalog;
use music::import::links::{self as import_links, Pasted};
use music::import::{
    Availability, Credit, Explicit, Isrc, ListKind, Preview, Recognised, RecordingId,
    RetrieveError, Source, SourceKind, SourceRecording, SourceRef,
};
use music::link;
use music::{Gone, MusicApi, Throttled, Track, TrackId, trouble};

/// How many times a page of a long list is asked for before the read stops short.
const PAGE_TRIES: u32 = 3;
/// The wait before the first retry of a page, doubled for each one after.
const PAGE_RETRY: Duration = Duration::from_secs(1);
/// The most continuation pages one list is read through, far past any list one import takes.
const PAGES: usize = 2_000;

/// Why a pasted link cannot be imported, in kinds the dialog explains in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Nothing in the text is a link to a list Musicat can import.
    Unrecognised,
    /// A mix YouTube makes up each time it is opened.
    Mix,
    /// A service with no reader yet, whose lists come in through an exported file.
    Elsewhere(SourceKind),
    /// The list is private, or does not exist.
    Unavailable,
    /// A short link that leads nowhere.
    LinkDead,
    /// The service answered in a way Musicat cannot read.
    Changed,
    /// The list holds no songs.
    Empty,
    /// The service could not be reached.
    Offline,
    /// A chosen file is not a kind an import reads.
    FileKind,
    /// A chosen file is larger than an import reads.
    FileTooLarge,
    /// A chosen file could not be opened or read.
    FileUnreadable,
    /// A chosen file has no song titles in it.
    NoTitles,
    /// A chosen playlist file names only files on disk, without titles to look for.
    LocalOnly,
}

/// What a pasted link names before anything is asked over the network.
#[derive(Clone)]
pub(super) enum Named {
    /// A list Musicat reads through its own catalogue, or through `source` when one is given.
    Ref {
        source: Option<Arc<dyn Source>>,
        named: SourceRef,
    },
    /// A SoundCloud address its catalogue has to resolve.
    SoundCloud(String),
    /// A short link of `source`, followed before it can be read.
    Follow {
        source: Arc<dyn Source>,
        link: String,
    },
}

/// What a whole read brought back: the list's own facts, and each entry with the playable song
/// it names when the service is one Musicat plays.
pub(super) struct Read {
    pub expected: Option<u32>,
    pub entries: Vec<(SourceRecording, Option<Track>)>,
}

/// The account's ways of reading a list: its catalogue, the public SoundCloud catalogue and the
/// other services' sources.
#[derive(Clone)]
pub(super) struct Reach {
    pub client: Arc<dyn MusicApi>,
    pub guest: Option<Arc<dyn GuestCatalog>>,
    pub sources: Arc<[Arc<dyn Source>]>,
}

/// Reads pasted text into what it names, asking each source first, then the services Musicat
/// plays itself.
pub(super) fn recognise(text: &str, sources: &[Arc<dyn Source>]) -> Result<Named, Problem> {
    let url = link::pasted(text).ok_or(Problem::Unrecognised)?;
    for source in sources {
        match source.recognise(&url) {
            Some(Recognised::Ref(named)) => {
                return Ok(Named::Ref {
                    source: Some(source.clone()),
                    named,
                });
            }
            Some(Recognised::Follow) => {
                return Ok(Named::Follow {
                    source: source.clone(),
                    link: url.to_string(),
                });
            }
            None => {}
        }
    }
    match import_links::read(&url) {
        Some(Pasted::Native(named)) => Ok(Named::Ref {
            source: None,
            named,
        }),
        Some(Pasted::SoundCloud(address)) => Ok(Named::SoundCloud(address)),
        Some(Pasted::Mix) => Err(Problem::Mix),
        Some(Pasted::Elsewhere(kind)) => Err(Problem::Elsewhere(kind)),
        None => Err(Problem::Unrecognised),
    }
}

/// The card for what `named` points at, with the list resolved to the id it is kept under.
pub(super) async fn preview(named: Named, reach: &Reach) -> Result<(SourceRef, Preview), Problem> {
    match named {
        Named::Ref {
            source: Some(source),
            named,
        } => {
            let card = source.preview(&named).await.map_err(problem)?;
            Ok((named, card))
        }
        Named::Follow { source, link } => {
            let followed = link::follow(&link).await.ok_or(Problem::LinkDead)?;
            let named = std::iter::once(followed.address.as_str())
                .chain(link::addresses(&followed.page))
                .filter_map(link::address)
                .find_map(|url| match source.recognise(&url) {
                    Some(Recognised::Ref(named)) => Some(named),
                    _ => None,
                })
                .ok_or(Problem::LinkDead)?;
            let card = source.preview(&named).await.map_err(problem)?;
            Ok((named, card))
        }
        Named::Ref {
            source: None,
            named,
        } => {
            let card = native_preview(&named, reach).await?;
            Ok((named, card))
        }
        Named::SoundCloud(address) => soundcloud_preview(&address, reach).await,
    }
}

/// Every recording of `named`, in order, and what the source said its length is.
pub(super) async fn retrieve(named: &SourceRef, reach: &Reach) -> Result<Read, RetrieveError> {
    let kind = named.kind;
    if let Some(source) = reach.sources.iter().find(|source| source.kind() == kind) {
        let retrieved = source.retrieve(named).await?;
        return Ok(Read {
            expected: retrieved.expected,
            entries: retrieved
                .entries
                .into_iter()
                .map(|recording| (recording, None))
                .collect(),
        });
    }
    let (expected, tracks) = match (kind, named.list) {
        (SourceKind::SoundCloud, list) => {
            let guest = reach.guest.as_ref().ok_or(RetrieveError::Changed)?;
            match list {
                ListKind::Track => {
                    let track = guest.track(&named.id).await.map_err(retrieve_error)?;
                    (Some(1), vec![track])
                }
                ListKind::Album => {
                    let album = guest.album(&named.id).await.map_err(retrieve_error)?;
                    (stated(album.album.track_count), album.tracks)
                }
                ListKind::Playlist | ListKind::Likes => {
                    let list = guest
                        .whole_playlist(&named.id)
                        .await
                        .map_err(retrieve_error)?;
                    (stated(list.playlist.track_count), list.tracks)
                }
            }
        }
        (_, ListKind::Track) => {
            let track = reach
                .client
                .track(&named.id)
                .await
                .map_err(retrieve_error)?;
            (Some(1), vec![track])
        }
        (_, ListKind::Album) => {
            let album = reach
                .client
                .album(&named.id)
                .await
                .map_err(retrieve_error)?;
            (stated(album.album.track_count), album.tracks)
        }
        (_, ListKind::Playlist | ListKind::Likes) => whole_list(&reach.client, &named.id).await?,
    };
    let entries = tracks
        .into_iter()
        .enumerate()
        .map(|(position, track)| {
            let recording = recording(position as u32, &track, kind);
            let playable = recording.native.is_some();
            (recording, playable.then_some(track))
        })
        .collect();
    Ok(Read { expected, entries })
}

/// A YouTube list read page by page until its continuation runs out. A page that keeps failing
/// ends the read with what came before it, which the stated count then shows to be short.
async fn whole_list(
    client: &Arc<dyn MusicApi>,
    id: &str,
) -> Result<(Option<u32>, Vec<Track>), RetrieveError> {
    let detail = client.playlist(id).await.map_err(retrieve_error)?;
    let expected = stated(detail.playlist.track_count);
    let mut tracks = detail.tracks;
    let mut next = detail.continuation;
    let mut pages = 0;
    while let Some(token) = next.take() {
        pages += 1;
        if pages > PAGES {
            log::warn!("imports: a list kept going past {PAGES} pages");
            break;
        }
        let mut tries = 0;
        let page = loop {
            tries += 1;
            match client.playlist_continuation(&token).await {
                Ok(page) => break Some(page),
                Err(error) if tries < PAGE_TRIES => {
                    log::info!("imports: a page failed, again: {error:#}");
                    tokio::time::sleep(PAGE_RETRY * 2u32.pow(tries - 1)).await;
                }
                Err(error) => {
                    log::warn!("imports: a page kept failing: {error:#}");
                    break None;
                }
            }
        };
        let Some((rows, more)) = page else {
            break;
        };
        if rows.is_empty() && more.as_deref() == Some(token.as_str()) {
            break;
        }
        tracks.extend(rows);
        next = more;
    }
    Ok((expected, tracks))
}

async fn native_preview(named: &SourceRef, reach: &Reach) -> Result<Preview, Problem> {
    let client = &reach.client;
    let (name, owner, artwork, expected) = match named.list {
        ListKind::Track => {
            let track = client.track(&named.id).await.map_err(read_problem)?;
            let artists = Some(track.artists.to_string()).filter(|line| !line.is_empty());
            (
                track.name.to_string(),
                artists,
                track.cover.map(|cover| cover.to_string()),
                Some(1),
            )
        }
        ListKind::Album => {
            let album = client.album(&named.id).await.map_err(read_problem)?.album;
            let artists = Some(album.artists).filter(|line| !line.is_empty());
            (album.name, artists, album.cover, stated(album.track_count))
        }
        ListKind::Playlist | ListKind::Likes => {
            let list = client.playlist(&named.id).await.map_err(read_problem)?;
            if list.tracks.is_empty() && list.continuation.is_none() {
                return Err(Problem::Empty);
            }
            let owner = Some(list.playlist.owner).filter(|owner| !owner.is_empty());
            let count = stated(list.playlist.track_count);
            (list.playlist.name, owner, list.playlist.cover, count)
        }
    };
    Ok(Preview {
        kind: named.kind,
        list: named.list,
        name,
        owner,
        artwork,
        expected,
    })
}

/// A SoundCloud address resolved through its public catalogue: a set or likes first, then an
/// album, then one track. The list is kept under the id the catalogue answers, not the address.
async fn soundcloud_preview(address: &str, reach: &Reach) -> Result<(SourceRef, Preview), Problem> {
    let guest = reach.guest.as_ref().ok_or(Problem::Unavailable)?;
    let found = guest.search(address).await;
    let card = |list: ListKind, id: String, name: String, owner: String, cover, count| {
        let named = SourceRef {
            kind: SourceKind::SoundCloud,
            list,
            id,
            region: None,
        };
        let card = Preview {
            kind: SourceKind::SoundCloud,
            list,
            name,
            owner: Some(owner).filter(|owner| !owner.is_empty()),
            artwork: cover,
            expected: stated(count),
        };
        Ok((named, card))
    };
    if let Ok(lists) = &found.playlists
        && let Some(list) = lists.first()
    {
        return card(
            ListKind::Playlist,
            guest_id(&list.id)?,
            list.name.clone(),
            list.owner.clone(),
            list.cover.clone(),
            list.track_count,
        );
    }
    if let Ok(albums) = &found.albums
        && let Some(album) = albums.first()
    {
        return card(
            ListKind::Album,
            guest_id(&album.id)?,
            album.name.clone(),
            album.artists.clone(),
            album.cover.clone(),
            album.track_count,
        );
    }
    if let Ok(tracks) = &found.tracks
        && let Some(track) = tracks.first()
        && let Some(TrackId::Outside(song)) = &track.id
    {
        return card(
            ListKind::Track,
            song.id.clone(),
            track.name.clone(),
            track.artists.to_string(),
            track.cover.as_deref().map(str::to_owned),
            1,
        );
    }
    match found.playlists.err().or_else(|| found.tracks.err()) {
        Some(error) => Err(read_problem(error)),
        None => Err(Problem::Unavailable),
    }
}

/// The source recording a playable service's row stands for, kept as the service gave it.
fn recording(position: u32, track: &Track, kind: SourceKind) -> SourceRecording {
    let own = match &track.id {
        Some(TrackId::Provider(id)) => Some(id.clone()),
        Some(TrackId::Outside(song)) => Some(song.id.clone()),
        _ => None,
    };
    let mut recording = SourceRecording::new(position, track.name.clone());
    recording.id = own.map(|id| RecordingId::new(kind, id));
    recording.artists = match track.artist_refs.is_empty() {
        true => Some(track.artists.to_string())
            .filter(|line| !line.is_empty())
            .map(Credit::primary)
            .into_iter()
            .collect(),
        false => track
            .artist_refs
            .iter()
            .map(|artist| Credit::primary(artist.name.clone()))
            .collect(),
    };
    recording.album = Some(track.album.to_string()).filter(|album| !album.is_empty());
    recording.duration = Some(track.duration).filter(|length| !length.is_zero());
    recording.isrc = track.meta.isrc.as_deref().and_then(Isrc::new);
    recording.explicit = match track.explicit {
        true => Explicit::Yes,
        false => Explicit::No,
    };
    recording.artwork = track.cover.as_deref().map(str::to_owned);
    recording.availability = match track.playable && track.id.is_some() {
        true => Availability::Available,
        false => Availability::Unavailable,
    };
    recording.native = track.id.clone().filter(|_| track.playable);
    recording
}

/// The SoundCloud catalogue's own id for a list it answered, which its reads take.
fn guest_id(id: &music::ItemId) -> Result<String, Problem> {
    id.soundcloud_id()
        .map(str::to_owned)
        .ok_or(Problem::Changed)
}

/// A count the service states, where zero stands for one it does not.
fn stated(count: u32) -> Option<u32> {
    (count > 0).then_some(count)
}

/// What a failed read means for the dialog.
fn read_problem(error: anyhow::Error) -> Problem {
    problem(retrieve_error(error))
}

fn problem(error: RetrieveError) -> Problem {
    match error {
        RetrieveError::Private | RetrieveError::NotFound => Problem::Unavailable,
        RetrieveError::LinkDead => Problem::LinkDead,
        RetrieveError::Changed | RetrieveError::TooLarge { .. } => Problem::Changed,
        RetrieveError::RateLimited { .. } | RetrieveError::Offline => Problem::Offline,
    }
}

/// Sorts a provider's error into what it means for an import.
pub(super) fn retrieve_error(error: anyhow::Error) -> RetrieveError {
    let text = format!("{error:#}");
    log::warn!("imports: cannot read a list: {text}");
    if Gone::of(&error) {
        RetrieveError::NotFound
    } else if error.is::<Throttled>() {
        RetrieveError::RateLimited { retry_after: None }
    } else if trouble::offline(&text) {
        RetrieveError::Offline
    } else if text.contains("not public") || text.contains("private") {
        RetrieveError::Private
    } else {
        RetrieveError::NotFound
    }
}
