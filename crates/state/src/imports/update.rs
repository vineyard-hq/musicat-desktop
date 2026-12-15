//! What an update of a list owes to the imports of it before: a row an earlier import already
//! decided keeps that decision rather than being matched again, which could land on another copy
//! of the same recording, and a song the playlist already holds is never written twice. A song
//! that only looks like one the playlist holds, by its title, artists and length, may be another
//! recording, such as an edit or a re-recording, so the listener decides it.

use std::collections::HashSet;
use std::time::Duration;

use music::import::{SourceKey, SourceRecording};
use music::{Track, TrackId, text};

use super::{Entry, EntryOutcome};

/// How far apart two copies' lengths may be for them to be one recording.
const SAME_LENGTH: Duration = Duration::from_secs(3);

/// A song an earlier import into the same playlist decided to put in, with the row it came from
/// and whether it went in.
#[derive(Clone, Debug)]
pub(super) struct Kept {
    pub original: SourceRecording,
    pub pick: Track,
    pub written: bool,
}

/// Whether the playlist a job fills holds a song already, as earlier imports put it there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Held {
    No,
    /// The very song, by its membership key.
    Same,
    /// Another song with the same title and artists and nearly the same length, which may be
    /// the same recording or a different one with the same name. It is neither added nor left
    /// out without the listener.
    Lookalike,
}

/// The songs earlier imports put into the playlist a job fills, read before the job decides
/// anything. Empty for a new playlist.
#[derive(Default)]
pub(super) struct Before {
    kept: Vec<Kept>,
    /// The membership keys of the songs that went in.
    written: HashSet<TrackId>,
}

impl Before {
    /// What `kept` says, with each id read as a membership key by `key`.
    pub fn new(kept: Vec<Kept>, key: impl Fn(&TrackId) -> TrackId) -> Self {
        let written = kept
            .iter()
            .filter(|kept| kept.written)
            .filter_map(|kept| kept.pick.id.as_ref())
            .map(key)
            .collect();
        Self { kept, written }
    }

    /// Whether the playlist holds `track` already from an earlier import: the very song, by its
    /// membership key `id`, or a song that looks like it, such as the single beside the album
    /// track, or an edit with the same name.
    pub fn holds(&self, track: &Track, id: &TrackId) -> Held {
        if self.written.contains(id) {
            return Held::Same;
        }
        let alike = self
            .kept
            .iter()
            .filter(|kept| kept.written)
            .any(|kept| same_recording(&kept.pick, track));
        match alike {
            true => Held::Lookalike,
            false => Held::No,
        }
    }

    /// Gives every pending entry that is a row an earlier import already decided that import's
    /// song: in the playlist already, it is earlier; still to go in, it goes in as that song,
    /// which the writer finds in the playlist when a stopped run put it there unrecorded. The
    /// entries changed, to be saved.
    pub fn carry(&self, entries: &mut [Entry], matcher: u32) -> Vec<Entry> {
        let mut changed = Vec::new();
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.outcome == EntryOutcome::Pending)
        {
            let Some(kept) = self
                .kept
                .iter()
                .filter(|kept| same_row(&kept.original, &entry.original))
                // one that went in wins over one still waiting
                .max_by_key(|kept| kept.written)
            else {
                continue;
            };
            entry.pick = Some(kept.pick.clone());
            entry.matcher = Some(matcher);
            match kept.written {
                true => {
                    entry.outcome = EntryOutcome::Earlier;
                    entry.written = true;
                }
                false => entry.outcome = EntryOutcome::Confident,
            }
            changed.push(entry.clone());
        }
        changed
    }
}

/// Whether two rows of a list are the same row read again: the same id when the source names
/// one, else the same ISRC or the same title, main artist, length and explicit flag. Two rows
/// whose ISRCs differ are two recordings, however alike their text, and even under one id, as a
/// service that swapped the recording behind a track keeps its id.
fn same_row(one: &SourceRecording, other: &SourceRecording) -> bool {
    if let (Some(isrc), Some(other)) = (&one.isrc, &other.isrc)
        && isrc != other
    {
        return false;
    }
    match (&one.id, &other.id) {
        (Some(one), Some(other)) => one == other,
        (None, None) => {
            let keys = other.keys();
            one.keys().iter().any(|key| {
                matches!(key, SourceKey::Isrc(_) | SourceKey::Text { .. }) && keys.contains(key)
            })
        }
        _ => false,
    }
}

/// Whether two catalog songs look like copies of one recording: the same title and artists, and
/// lengths within [`SAME_LENGTH`].
fn same_recording(one: &Track, other: &Track) -> bool {
    let title = text::key(&one.name);
    !title.is_empty()
        && title == text::key(&other.name)
        && text::key(&one.artists) == text::key(&other.artists)
        && !one.duration.is_zero()
        && one.duration.abs_diff(other.duration) <= SAME_LENGTH
}

#[cfg(test)]
mod tests {
    use music::import::Credit;

    use super::*;

    fn row(position: u32, title: &str, artist: &str) -> SourceRecording {
        let mut row = SourceRecording::new(position, title);
        row.artists = vec![Credit::primary(artist)];
        row.duration = Some(Duration::from_secs(242));
        if title.starts_with("Viva") {
            row.isrc = music::import::Isrc::new("GBAYE0800265");
        }
        row
    }

    fn track(id: &str, name: &str, artist: &str, seconds: u64) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            artists: artist.into(),
            duration: Duration::from_secs(seconds),
            playable: true,
            ..Track::default()
        }
    }

    fn pending(original: SourceRecording) -> Entry {
        Entry::pending(original, None)
    }

    /// The third VM run: an import stopped after writing the album's "Viva La Vida", and the
    /// update of the same file then matched that row to the single.
    #[test]
    fn a_row_an_earlier_import_put_in_is_never_matched_again() {
        let album = track("album", "Viva La Vida", "Coldplay", 242);
        let before = Before::new(
            vec![Kept {
                original: row(5, "Viva La Vida", "Coldplay"),
                pick: album.clone(),
                written: true,
            }],
            TrackId::clone,
        );
        let mut entries = vec![
            pending(row(5, "Viva La Vida", "Coldplay")),
            pending(row(6, "Believer", "Imagine Dragons")),
        ];
        let changed = before.carry(&mut entries, 8);
        assert_eq!(changed.len(), 1);
        assert_eq!(entries[0].outcome, EntryOutcome::Earlier);
        assert!(entries[0].written);
        assert_eq!(entries[0].pick.as_ref(), Some(&album));
        // a row the earlier import never decided is matched as any other
        assert_eq!(entries[1].outcome, EntryOutcome::Pending);
        // the very song is held, under its own id
        assert_eq!(before.holds(&album, album.id.as_ref().unwrap()), Held::Same);
        // the single, or an edit with the same name, only looks like it: the listener decides
        let single = track("single", "Viva La Vida", "Coldplay", 241);
        assert_eq!(
            before.holds(&single, single.id.as_ref().unwrap()),
            Held::Lookalike
        );
        let other = track("live", "Viva La Vida (Live)", "Coldplay", 260);
        assert_eq!(before.holds(&other, other.id.as_ref().unwrap()), Held::No);
        let namesake = track("one", "One", "Metallica", 242);
        assert_eq!(
            before.holds(&namesake, namesake.id.as_ref().unwrap()),
            Held::No
        );
    }

    #[test]
    fn a_row_a_stopped_import_decided_but_did_not_record_goes_in_as_that_song() {
        let album = track("album", "Viva La Vida", "Coldplay", 242);
        let before = Before::new(
            vec![Kept {
                original: row(5, "Viva La Vida", "Coldplay"),
                pick: album.clone(),
                written: false,
            }],
            TrackId::clone,
        );
        let mut entries = vec![pending(row(5, "Viva La Vida", "Coldplay"))];
        before.carry(&mut entries, 8);
        assert_eq!(entries[0].outcome, EntryOutcome::Confident);
        assert!(!entries[0].written);
        assert_eq!(entries[0].pick.as_ref(), Some(&album));
        // a song not written is not one the playlist holds
        assert_eq!(before.holds(&album, album.id.as_ref().unwrap()), Held::No);
    }

    #[test]
    fn rows_are_the_same_by_id_or_else_by_isrc_or_text() {
        let one = row(0, "One", "U2");
        let mut other = row(3, "One", "Metallica");
        other.isrc = None;
        assert!(same_row(&one, &row(9, "One", "U2")));
        assert!(!same_row(&one, &other));
        let mut named = one.clone();
        named.id = Some(music::import::RecordingId::new(
            music::import::SourceKind::Spotify,
            "a",
        ));
        assert!(!same_row(&one, &named));
        // the same text but another ISRC, as a remaster beside the original can be
        let mut remaster = row(9, "Viva La Vida", "Coldplay");
        remaster.isrc = music::import::Isrc::new("GBAYE0800999");
        assert!(same_row(
            &row(5, "Viva La Vida", "Coldplay"),
            &row(1, "Viva La Vida", "Coldplay")
        ));
        assert!(!same_row(&row(5, "Viva La Vida", "Coldplay"), &remaster));
        let mut again = named.clone();
        again.title = "One (2017 Remaster)".to_owned();
        assert!(same_row(&named, &again));
    }

    /// An update whose row keeps its source id while the service swapped the recording behind
    /// it, so its ISRC changed: the earlier pick is not carried over.
    #[test]
    fn a_row_under_the_same_id_with_another_isrc_is_matched_again() {
        let id = music::import::RecordingId::new(music::import::SourceKind::Spotify, "a");
        let mut old = row(5, "Viva La Vida", "Coldplay");
        old.id = Some(id.clone());
        let mut swapped = old.clone();
        swapped.isrc = music::import::Isrc::new("GBAYE0800999");
        assert!(!same_row(&old, &swapped));
        let before = Before::new(
            vec![Kept {
                original: old.clone(),
                pick: track("album", "Viva La Vida", "Coldplay", 242),
                written: true,
            }],
            TrackId::clone,
        );
        let mut entries = vec![pending(swapped), pending(old.clone())];
        let changed = before.carry(&mut entries, 8);
        assert_eq!(changed.len(), 1);
        assert_eq!(entries[0].outcome, EntryOutcome::Pending);
        assert!(entries[0].pick.is_none());
        // the same id and ISRC, or an ISRC on one side only, still carries the pick
        assert_eq!(entries[1].outcome, EntryOutcome::Earlier);
        let mut unnamed = old.clone();
        unnamed.isrc = None;
        assert!(same_row(&old, &unnamed));
    }
}
