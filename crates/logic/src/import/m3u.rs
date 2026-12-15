//! M3U and M3U8 playlists brought in to a streaming playlist: each entry becomes a recording to
//! match from what its `#EXTINF` line says, or the song itself when it is the address of a song
//! of a service Musicat plays. A file on disk named with no text cannot be found in a catalog,
//! so it is reported rather than dropped; local playlists have an import of their own for those.

use music::import::links::{self as import_links, Pasted};
use music::import::{Credit, ListKind, RecordingId, SourceRecording};
use music::{link, playlist_file};

/// The recordings of one M3U file and the entries that could not be brought in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playlist {
    /// The name a `#PLAYLIST:` line gives.
    pub name: Option<String>,
    /// In the file's order, numbered from 0 among the recordings kept.
    pub entries: Vec<SourceRecording>,
    /// Entries that name a file on disk, or an address, with no title to look for.
    pub not_importable: usize,
}

/// The recordings `bytes`, an M3U or M3U8 file, names.
pub fn read(bytes: &[u8]) -> Playlist {
    let file = playlist_file::m3u(bytes);
    let mut entries = Vec::new();
    let mut not_importable = 0;
    for entry in file.entries {
        let position = entries.len() as u32;
        match recording(position, entry) {
            Some(recording) => entries.push(recording),
            None => not_importable += 1,
        }
    }
    Playlist {
        name: file.name,
        entries,
        not_importable,
    }
}

/// The recording one entry stands for: a playable song when it is the address of one, else the
/// artist, title, album and length its lines give. `None` when it gives no title to look for.
fn recording(position: u32, entry: playlist_file::Entry) -> Option<SourceRecording> {
    let native = match &entry.target {
        playlist_file::Target::Web(address) => native_song(address),
        _ => None,
    };
    let info = entry.info.filter(|info| !info.title.trim().is_empty());
    let title = match (&info, &native) {
        (Some(info), _) => info.title.trim().to_owned(),
        // a song Musicat plays needs no title to go in, so its id stands until it is read
        (None, Some((_, id))) => id.id.clone(),
        (None, None) => return None,
    };
    let mut recording = SourceRecording::new(position, title);
    if let Some(info) = &info {
        recording.artists = info
            .artist
            .iter()
            .map(|artist| Credit::primary(artist.trim()))
            .collect();
        recording.duration = info.duration;
        recording
            .raw
            .push(("EXTINF".to_owned(), info.display.clone()));
    }
    recording.album = entry.album.filter(|album| !album.trim().is_empty());
    if let playlist_file::Target::Web(address) = &entry.target {
        recording.link = Some(address.clone());
    }
    if let Some((song, id)) = native {
        recording.native = Some(song);
        recording.id = Some(id);
    }
    Some(recording)
}

/// The playable song a web address names, with its id in the service that issued it, when it
/// is a song of a service Musicat plays and its id alone says which. A SoundCloud address needs
/// its catalogue to say what it names, so it is matched by its text instead.
fn native_song(address: &str) -> Option<(music::TrackId, RecordingId)> {
    let url = link::address(address)?;
    let Pasted::Native(named) = import_links::read(&url)? else {
        return None;
    };
    if named.list != ListKind::Track {
        return None;
    }
    let song = named.kind.native(&named.id)?;
    Some((song, RecordingId::new(named.kind, named.id)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::import::SourceKind;

    use super::*;

    #[test]
    fn entries_become_songs_to_match_songs_to_keep_or_a_count_of_what_cannot_come() {
        let file = "#EXTM3U\n\
            #PLAYLIST:Road trip\n\
            #EXTINF:354,Queen - Bohemian Rhapsody\n\
            C:\\Music\\Queen\\Bohemian Rhapsody.mp3\n\
            #EXTINF:-1,Rick Astley - Never Gonna Give You Up\n\
            https://music.youtube.com/watch?v=dQw4w9WgXcQ\n\
            https://youtu.be/kJQP7kiw5Fk\n\
            #EXTINF:200,Daft Punk - One More Time\n\
            https://soundcloud.com/daftpunk/one-more-time\n\
            /home/me/Music/untitled.flac\n\
            https://example.com/stream\n";
        let playlist = read(file.as_bytes());
        assert_eq!(playlist.name.as_deref(), Some("Road trip"));
        assert_eq!(playlist.not_importable, 2);
        let [queen, rick, despacito, daft] = playlist.entries.as_slice() else {
            panic!("four entries are kept: {:?}", playlist.entries);
        };

        // a file on disk with an EXTINF line is looked for by its artist, title and length
        assert_eq!(queen.position, 0);
        assert_eq!(queen.title, "Bohemian Rhapsody");
        assert_eq!(queen.primary(), Some("Queen"));
        assert_eq!(queen.duration, Some(Duration::from_secs(354)));
        assert_eq!(queen.native, None);

        // a YouTube address is the song itself, with or without a line about it
        let video = |id: &str| Some(music::TrackId::outside(music::YOUTUBE, id));
        assert_eq!(rick.native, video("dQw4w9WgXcQ"));
        assert_eq!(rick.title, "Never Gonna Give You Up");
        assert_eq!(rick.duration, None);
        assert_eq!(
            rick.id,
            Some(RecordingId::new(SourceKind::YouTubeMusic, "dQw4w9WgXcQ"))
        );
        assert_eq!(despacito.native, video("kJQP7kiw5Fk"));
        assert_eq!(despacito.position, 2);

        // a SoundCloud address is matched by its text and keeps the address
        assert_eq!(daft.native, None);
        assert_eq!(daft.title, "One More Time");
        assert_eq!(
            daft.link.as_deref(),
            Some("https://soundcloud.com/daftpunk/one-more-time")
        );
    }
}
