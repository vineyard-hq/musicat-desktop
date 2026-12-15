//! M3U and M3U8 playlists brought in to a streaming playlist: each entry becomes a recording to
//! match from what its `#EXTINF` line says, or the song itself when it is the address of a song
//! of a service Musicat plays. Such a song takes its title, artist, length and cover from its
//! service when the import looks it up by id, never from the `#EXTINF` line above it, which may
//! name another song. A file on disk named with no text cannot be found in a catalog, so it is
//! counted apart rather than dropped; local playlists have an import of their own for those. An
//! `#EXTINF` line no entry follows, and an address that names nothing to look for, are counted
//! as rows that could not be read, and a second address of the same song as a repeat.

use music::import::links as import_links;
use music::import::{Credit, RecordingId, SourceRecording};
use music::{link, playlist_file};

/// The recordings of one M3U file and the entries that could not be brought in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playlist {
    /// The name a `#PLAYLIST:` line gives.
    pub name: Option<String>,
    /// In the file's order, numbered from 0 among the recordings kept. A repeat of a song is
    /// kept in its place too, and counted in `repeats`.
    pub entries: Vec<SourceRecording>,
    /// Entries that name a file on the computer with no title to look for.
    pub local: usize,
    /// Entries that could not be read: an address with no title that names no song Musicat
    /// plays, and an `#EXTINF` line no entry follows.
    pub unreadable: usize,
    /// Entries among `entries` that name the same song of a service Musicat plays as an entry
    /// before them.
    pub repeats: usize,
}

/// The recordings `bytes`, an M3U or M3U8 file, names.
pub fn read(bytes: &[u8]) -> Playlist {
    let file = playlist_file::m3u(bytes);
    let mut playlist = Playlist {
        name: file.name,
        entries: Vec::new(),
        local: 0,
        unreadable: file.orphans,
        repeats: 0,
    };
    let mut seen = std::collections::HashSet::new();
    for entry in file.entries {
        let position = playlist.entries.len() as u32;
        let on_disk = !matches!(entry.target, playlist_file::Target::Web(_));
        match recording(position, entry) {
            Some(recording) => {
                if let Some(song) = &recording.native
                    && !seen.insert(song.clone())
                {
                    playlist.repeats += 1;
                }
                playlist.entries.push(recording);
            }
            None if on_disk => playlist.local += 1,
            None => playlist.unreadable += 1,
        }
    }
    playlist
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
        // a song Musicat plays is read by its id, so its id stands until the import looks it up
        (_, Some((_, id))) => id.id.clone(),
        (Some(info), None) => info.title.trim().to_owned(),
        (None, None) => return None,
    };
    let mut recording = SourceRecording::new(position, title);
    if let Some(info) = &info {
        // the line above an address may name another song, so it only describes a file's
        if native.is_none() {
            recording.artists = info
                .artist
                .iter()
                .map(|artist| Credit::primary(artist.trim()))
                .collect();
            recording.duration = info.duration;
        }
        recording
            .raw
            .push(("EXTINF".to_owned(), info.display.clone()));
    }
    if native.is_none() {
        recording.album = entry.album.filter(|album| !album.trim().is_empty());
    }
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
    // one line is one song, so a watch link that also names its list is still that video
    let named = import_links::song(&url)?;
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
            #EXTINF:225,a-ha - Take On Me\n\
            https://music.youtube.com/watch?v=dQw4w9WgXcQ\n\
            https://youtu.be/kJQP7kiw5Fk\n\
            #EXTINF:200,Daft Punk - One More Time\n\
            https://soundcloud.com/daftpunk/one-more-time\n\
            /home/me/Music/untitled.flac\n\
            https://example.com/stream\n\
            https://youtu.be/dQw4w9WgXcQ\n\
            https://www.youtube.com/watch?v=kJQP7kiw5Fk&list=PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG\n\
            #EXTINF:180,Nobody - Line With No Entry\n\
            #EXTINF:181,Nobody - Another Line\n";
        let playlist = read(file.as_bytes());
        assert_eq!(playlist.name.as_deref(), Some("Road trip"));
        // a file on the computer, apart from what could not be read: a bare address of no
        // song and two lines no entry followed
        assert_eq!(playlist.local, 1);
        assert_eq!(playlist.unreadable, 3);
        assert_eq!(playlist.repeats, 2);
        let [queen, rick, despacito, daft, again, listed] = playlist.entries.as_slice() else {
            panic!("six entries are kept: {:?}", playlist.entries);
        };

        // a file on disk with an EXTINF line is looked for by its artist, title and length
        assert_eq!(queen.position, 0);
        assert_eq!(queen.title, "Bohemian Rhapsody");
        assert_eq!(queen.primary(), Some("Queen"));
        assert_eq!(queen.duration, Some(Duration::from_secs(354)));
        assert_eq!(queen.native, None);

        // a YouTube address is the song itself, and the line above it, naming another song,
        // gives it nothing: the import reads the song by its id
        let video = |id: &str| Some(music::TrackId::outside(music::YOUTUBE, id));
        assert_eq!(rick.native, video("dQw4w9WgXcQ"));
        assert_eq!(rick.title, "dQw4w9WgXcQ");
        assert_eq!(rick.primary(), None);
        assert_eq!(rick.duration, None);
        assert_eq!(
            rick.id,
            Some(RecordingId::new(SourceKind::YouTubeMusic, "dQw4w9WgXcQ"))
        );
        assert_eq!(despacito.native, video("kJQP7kiw5Fk"));
        assert_eq!(despacito.position, 2);
        // the second address of the same song is kept in its place and counted as a repeat
        assert_eq!(again.native, rick.native);
        // a watch link that also names its list is still the one video
        assert_eq!(listed.native, despacito.native);

        // a SoundCloud address is matched by its text and keeps the address
        assert_eq!(daft.native, None);
        assert_eq!(daft.title, "One More Time");
        assert_eq!(
            daft.link.as_deref(),
            Some("https://soundcloud.com/daftpunk/one-more-time")
        );
    }
}
