//! M3U and M3U8 playlists, the plain lists of file paths most players read and write.

use std::path::{Component, Path, PathBuf};

use music::playlist_file::{self, Target};
use music::{Track, TrackId};
use percent_encoding::percent_decode_str;

const HEADER: &str = "#EXTM3U";

/// The files an M3U playlist names, in its order. A relative entry is read against `folder`, the
/// folder the playlist sits in, and a `file://` URL is turned back into a path. Comments, `#EXT`
/// lines and web addresses are left out.
pub fn read(bytes: &[u8], folder: &Path) -> Vec<PathBuf> {
    playlist_file::m3u(bytes)
        .entries
        .into_iter()
        .filter_map(|entry| {
            let path = match entry.target {
                Target::Path(path) => separated(&path),
                Target::FileUrl(rest) => file_url(&rest),
                Target::Web(_) => return None,
            };
            // Joining an absolute path, or a rooted one on Windows, keeps it rather than the folder.
            Some(folder.join(path))
        })
        .collect()
}

/// `tracks` as an M3U8 playlist to be saved in `folder`. A track inside `folder` is written
/// relative to it, so the folder can be moved or copied whole with its playlist, and any other
/// track keeps its full path.
pub fn write(tracks: &[Track], folder: &Path) -> String {
    let mut text = format!("{HEADER}\n");
    for track in tracks {
        let Some(path) = track.id.as_ref().and_then(TrackId::local) else {
            continue;
        };
        let path = path.strip_prefix(folder).unwrap_or(path);
        let title = match track.artists.is_empty() {
            true => track.name.clone(),
            false => format!("{} - {}", track.artists, track.name),
        };
        text.push_str(&format!(
            "#EXTINF:{},{}\n{}\n",
            track.duration.as_secs(),
            title.replace(['\r', '\n'], " "),
            path.display()
        ));
    }
    text
}

/// The path a `file://` URL points at, given what follows the scheme. An empty or `localhost`
/// host means this computer, and a Windows drive letter loses the slash in front of it.
fn file_url(rest: &str) -> PathBuf {
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode_str(rest).decode_utf8_lossy().into_owned();
    let drive = decoded.as_bytes();
    let path = match drive {
        [b'/', letter, b':', ..] if cfg!(windows) && letter.is_ascii_alphabetic() => &decoded[1..],
        _ => &decoded,
    };
    separated(path)
}

/// A path written with the other system's separator, such as a playlist made on Windows read on
/// Linux, turned into this system's. A line that already uses this system's separator is kept
/// as it is, since a Unix file name may hold a backslash.
fn separated(path: &str) -> PathBuf {
    let path = match cfg!(windows) {
        true => path.replace('/', "\\"),
        false if !path.contains('/') => path.replace('\\', "/"),
        false => path.to_owned(),
    };
    PathBuf::from(path)
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}
