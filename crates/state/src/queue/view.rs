//! The active queue exposed to consumers, independent of where playback happens.

use gpui::{App, Entity};
use music::Track;

use crate::{Devices, Elsewhere, Origin, Queue, QueueKind, QueuePosition, QueueSections};

/// A cheap handle to the active play order. Only requested tracks are copied from the local
/// queue or remote metadata cache, never the whole playlist.
#[derive(Clone)]
pub struct QueueView {
    source: Source,
    pub sections: QueueSections,
    pub playing: bool,
}

#[derive(Clone)]
enum Source {
    Local(Entity<Queue>),
    Remote(Entity<Devices>),
}

/// A specific occurrence selected from another device's queue.
#[derive(Clone)]
pub struct RemoteQueuePick {
    pub(crate) device: String,
    pub(crate) track: music::connect::QueuedTrack,
    pub(crate) forward: bool,
    pub(crate) context: Option<music::connect::Collection>,
}

impl QueueView {
    pub(crate) fn new(
        queue: Entity<Queue>,
        remote: Option<(Entity<Devices>, Elsewhere)>,
        playing: bool,
        cx: &App,
    ) -> Self {
        let (source, sections, playing) = match remote {
            Some((devices, remote)) => {
                let sections = devices.read(cx).queue_sections();
                (Source::Remote(devices), sections, remote.state.playing)
            }
            None => {
                let sections = queue.read(cx).sections.clone();
                (Source::Local(queue), sections, playing)
            }
        };
        Self {
            source,
            sections,
            playing,
        }
    }

    /// Compare the original local listing or the rows the remote device reports.
    pub fn matches_listing<'a>(&self, tracks: impl Iterator<Item = &'a Track>, cx: &App) -> bool {
        match &self.source {
            Source::Local(queue) => queue.read(cx).matches_listing(tracks),
            Source::Remote(devices) => devices
                .read(cx)
                .steered()
                .is_some_and(|remote| remote_matches(&remote.state, tracks)),
        }
    }

    pub fn editable(&self) -> bool {
        matches!(self.source, Source::Local(_))
    }

    /// Remote queues are read-only; zero is never used to authorize an edit there.
    pub fn revision(&self, cx: &App) -> u64 {
        match &self.source {
            Source::Local(queue) => queue.read(cx).revision(),
            Source::Remote(_) => 0,
        }
    }

    pub fn origin(&self, cx: &App) -> Option<Origin> {
        match &self.source {
            Source::Local(queue) => queue.read(cx).origin().cloned(),
            Source::Remote(devices) => devices.read(cx).origin(cx),
        }
    }

    /// Why the track at `position` is in the queue, when the source knows. A queue steered
    /// on another device only says so for its upcoming tracks.
    pub fn kind(&self, position: QueuePosition, cx: &App) -> Option<QueueKind> {
        match &self.source {
            Source::Local(queue) => queue.read(cx).kind(position),
            Source::Remote(_) => self.sections.kind(position),
        }
    }

    pub fn remote_pick(&self, position: QueuePosition, cx: &App) -> Option<RemoteQueuePick> {
        match &self.source {
            Source::Remote(devices) => devices.read(cx).queue_jump(position),
            Source::Local(_) => None,
        }
    }

    /// Uses the occurrence identity from the queue being shown.
    pub fn uid(&self, position: QueuePosition, cx: &App) -> Option<String> {
        match &self.source {
            Source::Local(queue) => queue.read(cx).uid(position).map(str::to_owned),
            Source::Remote(devices) => devices.read(cx).queue_uid(position),
        }
    }

    /// Whether the provider mixed the song at `position` in as a recommendation.
    pub fn recommended(&self, position: QueuePosition, cx: &App) -> bool {
        match &self.source {
            Source::Local(queue) => queue.read(cx).recommended(position),
            Source::Remote(devices) => devices.read(cx).queue_recommended(position),
        }
    }

    pub fn track(&self, position: QueuePosition, cx: &App) -> Option<Track> {
        match &self.source {
            Source::Local(queue) => {
                let queue = queue.read(cx);
                match position {
                    QueuePosition::Past(at) => queue.past().nth(at),
                    QueuePosition::Current => queue.current(),
                    QueuePosition::Upcoming(at) => queue.upcoming().nth(at),
                }
                .cloned()
            }
            Source::Remote(devices) => devices.read(cx).queue_tracks(position),
        }
    }
}

/// Match the current occurrence and its neighbors, ignoring hand additions and suggestions.
/// Earlier history may include a previous queue, so compare just the required suffix of it.
fn remote_matches<'a>(
    state: &music::connect::Snapshot,
    tracks: impl Iterator<Item = &'a Track>,
) -> bool {
    let Some(current) = &state.track else {
        return false;
    };
    let context =
        |row: &&music::connect::QueuedTrack| !row.queued && !row.suggested && !row.recommended;
    if !context(&current) {
        return false;
    }
    // A cast can shuffle the handed songs without reporting a shuffle flag. Compare
    // occurrences, not their positions, and stop at the size of the reported window.
    let limit = state.previous.len() + state.upcoming.len() + 1;
    let Some(mut listed) = tracks
        .take(limit + 1)
        .map(Track::provider_id)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    if listed.len() > limit {
        return false;
    }
    let mut remote: Vec<_> = state
        .previous
        .iter()
        .filter(context)
        .map(|row| row.id.as_str())
        .collect();
    let past = remote.len();
    remote.push(&current.id);
    remote.extend(
        state
            .upcoming
            .iter()
            .filter(context)
            .map(|row| row.id.as_str()),
    );
    // Only an ordered match can establish where an older queue ends. Sorting a
    // partial history would let an extra occurrence disappear into that queue.
    if remote.len() != listed.len() {
        return remote.len() <= past + listed.len() && remote.ends_with(&listed);
    }
    if remote == listed {
        return true;
    }
    listed.sort_unstable();
    remote.sort_unstable();
    listed == remote
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::{
        TrackId,
        connect::{QueuedTrack, Snapshot},
    };

    fn song(id: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            ..Default::default()
        }
    }

    #[test]
    fn resume_a_matching_cast_with_manual_additions_but_not_the_unfiltered_album() {
        let favorites = [song("a"), song("c")];
        let mut state = Snapshot {
            track: Some(QueuedTrack::new("a".into(), false)),
            upcoming: vec![
                QueuedTrack::new("b".into(), true),
                QueuedTrack::new("c".into(), false),
            ],
            ..Default::default()
        };
        assert!(remote_matches(&state, favorites.iter()));
        state.upcoming[0].queued = false;
        assert!(!remote_matches(&state, favorites.iter()));
    }

    #[test]
    fn a_shuffled_cast_matches_the_same_favorites_with_the_same_counts() {
        let mut state = Snapshot {
            track: Some(QueuedTrack::new("c".into(), false)),
            upcoming: vec![QueuedTrack::new("a".into(), false)],
            ..Default::default()
        };
        for playing in [false, true] {
            state.playing = playing;
            assert!(remote_matches(&state, [song("a"), song("c")].iter()));
        }
        state.upcoming.push(QueuedTrack::new("c".into(), false));
        assert!(remote_matches(
            &state,
            [song("a"), song("c"), song("c")].iter()
        ));
        assert!(!remote_matches(
            &state,
            [song("a"), song("a"), song("c")].iter()
        ));
    }

    #[test]
    fn a_cast_midway_through_a_listing_preserves_repeated_occurrences() {
        let state = Snapshot {
            previous: vec![
                QueuedTrack::new("past".into(), false),
                QueuedTrack::new("a".into(), false),
            ],
            track: Some(QueuedTrack::new("c".into(), false)),
            upcoming: vec![QueuedTrack::new("a".into(), false)],
            ..Default::default()
        };
        assert!(remote_matches(
            &state,
            [song("a"), song("c"), song("a")].iter()
        ));
        assert!(!remote_matches(&state, [song("a"), song("c")].iter()));
        assert!(!remote_matches(
            &state,
            [song("b"), song("c"), song("a")].iter()
        ));
    }
}
