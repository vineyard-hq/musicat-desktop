//! A playlist file chosen in the New playlist dialog: a CSV or text export of another app, or
//! an M3U playlist, read once when it is chosen into the recordings an import matches. Rows that
//! cannot be read are counted, never dropped silently.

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
    /// Rows that could not be brought in: unreadable rows of a sheet, or playlist entries that
    /// name a file on disk without a title.
    pub left_out: u32,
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
        "m3u" | "m3u8" => true,
        "csv" | "tsv" | "txt" => false,
        _ => return Err(Problem::FileKind),
    };
    let size = std::fs::metadata(path)
        .inspect_err(|error| log::warn!("imports: cannot look at a chosen file: {error}"))
        .map_err(|_| Problem::FileUnreadable)?
        .len();
    if size > MOST_BYTES {
        return Err(Problem::FileTooLarge);
    }
    let bytes = std::fs::read(path)
        .inspect_err(|error| log::warn!("imports: cannot read a chosen file: {error}"))
        .map_err(|_| Problem::FileUnreadable)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.clone());
    let (kind, format, name, mut entries, left_out) = match m3u {
        true => {
            let playlist = m3u::read(&bytes);
            if playlist.entries.is_empty() {
                return Err(match playlist.not_importable {
                    0 => Problem::NoTitles,
                    _ => Problem::LocalOnly,
                });
            }
            let left_out = playlist.not_importable;
            (
                SourceKind::M3u,
                FileFormat::M3u,
                playlist.name,
                playlist.entries,
                left_out,
            )
        }
        false => {
            let sheet = csv::read(&bytes).map_err(|error| match error {
                CsvError::Empty | CsvError::NoTitles => Problem::NoTitles,
            })?;
            if sheet.entries.is_empty() {
                return Err(Problem::NoTitles);
            }
            let left_out = sheet.unreadable.len();
            (
                SourceKind::Csv,
                format_of(sheet.format),
                sheet.name,
                sheet.entries,
                left_out,
            )
        }
    };
    // the list's places run without gaps, so a long file splits by them evenly
    for (position, entry) in entries.iter_mut().enumerate() {
        entry.position = position as u32;
    }
    let rows = entries.len() as u32;
    let left_out = left_out as u32;
    let completeness = match left_out {
        0 => Completeness::Unknown,
        _ => Completeness::Partial {
            read: rows,
            expected: Some(rows + left_out),
            why: Shortfall::Unreadable,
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
            expected: Some(rows),
        },
        facts: FileFacts {
            name: file_name,
            format,
            left_out,
        },
        completeness,
        entries,
    })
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
