//! What one cell of an export says: a length, a year, an explicit flag, artist credits, or the
//! id of a recording in a service's own format.

use std::time::Duration;

use music::import::{Credit, Explicit, RecordingId, SourceKind};
use music::link;

/// The length of a Spotify id, base-62.
const SPOTIFY_ID: usize = 22;
/// A bare count above this is milliseconds when nothing says the unit: no song lasts this
/// many seconds, and few last this many milliseconds.
const MILLISECONDS_ABOVE: u64 = 10_000;

/// Acts whose own name holds a comma, which an export that joins artists with commas without
/// escaping them would otherwise split.
const COMMA_NAMES: &[&str] = &[
    "Earth, Wind & Fire",
    "Crosby, Stills, Nash & Young",
    "Crosby, Stills & Nash",
    "Emerson, Lake & Palmer",
    "Blood, Sweat & Tears",
    "Peter, Paul and Mary",
    "Peter, Bjorn and John",
    "Now, Now",
];

/// The unit a column's header gives its lengths in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unit {
    Milliseconds,
    Seconds,
    Unstated,
}

/// How a format joins several artists in one cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Join {
    /// Exportify: a comma, with a comma inside a name written `\,`. Older files join with `;`.
    Exportify,
    /// A comma and a space, as Soundiiz writes.
    CommaSpace,
    /// Unknown: the whole cell is one credit, so `Tyler, The Creator` stays whole.
    Whole,
}

/// A length written as milliseconds, seconds, `157s`, `m:ss` or `h:mm:ss`.
pub(super) fn duration(cell: &str, unit: Unit) -> Option<Duration> {
    let cell = cell.trim();
    if cell.contains(':') {
        // `m:ss` or `h:mm:ss`, each part after the first below sixty, so `1:99` stays unknown
        let parts: Vec<&str> = cell.split(':').collect();
        if !(2..=3).contains(&parts.len()) {
            return None;
        }
        let mut seconds = 0u64;
        for (at, part) in parts.iter().enumerate() {
            let part: u64 = part.trim().parse().ok()?;
            if at > 0 && part >= 60 {
                return None;
            }
            seconds = seconds.checked_mul(60)?.checked_add(part)?;
        }
        return (seconds > 0).then(|| Duration::from_secs(seconds));
    }
    if let Some(seconds) = cell.strip_suffix('s').filter(|_| !cell.ends_with("ms")) {
        return positive_seconds(seconds.trim().parse().ok()?);
    }
    if let Some(milliseconds) = cell.strip_suffix("ms") {
        return positive_milliseconds(milliseconds.trim().parse().ok()?);
    }
    let number: f64 = cell.parse().ok()?;
    match unit {
        Unit::Milliseconds => positive_milliseconds(number),
        Unit::Seconds => positive_seconds(number),
        Unit::Unstated if number > MILLISECONDS_ABOVE as f64 => positive_milliseconds(number),
        Unit::Unstated => positive_seconds(number),
    }
}

/// The year a date or year cell starts with, such as `2022` for `2022-09-30`.
pub(super) fn year(cell: &str) -> Option<i32> {
    let digits: String = cell.trim().chars().take(4).collect();
    let year: i32 = digits.parse().ok()?;
    (digits.len() == 4 && (1000..3000).contains(&year)).then_some(year)
}

/// Whether a cell marks a song explicit.
pub(super) fn explicit(cell: &str) -> Explicit {
    match cell.trim().to_lowercase().as_str() {
        "true" | "yes" | "1" | "explicit" | "y" => Explicit::Yes,
        "false" | "no" | "0" | "clean" | "n" => Explicit::No,
        _ => Explicit::Unknown,
    }
}

/// The artist credits of one cell, split the way its format joins them. Every name is a primary
/// credit, since these formats list artists without saying who is a guest.
pub(super) fn credits(cell: &str, join: Join) -> Vec<Credit> {
    let names: Vec<String> = match join {
        Join::Whole => vec![cell.to_owned()],
        Join::CommaSpace => cell.split(", ").map(str::to_owned).collect(),
        Join::Exportify if !cell.contains("\\,") && cell.contains(';') => {
            cell.split(';').map(str::to_owned).collect()
        }
        Join::Exportify => escaped_commas(cell),
    };
    names
        .into_iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .map(Credit::primary)
        .collect()
}

/// The source kind a platform's name in an export means, such as Soundiiz's `platform` column or
/// TuneMyMusic's `Spotify - id` header.
pub(super) fn platform(name: &str) -> Option<SourceKind> {
    let name: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    Some(match name.as_str() {
        "spotify" => SourceKind::Spotify,
        "youtubemusic" | "ytmusic" => SourceKind::YouTubeMusic,
        "youtube" => SourceKind::YouTube,
        "soundcloud" => SourceKind::SoundCloud,
        "deezer" => SourceKind::Deezer,
        "tidal" => SourceKind::Tidal,
        "applemusic" | "itunes" | "apple" => SourceKind::AppleMusic,
        _ => return None,
    })
}

/// The recording a link or URI in a cell names, when its shape says which service it belongs
/// to: a Spotify track URI or link, or a YouTube or YouTube Music video link.
pub(super) fn linked(cell: &str) -> Option<RecordingId> {
    let cell = cell.trim();
    let url = link::address(cell)?;
    if url.scheme() == "spotify" {
        let parts: Vec<&str> = url.path().split(':').collect();
        return match parts.as_slice() {
            ["track", id] if spotify_id(id) => Some(RecordingId::new(SourceKind::Spotify, *id)),
            _ => None,
        };
    }
    let host = link::host(&url)?;
    let segments = link::segments(&url);
    match host {
        "open.spotify.com" | "play.spotify.com" => {
            // a regional path such as /intl-de/track/… names the same track
            let at = segments.iter().position(|part| *part == "track")?;
            let id = segments.get(at + 1).filter(|id| spotify_id(id))?;
            Some(RecordingId::new(SourceKind::Spotify, *id))
        }
        // only a watch page names a video by `v`; a channel or playlist page with one does not
        "music.youtube.com" if segments == ["watch"] => {
            video(link::query(&url, "v")?, SourceKind::YouTubeMusic)
        }
        "youtube.com" if segments == ["watch"] => {
            video(link::query(&url, "v")?, SourceKind::YouTube)
        }
        "youtu.be" => video(segments.first()?.to_string(), SourceKind::YouTube),
        _ => None,
    }
}

/// The recording a bare id names, given the kind of service its column belongs to. A YouTube
/// id must have a video id's shape and a Spotify id a track id's.
pub(super) fn bare(cell: &str, kind: SourceKind) -> Option<RecordingId> {
    let id = cell.trim();
    if let Some(linked) = linked(id) {
        return Some(linked);
    }
    let fits = match kind {
        SourceKind::YouTube | SourceKind::YouTubeMusic => kind.native(id).is_some(),
        SourceKind::Spotify => spotify_id(id),
        _ => !id.is_empty() && !id.contains(char::is_whitespace),
    };
    fits.then(|| RecordingId::new(kind, id))
}

/// Whether a cell has the shape of a bare YouTube video id: eleven letters, digits, `-` or `_`,
/// with at least one character no word of a title would have, so a column of one-word titles is
/// not read as ids.
pub(super) fn looks_like_video_id(cell: &str) -> bool {
    let cell = cell.trim();
    SourceKind::YouTube.native(cell).is_some()
        && cell
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '-' | '_'))
}

/// A YouTube video id from a link, if it has a video id's shape.
fn video(id: String, kind: SourceKind) -> Option<RecordingId> {
    kind.native(&id).map(|_| RecordingId::new(kind, id))
}

/// Whether `id` has the shape of a Spotify id.
fn spotify_id(id: &str) -> bool {
    id.len() == SPOTIFY_ID && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Names joined by commas, where `\,` is a comma inside a name. The commas of an act in
/// [`COMMA_NAMES`] stay inside the name. Any other comma separates, so `Tyler, The Creator`
/// unescaped reads as two names, which the matcher reads whole again where a catalog credits
/// the act.
fn escaped_commas(cell: &str) -> Vec<String> {
    let protected = comma_names(cell);
    let mut names = vec![String::new()];
    let mut chars = cell.chars().peekable();
    let mut at = 0;
    while let Some(c) = chars.next() {
        let here = at;
        at += c.len_utf8();
        if c == ',' && !protected[here] {
            names.push(String::new());
            continue;
        }
        let c = match c {
            '\\' if chars.peek() == Some(&',') => {
                at += 1;
                chars.next().unwrap_or(c)
            }
            _ => c,
        };
        if let Some(name) = names.last_mut() {
            name.push(c);
        }
    }
    names
}

/// For every byte of `cell`, whether it lies inside an act of [`COMMA_NAMES`], found in one pass
/// over the cell for each name.
fn comma_names(cell: &str) -> Vec<bool> {
    // ASCII lowercasing keeps every byte where it was
    let lower = cell.to_ascii_lowercase();
    let mut protected = vec![false; cell.len()];
    for name in COMMA_NAMES {
        let name = name.to_ascii_lowercase();
        for (start, _) in lower.match_indices(&name) {
            protected[start..start + name.len()].fill(true);
        }
    }
    protected
}

fn positive_seconds(seconds: f64) -> Option<Duration> {
    (seconds > 0.0)
        .then(|| Duration::try_from_secs_f64(seconds).ok())
        .flatten()
}

fn positive_milliseconds(milliseconds: f64) -> Option<Duration> {
    positive_seconds(milliseconds / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(cell: &str, join: Join) -> Vec<String> {
        credits(cell, join)
            .into_iter()
            .map(|credit| credit.name)
            .collect()
    }

    #[test]
    fn lengths_are_read_in_every_unit_exports_use() {
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(duration("157000", Unit::Milliseconds), secs(157));
        assert_eq!(duration("157", Unit::Seconds), secs(157));
        assert_eq!(duration("157s", Unit::Unstated), secs(157));
        assert_eq!(duration("2:37", Unit::Unstated), secs(157));
        assert_eq!(duration("1:02:03", Unit::Unstated), secs(3723));
        assert_eq!(duration("157000", Unit::Unstated), secs(157));
        assert_eq!(duration("157", Unit::Unstated), secs(157));
        assert_eq!(duration("", Unit::Unstated), None);
        assert_eq!(duration("soon", Unit::Unstated), None);
        assert_eq!(duration("0", Unit::Unstated), None);
    }

    #[test]
    fn a_clock_length_out_of_range_reads_as_none() {
        assert_eq!(
            duration("2:39", Unit::Unstated),
            Some(Duration::from_secs(159))
        );
        assert_eq!(duration("1:99", Unit::Unstated), None);
        assert_eq!(duration("1:02:60", Unit::Unstated), None);
        assert_eq!(duration("1:02:03:04", Unit::Unstated), None);
        assert_eq!(duration("1:", Unit::Unstated), None);
    }

    #[test]
    fn a_long_cell_of_names_is_split_in_one_pass() {
        let cell = vec!["Earth, Wind & Fire"; 2_000]
            .into_iter()
            .chain(vec!["A"; 20_000])
            .collect::<Vec<_>>()
            .join(",");
        let names = names(&cell, Join::Exportify);
        assert_eq!(names.len(), 22_000);
        assert_eq!(names[0], "Earth, Wind & Fire");
        assert_eq!(names[21_999], "A");
    }

    #[test]
    fn a_length_too_large_to_hold_reads_as_none() {
        assert_eq!(duration("1e300", Unit::Unstated), None);
        assert_eq!(duration("1e300", Unit::Milliseconds), None);
        assert_eq!(duration("307445734561825860:59:59", Unit::Unstated), None);
        assert_eq!(duration("inf", Unit::Seconds), None);
    }

    #[test]
    fn only_a_known_format_splits_artists() {
        assert_eq!(
            names("Tyler, The Creator", Join::Whole),
            ["Tyler, The Creator"]
        );
        assert_eq!(
            names("Earth, Wind & Fire", Join::Whole),
            ["Earth, Wind & Fire"]
        );
        assert_eq!(
            names("Simon & Garfunkel", Join::Whole),
            ["Simon & Garfunkel"]
        );
        assert_eq!(
            names("Tyler\\, The Creator,Kali Uchis", Join::Exportify),
            ["Tyler, The Creator", "Kali Uchis"]
        );
        assert_eq!(
            names("Daft Punk, Pharrell Williams", Join::Exportify),
            ["Daft Punk", "Pharrell Williams"]
        );
        // an unescaped comma separates; the matcher reads the act whole again
        assert_eq!(
            names("Tyler, The Creator,Kali Uchis", Join::Exportify),
            ["Tyler", "The Creator", "Kali Uchis"]
        );
        assert_eq!(
            names("Taylor Swift, The National", Join::Exportify),
            ["Taylor Swift", "The National"]
        );
        assert_eq!(
            names("Earth, Wind & Fire,The Emotions", Join::Exportify),
            ["Earth, Wind & Fire", "The Emotions"]
        );
        assert_eq!(
            names("Sam Smith;Kim Petras", Join::Exportify),
            ["Sam Smith", "Kim Petras"]
        );
        assert_eq!(
            names("Sam Smith, Kim Petras", Join::CommaSpace),
            ["Sam Smith", "Kim Petras"]
        );
    }

    #[test]
    fn ids_are_read_from_links_uris_and_bare_cells() {
        let id = |kind, id: &str| Some(RecordingId::new(kind, id));
        assert_eq!(
            linked("spotify:track:3nqQXoyQOWXiESFLlDF1hG"),
            id(SourceKind::Spotify, "3nqQXoyQOWXiESFLlDF1hG")
        );
        assert_eq!(
            linked("https://open.spotify.com/intl-de/track/3nqQXoyQOWXiESFLlDF1hG?si=x"),
            id(SourceKind::Spotify, "3nqQXoyQOWXiESFLlDF1hG")
        );
        assert_eq!(
            linked("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=x"),
            id(SourceKind::YouTubeMusic, "dQw4w9WgXcQ")
        );
        assert_eq!(
            linked("https://youtu.be/dQw4w9WgXcQ"),
            id(SourceKind::YouTube, "dQw4w9WgXcQ")
        );
        assert_eq!(
            linked("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            id(SourceKind::YouTube, "dQw4w9WgXcQ")
        );
        // a page that is not a watch page names no video, whatever its query says
        assert_eq!(
            linked("https://www.youtube.com/channel/UC123?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            linked("https://music.youtube.com/playlist?list=PL1&v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(linked("spotify:local:Artist:Album:Song:200"), None);
        assert_eq!(linked("https://soundcloud.com/artist/song"), None);
        assert_eq!(
            bare("dQw4w9WgXcQ", SourceKind::YouTubeMusic),
            id(SourceKind::YouTubeMusic, "dQw4w9WgXcQ")
        );
        assert_eq!(bare("short", SourceKind::YouTubeMusic), None);
        assert!(looks_like_video_id("dQw4w9WgXcQ"));
        assert!(!looks_like_video_id("Yesterdayss"));
    }
}
