//! Reading a list to import: what a pasted link names, the card the dialog shows for it, and the
//! whole list with how much of it came back. YouTube Music, YouTube and SoundCloud are read
//! through the signed-in account's own catalogue, every other service through its `Source`.
//!
//! Request budget of a card, once typing has paused on a whole link: a YouTube Music or YouTube
//! playlist, album or song costs one request for its header, and never a song search, since
//! [`ListCards`] reads no rows; a SoundCloud address costs one resolve request (a short link one
//! more to follow it, and the catalogue's first request of a session one to read its client id);
//! a short link of another service one request to follow it, then what its reader's preview
//! costs: a Spotify playlist or album two (its oEmbed card and its page), a Spotify song one; a
//! Deezer playlist, album or song one; an Apple Music playlist or album one (its page), an Apple
//! Music song three (its page, the web player's script for a catalog token unless one is held,
//! and the catalog). A Tidal link costs nothing, since it is answered with a file import at once.
//! The look at an earlier import of the same list reads the app's database only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use music::features::{GuestCatalog, ListCards};
use music::import::links::{self as import_links, Pasted};
use music::import::{
    Availability, Completeness, Credit, Explicit, FileOnly, Isrc, ListKind, Preview, Recognised,
    RecordingId, RetrieveError, Shortfall, Source, SourceKind, SourceRecording, SourceRef,
};
use music::link;
use music::{Gone, MusicApi, Throttled, Track, TrackId, trouble};

/// How many times a page of a long list is asked for before the read stops short.
const PAGE_TRIES: u32 = 3;
/// The wait before the first retry of a page, doubled for each one after.
const PAGE_RETRY: Duration = Duration::from_secs(1);
/// The most continuation pages one list is read through, far past any list one import takes.
const PAGES: usize = 2_000;
/// The hosts Spotify, Apple Music, Deezer and TIDAL serve covers from, and those YouTube,
/// YouTube Music and SoundCloud serve them from for a file exported from them, each with its
/// subdomains. Artwork an outside service or a file names elsewhere is not shown.
const ARTWORK_HOSTS: [&str; 9] = [
    "scdn.co",
    "spotifycdn.com",
    "mzstatic.com",
    "dzcdn.net",
    "tidal.com",
    "ytimg.com",
    "googleusercontent.com",
    "ggpht.com",
    "sndcdn.com",
];

/// Why a pasted link cannot be imported, in kinds the dialog explains in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Nothing in the text is a link to a list Musicat can import.
    Unrecognised,
    /// A mix YouTube makes up each time it is opened.
    Mix,
    /// A service Musicat reads no lists from, whose lists come in through an exported file.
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
    /// The service is turning requests away for now. Trying again in a few minutes works.
    Busy,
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

/// Whether pasted text is worth a request yet: what it names when it is a whole link, a problem
/// to say at once, or a link still being typed.
pub(super) enum Gate {
    Read(Named),
    Problem(Problem),
    /// A link of a service Musicat reads whose id is not whole yet.
    Partial,
}

/// What a whole read brought back: the list's own facts, and each entry with the playable song
/// it names when the service is one Musicat plays.
pub(super) struct Read {
    pub expected: Option<u32>,
    pub entries: Vec<(SourceRecording, Option<Track>)>,
    /// Why the read stopped before the end of the list, when it did.
    pub short: Option<Shortfall>,
}

/// The account's ways of reading a list: its catalogue, the public SoundCloud catalogue and the
/// other services' sources.
#[derive(Clone)]
pub(super) struct Reach {
    pub client: Arc<dyn MusicApi>,
    /// The catalogue's one-request cards for its own links.
    pub cards: Option<Arc<dyn ListCards>>,
    pub guest: Option<Arc<dyn GuestCatalog>>,
    pub sources: Arc<[Arc<dyn Source>]>,
}

/// Reads pasted text into what it names, asking each source first, then the services whose
/// lists come in as files, then the services Musicat plays itself.
pub(super) fn recognise(
    text: &str,
    sources: &[Arc<dyn Source>],
    file_only: &[FileOnly],
) -> Result<Named, Problem> {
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
    // a short link of such a service is answered without following it: it leads to a list
    // that is not read either way
    if let Some(service) = file_only
        .iter()
        .find(|service| (service.recognise)(&url).is_some())
    {
        return Err(Problem::Elsewhere(service.kind));
    }
    match import_links::read(&url) {
        Some(Pasted::Native(named)) => Ok(Named::Ref {
            source: None,
            named,
        }),
        Some(Pasted::SoundCloud(address)) => Ok(Named::SoundCloud(address)),
        Some(Pasted::Mix) => Err(Problem::Mix),
        // a page of a service with a reader that names no list, such as an artist's
        Some(Pasted::Elsewhere(kind)) if sources.iter().any(|source| source.kind() == kind) => {
            Err(Problem::Unrecognised)
        }
        Some(Pasted::Elsewhere(kind)) => Err(Problem::Elsewhere(kind)),
        None => Err(Problem::Unrecognised),
    }
}

/// Whether `text` names a list worth one request now. Only a whole link passes: a link whose id
/// is still being typed waits, so typing a link never asks the network for every partial id.
/// Spotify, Deezer and Apple Music links pass the same way: their readers name a list only for
/// an id of their own shape (a Spotify id of 22 characters, an Apple Music playlist id past
/// `pl.` and its first twelve), a short link passes only once it carries a code, and a number
/// that could still grow, a Deezer or Apple Music one, waits for typing to pause like any other.
pub(super) fn gate(text: &str, sources: &[Arc<dyn Source>], file_only: &[FileOnly]) -> Gate {
    match recognise(text, sources, file_only) {
        Ok(named) if worth_reading(&named) => Gate::Read(named),
        Ok(_) => Gate::Partial,
        Err(problem) => Gate::Problem(problem),
    }
}

/// Whether what `named` points at is whole enough to ask about. A list another service's reader
/// named is, since a reader names only ids of its service's shape; a short link is once its
/// code is there, and it is followed only then.
fn worth_reading(named: &Named) -> bool {
    match named {
        Named::Ref {
            source: Some(_), ..
        } => true,
        Named::Follow { link, .. } => import_links::short_complete(link),
        Named::Ref {
            source: None,
            named,
        } => import_links::complete(named),
        Named::SoundCloud(address) => import_links::soundcloud_complete(address),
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
            Ok((named, outside(card)))
        }
        Named::Follow { source, link } => {
            // a host that could not be reached says nothing about where the link leads; a link
            // that redirects off https or in circles, or lands on a page naming no list of the
            // source, leads nowhere
            let followed = link::follow_to(&link).await.map_err(|why| match why {
                link::Unfollowed::Unreachable => Problem::Offline,
                link::Unfollowed::Dead => Problem::LinkDead,
            })?;
            // a page refused for now or cut off on the way may name the list further on, so the
            // link is tried again later rather than called dead
            let missing = match followed.whole {
                true => Problem::LinkDead,
                false => Problem::Offline,
            };
            let named = std::iter::once(followed.address.as_str())
                .chain(link::addresses(&followed.page))
                .filter_map(link::address)
                .find_map(|url| match source.recognise(&url) {
                    Some(Recognised::Ref(named)) => Some(named),
                    _ => None,
                })
                .ok_or(missing)?;
            let card = source.preview(&named).await.map_err(problem)?;
            Ok((named, outside(card)))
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

/// Every recording of `named`, in order, and what the source said its length is. A reader sends
/// nothing more once `stop` is set; a list of the app's own providers is read through their
/// clients, whose own retries are bounded, and is not cut short by it.
pub(super) async fn retrieve(
    named: &SourceRef,
    reach: &Reach,
    stop: &AtomicBool,
) -> Result<Read, RetrieveError> {
    let kind = named.kind;
    if let Some(source) = reach.sources.iter().find(|source| source.kind() == kind) {
        let retrieved = source.retrieve(named, stop).await?;
        let short = match retrieved.completeness {
            Completeness::Partial { why, .. } => Some(why),
            Completeness::Whole | Completeness::Unknown => None,
        };
        return Ok(Read {
            expected: retrieved.expected,
            short,
            entries: retrieved
                .entries
                .into_iter()
                .map(|mut recording| {
                    recording.artwork = web(recording.artwork);
                    (recording, None)
                })
                .collect(),
        });
    }
    let (expected, tracks, short) = match (kind, named.list) {
        (SourceKind::SoundCloud, list) => {
            let guest = reach.guest.as_ref().ok_or(RetrieveError::Changed)?;
            match list {
                ListKind::Track => {
                    let track = guest.track(&named.id).await.map_err(retrieve_error)?;
                    (Some(1), vec![track], None)
                }
                ListKind::Album => {
                    let (expected, tracks) = soundcloud_album(guest.as_ref(), &named.id).await?;
                    (expected, tracks, None)
                }
                ListKind::Playlist | ListKind::Likes => {
                    let list = guest
                        .whole_playlist(&named.id)
                        .await
                        .map_err(retrieve_error)?;
                    (stated(list.playlist.track_count), list.tracks, None)
                }
            }
        }
        (_, ListKind::Track) => {
            let track = reach
                .client
                .track(&named.id)
                .await
                .map_err(retrieve_error)?;
            (Some(1), vec![track], None)
        }
        (_, ListKind::Album) => {
            let album = reach
                .client
                .album(&named.id)
                .await
                .map_err(retrieve_error)?;
            (stated(album.album.track_count), album.tracks, None)
        }
        (_, ListKind::Playlist | ListKind::Likes) => {
            whole_list(&reach.client, &named.id, stop).await?
        }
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
    Ok(Read {
        expected,
        entries,
        short,
    })
}

/// A SoundCloud album read whole for an import, as a set is: every row in its place, one the
/// service will not play kept unplayable for review, and the count the service states. The
/// album's own page leaves such rows out and counts only those it keeps, which would read an
/// album with a song it cannot play as whole without that song. A row that names no album of
/// its own is named after the album, as the album's page names it.
async fn soundcloud_album(
    guest: &dyn GuestCatalog,
    id: &str,
) -> Result<(Option<u32>, Vec<Track>), RetrieveError> {
    let list = guest.whole_playlist(id).await.map_err(retrieve_error)?;
    let name = list.playlist.name;
    let mut tracks = list.tracks;
    for track in tracks.iter_mut().filter(|track| track.album.is_empty()) {
        track.album = name.as_str().into();
    }
    Ok((stated(list.playlist.track_count), tracks))
}

/// A YouTube list read page by page until its continuation runs out. A page that keeps failing
/// while the connection is down or the service is pacing fails the read, so the import waits
/// and reads again; any other page that keeps failing ends the read with what came before it,
/// and says why, so the import is reported partial whatever the list's stated count. No page is
/// asked for once `stop` is set, which ends the read as `Offline`, read by the job as stopped.
async fn whole_list(
    client: &Arc<dyn MusicApi>,
    id: &str,
    stop: &AtomicBool,
) -> Result<(Option<u32>, Vec<Track>, Option<Shortfall>), RetrieveError> {
    let detail = client.playlist(id).await.map_err(retrieve_error)?;
    let expected = stated(detail.playlist.track_count);
    let mut tracks = detail.tracks;
    let mut next = detail.continuation;
    let mut pages = 0;
    let mut short = None;
    while let Some(token) = next.take() {
        pages += 1;
        if pages > PAGES {
            log::warn!("imports: a list kept going past {PAGES} pages");
            short = Some(Shortfall::SourceLimit);
            break;
        }
        let mut tries = 0;
        let page = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(RetrieveError::Offline);
            }
            tries += 1;
            match client.playlist_continuation(&token).await {
                Ok(page) => break Ok(page),
                Err(error) if tries < PAGE_TRIES => {
                    log::info!("imports: a page failed, again: {error:#}");
                    tokio::time::sleep(PAGE_RETRY * 2u32.pow(tries - 1)).await;
                }
                Err(error) => {
                    log::warn!("imports: a page kept failing: {error:#}");
                    break Err(page_stop(retrieve_error(error))?);
                }
            }
        };
        let (rows, more) = match page {
            Ok(page) => page,
            Err(why) => {
                short = Some(why);
                break;
            }
        };
        if rows.is_empty() && more.as_deref() == Some(token.as_str()) {
            log::warn!("imports: a list's next page kept pointing at itself");
            short = Some(Shortfall::Changed);
            break;
        }
        tracks.extend(rows);
        next = more;
    }
    Ok((expected, tracks, short))
}

/// The card of a YouTube Music or YouTube list or song, from one request for its header.
async fn native_preview(named: &SourceRef, reach: &Reach) -> Result<Preview, Problem> {
    let cards = reach.cards.as_ref().ok_or(Problem::Changed)?;
    let card = match named.list {
        ListKind::Track => cards.song_card(&named.id).await,
        ListKind::Album => cards.album_card(&named.id).await,
        ListKind::Playlist | ListKind::Likes => cards.playlist_card(&named.id).await,
    }
    .map_err(read_problem)?;
    if card.empty {
        return Err(Problem::Empty);
    }
    Ok(Preview {
        kind: named.kind,
        list: named.list,
        name: card.name,
        owner: card.owner,
        artwork: card.artwork,
        expected: card.expected,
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

/// What a source's refusal means for the dialog, each kind with its own plain words.
fn problem(error: RetrieveError) -> Problem {
    match error {
        RetrieveError::Private | RetrieveError::NotFound => Problem::Unavailable,
        RetrieveError::LinkDead => Problem::LinkDead,
        RetrieveError::Changed => Problem::Changed,
        RetrieveError::RateLimited { .. } => Problem::Busy,
        RetrieveError::Offline => Problem::Offline,
    }
}

/// What a page that kept failing means for the read of a long list: a lost connection or a
/// pacing service fails the read so it is tried again whole, and anything else stops it short.
fn page_stop(error: RetrieveError) -> Result<Shortfall, RetrieveError> {
    match error {
        RetrieveError::Offline | RetrieveError::RateLimited { .. } => Err(error),
        _ => Ok(Shortfall::PageFailed),
    }
}

/// Sorts a provider's error into what it means for an import. Only a list the service says is
/// gone or private is unavailable; any error it does not recognise may pass or comes from a
/// changed page, so the import tries again rather than calling a working link dead.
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
        RetrieveError::Changed
    }
}

/// A card read from a service the app does not play, with only artwork on the web kept.
fn outside(card: Preview) -> Preview {
    Preview {
        artwork: web(card.artwork),
        ..card
    }
}

/// Artwork named by a service the app does not play or by a chosen file, kept only when it is
/// an https address on a host those services serve covers from, since the cover drawer reads a
/// `file://` address from the disk and any other host would be asked for it.
pub(super) fn web(artwork: Option<String>) -> Option<String> {
    artwork.filter(|url| {
        link::address(url).is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some_and(|host| {
                    ARTWORK_HOSTS.iter().any(|allowed| {
                        host == *allowed
                            || host
                                .strip_suffix(allowed)
                                .is_some_and(|sub| sub.ends_with('.'))
                    })
                })
        })
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use music::import::Retrieved;
    use reqwest::Url;

    use super::*;

    #[test]
    fn only_artwork_on_the_web_is_kept_from_an_outside_service() {
        let kept = |url: &str| web(Some(url.to_owned())).is_some();
        assert!(kept("https://i.scdn.co/image/ab67"));
        assert!(kept("https://image-cdn-ak.spotifycdn.com/image/ab67"));
        assert!(kept(
            "https://is1-ssl.mzstatic.com/image/thumb/a/1000x1000bb.jpg"
        ));
        assert!(kept(
            "https://cdn-images.dzcdn.net/images/cover/a/1000x1000.jpg"
        ));
        assert!(kept("HTTPS://I.SCDN.CO/image/ab67"));
        // a file exported from YouTube, YouTube Music or SoundCloud keeps their covers
        assert!(kept("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"));
        assert!(kept(
            "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj"
        ));
        assert!(kept("https://yt3.ggpht.com/abc=s176"));
        assert!(kept("https://i1.sndcdn.com/artworks-000-t500x500.jpg"));
        assert!(!kept("https://sndcdn.com.example.net/a.jpg"));
        // a host no service serves covers from, a lookalike of one, or plain http
        assert!(!kept("https://example.com/a.jpg"));
        assert!(!kept("https://scdn.co.example.com/a.jpg"));
        assert!(!kept("https://notscdn.co/a.jpg"));
        assert!(!kept("http://i.scdn.co/image/ab67"));
        assert!(!kept("file:///etc/passwd"));
        assert!(!kept("/home/someone/cover.png"));
        assert!(!kept("C:\\cover.png"));
    }

    #[test]
    fn an_unknown_read_error_is_tried_again_rather_than_called_unavailable() {
        let unknown = retrieve_error(anyhow::anyhow!("server answered 502"));
        assert_eq!(unknown, RetrieveError::Changed);
        assert_eq!(problem(unknown), Problem::Changed);
        assert_eq!(
            retrieve_error(anyhow::anyhow!("this playlist is private")),
            RetrieveError::Private
        );
        assert_eq!(
            retrieve_error(anyhow::Error::new(Gone)),
            RetrieveError::NotFound
        );
        assert_eq!(problem(RetrieveError::NotFound), Problem::Unavailable);
    }

    fn gated(text: &str) -> &'static str {
        match gate(text, &[], &[]) {
            Gate::Read(_) => "read",
            Gate::Partial => "partial",
            Gate::Problem(_) => "problem",
        }
    }

    #[test]
    fn only_a_whole_link_is_worth_a_request() {
        let link = "https://music.youtube.com/playlist?list=PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG";
        assert_eq!(gated(link), "read");
        // every shorter link typed on the way there waits, apart from the old 16-letter id
        let asked = (1..link.len())
            .filter(|end| gated(&link[..*end]) == "read")
            .count();
        assert_eq!(asked, 1);
        assert_eq!(gated("https://youtu.be/dQw4w9WgXcQ"), "read");
        assert_eq!(gated("https://youtu.be/dQw4w9W"), "partial");
        assert_eq!(gated("https://soundcloud.com/daftpunk"), "partial");
        assert_eq!(
            gated("https://soundcloud.com/daftpunk/sets/discovery"),
            "read"
        );
        assert_eq!(gated("hello world"), "problem");
        assert_eq!(
            gated("https://music.youtube.com/watch?v=abc&list=RDAMVMabc"),
            "problem"
        );
    }

    #[test]
    fn a_page_that_keeps_failing_offline_waits_and_any_other_stops_the_read_short() {
        assert_eq!(
            page_stop(RetrieveError::Offline),
            Err(RetrieveError::Offline)
        );
        assert!(page_stop(RetrieveError::RateLimited { retry_after: None }).is_err());
        assert_eq!(page_stop(RetrieveError::Changed), Ok(Shortfall::PageFailed));
    }

    /// A reader of `kind` that names nothing, as a reader does for a page of its service that
    /// is not a list.
    struct Silent(SourceKind);

    #[async_trait]
    impl Source for Silent {
        fn kind(&self) -> SourceKind {
            self.0
        }

        fn recognise(&self, _url: &Url) -> Option<Recognised> {
            None
        }

        async fn preview(&self, _source: &SourceRef) -> Result<Preview, RetrieveError> {
            Err(RetrieveError::NotFound)
        }

        async fn retrieve(
            &self,
            _source: &SourceRef,
            _stop: &AtomicBool,
        ) -> Result<Retrieved, RetrieveError> {
            Err(RetrieveError::NotFound)
        }
    }

    /// A reader whose short links are `spotify.link` addresses, followed before they are read.
    struct Shortened;

    #[async_trait]
    impl Source for Shortened {
        fn kind(&self) -> SourceKind {
            SourceKind::Spotify
        }

        fn recognise(&self, url: &Url) -> Option<Recognised> {
            (url.host_str() == Some("spotify.link")).then_some(Recognised::Follow)
        }

        async fn preview(&self, _source: &SourceRef) -> Result<Preview, RetrieveError> {
            Err(RetrieveError::NotFound)
        }

        async fn retrieve(
            &self,
            _source: &SourceRef,
            _stop: &AtomicBool,
        ) -> Result<Retrieved, RetrieveError> {
            Err(RetrieveError::NotFound)
        }
    }

    #[test]
    fn a_readers_short_link_is_followed_only_once_its_code_is_whole() {
        let sources: [Arc<dyn Source>; 1] = [Arc::new(Shortened)];
        let file_only = [FileOnly {
            kind: SourceKind::Tidal,
            recognise: tidal,
        }];
        let gated = |text: &str| match gate(text, &sources, &file_only) {
            Gate::Read(_) => "read",
            Gate::Partial => "partial",
            Gate::Problem(_) => "problem",
        };
        assert_eq!(gated("https://spotify.link/AbCdEfGh12"), "read");
        assert_eq!(gated("https://spotify.link/AbC"), "partial");
        assert_eq!(gated("https://spotify.link/"), "partial");
        // a service read only from files is answered without a request
        assert_eq!(gated("https://tidal.link/AbCdEfGh12"), "problem");
    }

    fn tidal(url: &Url) -> Option<Recognised> {
        (url.host_str() == Some("tidal.link")).then_some(Recognised::Follow)
    }

    fn problem_of(text: &str, sources: &[Arc<dyn Source>]) -> Option<Problem> {
        let file_only = [FileOnly {
            kind: SourceKind::Tidal,
            recognise: tidal,
        }];
        recognise(text, sources, &file_only).err()
    }

    #[test]
    fn a_service_read_only_from_files_says_so_and_a_page_of_a_read_service_is_unrecognised() {
        assert_eq!(
            problem_of("https://tidal.link/abc", &[]),
            Some(Problem::Elsewhere(SourceKind::Tidal))
        );
        let artist = "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF";
        assert_eq!(
            problem_of(artist, &[]),
            Some(Problem::Elsewhere(SourceKind::Spotify))
        );
        let spotify: Arc<dyn Source> = Arc::new(Silent(SourceKind::Spotify));
        assert_eq!(problem_of(artist, &[spotify]), Some(Problem::Unrecognised));
    }

    /// A public catalogue whose album page leaves out the row it cannot play, as SoundCloud's
    /// does, while its whole read keeps it.
    struct Album;

    #[async_trait]
    impl GuestCatalog for Album {
        fn service(&self) -> &'static str {
            "soundcloud"
        }
        fn playback(&self) -> Arc<dyn music::PlaybackFactory> {
            unimplemented!()
        }
        fn share_url(&self, _kind: music::MediaKind, _id: &str) -> Option<String> {
            None
        }
        async fn search(&self, _query: &str) -> music::Found {
            unimplemented!()
        }
        async fn search_tracks(&self, _query: &str) -> anyhow::Result<Vec<Track>> {
            unimplemented!()
        }
        async fn track(&self, _id: &str) -> anyhow::Result<Track> {
            unimplemented!()
        }
        async fn artist(&self, _id: &str) -> anyhow::Result<music::Artist> {
            unimplemented!()
        }
        async fn artist_tracks(&self, _id: &str) -> anyhow::Result<Vec<Track>> {
            unimplemented!()
        }
        async fn album(&self, _id: &str) -> anyhow::Result<music::AlbumDetail> {
            let tracks = vec![song("A", true), song("C", true)];
            Ok(music::AlbumDetail {
                album: music::Album {
                    track_count: 2,
                    ..music::Album::default()
                },
                tracks,
                release_at: None,
            })
        }
        async fn playlist(&self, _id: &str) -> anyhow::Result<music::PlaylistDetail> {
            unimplemented!()
        }
        async fn related(&self, _id: &str) -> anyhow::Result<Vec<Track>> {
            unimplemented!()
        }
        async fn whole_playlist(&self, _id: &str) -> anyhow::Result<music::PlaylistDetail> {
            Ok(music::PlaylistDetail {
                playlist: music::Playlist {
                    name: "Debut".to_owned(),
                    track_count: 3,
                    ..music::Playlist::default()
                },
                tracks: vec![song("A", true), song("B", false), song("C", true)],
                continuation: None,
            })
        }
    }

    fn song(name: &str, playable: bool) -> Track {
        Track {
            name: name.into(),
            playable,
            ..Track::default()
        }
    }

    #[test]
    fn a_soundcloud_album_keeps_the_song_it_cannot_play_for_review() {
        let (expected, tracks) =
            futures::executor::block_on(soundcloud_album(&Album, "123")).unwrap();
        assert_eq!(expected, Some(3));
        let names: Vec<&str> = tracks.iter().map(|track| track.name.as_ref()).collect();
        assert_eq!(names, ["A", "B", "C"]);
        assert!(!tracks[1].playable);
        assert!(tracks.iter().all(|track| track.album.as_ref() == "Debut"));
    }

    #[test]
    fn every_refusal_has_its_own_words() {
        let cases = [
            (RetrieveError::Private, Problem::Unavailable),
            (RetrieveError::NotFound, Problem::Unavailable),
            (RetrieveError::LinkDead, Problem::LinkDead),
            (RetrieveError::Changed, Problem::Changed),
            (
                RetrieveError::RateLimited {
                    retry_after: Some(Duration::from_secs(30)),
                },
                Problem::Busy,
            ),
            (RetrieveError::Offline, Problem::Offline),
        ];
        for (error, expected) in cases {
            assert_eq!(problem(error), expected, "{error}");
        }
    }
}
