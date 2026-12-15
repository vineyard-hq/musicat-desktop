//! Which column of an export holds what: the exact headers of known tools first, then common
//! names for each field, then what the cells themselves look like.

use music::import::{Isrc, SourceKind};

use super::Format;
use super::cells::{self, Join, Unit};
use super::records::Record;

/// How many rows are looked at to tell what a column holds.
const SAMPLE: usize = 50;
/// What a Spotify artist URI starts with.
const SPOTIFY_ARTIST: &str = "spotify:artist:";

const TITLE: &[&str] = &[
    "title",
    "track",
    "track name",
    "song",
    "song name",
    "name",
    "track title",
    "song title",
];
const ARTISTS: &[&str] = &[
    "artist",
    "artists",
    "artist name",
    "artist name(s)",
    "artist names",
    "performer",
];
const ALBUM: &[&str] = &["album", "album name", "album title", "release"];
const ALBUM_ARTIST: &[&str] = &["album artist", "album artist name", "album artist name(s)"];
const DURATION: &[&str] = &["duration", "length", "time", "track duration"];
const ISRC: &[&str] = &["isrc", "isrc code"];
const LINKS: &[&str] = &[
    "track uri",
    "spotify uri",
    "uri",
    "url",
    "link",
    "track url",
    "track link",
    "spotify url",
];
const PLAYLIST: &[&str] = &["playlist", "playlist name", "playlist title"];
const EXPLICIT: &[&str] = &["explicit", "explicit lyrics"];
const YEAR: &[&str] = &["year", "release date", "album release date", "release year"];
const ARTWORK: &[&str] = &[
    "artwork",
    "artwork url",
    "cover",
    "cover url",
    "image",
    "album image url",
];

/// What each column of a file holds, by its index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub format: Format,
    pub title: Option<usize>,
    pub artists: Artists,
    pub album: Option<usize>,
    /// Joined the same way as the artists.
    pub album_artist: Option<(usize, Join)>,
    pub duration: Option<(usize, Unit)>,
    pub isrc: Option<usize>,
    pub explicit: Option<usize>,
    pub year: Option<usize>,
    pub artwork: Option<usize>,
    pub playlist: Option<usize>,
    /// Columns naming the recording, tried in order.
    pub ids: Vec<Ids>,
    /// A column of web addresses of the recording.
    pub link: Option<usize>,
    /// Whether the format was told from what the rows below look like rather than from the
    /// header's names, as for a translated Exportify file. Such a guess never wins over a
    /// header above it that reads.
    pub inferred: bool,
}

/// Where a file keeps its artists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Artists {
    Missing,
    /// One cell, joined the format's way.
    Joined(usize, Join),
    /// One artist per column, such as `Artist Name 1`, `Artist Name 2`.
    Numbered(Vec<usize>),
}

/// A column that names the recording in a service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ids {
    /// Links or URIs, which say their service themselves.
    Linked(usize),
    /// Bare ids of one service.
    Bare(usize, SourceKind),
    /// Bare ids whose service another column names, as Soundiiz writes them.
    ByPlatform { id: usize, platform: usize },
}

/// One header cell, normalised for comparison.
struct Header {
    /// Lowercased, with `_` and `-` read as spaces and spaces collapsed.
    name: String,
    /// The name without a unit such as ` (ms)`.
    base: String,
    unit: Unit,
}

impl Layout {
    /// What the columns under `header` hold, judged from their names and, for unknown names,
    /// from the `rows` below.
    pub fn detect(header: &[String], rows: &[Record]) -> Self {
        let headers: Vec<Header> = header.iter().map(|cell| Header::new(cell)).collect();
        let known = exportify(&headers)
            .or_else(|| soundiiz(&headers))
            .or_else(|| apple(&headers))
            .or_else(|| takeout(&headers))
            .or_else(|| tune_my_music(&headers));
        if let Some(layout) = known {
            return layout;
        }
        let mut layout = synonyms(&headers);
        sniff(&mut layout, header.len(), rows);
        if layout.title.is_none()
            && let Some(positional) = positional_exportify(rows)
        {
            return positional;
        }
        layout
    }

    /// Whether the `rows` under the header can be read with this layout: it finds titles, or ids
    /// Musicat plays without a title, as in a YouTube Music Takeout playlist or a column of
    /// YouTube links. A column of Spotify links alone is not enough. A link column is searched
    /// to its end, so a playable link below many unreadable rows still counts.
    pub fn readable(&self, rows: &[Record]) -> bool {
        self.title.is_some()
            || self.ids.iter().any(|ids| match *ids {
                Ids::Bare(_, kind) => {
                    matches!(kind, SourceKind::YouTube | SourceKind::YouTubeMusic)
                }
                Ids::Linked(at) => rows
                    .iter()
                    .filter_map(|row| row.cells.get(at))
                    .any(|cell| cells::linked(cell).is_some_and(|id| id.native().is_some())),
                Ids::ByPlatform { .. } => false,
            })
    }

    fn empty(format: Format) -> Self {
        Self {
            format,
            title: None,
            artists: Artists::Missing,
            album: None,
            album_artist: None,
            duration: None,
            isrc: None,
            explicit: None,
            year: None,
            artwork: None,
            playlist: None,
            ids: Vec::new(),
            link: None,
            inferred: false,
        }
    }
}

impl Header {
    fn new(cell: &str) -> Self {
        let name = cell
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
            .to_lowercase()
            .replace(['_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let units = [
            (" (ms)", Unit::Milliseconds),
            (" (milliseconds)", Unit::Milliseconds),
            (" ms", Unit::Milliseconds),
            (" (s)", Unit::Seconds),
            (" (sec)", Unit::Seconds),
            (" (seconds)", Unit::Seconds),
        ];
        let (base, unit) = units
            .iter()
            .find_map(|(suffix, unit)| Some((name.strip_suffix(suffix)?.to_owned(), *unit)))
            .unwrap_or_else(|| (name.clone(), Unit::Unstated));
        Self { name, base, unit }
    }

    fn is(&self, names: &[&str]) -> bool {
        names.contains(&self.name.as_str()) || names.contains(&self.base.as_str())
    }
}

/// The first column whose header is one of `names`.
fn find(headers: &[Header], names: &[&str]) -> Option<usize> {
    headers.iter().position(|header| header.is(names))
}

/// The first column whose header is exactly `name`.
fn exact(headers: &[Header], name: &str) -> Option<usize> {
    headers.iter().position(|header| header.name == name)
}

/// Exportify: `Track URI` and `Artist Name(s)` beside a length in milliseconds. Its current
/// export names the length `Track Duration (ms)`, a later one `Duration (ms)`, and exports before
/// 2023 named the id `Spotify ID`.
fn exportify(headers: &[Header]) -> Option<Layout> {
    let uri = exact(headers, "track uri");
    let id = exact(headers, "spotify id");
    let artists = exact(headers, "artist name(s)")?;
    let duration =
        exact(headers, "track duration (ms)").or_else(|| exact(headers, "duration (ms)"))?;
    if uri.is_none() && id.is_none() {
        return None;
    }
    let mut layout = Layout::empty(Format::Exportify);
    layout.title = exact(headers, "track name");
    layout.artists = Artists::Joined(artists, Join::Exportify);
    layout.album = exact(headers, "album name");
    layout.album_artist = exact(headers, "album artist name(s)").map(|at| (at, Join::Exportify));
    layout.duration = Some((duration, Unit::Milliseconds));
    layout.isrc = exact(headers, "isrc");
    layout.explicit = exact(headers, "explicit");
    layout.year = exact(headers, "album release date").or_else(|| exact(headers, "release date"));
    layout.artwork = exact(headers, "album image url");
    layout.ids = uri
        .map(Ids::Linked)
        .into_iter()
        .chain(id.map(|id| Ids::Bare(id, SourceKind::Spotify)))
        .collect();
    Some(layout)
}

/// Soundiiz: `title,artist,album,isrc,platform,trackId,duration,addedDate,addedBy,url`.
fn soundiiz(headers: &[Header]) -> Option<Layout> {
    let start = ["title", "artist", "album", "isrc", "platform", "trackid"];
    let names: Vec<&str> = headers.iter().map(|header| header.name.as_str()).collect();
    if !names.starts_with(&start) {
        return None;
    }
    let mut layout = Layout::empty(Format::Soundiiz);
    layout.title = Some(0);
    layout.artists = Artists::Joined(1, Join::CommaSpace);
    layout.album = Some(2);
    layout.isrc = Some(3);
    layout.duration = exact(headers, "duration").map(|at| (at, Unit::Unstated));
    layout.link = exact(headers, "url");
    layout.ids = std::iter::once(Ids::ByPlatform { id: 5, platform: 4 })
        .chain(layout.link.map(Ids::Linked))
        .collect();
    Some(layout)
}

/// Apple Music or iTunes "Export Playlist…" text: `Name`, `Artist`, `Time` in seconds and
/// `Location` among some thirty columns.
fn apple(headers: &[Header]) -> Option<Layout> {
    let title = exact(headers, "name")?;
    let artist = exact(headers, "artist")?;
    let time = exact(headers, "time")?;
    exact(headers, "location")?;
    let mut layout = Layout::empty(Format::AppleText);
    layout.title = Some(title);
    layout.artists = Artists::Joined(artist, Join::Whole);
    layout.album = exact(headers, "album");
    layout.duration = Some((time, Unit::Seconds));
    layout.year = exact(headers, "year");
    Some(layout)
}

/// A YouTube Music Takeout file, whose first column is `Video ID`: library songs with `Song
/// Title`, `Album Title` and `Artist Name 1…n`, or a playlist with ids and dates alone.
fn takeout(headers: &[Header]) -> Option<Layout> {
    if headers.first()?.name != "video id" {
        return None;
    }
    let mut layout = Layout::empty(Format::Takeout);
    layout.title = exact(headers, "song title");
    layout.album = exact(headers, "album title");
    layout.artists = numbered(headers);
    layout.ids = vec![Ids::Bare(0, SourceKind::YouTubeMusic)];
    Some(layout)
}

/// TuneMyMusic: `Track name`, `Artist name`, `Album`, `Playlist name`, `Type`, `ISRC`, with a
/// `<Service> - id` column for each service it read ids from.
fn tune_my_music(headers: &[Header]) -> Option<Layout> {
    let title = exact(headers, "track name")?;
    let artist = exact(headers, "artist name")?;
    let mut layout = Layout::empty(Format::TuneMyMusic);
    layout.title = Some(title);
    layout.artists = Artists::Joined(artist, Join::Whole);
    layout.album = exact(headers, "album");
    layout.isrc = exact(headers, "isrc");
    layout.playlist = exact(headers, "playlist name");
    layout.ids = platform_ids(headers);
    // TuneMyMusic writes none of these, but a spreadsheet with its two column names may
    let generic = synonyms(headers);
    layout.album_artist = generic.album_artist;
    layout.duration = generic.duration;
    layout.explicit = generic.explicit;
    layout.year = generic.year;
    layout.artwork = generic.artwork;
    Some(layout)
}

/// A file of unknown shape, read through the common names of each field.
fn synonyms(headers: &[Header]) -> Layout {
    let mut layout = Layout::empty(Format::Other);
    layout.title = find(headers, TITLE);
    layout.artists = match find(headers, ARTISTS) {
        Some(at) => Artists::Joined(at, Join::Whole),
        None => numbered(headers),
    };
    layout.album = find(headers, ALBUM);
    layout.album_artist = find(headers, ALBUM_ARTIST).map(|at| (at, Join::Whole));
    layout.duration = find(headers, DURATION).map(|at| (at, headers[at].unit));
    layout.isrc = find(headers, ISRC);
    layout.explicit = find(headers, EXPLICIT);
    layout.year = find(headers, YEAR);
    layout.artwork = find(headers, ARTWORK);
    layout.playlist = find(headers, PLAYLIST);
    layout.link = find(headers, LINKS);
    let platform = exact(headers, "platform");
    let id = find(headers, &["track id", "trackid", "id"]);
    layout.ids = platform_ids(headers);
    if let (Some(id), Some(platform)) = (id, platform) {
        layout.ids.push(Ids::ByPlatform { id, platform });
    }
    if let Some(at) = exact(headers, "video id") {
        layout.ids.push(Ids::Bare(at, SourceKind::YouTube));
    }
    layout.ids.extend(layout.link.map(Ids::Linked));
    layout
}

/// Fills what the headers left unknown from what the cells of each other column look like:
/// track links or URIs, YouTube video ids, ISRCs and `m:ss` lengths. A column a header already
/// named is never read again, so a playlist named `Summer-2024` is not taken for a video id.
fn sniff(layout: &mut Layout, width: usize, rows: &[Record]) {
    let taken = |layout: &Layout, at: usize| {
        layout.title == Some(at)
            || layout.album == Some(at)
            || layout.album_artist.is_some_and(|(column, _)| column == at)
            || layout.isrc == Some(at)
            || layout.duration.is_some_and(|(column, _)| column == at)
            || layout.link == Some(at)
            || layout.playlist == Some(at)
            || layout.explicit == Some(at)
            || layout.year == Some(at)
            || layout.artwork == Some(at)
            || layout.ids.iter().any(|ids| match *ids {
                Ids::Linked(column) | Ids::Bare(column, _) => column == at,
                Ids::ByPlatform { id, platform } => id == at || platform == at,
            })
            || match &layout.artists {
                Artists::Missing => false,
                Artists::Joined(column, _) => *column == at,
                Artists::Numbered(columns) => columns.contains(&at),
            }
    };
    for at in 0..width {
        if taken(layout, at) {
            continue;
        }
        let sample: Vec<&str> = rows
            .iter()
            .take(SAMPLE)
            .filter_map(|row| row.cells.get(at))
            .map(|cell| cell.trim())
            .filter(|cell| !cell.is_empty())
            .collect();
        if sample.is_empty() {
            continue;
        }
        let all = |test: fn(&str) -> bool| sample.iter().all(|cell| test(cell));
        if all(|cell| cells::linked(cell).is_some()) {
            layout.ids.push(Ids::Linked(at));
        } else if all(cells::looks_like_video_id) {
            layout.ids.push(Ids::Bare(at, SourceKind::YouTube));
        } else if layout.isrc.is_none() && all(|cell| Isrc::new(cell).is_some()) {
            layout.isrc = Some(at);
        } else if layout.duration.is_none()
            && all(|cell| cell.contains(':') && cells::duration(cell, Unit::Unstated).is_some())
        {
            layout.duration = Some((at, Unit::Unstated));
        }
    }
}

/// Exportify in another language, whose headers are translated: its first column holds Spotify
/// track URIs and its second the track's name. When the third holds artist URIs, the rest
/// follows Exportify's current column order.
fn positional_exportify(rows: &[Record]) -> Option<Layout> {
    let column = |at: usize| {
        rows.iter()
            .take(SAMPLE)
            .filter_map(move |row| row.cells.get(at))
            .map(|cell| cell.trim())
            .filter(|cell| !cell.is_empty())
    };
    let tracks = column(0).count() > 0
        && column(0)
            .all(|cell| cells::linked(cell).is_some_and(|id| id.kind == SourceKind::Spotify));
    if !tracks {
        return None;
    }
    let mut layout = Layout::empty(Format::Exportify);
    layout.inferred = true;
    layout.title = Some(1);
    layout.ids = vec![Ids::Linked(0)];
    let artist_uris = column(2).count() > 0
        && column(2).all(|cell| {
            cell.split(',')
                .all(|uri| uri.trim().starts_with(SPOTIFY_ARTIST))
        });
    if artist_uris {
        layout.artists = Artists::Joined(3, Join::Exportify);
        layout.album = Some(5);
        layout.album_artist = Some((7, Join::Exportify));
        layout.year = Some(8);
        layout.artwork = Some(9);
        layout.duration = Some((12, Unit::Milliseconds));
        layout.explicit = Some(14);
        layout.isrc = Some(16);
    }
    Some(layout)
}

/// Artist columns numbered from 1, such as `Artist Name 1` or `Artist 2`, in order.
fn numbered(headers: &[Header]) -> Artists {
    let mut columns: Vec<(u32, usize)> = headers
        .iter()
        .enumerate()
        .filter_map(|(at, header)| {
            let rest = header
                .name
                .strip_prefix("artist name ")
                .or_else(|| header.name.strip_prefix("artist "))?;
            Some((rest.parse().ok()?, at))
        })
        .collect();
    columns.sort_unstable();
    match columns.is_empty() {
        true => Artists::Missing,
        false => Artists::Numbered(columns.into_iter().map(|(_, at)| at).collect()),
    }
}

/// Columns of bare ids named after their service, such as TuneMyMusic's `Spotify - id`.
fn platform_ids(headers: &[Header]) -> Vec<Ids> {
    headers
        .iter()
        .enumerate()
        .filter_map(|(at, header)| {
            let service = header.name.strip_suffix(" id")?;
            Some(Ids::Bare(at, cells::platform(service)?))
        })
        .collect()
}
