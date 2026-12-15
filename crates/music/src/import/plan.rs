//! The arithmetic of saving an import: how much of the list to write next, where a song goes
//! among the songs already written, which entries repeat an earlier one, how a list too long for
//! one playlist is split, and what a playlist read back says was written already. Nothing here
//! asks the network.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;
use std::time::Duration;

use super::Completeness;
use super::Shortfall;

/// How many songs each write of an import carries, in order: a small first write so the
/// playlist is listenable within seconds, then growing ones so a long list takes few writes.
/// Every write after the last of these carries [`LAST_BATCH`].
const BATCHES: [usize; 5] = [25, 50, 100, 200, 400];
/// The most songs one write of an import carries.
const LAST_BATCH: usize = 500;
/// How long the first write waits for its batch to fill before going with what it has.
const FIRST_WAIT: Duration = Duration::from_secs(10);
/// How long every later write waits after the one before it, unless the list is all decided.
const WRITE_GAP: Duration = Duration::from_secs(15);
/// How many written neighbours on each side a placed song carries as anchors.
const ANCHORS: usize = 3;

/// The songs written on each side of a source position, closest first, so a song resolved later
/// lands beside the nearest neighbour that is still in the playlist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Anchors<T> {
    pub after: Vec<T>,
    pub before: Vec<T>,
}

/// Whether one entry is the first of its song or repeats an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occurrence {
    First,
    /// The same song as the entry at this earlier position.
    Repeat {
        of: u32,
    },
}

/// How many songs the write after `written` earlier writes carries.
pub fn batch(written: usize) -> usize {
    BATCHES.get(written).copied().unwrap_or(LAST_BATCH)
}

/// Whether a write is due: `ready` decided songs wait to be written, `written` writes went
/// before, the last one `since` ago (or since the job started), and `settled` says nothing is
/// left to decide, when the rest goes at once.
pub fn due(ready: usize, written: usize, since: Duration, settled: bool) -> bool {
    if ready == 0 {
        return false;
    }
    if settled {
        return true;
    }
    let wait = match written {
        0 => FIRST_WAIT,
        _ => WRITE_GAP,
    };
    ready >= batch(written) || since >= wait
}

/// Where the song at source `position` goes among `written`, the songs already written with
/// their source positions in source order: the nearest earlier ones closest first, and the
/// nearest later ones closest first.
pub fn anchors<T: Clone>(written: &[(u32, T)], position: u32) -> Anchors<T> {
    let split = written.partition_point(|(at, _)| *at < position);
    let after = written[..split]
        .iter()
        .rev()
        .take(ANCHORS)
        .map(|(_, song)| song.clone())
        .collect();
    let before = written[split..]
        .iter()
        .filter(|(at, _)| *at != position)
        .take(ANCHORS)
        .map(|(_, song)| song.clone())
        .collect();
    Anchors { after, before }
}

/// Marks each entry as the first of its song or a repeat of an earlier entry, given each
/// entry's position and the key two copies of one song share. Entries without a key, such as an
/// unavailable one, are always first.
pub fn occurrences<K: Eq + Hash>(
    entries: impl IntoIterator<Item = (u32, Option<K>)>,
) -> Vec<(u32, Occurrence)> {
    let mut first: HashMap<K, u32> = HashMap::new();
    entries
        .into_iter()
        .map(|(position, key)| {
            let occurrence = match key {
                Some(key) => match first.get(&key) {
                    Some(of) => Occurrence::Repeat { of: *of },
                    None => {
                        first.insert(key, position);
                        Occurrence::First
                    }
                },
                None => Occurrence::First,
            };
            (position, occurrence)
        })
        .collect()
}

/// The source positions each playlist of an import holds, when `entries` recordings go into
/// playlists of at most `limit` songs each. A list that fits is one part.
pub fn parts(entries: u32, limit: usize) -> Vec<Range<u32>> {
    let limit = u32::try_from(limit.max(1)).unwrap_or(u32::MAX);
    // an empty list still makes one playlist
    (0..entries.div_ceil(limit).max(1))
        .map(|part| part * limit..((part + 1) * limit).min(entries))
        .collect()
}

/// How much of a list was read, from what the source stated, what came back and why the read
/// stopped early when it did. A read that stopped early is partial whatever the source stated,
/// a complete read of a source that states nothing gives `Unknown`, and reading more than it
/// stated is whole.
pub fn completeness(expected: Option<u32>, read: u32, short: Option<Shortfall>) -> Completeness {
    match (expected, short) {
        (Some(expected), short) if read < expected => Completeness::Partial {
            read,
            expected: Some(expected),
            why: short.unwrap_or(Shortfall::PageFailed),
        },
        (expected, Some(why)) => Completeness::Partial {
            read,
            expected: expected.filter(|expected| *expected > read),
            why,
        },
        (Some(_), None) => Completeness::Whole,
        (None, None) => Completeness::Unknown,
    }
}

/// The positions among `wanted`, the songs an import means to write with their positions,
/// that the playlist already holds, given `held`, the keys of the songs it holds now. This is
/// how a resumed import learns what a write whose answer was lost did, so nothing goes in
/// twice.
pub fn written<K: Eq + Hash>(wanted: impl IntoIterator<Item = (u32, K)>, held: &[K]) -> Vec<u32> {
    let held: HashSet<&K> = held.iter().collect();
    wanted
        .into_iter()
        .filter(|(_, key)| held.contains(key))
        .map(|(position, _)| position)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_grow_and_wait_only_while_more_is_coming() {
        assert_eq!(
            (0..7).map(batch).collect::<Vec<_>>(),
            [25, 50, 100, 200, 400, 500, 500]
        );
        assert!(!due(0, 0, Duration::from_secs(60), true));
        assert!(!due(10, 0, Duration::from_secs(1), false));
        assert!(due(10, 0, FIRST_WAIT, false));
        assert!(due(25, 0, Duration::ZERO, false));
        assert!(!due(49, 1, Duration::from_secs(14), false));
        assert!(due(49, 1, WRITE_GAP, false));
        assert!(due(1, 3, Duration::ZERO, true));
    }

    #[test]
    fn anchors_are_the_nearest_written_neighbours_closest_first() {
        let written = [(0, "a"), (1, "b"), (2, "c"), (3, "d"), (7, "e"), (9, "f")];
        assert_eq!(
            anchors(&written, 5),
            Anchors {
                after: vec!["d", "c", "b"],
                before: vec!["e", "f"],
            }
        );
        assert_eq!(
            anchors(&written, 0),
            Anchors {
                after: vec![],
                before: vec!["b", "c", "d"],
            }
        );
        assert_eq!(
            anchors(&written, 12),
            Anchors {
                after: vec!["f", "e", "d"],
                before: vec![],
            }
        );
        assert_eq!(anchors::<&str>(&[], 4), Anchors::default());
    }

    #[test]
    fn a_repeat_points_at_the_first_place_of_its_song() {
        let marked = occurrences([
            (0, Some("x")),
            (1, Some("y")),
            (2, None),
            (3, Some("x")),
            (4, None),
            (5, Some("x")),
        ]);
        assert_eq!(
            marked,
            [
                (0, Occurrence::First),
                (1, Occurrence::First),
                (2, Occurrence::First),
                (3, Occurrence::Repeat { of: 0 }),
                (4, Occurrence::First),
                (5, Occurrence::Repeat { of: 0 }),
            ]
        );
    }

    #[test]
    fn a_long_list_splits_by_position_into_parts_that_fit() {
        // an empty list or one that fits makes one playlist
        assert_eq!(parts(0, 5000).len(), 1);
        assert_eq!(parts(0, 5000)[0], 0..0);
        assert_eq!(parts(5000, 5000).len(), 1);
        assert_eq!(parts(5000, 5000)[0], 0..5000);
        assert_eq!(parts(5001, 5000), [0..5000, 5000..5001]);
        assert_eq!(parts(12000, 5000), [0..5000, 5000..10000, 10000..12000]);
    }

    #[test]
    fn a_list_read_short_of_its_stated_length_is_partial() {
        assert_eq!(completeness(Some(150), 150, None), Completeness::Whole);
        assert_eq!(completeness(Some(150), 151, None), Completeness::Whole);
        assert_eq!(completeness(None, 12, None), Completeness::Unknown);
        assert_eq!(
            completeness(Some(150), 100, None),
            Completeness::Partial {
                read: 100,
                expected: Some(150),
                why: Shortfall::PageFailed,
            }
        );
    }

    #[test]
    fn a_read_that_stopped_early_is_never_whole() {
        // nothing stated how long the list is, so only the stop tells it was cut short
        assert_eq!(
            completeness(None, 200, Some(Shortfall::PageFailed)),
            Completeness::Partial {
                read: 200,
                expected: None,
                why: Shortfall::PageFailed,
            }
        );
        // a stated count the rows already reach does not make a cut read whole either
        assert_eq!(
            completeness(Some(200), 200, Some(Shortfall::SourceLimit)),
            Completeness::Partial {
                read: 200,
                expected: None,
                why: Shortfall::SourceLimit,
            }
        );
    }

    #[test]
    fn a_resumed_import_counts_what_the_playlist_already_holds() {
        let wanted = [(0, "a"), (1, "b"), (4, "c"), (5, "d")];
        assert_eq!(written(wanted, &["z", "c", "a"]), [0, 4]);
        assert!(written(wanted, &[]).is_empty());
    }
}
