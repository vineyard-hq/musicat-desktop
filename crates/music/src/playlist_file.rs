//! Playlist files read line by line: the text of a file in whatever encoding it was saved in,
//! and the entries of an M3U or M3U8 playlist with what its `#EXTINF` lines say about them.

use std::time::Duration;

const HEADER_INFO: &str = "#EXTINF:";
const HEADER_NAME: &str = "#PLAYLIST:";
const HEADER_ALBUM: &str = "#EXTALB:";
const HEADER_ARTIST: &str = "#EXTART:";
const FILE_URL: &str = "file://";
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const UTF16_LE_BOM: &[u8] = b"\xFF\xFE";
const UTF16_BE_BOM: &[u8] = b"\xFE\xFF";
/// What Windows-1252 maps the bytes 0x80 to 0x9F to. The five bytes it leaves undefined keep
/// their Latin-1 control characters, as browsers read them.
const WINDOWS_1252_HIGH: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
];

/// An M3U playlist as written: its name, when it states one, and its entries in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct M3u {
    pub name: Option<String>,
    pub entries: Vec<Entry>,
    /// `#EXTINF:` lines no entry followed: another such line, or the end of the file, came
    /// first. Each stands for a song the file meant to list and does not point at.
    pub orphans: usize,
}

/// One entry of an M3U playlist: where it points and what the lines before it said about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub target: Target,
    pub info: Option<Info>,
    /// The album an `#EXTALB:` line gave.
    pub album: Option<String>,
    /// The artist an `#EXTART:` line gave, kept whether or not an `#EXTINF:` line came with it.
    /// [`Info::artist`] takes it too when the display text names no artist.
    pub artist: Option<String>,
}

/// Where an entry points, as the line spelled it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A file path, relative to the playlist's folder or absolute.
    Path(String),
    /// A `file://` address: what follows the scheme, still percent-encoded.
    FileUrl(String),
    /// Any other address, such as a web page or a stream.
    Web(String),
}

/// What an `#EXTINF:` line says about the entry after it. The display text is usually
/// `Artist - Title`, split at its first ` - `, so an artist or title with one of its own is
/// split in the wrong place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// `None` when the line gives `-1` or no length.
    pub duration: Option<Duration>,
    pub artist: Option<String>,
    pub title: String,
    /// The text after the comma, untouched.
    pub display: String,
}

/// The text of a file saved by another app: UTF-8 or UTF-16 with a byte order mark, UTF-8
/// without one, and otherwise Windows-1252, which older Windows apps write and which reads
/// plain Latin-1 the same for every letter.
pub fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(UTF8_BOM) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(UTF16_LE_BOM) {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(UTF16_BE_BOM) {
        return utf16(rest, u16::from_be_bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&byte| windows_1252(byte)).collect(),
    }
}

/// The entries of an M3U or M3U8 playlist, in its order. Blank lines and comments are left
/// out, and an `#EXTINF:`, `#EXTALB:` or `#EXTART:` line applies to the entry that follows it.
pub fn m3u(bytes: &[u8]) -> M3u {
    let mut playlist = M3u::default();
    let mut info = None;
    let mut album = None;
    let mut artist = None;
    for line in decode(bytes).lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = strip_tag(line, HEADER_INFO) {
            playlist.orphans += usize::from(info.is_some());
            info = Some(extinf(rest));
            continue;
        }
        if let Some(rest) = strip_tag(line, HEADER_NAME) {
            playlist.name = Some(rest.trim().to_owned()).filter(|name| !name.is_empty());
            continue;
        }
        if let Some(rest) = strip_tag(line, HEADER_ALBUM) {
            album = Some(rest.trim().to_owned());
            continue;
        }
        if let Some(rest) = strip_tag(line, HEADER_ARTIST) {
            artist = Some(rest.trim().to_owned());
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let mut info: Option<Info> = info.take();
        let artist = artist.take();
        if let Some(artist) = &artist
            && let Some(info) = info.as_mut()
            && info.artist.is_none()
        {
            info.artist = Some(artist.clone());
        }
        playlist.entries.push(Entry {
            target: target(line),
            info,
            album: album.take(),
            artist,
        });
    }
    playlist.orphans += usize::from(info.is_some());
    playlist
}

/// What follows `tag` at the start of `line`, ignoring the tag's case.
fn strip_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    line.get(..tag.len())
        .filter(|start| start.eq_ignore_ascii_case(tag))
        .map(|_| &line[tag.len()..])
}

/// What an `#EXTINF:` line says, given what follows the tag: a length in seconds, optional
/// attributes, a comma and the display text.
fn extinf(rest: &str) -> Info {
    // the first comma outside a quoted attribute, so `tvg-name="Jazz, Live"` stays whole
    let mut quoted = false;
    let comma = rest.char_indices().find_map(|(at, c)| match c {
        '"' => {
            quoted = !quoted;
            None
        }
        ',' if !quoted => Some(at),
        _ => None,
    });
    let (head, display) = match comma {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => (rest, ""),
    };
    let duration = head
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .filter(|seconds| *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    let display = display.trim().to_owned();
    let (artist, title) = match display.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => {
            (Some(artist.trim().to_owned()), title.trim().to_owned())
        }
        _ => (None, display.clone()),
    };
    Info {
        duration,
        artist,
        title,
        display,
    }
}

/// Where one entry line points.
fn target(line: &str) -> Target {
    match line.get(..FILE_URL.len()) {
        Some(scheme) if scheme.eq_ignore_ascii_case(FILE_URL) => {
            Target::FileUrl(line[FILE_URL.len()..].to_owned())
        }
        _ if line.contains("://") => Target::Web(line.to_owned()),
        _ => Target::Path(line.to_owned()),
    }
}

/// UTF-16 text in the byte order `unit` reads, with a trailing odd byte dropped.
fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| unit(*pair))
        .collect();
    String::from_utf16_lossy(&units)
}

/// The character Windows-1252 maps `byte` to.
fn windows_1252(byte: u8) -> char {
    match byte {
        0x80..=0x9F => WINDOWS_1252_HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_encoding_a_playlist_app_saves_in_is_read() {
        assert_eq!(decode(b"\xEF\xBB\xBFBeyonc\xC3\xA9"), "Beyoncé");
        assert_eq!(decode(b"Beyonc\xC3\xA9"), "Beyoncé");
        assert_eq!(decode(b"Beyonc\xE9 \x93hi\x94 \x96"), "Beyoncé “hi” –");
        assert_eq!(decode(b"\xFF\xFEh\x00\xE9\x00"), "hé");
        assert_eq!(decode(b"\xFE\xFF\x00h\x00\xE9"), "hé");
    }

    #[test]
    fn a_length_too_large_to_hold_is_left_unknown() {
        for line in ["#EXTINF:1e30,Song", "#EXTINF:18446744073709551616,Song"] {
            assert_eq!(extinf(&line[HEADER_INFO.len()..]).duration, None, "{line}");
        }
    }

    #[test]
    fn a_comma_inside_a_quoted_attribute_does_not_end_the_header() {
        let info = extinf("-1 tvg-name=\"Jazz, Live\",Station, with a comma");
        assert_eq!(info.title, "Station, with a comma");
        assert_eq!(info.duration, None);
    }

    #[test]
    fn an_artist_line_without_extinf_is_kept() {
        let playlist = m3u(b"#EXTM3U\n#EXTART:Artist\nfile.mp3\nnext.mp3\n");
        assert_eq!(playlist.entries[0].artist.as_deref(), Some("Artist"));
        assert_eq!(playlist.entries[0].info, None);
        assert_eq!(playlist.entries[1].artist, None);
    }

    #[test]
    fn extinf_lines_describe_the_entry_after_them() {
        let text = "\u{FEFF}#EXTM3U\r\n#PLAYLIST:Road trip\r\n\
            #EXTINF:157,Sam Smith - Unholy (feat. Kim Petras)\r\n\
            Music\\Sam Smith\\Unholy.mp3\r\n\
            #EXTINF:-1 tvg-id=\"x\",Radio\r\n\
            http://radio.example:8000/stream\r\n\
            # a comment\r\n\
            #EXTALB:Twelve Carat Toothache\r\n\
            #EXTART:Post Malone\r\n\
            #EXTINF:193,I Like You\r\n\
            file:///C:/Music/I%20Like%20You.flac\r\n\
            plain.mp3\r\n";
        let playlist = m3u(text.as_bytes());
        assert_eq!(playlist.name.as_deref(), Some("Road trip"));
        let [first, second, third, fourth] = playlist.entries.as_slice() else {
            panic!("four entries: {:?}", playlist.entries);
        };
        assert_eq!(
            first.target,
            Target::Path("Music\\Sam Smith\\Unholy.mp3".to_owned())
        );
        let info = first.info.as_ref().unwrap();
        assert_eq!(info.duration, Some(Duration::from_secs(157)));
        assert_eq!(info.artist.as_deref(), Some("Sam Smith"));
        assert_eq!(info.title, "Unholy (feat. Kim Petras)");

        assert_eq!(
            second.target,
            Target::Web("http://radio.example:8000/stream".to_owned())
        );
        let info = second.info.as_ref().unwrap();
        assert_eq!((info.duration, info.artist.as_deref()), (None, None));
        assert_eq!(info.title, "Radio");

        assert_eq!(
            third.target,
            Target::FileUrl("/C:/Music/I%20Like%20You.flac".to_owned())
        );
        let info = third.info.as_ref().unwrap();
        assert_eq!(info.artist.as_deref(), Some("Post Malone"));
        assert_eq!(third.album.as_deref(), Some("Twelve Carat Toothache"));

        assert_eq!(fourth.target, Target::Path("plain.mp3".to_owned()));
        assert_eq!((&fourth.info, &fourth.album), (&None, &None));
        assert_eq!(third.artist.as_deref(), Some("Post Malone"));
    }
}
