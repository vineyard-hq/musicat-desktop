//! A playlist file chosen in the New playlist dialog: a CSV or text export of another app, or
//! an M3U playlist, read once when it is chosen into the recordings an import matches. Rows that
//! cannot be read are counted, never dropped silently, and so are rows that point to a file on
//! the computer and second rows of the same song.
//!
//! The numbers agree from the card to the playlist: the card's songs are the rows read less
//! their repeats, and the completion toast counts the songs added out of every row the file
//! has, unreadable ones and ones on the computer included, less the repeats.

use std::io::Read as _;
use std::path::Path;

use logic::import::csv::{self, CsvError, Format};
use logic::import::m3u;
use music::import::{
    Completeness, ListKind, Preview, Shortfall, SourceKind, SourceRecording, SourceRef,
};
use sha2::{Digest as _, Sha256};

use super::read::Problem;

/// The largest file an import reads.
const MOST_BYTES: u64 = 20 * 1024 * 1024;

/// The extensions of the spreadsheets and text lists an import reads, in any case.
pub const LIST_EXTENSIONS: [&str; 3] = ["csv", "tsv", "txt"];

/// The extensions of the M3U playlists an import reads, in any case.
pub const M3U_EXTENSIONS: [&str; 2] = ["m3u", "m3u8"];

/// What kind of file was chosen, as its card names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Exportify,
    Soundiiz,
    TuneMyMusic,
    /// A YouTube Music file from Google Takeout.
    Takeout,
    /// Apple Music or iTunes "Export Playlist…" text.
    AppleText,
    /// A spreadsheet of no known tool.
    Spreadsheet,
    M3u,
}

/// What the card says about a chosen file beside the list's own name and length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFacts {
    /// The file's own name, as the listener chose it.
    pub name: String,
    pub format: FileFormat,
    /// Rows that could not be brought in: `unreadable` and `local` together.
    pub left_out: u32,
    /// Rows that could not be read: unreadable rows of a sheet, and playlist entries that name
    /// nothing to look for, such as an `#EXTINF` line no entry follows. The card says "N songs
    /// in this file couldn't be read".
    pub unreadable: u32,
    /// Playlist entries that point to a file on the computer with no title to look for. The
    /// card says these apart, as songs that point to a file on the computer.
    pub local: u32,
    /// Entries that name a song an entry before them named already. They are kept once, and
    /// the card's song count (`Preview::expected`) leaves them out.
    pub repeats: u32,
}

/// A chosen file, read: the list as an import keeps it, the card, and its recordings.
pub(super) struct Chosen {
    pub source: SourceRef,
    pub preview: Preview,
    pub facts: FileFacts,
    pub completeness: Completeness,
    pub entries: Vec<SourceRecording>,
}

/// Reads the file at `path`. Blocks, so callers run it on a blocking thread.
pub(super) fn read(path: &Path) -> Result<Chosen, Problem> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let m3u = match extension.as_str() {
        extension if M3U_EXTENSIONS.contains(&extension) => true,
        extension if LIST_EXTENSIONS.contains(&extension) => false,
        _ => return Err(Problem::FileKind),
    };
    let size = std::fs::metadata(path)
        .inspect_err(|error| log::warn!("imports: cannot look at a chosen file: {error}"))
        .map_err(|_| Problem::FileUnreadable)?
        .len();
    if size > MOST_BYTES {
        return Err(Problem::FileTooLarge);
    }
    // a file still growing after the look at its size is read no further than the limit
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MOST_BYTES + 1).read_to_end(&mut bytes))
        .inspect_err(|error| log::warn!("imports: cannot read a chosen file: {error}"))
        .map_err(|_| Problem::FileUnreadable)?;
    if bytes.len() as u64 > MOST_BYTES {
        return Err(Problem::FileTooLarge);
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.clone());
    let (kind, format, name, mut entries, unreadable, local) = match m3u {
        true => {
            let playlist = m3u::read(&bytes);
            if playlist.entries.is_empty() {
                return Err(match playlist.local {
                    0 => Problem::NoTitles,
                    _ => Problem::LocalOnly,
                });
            }
            (
                SourceKind::M3u,
                FileFormat::M3u,
                playlist.name,
                playlist.entries,
                playlist.unreadable,
                playlist.local,
            )
        }
        false => {
            let sheet = csv::read(&bytes).map_err(|error| match error {
                CsvError::Empty | CsvError::NoTitles => Problem::NoTitles,
            })?;
            if sheet.entries.is_empty() {
                return Err(Problem::NoTitles);
            }
            let unreadable = sheet.unreadable.len();
            (
                SourceKind::Csv,
                format_of(sheet.format),
                sheet.name,
                sheet.entries,
                unreadable,
                0,
            )
        }
    };
    // the list's places run without gaps, so a long file splits by them evenly
    for (position, entry) in entries.iter_mut().enumerate() {
        entry.position = position as u32;
    }
    let rows = entries.len() as u32;
    let (unreadable, local) = (unreadable as u32, local as u32);
    let left_out = unreadable + local;
    let repeats = repeats(&entries);
    let completeness = match left_out {
        0 => Completeness::Unknown,
        _ => Completeness::Partial {
            read: rows,
            expected: Some(rows + left_out),
            why: Shortfall::Rows { unreadable, local },
        },
    };
    Ok(Chosen {
        source: SourceRef {
            kind,
            list: ListKind::Playlist,
            id: fingerprint(&bytes),
            region: None,
        },
        preview: Preview {
            kind,
            list: ListKind::Playlist,
            name: name.filter(|name| !name.trim().is_empty()).unwrap_or(stem),
            owner: None,
            artwork: None,
            expected: Some(rows - repeats),
        },
        facts: FileFacts {
            name: file_name,
            format,
            left_out,
            unreadable,
            local,
            repeats,
        },
        completeness,
        entries,
    })
}

/// How many of `entries` name a song of a service Musicat plays that an entry before them named,
/// which the playlist holds once.
fn repeats(entries: &[SourceRecording]) -> u32 {
    let mut seen = std::collections::HashSet::new();
    entries
        .iter()
        .filter_map(|entry| entry.native.as_ref())
        .filter(|song| !seen.insert(song.membership_key().into_owned()))
        .count() as u32
}

/// The id a file is kept under: a hash of its bytes, so the same file chosen again is known as
/// an earlier import.
fn fingerprint(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn format_of(format: Format) -> FileFormat {
    match format {
        Format::Exportify => FileFormat::Exportify,
        Format::Soundiiz => FileFormat::Soundiiz,
        Format::TuneMyMusic => FileFormat::TuneMyMusic,
        Format::Takeout => FileFormat::Takeout,
        Format::AppleText => FileFormat::AppleText,
        Format::Other => FileFormat::Spreadsheet,
    }
}
