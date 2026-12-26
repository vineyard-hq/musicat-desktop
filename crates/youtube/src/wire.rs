use std::time::Duration;

use music::features::Attributed;
use music::{
    Album, AlbumDetail, Artist, ArtistProfile, ArtistRef, ContentKind, ItemId, Playlist,
    PlaylistDetail, ReleaseType, Track, TrackId, UserProfile,
};
use serde_json::Value;
use ytmusic::nav::Nav as _;

/// The longer edge of a large cover, wide enough for the fullscreen player on a 2x display.
const COVER_LARGE: u32 = 1200;
/// The path to `musicVideoType` inside a raw YouTube Music `watchEndpoint`.
const MUSIC_VIDEO_TYPE: &[&str] = &[
    "watchEndpointMusicSupportedConfigs",
    "watchEndpointMusicConfig",
    "musicVideoType",
];

/// A song as YouTube Music lists it, without raw `watchEndpoint` evidence for its content kind,
/// so it stays [`ContentKind::Unknown`] unless the row is one of the listener's uploads.
/// Only an album listing knows the song's place, so the track and disc numbers stay unknown here
/// and [`album_detail`] sets them.
pub fn track(source: ytmusic::Track) -> Track {
    let content_kind = match uploaded(&source) {
        true => ContentKind::Upload,
        false => ContentKind::Unknown,
    };
    track_with_kind(source, content_kind)
}

/// Converts a `ytmusic::Track` while preserving an explicit [`ContentKind`] read from raw
/// YouTube Music metadata before `ytmusic` discards `musicVideoType` distinctions.
pub(crate) fn track_with_kind(mut source: ytmusic::Track, content_kind: ContentKind) -> Track {
    album_out_of_artists(&mut source);
    let artists = source
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let artist_refs = source
        .artists
        .into_iter()
        .map(|artist| ArtistRef {
            name: artist.name,
            id: artist.id.map(ItemId::provider),
            channel: artist.channel,
        })
        .collect();
    Track {
        id: source.video_id.map(TrackId::Provider),
        name: source.title,
        playable: source.available,
        artists: artists.into(),
        artist_refs,
        album: source
            .album
            .as_ref()
            .map(|album| album.name.as_str())
            .unwrap_or_default()
            .into(),
        // YouTube Music names a song's own artists only
        album_artist: Default::default(),
        album_id: source
            .album
            .and_then(|album| album.id)
            .map(ItemId::provider),
        cover: cover(&source.thumbnails).map(Into::into),
        duration: source.duration.unwrap_or(Duration::ZERO),
        added_at: None,
        popularity: 0,
        explicit: source.explicit,
        content_kind,
        ..Track::default()
    }
}

/// Maps a raw YouTube Music `musicVideoType` string to [`ContentKind`]. Missing or unfamiliar
/// values become [`ContentKind::Unknown`] rather than guessing.
pub(crate) fn content_kind(music_video_type: Option<&str>) -> ContentKind {
    match music_video_type {
        Some("MUSIC_VIDEO_TYPE_ATV") => ContentKind::Song,
        Some(
            "MUSIC_VIDEO_TYPE_OMV"
            | "MUSIC_VIDEO_TYPE_UGC"
            | "MUSIC_VIDEO_TYPE_VIDEO"
            | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"
            | "MUSIC_VIDEO_TYPE_LIVE",
        ) => ContentKind::Video,
        Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK") => ContentKind::Upload,
        Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => ContentKind::Podcast,
        _ => ContentKind::Unknown,
    }
}

/// Reads `musicVideoType` from a raw `watchEndpoint`, ignoring endpoints that name a different
/// `videoId` than `expected_video_id`.
pub(crate) fn watch_endpoint_type<'a>(
    endpoint: &'a Value,
    expected_video_id: Option<&str>,
) -> Option<&'a str> {
    if let Some(expected) = expected_video_id
        && let Some(video_id) = endpoint.str_at(&["videoId"])
        && video_id != expected
    {
        return None;
    }
    endpoint.str_at(MUSIC_VIDEO_TYPE)
}

/// Reads the explicit `watchEndpoint` `musicVideoType` from a raw
/// `musicResponsiveListItemRenderer` item before `ytmusic::parse::list_item_track` discards it.
pub(crate) fn list_item_content_kind(item: &Value, video_id: Option<&str>) -> ContentKind {
    let renderer = item
        .at(&["musicResponsiveListItemRenderer"])
        .unwrap_or(item);
    let first_column_endpoint = renderer
        .items(&["flexColumns"])
        .iter()
        .find_map(|column| column.at(&["musicResponsiveListItemFlexColumnRenderer"]))
        .and_then(|column| {
            column.at(&["text", "runs", "0", "navigationEndpoint", "watchEndpoint"])
        });
    let overlay_endpoint = renderer.at(&[
        "overlay",
        "musicItemThumbnailOverlayRenderer",
        "content",
        "musicPlayButtonRenderer",
        "playNavigationEndpoint",
        "watchEndpoint",
    ]);
    let nav_endpoint = renderer.at(&["navigationEndpoint", "watchEndpoint"]);

    let video_type = first_column_endpoint
        .and_then(|endpoint| watch_endpoint_type(endpoint, video_id))
        .or_else(|| overlay_endpoint.and_then(|endpoint| watch_endpoint_type(endpoint, video_id)))
        .or_else(|| nav_endpoint.and_then(|endpoint| watch_endpoint_type(endpoint, video_id)));
    content_kind(video_type)
}

/// Reads the explicit `watchEndpoint` `musicVideoType` from a raw radio panel item before
/// `ytmusic::parse::panel_track` discards it.
pub(crate) fn panel_item_content_kind(item: &Value, video_id: Option<&str>) -> ContentKind {
    let renderer = item
        .at(&["playlistPanelVideoRenderer"])
        .or_else(|| {
            item.at(&[
                "playlistPanelVideoWrapperRenderer",
                "primaryRenderer",
                "playlistPanelVideoRenderer",
            ])
        })
        .unwrap_or(item);
    let video_type = renderer
        .at(&["navigationEndpoint", "watchEndpoint"])
        .and_then(|endpoint| watch_endpoint_type(endpoint, video_id));
    content_kind(video_type)
}

/// Whether a parsed row plays one of the listener's uploads. YouTube credits an upload to pages
/// under a privately owned browse id and `ytmusic` files the upload itself as a video. On a list
/// row `ytmusic` keeps such an id on the album, and on an artist only through its plain artist
/// fallback, so either column is enough. A row `ytmusic` already swapped for a catalogue song
/// plays that song instead, so it no longer counts.
pub(crate) fn uploaded(source: &ytmusic::Track) -> bool {
    source.is_video()
        && source
            .artists
            .iter()
            .filter_map(|artist| artist.id.as_deref())
            .chain(source.album.as_ref().and_then(|album| album.id.as_deref()))
            .any(crate::links::is_uploaded)
}

/// Moves an album that a search row listed among a song's artists back to the album, since its
/// browse id says what it is. An album the song already names stays.
fn album_out_of_artists(source: &mut ytmusic::Track) {
    let (albums, artists): (Vec<_>, Vec<_>) = std::mem::take(&mut source.artists)
        .into_iter()
        .partition(|credit| credit.id.as_deref().is_some_and(crate::links::is_album));
    source.artists = artists;
    if source.album.is_none() {
        source.album = albums.into_iter().next().map(|credit| ytmusic::AlbumRef {
            name: credit.name,
            id: credit.id,
        });
    }
}

pub fn album(source: ytmusic::Album) -> Album {
    let artists = source
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Album {
        id: ItemId::provider(source.browse_id),
        name: source.title,
        artists,
        artist_refs: source
            .artists
            .into_iter()
            .map(|artist| ArtistRef {
                name: artist.name,
                id: artist.id.map(ItemId::provider),
                channel: artist.channel,
            })
            .collect(),
        cover: cover(&source.thumbnails),
        cover_large: cover_large(&source.thumbnails),
        release_type: release_type(source.kind),
        year: source.year.unwrap_or(0),
        track_count: source.track_count.unwrap_or(0),
        release_date: music::ReleaseDate::from_parts(source.year.unwrap_or_default(), 0, 0),
        label: String::new(),
        copyrights: Vec::new(),
        added_at: None,
    }
}

pub fn album_detail(source: ytmusic::AlbumDetail) -> AlbumDetail {
    let album = album(source.album);
    let release_date = music::ReleaseDate::from_parts(album.year, 0, 0);
    let tracks = source
        .tracks
        .into_iter()
        .enumerate()
        .map(|(index, item)| Track {
            release_date,
            track_number: index as u32 + 1,
            disc_number: 1,
            ..track(item)
        })
        .collect();
    AlbumDetail {
        album,
        tracks,
        release_at: None,
    }
}

pub fn playlist(source: ytmusic::Playlist, owned: bool, public: bool) -> Playlist {
    Playlist {
        revision: None,
        id: ItemId::provider(source.id),
        name: source.title,
        description: None,
        owner: source.author.unwrap_or_default(),
        owner_id: String::new(),
        owned: owned || source.owned,
        collaborative: false,
        blend: false,
        public: source.public.unwrap_or(public),
        cover: cover(&source.thumbnails),
        cover_origin: music::CoverOrigin::Unknown,
        track_count: source.track_count.unwrap_or(0),
        modified_at: None,
        read_only: false,
        left_out: 0,
        incomplete: false,
    }
}

pub fn playlist_detail(source: ytmusic::PlaylistDetail) -> PlaylistDetail {
    let owned = source.playlist.owned;
    let public = source.public;
    let tracks = source.tracks.into_iter().map(track).collect();
    PlaylistDetail {
        playlist: playlist(source.playlist, owned, public),
        tracks,
        continuation: source.continuation,
    }
}

pub fn playlist_page(source: ytmusic::PlaylistPage) -> (Vec<Track>, Option<String>) {
    let tracks = source.tracks.into_iter().map(track).collect();
    (tracks, source.continuation)
}

pub fn artist(source: ytmusic::Artist) -> Artist {
    let top_tracks = source.top_tracks.into_iter().map(track).collect();
    let albums = source
        .albums
        .into_iter()
        .chain(source.singles)
        .map(album)
        .collect();
    let (biography, biography_credit) = match source.description {
        Some(description) => wikipedia_credit(description),
        None => (None, None),
    };
    Artist {
        name: source.name,
        upcoming_release: None,
        cover_large: cover_large(&source.thumbnails),
        // YouTube's header picture is also the artist's portrait, so the page washes the portrait
        // out behind the hero instead of showing the same picture twice.
        banner: None,
        biography,
        biography_credit,
        monthly_listeners: None,
        followers: None,
        top_tracks,
        albums: music::newest_first(albums),
    }
}

pub fn artist_profile(source: &ytmusic::Artist) -> ArtistProfile {
    ArtistProfile {
        name: source.name.clone(),
        cover_large: cover_large(&source.thumbnails),
        biography: source.description.clone(),
    }
}

pub fn profile(source: ytmusic::Profile) -> UserProfile {
    UserProfile {
        avatar: source
            .thumbnails
            .last()
            .map(|thumbnail| thumbnail.url.clone()),
        id: source.email.unwrap_or_else(|| source.name.clone()),
        display_name: source.name,
    }
}

fn release_type(kind: ytmusic::AlbumKind) -> ReleaseType {
    match kind {
        ytmusic::AlbumKind::Album => ReleaseType::Album,
        ytmusic::AlbumKind::Single => ReleaseType::Single,
        ytmusic::AlbumKind::Ep => ReleaseType::Ep,
        ytmusic::AlbumKind::Compilation => ReleaseType::Compilation,
    }
}

pub fn cover(thumbnails: &[ytmusic::Thumbnail]) -> Option<String> {
    thumbnails.last().map(|thumb| thumb.url.clone())
}

/// The largest thumbnail, asked of Google's image server at `COVER_LARGE` on its longer edge
/// when the api offers less. YouTube Music hands out 544 pixels at most, though the server
/// scales the same picture to any size.
pub fn cover_large(thumbnails: &[ytmusic::Thumbnail]) -> Option<String> {
    thumbnails
        .last()
        .map(|thumb| resized(&thumb.url, COVER_LARGE))
}

/// Shrinks matching width and height options or a longest-side option on a Google cover URL.
/// Without `-c` the server fits the picture inside that square rather than cropping it, so the
/// side leaves room for a wide one. Returns `None` if no smaller size covers `edge`.
pub fn thumbnail_at(url: &str, edge: u32) -> Option<String> {
    let (base, options) = url.rsplit_once('=')?;
    let host = base.strip_prefix("https://")?.split('/').next()?;
    if !(host.ends_with(".googleusercontent.com") || host.ends_with(".ggpht.com"))
        || base.contains('?')
        || options.contains(['/', '?', '&'])
    {
        return None;
    }
    let size = |prefix: char| {
        options
            .split('-')
            .find_map(|option| option.strip_prefix(prefix)?.parse::<u32>().ok())
    };
    let current = match (size('w'), size('h'), size('s')) {
        (Some(width), Some(height), None) if width == height => width,
        (None, None, Some(longer)) => longer,
        _ => return None,
    };
    let side = match options.split('-').any(|option| option == "c") {
        true => music::cover::thumbnail_side(edge, current)?,
        false => music::cover::fitted_thumbnail_side(edge, current)?,
    };
    let options = options
        .split('-')
        .map(|option| {
            let sized = ['w', 'h', 's'].into_iter().find(|prefix| {
                option
                    .strip_prefix(*prefix)
                    .is_some_and(|value| value.parse::<u32>().is_ok())
            });
            match sized {
                Some(prefix) => format!("{prefix}{side}"),
                None => option.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("-");
    Some(format!("{base}={options}"))
}

/// Rewrites the `=w<width>-h<height>` options of a googleusercontent url so its longer edge is
/// at least `edge`, keeping the aspect and every other option. Any other url, or one already
/// that large, comes back unchanged.
fn resized(url: &str, edge: u32) -> String {
    let Some((base, options)) = url.rsplit_once('=') else {
        return url.to_owned();
    };
    if !base.contains(".googleusercontent.com/") {
        return url.to_owned();
    }
    let size = |prefix: char| {
        options
            .split('-')
            .find_map(|option| option.strip_prefix(prefix)?.parse::<u32>().ok())
    };
    let (Some(width), Some(height)) = (size('w'), size('h')) else {
        return url.to_owned();
    };
    let longer = width.max(height);
    if longer == 0 || longer >= edge {
        return url.to_owned();
    }
    let scale = |side: u32| u64::from(side) * u64::from(edge) / u64::from(longer);
    let numeric = |option: &str, prefix: char| {
        option
            .strip_prefix(prefix)
            .is_some_and(|value| value.parse::<u32>().is_ok())
    };
    let options = options
        .split('-')
        .map(|option| {
            if numeric(option, 'w') {
                format!("w{}", scale(width))
            } else if numeric(option, 'h') {
                format!("h{}", scale(height))
            } else {
                option.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("-");
    format!("{base}={options}")
}

/// Splits YouTube Music's closing line `From Wikipedia (<article>) under <licence> (<address>)`
/// off an artist description, into a credit with those links. YouTube shortens a long licence
/// address with an ellipsis, so a shortened one is read back from the licence's name. A
/// description without that line comes back whole, with no credit.
fn wikipedia_credit(description: String) -> (Option<String>, Option<Attributed>) {
    const LEAD: &str = "From Wikipedia (";
    let Some((text, credit)) = description.rfind(LEAD).and_then(|at| {
        let tail = description[at + LEAD.len()..].trim_end();
        let (page, rest) = tail.split_once(") under ")?;
        let (license, address) = rest.strip_suffix(')')?.rsplit_once(" (")?;
        let license = license.trim();
        if !page.starts_with("https://") || license.is_empty() {
            return None;
        }
        let shortened = address.ends_with("...") || address.ends_with('\u{2026}');
        let license_url = match address.starts_with("http") && !shortened {
            true => Some(address.to_owned()),
            false => license
                .rsplit_once("CC-BY-SA ")
                .map(|(_, version)| version.trim())
                .filter(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
                .map(|version| format!("https://creativecommons.org/licenses/by-sa/{version}/")),
        };
        let credit = Attributed {
            source: "Wikipedia".to_owned(),
            license: Some(license.to_owned()),
            license_url,
            page: Some(page.to_owned()),
            ..Attributed::default()
        };
        Some((description[..at].trim_end().to_owned(), credit))
    }) else {
        return (Some(description), None);
    };
    ((!text.is_empty()).then_some(text), Some(credit))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square size the server fits a picture into leaves room for a wide one, as a longest
    /// side does, while one it crops to asks for the edge alone.
    #[test]
    fn a_square_size_without_a_crop_leaves_room_for_a_wide_picture() {
        let at = |options: &str| {
            thumbnail_at(
                &format!("https://lh3.googleusercontent.com/cover={options}"),
                64,
            )
        };
        let shrunk =
            |options: &str| Some(format!("https://lh3.googleusercontent.com/cover={options}"));
        assert_eq!(at("w544-h544-l90-rj"), shrunk("w128-h128-l90-rj"));
        assert_eq!(at("w544-h544-c-l90-rj"), shrunk("w64-h64-c-l90-rj"));
        assert_eq!(at("s544"), shrunk("s128"));
        assert_eq!(at("s544-c"), shrunk("s64-c"));
        assert_eq!(at("w544-h306-l90-rj"), None);
    }

    /// A search row that lists the album among the artists keeps the idless artist and gets
    /// the album back, while an album the song already names stays.
    #[test]
    fn an_album_listed_among_the_artists_becomes_the_album() {
        let credit = |name: &str, id: Option<&str>| ytmusic::ArtistRef {
            name: name.to_owned(),
            id: id.map(str::to_owned),
            channel: false,
        };
        let row = ytmusic::Track {
            video_id: Some("b1kbLwvqugk".to_owned()),
            title: "Anti-Hero".to_owned(),
            artists: vec![
                credit("Taylor Swift", None),
                credit("Midnights", Some("MPREb_abc")),
                credit("Bleachers", Some("UCxyz")),
            ],
            ..ytmusic::Track::default()
        };
        let moved = track(row.clone());
        assert_eq!(&*moved.artists, "Taylor Swift, Bleachers");
        assert_eq!(
            moved
                .artist_refs
                .iter()
                .map(|artist| (artist.name.as_str(), artist.id.is_some()))
                .collect::<Vec<_>>(),
            [("Taylor Swift", false), ("Bleachers", true)]
        );
        assert_eq!(&*moved.album, "Midnights");
        assert_eq!(moved.album_id, Some(ItemId::provider("MPREb_abc")));

        let mut named = row;
        named.album = Some(ytmusic::AlbumRef {
            name: "Midnights (3am Edition)".to_owned(),
            id: Some("MPREb_own".to_owned()),
        });
        let named = track(named);
        assert_eq!(&*named.album, "Midnights (3am Edition)");
        assert_eq!(named.album_id, Some(ItemId::provider("MPREb_own")));
    }

    #[test]
    fn music_video_type_maps_documented_kinds_and_marks_others_unknown() {
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_ATV")),
            ContentKind::Song
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_OMV")),
            ContentKind::Video
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_UGC")),
            ContentKind::Video
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_VIDEO")),
            ContentKind::Video
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_LIVE")),
            ContentKind::Video
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK")),
            ContentKind::Upload
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE")),
            ContentKind::Podcast
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_UNSPECIFIED")),
            ContentKind::Unknown
        );
        assert_eq!(
            content_kind(Some("MUSIC_VIDEO_TYPE_FUTURE")),
            ContentKind::Unknown
        );
        assert_eq!(content_kind(Some("")), ContentKind::Unknown);
        assert_eq!(content_kind(None), ContentKind::Unknown);
    }

    #[test]
    fn track_without_raw_evidence_is_unknown_regardless_of_ytmusic_kind_or_album() {
        let song_guess = ytmusic::Track {
            video_id: Some("song123".to_owned()),
            title: "Track (Official Audio)".to_owned(),
            album: Some(ytmusic::AlbumRef {
                name: "Some Album".to_owned(),
                id: Some("MPREb_1".to_owned()),
            }),
            kind: ytmusic::TrackKind::Song,
            ..ytmusic::Track::default()
        };
        let video_guess = ytmusic::Track {
            video_id: Some("vid123".to_owned()),
            title: "Track (Official Music Video)".to_owned(),
            kind: ytmusic::TrackKind::Video,
            ..ytmusic::Track::default()
        };

        assert_eq!(track(song_guess).content_kind, ContentKind::Unknown);
        assert_eq!(track(video_guess).content_kind, ContentKind::Unknown);
    }

    #[test]
    fn privately_owned_credit_marks_only_an_unswapped_video_as_upload() {
        let upload = ytmusic::Track {
            video_id: Some("up1".to_owned()),
            artists: vec![ytmusic::ArtistRef {
                name: "Me".to_owned(),
                id: Some("FEmusic_library_privately_owned_artist_detailb_abc".to_owned()),
                channel: false,
            }],
            kind: ytmusic::TrackKind::Video,
            ..ytmusic::Track::default()
        };
        let album_only = ytmusic::Track {
            artists: Vec::new(),
            album: Some(ytmusic::AlbumRef {
                name: "Demos".to_owned(),
                id: Some("FEmusic_library_privately_owned_release_detailb_def".to_owned()),
            }),
            ..upload.clone()
        };
        let swapped = ytmusic::Track {
            video_id: Some("song1".to_owned()),
            kind: ytmusic::TrackKind::Song,
            ..upload.clone()
        };

        assert_eq!(track(upload).content_kind, ContentKind::Upload);
        assert_eq!(track(album_only).content_kind, ContentKind::Upload);
        assert_eq!(track(swapped).content_kind, ContentKind::Unknown);
    }

    #[test]
    fn list_item_reads_watch_endpoint_and_ignores_mismatched_video_id() {
        let overlay_fallback = serde_json::json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": "vid1" },
                "flexColumns": [
                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [
                        { "text": "Title" }
                    ] } } }
                ],
                "overlay": {
                    "musicItemThumbnailOverlayRenderer": {
                        "content": {
                            "musicPlayButtonRenderer": {
                                "playNavigationEndpoint": {
                                    "watchEndpoint": {
                                        "videoId": "vid1",
                                        "watchEndpointMusicSupportedConfigs": {
                                            "watchEndpointMusicConfig": {
                                                "musicVideoType": "MUSIC_VIDEO_TYPE_OMV"
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        assert_eq!(
            list_item_content_kind(&overlay_fallback, Some("vid1")),
            ContentKind::Video
        );
        assert_eq!(
            list_item_content_kind(&overlay_fallback, Some("other")),
            ContentKind::Unknown
        );
    }

    #[test]
    fn artist_lists_albums_and_singles_together_newest_first() {
        let release = |id: &str, kind: ytmusic::AlbumKind, year: Option<i32>| ytmusic::Album {
            browse_id: id.to_owned(),
            playlist_id: None,
            title: id.to_owned(),
            artists: Vec::new(),
            kind,
            year,
            track_count: None,
            thumbnails: Vec::new(),
        };
        let source = ytmusic::Artist {
            browse_id: "UCartist".to_owned(),
            name: "Artist".to_owned(),
            description: None,
            subscribers: None,
            thumbnails: Vec::new(),
            top_tracks: Vec::new(),
            songs: None,
            albums: vec![
                release("album-2024", ytmusic::AlbumKind::Album, Some(2024)),
                release("album-2020", ytmusic::AlbumKind::Album, Some(2020)),
            ],
            singles: vec![
                release("single-2025", ytmusic::AlbumKind::Single, Some(2025)),
                release("ep-2022", ytmusic::AlbumKind::Ep, Some(2022)),
            ],
        };

        let page = artist(source);
        let ids: Vec<&str> = page.albums.iter().map(|album| album.id.as_str()).collect();
        assert_eq!(ids, ["single-2025", "album-2024", "ep-2022", "album-2020"]);
    }
}
