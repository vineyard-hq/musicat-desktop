//! Playlists exported as CSV or tab-separated text by Exportify, Soundiiz, TuneMyMusic, YouTube
//! Music Takeout, Apple Music, or a spreadsheet of unknown shape.
//!
//! The reader is tolerant of encoding, delimiter and quoting, and strict about meaning: a known
//! tool's columns are read the way that tool writes them, an unknown file's artist cell stays one
//! credit, and every row that cannot be read is reported with its line rather than dropped.

mod cells;
mod columns;
mod records;

use std::collections::BTreeSet;
use std::fmt;

use music::import::{Completeness, Isrc, RecordingId, Retrieved, Shortfall, SourceRecording};
use music::playlist_file;

use cells::Join;
use columns::{Artists, Ids, Layout};
use records::Record;

/// How many records at the top of a file may come before its header, as the playlist details
/// an older Takeout file writes first.
const PREAMBLE: usize = 20;

/// Which tool wrote a file, as far as its header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Exportify,
    Soundiiz,
    TuneMyMusic,
    /// A YouTube Music file from Google Takeout.
    Takeout,
    /// Apple Music or iTunes "Export Playlist…" text.
    AppleText,
    /// A file of unknown shape, read through common column names and what its cells look like.
    Other,
}

/// The recordings of one file and the rows that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sheet {
    pub format: Format,
    /// The playlist's name, when a column names one playlist for every row.
    pub name: Option<String>,
    pub entries: Vec<SourceRecording>,
    pub unreadable: Vec<Unreadable>,
}

/// A row that could not be read, by the line it starts on, from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub line: usize,
    pub why: Why,
}

/// Why a row could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The row has no title, and no id of a song Musicat plays.
    NoTitle,
    /// A quote opened in the row was never closed, so the rest of the file ran into it.
    UnclosedQuote,
}

/// Why a file could not be read at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsvError {
    /// The file holds no rows.
    Empty,
    /// No column of the file holds song titles, nor ids of songs Musicat plays.
    NoTitles,
}

impl Sheet {
    /// How much of the file was read: all of it, or every row but the unreadable ones.
    pub fn completeness(&self) -> Completeness {
        match self.unreadable.len() {
            0 => Completeness::Unknown,
            missing => Completeness::Partial {
                read: count(self.entries.len()),
                expected: Some(count(self.entries.len() + missing)),
                why: Shortfall::Unreadable,
            },
        }
    }

    /// The file as a retrieved list, named `fallback`, such as the file's name, when no column
    /// names the playlist.
    pub fn retrieved(self, fallback: String) -> Retrieved {
        let completeness = self.completeness();
        Retrieved {
            name: self.name.unwrap_or(fallback),
            owner: None,
            artwork: None,
            expected: None,
            entries: self.entries,
            completeness,
        }
    }
}

impl fmt::Display for CsvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the file holds no rows"),
            Self::NoTitles => f.write_str("no column of the file holds song titles"),
        }
    }
}

impl std::error::Error for CsvError {}

/// The recordings a playlist export holds, in its order. The header is looked for among the
/// first rows, so details a tool writes above it are skipped.
pub fn read(bytes: &[u8]) -> Result<Sheet, CsvError> {
    let text = playlist_file::decode(bytes);
    let records = records::records(&text);
    if records.is_empty() {
        return Err(CsvError::Empty);
    }
    let candidates: Vec<(usize, Layout)> = records
        .iter()
        .take(PREAMBLE)
        .enumerate()
        .map(|(at, header)| (at, Layout::detect(&header.cells, &records[at + 1..])))
        .filter(|(at, layout)| layout.readable(&records[at + 1..]))
        .collect();
    // a known tool's header wins over a row of details above it that happens to name a title,
    // but a format guessed from the rows below never wins over an earlier header that reads, so
    // a track row is never taken for the header
    let (at, layout) = candidates
        .iter()
        .find(|(_, layout)| layout.format != Format::Other && !layout.inferred)
        .or_else(|| candidates.first())
        .cloned()
        .ok_or(CsvError::NoTitles)?;
    let header = &records[at].cells;
    let mut sheet = Sheet {
        format: layout.format,
        name: None,
        entries: Vec::new(),
        unreadable: Vec::new(),
    };
    let mut playlists = BTreeSet::new();
    for (position, record) in records[at + 1..].iter().enumerate() {
        if record.unterminated {
            sheet.unreadable.push(Unreadable {
                line: record.line,
                why: Why::UnclosedQuote,
            });
            continue;
        }
        let Some(entry) = recording(&layout, header, record, count(position)) else {
            sheet.unreadable.push(Unreadable {
                line: record.line,
                why: Why::NoTitle,
            });
            continue;
        };
        if let Some(name) = layout.playlist.and_then(|at| cell(record, at)) {
            playlists.insert(name.to_owned());
        }
        sheet.entries.push(entry);
    }
    if playlists.len() == 1 {
        sheet.name = playlists.pop_first();
    }
    Ok(sheet)
}

/// One row read with `layout`, or `None` when it has neither a title nor a playable id.
fn recording(
    layout: &Layout,
    header: &[String],
    record: &Record,
    position: u32,
) -> Option<SourceRecording> {
    let text = |at: Option<usize>| at.and_then(|at| cell(record, at)).map(str::to_owned);
    let ids: Vec<RecordingId> = layout
        .ids
        .iter()
        .filter_map(|ids| match *ids {
            Ids::Linked(at) => cells::linked(cell(record, at)?),
            Ids::Bare(at, kind) => cells::bare(cell(record, at)?, kind),
            Ids::ByPlatform { id, platform } => {
                cells::bare(cell(record, id)?, cells::platform(cell(record, platform)?)?)
            }
        })
        .collect();
    // an id Musicat plays wins over one it does not, whichever column comes first
    let id = ids
        .iter()
        .find(|id| id.native().is_some())
        .or_else(|| ids.first())
        .cloned();
    let native = id.as_ref().and_then(|id| id.native());
    let title = text(layout.title).unwrap_or_default();
    if title.is_empty() && native.is_none() {
        return None;
    }
    let mut entry = SourceRecording::new(position, title);
    entry.artists = match &layout.artists {
        Artists::Missing => Vec::new(),
        Artists::Joined(at, join) => cell(record, *at)
            .map(|names| cells::credits(names, *join))
            .unwrap_or_default(),
        Artists::Numbered(columns) => columns
            .iter()
            .filter_map(|at| cell(record, *at))
            .flat_map(|name| cells::credits(name, Join::Whole))
            .collect(),
    };
    entry.album = text(layout.album);
    entry.album_artist = layout.album_artist.and_then(|(at, join)| {
        let names: Vec<String> = cells::credits(cell(record, at)?, join)
            .into_iter()
            .map(|credit| credit.name)
            .collect();
        Some(names.join(", "))
    });
    entry.duration = layout
        .duration
        .and_then(|(at, unit)| cells::duration(cell(record, at)?, unit));
    entry.year = layout.year.and_then(|at| cells::year(cell(record, at)?));
    entry.isrc = layout.isrc.and_then(|at| Isrc::new(cell(record, at)?));
    entry.explicit = layout
        .explicit
        .and_then(|at| cell(record, at))
        .map(cells::explicit)
        .unwrap_or_default();
    entry.artwork = text(layout.artwork);
    entry.link = layout
        .link
        .into_iter()
        .chain(layout.ids.iter().filter_map(|ids| match ids {
            Ids::Linked(at) => Some(*at),
            Ids::Bare(..) | Ids::ByPlatform { .. } => None,
        }))
        .filter_map(|at| cell(record, at))
        .find(|cell| {
            music::link::address(cell).is_some_and(|url| matches!(url.scheme(), "http" | "https"))
        })
        .map(str::to_owned);
    entry.native = native;
    entry.id = id;
    entry.raw = record
        .cells
        .iter()
        .enumerate()
        .map(|(at, value)| {
            let name = header.get(at).cloned().unwrap_or_default();
            (name, value.clone())
        })
        .collect();
    Some(entry)
}

/// The trimmed text of a row's cell, `None` when it is missing or blank.
fn cell(record: &Record, at: usize) -> Option<&str> {
    record
        .cells
        .get(at)
        .map(|cell| cell.trim())
        .filter(|cell| !cell.is_empty())
}

/// A count of rows as stored, which no file comes near overflowing.
fn count(rows: usize) -> u32 {
    u32::try_from(rows).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::import::{Credit, Explicit, SourceKind};
    use music::{TrackId, YOUTUBE};

    use super::*;

    fn names(entry: &SourceRecording) -> Vec<&str> {
        entry
            .artists
            .iter()
            .map(|credit| credit.name.as_str())
            .collect()
    }

    fn secs(seconds: u64) -> Option<Duration> {
        Some(Duration::from_secs(seconds))
    }

    #[test]
    fn exportify_is_read_with_its_escaped_artists_and_milliseconds() {
        let text = "\"Track URI\",\"Track Name\",\"Artist URI(s)\",\"Artist Name(s)\",\"Album URI\",\
            \"Album Name\",\"Album Artist URI(s)\",\"Album Artist Name(s)\",\"Album Release Date\",\
            \"Album Image URL\",\"Disc Number\",\"Track Number\",\"Track Duration (ms)\",\
            \"Track Preview URL\",\"Explicit\",\"Popularity\",\"ISRC\",\"Added By\",\"Added At\"\n\
            \"spotify:track:0000000000000000000001\",\"Song One\",\"spotify:artist:a,spotify:artist:b\",\
            \"Tyler\\, The Creator,Guest Singer\",\"spotify:album:x\",\"First Album\",\"spotify:artist:a\",\
            \"Tyler\\, The Creator\",\"2017-07-21\",\"https://i.scdn.co/image/x\",\"1\",\"3\",\"201000\",\
            \"\",\"true\",\"50\",\"USAB11700001\",\"\",\"2024-01-01T00:00:00Z\"\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Exportify);
        let [song] = sheet.entries.as_slice() else {
            panic!("{sheet:?}");
        };
        assert_eq!(song.title, "Song One");
        assert_eq!(names(song), ["Tyler, The Creator", "Guest Singer"]);
        assert_eq!(song.album.as_deref(), Some("First Album"));
        assert_eq!(song.album_artist.as_deref(), Some("Tyler, The Creator"));
        assert_eq!(song.duration, Some(Duration::from_millis(201_000)));
        assert_eq!(song.year, Some(2017));
        assert_eq!(song.explicit, Explicit::Yes);
        assert_eq!(song.isrc.as_ref().map(Isrc::as_str), Some("USAB11700001"));
        assert_eq!(
            song.id,
            Some(RecordingId::new(
                SourceKind::Spotify,
                "0000000000000000000001"
            ))
        );
        assert_eq!(song.native, None);
        assert_eq!(song.raw.len(), 19);
        assert_eq!(sheet.completeness(), Completeness::Unknown);
    }

    #[test]
    fn later_and_older_exportify_headers_are_known() {
        let later = "Track URI,Track Name,Album Name,Artist Name(s),Release Date,Duration (ms),\
            Popularity,Explicit,Added By,Added At\n\
            spotify:track:0000000000000000000002,Song Two,Album,\"Duo A,Duo B\",2013-05-17,369626,\
            70,false,,\n";
        let sheet = read(later.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Exportify);
        assert_eq!(names(&sheet.entries[0]), ["Duo A", "Duo B"]);
        assert_eq!(sheet.entries[0].explicit, Explicit::No);
        assert_eq!(sheet.entries[0].year, Some(2013));

        let older = "Spotify ID,Artist IDs,Track Name,Album Name,Artist Name(s),Release Date,\
            Duration (ms),Popularity,Added By,Added At\n\
            0000000000000000000003,a,Song Three,Album,Solo,2001,180000,1,,\n";
        let sheet = read(older.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Exportify);
        assert_eq!(sheet.entries[0].duration, secs(180));
        assert_eq!(
            sheet.entries[0].id,
            Some(RecordingId::new(
                SourceKind::Spotify,
                "0000000000000000000003"
            ))
        );
    }

    #[test]
    fn translated_exportify_headers_are_read_by_position() {
        let text = "\"Titel-URI\",\"Titelname\",\"Künstler-URI(s)\",\"Künstlername(n)\",\"Album-URI\",\
            \"Albumname\",\"Albumkünstler-URI(s)\",\"Albumkünstlername(n)\",\"Erscheinungsdatum\",\
            \"Albumbild-URL\",\"Disc\",\"Titelnummer\",\"Dauer (ms)\",\"Vorschau\",\"Explizit\",\
            \"Beliebtheit\",\"ISRC\"\n\
            \"spotify:track:0000000000000000000004\",\"Lied\",\"spotify:artist:a\",\"Sängerin\",\"\",\
            \"Platte\",\"\",\"\",\"1999\",\"\",\"1\",\"1\",\"240000\",\"\",\"false\",\"1\",\"DEAB19900001\"\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Exportify);
        let song = &sheet.entries[0];
        assert_eq!(
            (song.title.as_str(), names(song)),
            ("Lied", vec!["Sängerin"])
        );
        assert_eq!(song.duration, secs(240));
        assert_eq!(song.album.as_deref(), Some("Platte"));
    }

    #[test]
    fn soundiiz_is_read_with_its_platform_ids_and_second_lengths() {
        let text = "\u{FEFF}title,artist,album,isrc,platform,trackId,duration,addedDate,addedBy,url\n\
            \"Song Four (feat. Guest)\",\"Lead, Guest\",\"Album\",USAB12200001,spotify,\
            0000000000000000000005,157s,\"2022-09-30 04:00\",,https://open.spotify.com/track/0000000000000000000005\n\
            \"Video Song\",\"Band\",\"\",,youtube,dQw4w9WgXcQ,212s,,,https://www.youtube.com/watch?v=dQw4w9WgXcQ\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Soundiiz);
        let [first, second] = sheet.entries.as_slice() else {
            panic!("{sheet:?}");
        };
        assert_eq!(names(first), ["Lead", "Guest"]);
        assert_eq!(first.duration, secs(157));
        assert_eq!(
            first.id,
            Some(RecordingId::new(
                SourceKind::Spotify,
                "0000000000000000000005"
            ))
        );
        assert_eq!(
            first.link.as_deref(),
            Some("https://open.spotify.com/track/0000000000000000000005")
        );
        assert_eq!(
            second.native,
            Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ"))
        );
        assert_eq!(second.position, 1);
    }

    #[test]
    fn tune_my_music_keeps_an_unknown_artist_cell_whole() {
        let text = "Track name,Artist name,Album,Playlist name,Type,ISRC,Spotify - id\n\
            Song Five,\"Tyler, The Creator\",Album,Road Trip,Favorite,,0000000000000000000006\n\
            Song Six,\"Earth, Wind & Fire\",Album,Road Trip,Favorite,USAB10000001,\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::TuneMyMusic);
        assert_eq!(sheet.name.as_deref(), Some("Road Trip"));
        assert_eq!(
            sheet.entries[0].artists,
            [Credit::primary("Tyler, The Creator")]
        );
        assert_eq!(
            sheet.entries[1].artists,
            [Credit::primary("Earth, Wind & Fire")]
        );
        assert_eq!(
            sheet.entries[0].id,
            Some(RecordingId::new(
                SourceKind::Spotify,
                "0000000000000000000006"
            ))
        );
    }

    #[test]
    fn takeout_songs_and_title_less_playlists_play_natively() {
        let library = "Video ID,Song Title,Album Title,Artist Name 1,Artist Name 2\n\
            dQw4w9WgXcQ,Song Seven,Album,Lead,Guest\n";
        let sheet = read(library.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Takeout);
        let song = &sheet.entries[0];
        assert_eq!(names(song), ["Lead", "Guest"]);
        assert_eq!(song.native, Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ")));

        let playlist = "Playlist Id,Channel Id,Time Created,Title\n\
            PL1,UC1,2020-01-01,Old Mix\n\
            \n\
            Video ID,Time Added\n\
            dQw4w9WgXcQ,2020-01-02\n\
            not-an-id,2020-01-03\n";
        let sheet = read(playlist.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Takeout);
        assert_eq!(sheet.entries.len(), 1);
        assert_eq!(sheet.entries[0].title, "");
        assert_eq!(
            sheet.unreadable,
            [Unreadable {
                line: 6,
                why: Why::NoTitle
            }]
        );
    }

    #[test]
    fn apple_music_text_is_read_from_utf16_with_tabs() {
        let text = "Name\tArtist\tComposer\tAlbum\tGrouping\tWork\tMovement Number\tMovement Count\t\
            Movement Name\tGenre\tSize\tTime\tDisc Number\tDisc Count\tTrack Number\tTrack Count\t\
            Year\tDate Modified\tDate Added\tBit Rate\tSample Rate\tVolume Adjustment\tKind\t\
            Equalizer\tComments\tPlays\tLast Played\tSkips\tLast Skipped\tMy Rating\tLocation\r\
            \"Heroes\"\tSimon & Garfunkel\t\tAlbum Été\t\t\t\t\t\tPop\t1\t371\t1\t1\t1\t1\t1977\t\t\t\
            \t\t\t\t\t\t\t\t\t\t\tMacintosh HD:Music:song.m4a\r";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend(unit.to_le_bytes());
        }
        let sheet = read(&bytes).unwrap();
        assert_eq!(sheet.format, Format::AppleText);
        let song = &sheet.entries[0];
        assert_eq!(song.title, "\"Heroes\"");
        assert_eq!(names(song), ["Simon & Garfunkel"]);
        assert_eq!(song.album.as_deref(), Some("Album Été"));
        assert_eq!((song.duration, song.year), (secs(371), Some(1977)));
    }

    #[test]
    fn an_unknown_file_is_read_through_column_names_and_cells() {
        let bytes = b"Title;Artist;Length;Where;Code\n\
            Beyonc\xE9 Song;Earth, Wind & Fire;3:25;https://youtu.be/dQw4w9WgXcQ;USAB10000002\n";
        let sheet = read(bytes).unwrap();
        assert_eq!(sheet.format, Format::Other);
        let song = &sheet.entries[0];
        assert_eq!(song.title, "Beyoncé Song");
        assert_eq!(names(song), ["Earth, Wind & Fire"]);
        assert_eq!(song.duration, secs(205));
        assert_eq!(song.native, Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ")));
        assert_eq!(song.isrc.as_ref().map(Isrc::as_str), Some("USAB10000002"));
    }

    #[test]
    fn unreadable_rows_are_counted_and_make_the_file_partial() {
        let text = "title,artist\nOne,A\n,B\nThree,C\n\"Four,D\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.entries.len(), 2);
        assert_eq!(sheet.entries[1].position, 2);
        assert_eq!(
            sheet.unreadable,
            [
                Unreadable {
                    line: 3,
                    why: Why::NoTitle
                },
                Unreadable {
                    line: 5,
                    why: Why::UnclosedQuote
                }
            ]
        );
        assert_eq!(
            sheet.completeness(),
            Completeness::Partial {
                read: 2,
                expected: Some(4),
                why: Shortfall::Unreadable
            }
        );
    }

    #[test]
    fn a_quote_opened_early_costs_one_row_not_the_file() {
        let mut text = String::from("title,artist\n\"Broken,A\n");
        for at in 0..500 {
            text.push_str(&format!("Song {at},Band\n"));
        }
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.entries.len(), 500);
        assert_eq!(
            sheet.completeness(),
            Completeness::Partial {
                read: 500,
                expected: Some(501),
                why: Shortfall::Unreadable
            }
        );
    }

    #[test]
    fn a_header_that_reads_is_never_replaced_by_a_track_row() {
        let text = "URL,Title,Artist\n\
            https://open.spotify.com/track/0000000000000000000011,Song One,Band\n\
            https://open.spotify.com/track/0000000000000000000012,Song Two,Band\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.format, Format::Other);
        let titles: Vec<&str> = sheet
            .entries
            .iter()
            .map(|entry| entry.title.as_str())
            .collect();
        assert_eq!(titles, ["Song One", "Song Two"]);
        assert!(sheet.unreadable.is_empty());
    }

    #[test]
    fn a_column_a_header_names_is_never_read_as_ids() {
        let text = "Title,Artist,Playlist Name\nSong,Band,Summer-2024\nOther,Band,Summer-2024\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.name.as_deref(), Some("Summer-2024"));
        assert!(
            sheet
                .entries
                .iter()
                .all(|entry| entry.native.is_none() && entry.id.is_none())
        );
    }

    #[test]
    fn a_header_below_a_line_without_delimiters_is_found() {
        let sheet = read(b"Road Trip\nTitle;Artist\nSong;Band\n").unwrap();
        assert_eq!(sheet.entries[0].title, "Song");
        assert_eq!(names(&sheet.entries[0]), ["Band"]);
    }

    #[test]
    fn a_spreadsheet_with_tune_my_music_names_keeps_its_other_columns() {
        let text = "Track Name,Artist Name,Duration (ms),Explicit\nSong,Band,180000,true\n";
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(sheet.entries[0].duration, secs(180));
        assert_eq!(sheet.entries[0].explicit, Explicit::Yes);
    }

    #[test]
    fn a_title_less_column_of_youtube_links_plays_natively() {
        let sheet = read(b"URL\nhttps://youtu.be/dQw4w9WgXcQ\n").unwrap();
        assert_eq!(
            sheet.entries[0].native,
            Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ"))
        );
        let spotify = b"URL\nhttps://open.spotify.com/track/0000000000000000000013\n";
        // a Spotify link alone names nothing Musicat plays
        assert!(read(spotify).map_or(true, |sheet| sheet.entries.is_empty()));
    }

    #[test]
    fn a_playable_link_below_many_unreadable_rows_is_found() {
        let mut text = String::from("URL\n");
        for _ in 0..60 {
            text.push_str("https://example.com/unknown\n");
        }
        text.push_str("https://youtu.be/dQw4w9WgXcQ\n");
        let sheet = read(text.as_bytes()).unwrap();
        assert_eq!(
            sheet.entries.last().and_then(|entry| entry.native.clone()),
            Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ"))
        );
    }

    #[test]
    fn a_playable_id_wins_over_an_earlier_column() {
        let text = "Title,Spotify ID,YouTube ID\n,0000000000000000000014,dQw4w9WgXcQ\n";
        let sheet = read(text.as_bytes()).unwrap();
        let [entry] = sheet.entries.as_slice() else {
            panic!("{sheet:?}");
        };
        assert_eq!(entry.native, Some(TrackId::outside(YOUTUBE, "dQw4w9WgXcQ")));
        assert_eq!(
            entry.id,
            Some(RecordingId::new(SourceKind::YouTube, "dQw4w9WgXcQ"))
        );
    }

    #[test]
    fn the_longest_length_a_cell_holds_still_makes_a_key() {
        let text = "Title,Artist,Length\nSong,Band,5124095576030431:00:15\n";
        let sheet = read(text.as_bytes()).unwrap();
        let entry = &sheet.entries[0];
        assert_eq!(entry.duration, secs(u64::MAX));
        assert!(!entry.keys().is_empty());
    }

    #[test]
    fn a_file_without_titles_is_refused() {
        assert_eq!(read(b""), Err(CsvError::Empty));
        assert_eq!(read(b"\n\n"), Err(CsvError::Empty));
        assert_eq!(read(b"foo,bar\n1,2\n"), Err(CsvError::NoTitles));
    }
}
