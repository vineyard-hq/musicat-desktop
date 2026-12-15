//! This app's copy of the room, kept revision by revision from what the server sends, and the
//! commands that carry a change made here into it. Neither touches gpui, so the rules about how
//! a listener's edit becomes a command are tested on their own.

use std::collections::{HashMap, HashSet};

use music::{Track, TrackId};

use super::wire::{MAX_TRACKS, Op, State, WireTrack};

/// The room as the server last described it.
#[derive(Default)]
pub(crate) struct Mirror {
    revision: u64,
    current: Option<String>,
    playing: bool,
    position: u64,
    at: u64,
    queue: Vec<String>,
    context: Vec<String>,
    /// Every entry the lists name, as this app holds its song.
    entries: HashMap<String, Entry>,
}

/// One entry: the song, and the member who put it in the room.
#[derive(Clone)]
pub(crate) struct Entry {
    pub track: Track,
    pub by: Option<String>,
}

/// An update that does not follow the revision this app holds, so the room has to be read whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gap;

/// A room said to be whole that leaves out its queue or its collection, which this app does not
/// take over the one it holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Partial;

/// What the room plays, as playback here is brought in step with it.
#[derive(Clone, Debug)]
pub(crate) struct Shared {
    /// The entry playing and its song.
    pub current: Option<(String, Track)>,
    /// What follows, each with whether it was queued by hand.
    pub upcoming: Vec<(Track, bool)>,
    pub playing: bool,
    /// Where `current` was, in milliseconds, at `at` on the server's clock.
    pub position: u64,
    pub at: u64,
}

/// Where the room stood after one revision: the entry playing and its song, and its clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Playhead {
    pub revision: u64,
    pub entry: Option<String>,
    pub song: Option<TrackId>,
    pub playing: bool,
    /// Where `entry` was, in milliseconds, at `at` on the server's clock.
    pub position: u64,
    pub at: u64,
}

impl Shared {
    pub fn track(&self) -> Option<&Track> {
        self.current.as_ref().map(|(_, track)| track)
    }

    pub fn track_id(&self) -> Option<&TrackId> {
        self.track().and_then(|track| track.id.as_ref())
    }
}

/// Playback here, as far as the room cares: the song, whether it plays, and what follows,
/// split into what was queued by hand and the stretch of the collection after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Local {
    pub current: Now,
    pub playing: bool,
    pub queued: Vec<TrackId>,
    pub context: Vec<TrackId>,
    /// Whether more songs are queued by hand here than the room takes, so `queued` is only the
    /// start of them and a room entry past its end was not taken out here.
    pub capped: bool,
}

/// What plays here, as far as the room may hear of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Now {
    /// A song the room can be told of.
    Song(TrackId),
    /// A file on this disk or a station, which the room never hears of and never follows.
    Unshared,
    /// Nothing at all.
    Nothing,
}

impl Now {
    /// What plays here, going by the id of the current track.
    pub fn of(id: Option<&TrackId>) -> Self {
        match id {
            None => Self::Nothing,
            Some(id) if id.is_local() || id.is_station() => Self::Unshared,
            Some(id) => Self::Song(id.clone()),
        }
    }

    fn song(&self) -> Option<&TrackId> {
        match self {
            Self::Song(id) => Some(id),
            Self::Unshared | Self::Nothing => None,
        }
    }
}

/// What changed here since playback was last shared or brought in step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Changed {
    /// Another song plays, picked by the listener or because the last one played out.
    pub track: bool,
    /// Another place in the queue plays, which may hold the same song as the one before, as
    /// when the listener skips to the next copy of the song playing.
    pub row: bool,
    /// Play, pause or a seek.
    pub playback: bool,
    /// What was queued by hand.
    pub queue: bool,
    /// The collection's stretch after the queue.
    pub context: bool,
    /// The song before played out to its end, rather than the listener moving on.
    pub ended: bool,
}

impl Mirror {
    /// Whether the room plays anything at all.
    pub fn idle(&self) -> bool {
        self.current.is_none()
    }

    /// Takes the whole room, as the server sends it on joining or after a gap. A room that
    /// leaves out its queue or its collection is refused before anything held here changes.
    pub fn replace(&mut self, state: State) -> Result<(), Partial> {
        if !state.is_whole() {
            return Err(Partial);
        }
        self.entries.clear();
        self.queue.clear();
        self.context.clear();
        self.revision = 0;
        self.apply(state);
        Ok(())
    }

    /// Takes one update, which has to follow the revision held here.
    /// Returns whether this revision changed the playing entry, even between copies of a song.
    pub fn update(&mut self, state: State) -> Result<bool, Gap> {
        if state.revision != self.revision + 1 {
            return Err(Gap);
        }
        let moved = self.current != state.current;
        self.apply(state);
        Ok(moved)
    }

    fn apply(&mut self, state: State) {
        for entry in state.tracks {
            // a song no provider here could play is left out, and so is every place naming it
            if let Some(track) = entry.track.track() {
                self.entries.insert(
                    entry.entry,
                    Entry {
                        track,
                        by: entry.by,
                    },
                );
            }
        }
        self.revision = state.revision;
        self.current = state.current;
        self.playing = state.playing;
        self.position = state.position;
        self.at = state.at;
        if let Some(queue) = state.queue {
            self.queue = queue;
        }
        if let Some(context) = state.context {
            self.context = context;
        }
        // entries nothing names any more are let go, so the map stays as big as the room
        let named: std::collections::HashSet<&String> = self
            .current
            .iter()
            .chain(&self.queue)
            .chain(&self.context)
            .collect();
        self.entries.retain(|id, _| named.contains(id));
    }

    /// The room as playback here takes it.
    pub fn shared(&self) -> Shared {
        let song = |id: &String| self.entries.get(id).map(|entry| entry.track.clone());
        Shared {
            current: self
                .current
                .as_ref()
                .and_then(|id| Some((id.clone(), song(id)?))),
            upcoming: self
                .queue
                .iter()
                .filter_map(|id| Some((song(id)?, true)))
                .chain(
                    self.context
                        .iter()
                        .filter_map(|id| Some((song(id)?, false))),
                )
                .collect(),
            playing: self.playing,
            position: self.position,
            at: self.at,
        }
    }

    /// Where the room stands now, with the revision that put it there.
    pub fn playhead(&self) -> Playhead {
        Playhead {
            revision: self.revision,
            entry: self.current.clone(),
            song: self
                .current
                .as_deref()
                .and_then(|entry| self.song(entry))
                .cloned(),
            playing: self.playing,
            position: self.position,
            at: self.at,
        }
    }

    fn song(&self, entry: &str) -> Option<&TrackId> {
        self.entries.get(entry)?.track.id.as_ref()
    }

    /// The command that moves the room on from the entry it plays to whatever it holds next, as
    /// a song playing out does, `playing` or not, or `None` when it plays nothing.
    pub fn moving_on(&self, playing: bool) -> Option<Op> {
        Some(Op::Advance {
            from: Some(self.current.clone()?),
            to: None,
            position: 0,
            playing,
        })
    }

    /// The commands that bring the room to `local`, for the kinds of change `changed` says the
    /// listener made here. `track` finds the songs this app holds, for any the room does not
    /// know yet, and `position` is where the song here is now.
    ///
    /// Only what changed here is sent, so a song the room holds that this app could not show is
    /// never taken out by a pause. Changes are named by the room's own entries, so two
    /// listeners editing at once each touch only what they meant to.
    pub fn plan(
        &self,
        local: &Local,
        changed: Changed,
        position: u64,
        track: impl Fn(&TrackId) -> Option<WireTrack>,
    ) -> Vec<Op> {
        let mut ops = Vec::new();
        let mut queue: Vec<(String, TrackId)> = self.listed(&self.queue);
        let mut context: Vec<(String, TrackId)> = self.listed(&self.context);
        let mut current = self.current.clone();
        let current_song = current.as_deref().and_then(|id| self.song(id));

        let here = local.current.song();
        // the next copy of the song playing is another entry, which the room moves on to
        if changed.track && (here != current_song || changed.row) {
            let id = match &local.current {
                Now::Song(id) => id,
                // the room's song played out here with nothing after it: the room moves on to
                // whatever it holds next, or stops
                Now::Nothing if changed.ended => {
                    if let Some(from) = &current {
                        ops.push(Op::Advance {
                            from: Some(from.clone()),
                            to: None,
                            position: 0,
                            playing: local.playing,
                        });
                    }
                    return ops;
                }
                // a file on this disk, a station or a stop here by hand: the room keeps what it
                // plays
                Now::Unshared | Now::Nothing => return ops,
            };
            let picked = queue
                .iter()
                .position(|(_, song)| song == id)
                .map(|at| queue.remove(at).0)
                .or_else(|| {
                    let at = context.iter().position(|(_, song)| song == id)?;
                    context.drain(..=at).next_back().map(|(entry, _)| entry)
                });
            match picked {
                Some(entry) => {
                    ops.push(Op::Advance {
                        from: current.clone(),
                        to: Some(entry.clone()),
                        position,
                        playing: local.playing,
                    });
                    current = Some(entry);
                }
                None => {
                    let Some(song) = track(id) else {
                        return ops;
                    };
                    ops.push(Op::Start {
                        track: song,
                        context: local.context.iter().filter_map(&track).collect(),
                        position,
                        playing: local.playing,
                    });
                    // the room's collection is now this one, and nothing is left to say of it
                    context = Vec::new();
                    current = None;
                }
            }
        } else if (changed.playback || changed.track)
            && let Some(from) = &current
            && here.is_some()
            && here == current_song
        {
            // only the room's own song is played, paused or sought for it, never one it does
            // not play
            ops.push(Op::Set {
                from: from.clone(),
                playing: local.playing,
                position,
            });
        }

        if changed.queue {
            ops.extend(queue_ops(&queue, &local.queued, local.capped, &track));
        }
        // a song picked from the collection slides its stretch on, and what follows is said
        let started = matches!(ops.first(), Some(Op::Start { .. }));
        if !started && (changed.context || current != self.current) {
            let held: Vec<&TrackId> = context.iter().map(|(_, song)| song).collect();
            if held != local.context.iter().collect::<Vec<_>>() {
                ops.push(Op::Context {
                    tracks: local.context.iter().filter_map(&track).collect(),
                    from: current.clone(),
                });
            }
        }
        ops
    }

    /// The entries queued by hand now, which a later [`Self::standing`] takes as the ones this
    /// app already knew of.
    pub fn queued_entries(&self) -> HashSet<String> {
        self.queue.iter().cloned().collect()
    }

    /// The room's hand queue as [`rebase`] takes it: each song, with whether its entry may be one
    /// this app published, because it was queued when `known` was taken or member `you` queued
    /// it since. An entry someone else queued meanwhile is never mistaken for one edited here,
    /// even when it holds the same song.
    pub fn standing(&self, known: &HashSet<String>, you: &str) -> Vec<(TrackId, bool)> {
        self.queue
            .iter()
            .filter_map(|entry| {
                let held = self.entries.get(entry)?;
                let ours = known.contains(entry) || held.by.as_deref() == Some(you);
                Some((held.track.id.clone()?, ours))
            })
            .collect()
    }

    /// The entries `list` names that this app holds a song for, with the song's id.
    fn listed(&self, list: &[String]) -> Vec<(String, TrackId)> {
        list.iter()
            .filter_map(|entry| Some((entry.clone(), self.song(entry)?.clone())))
            .collect()
    }
}

/// The hand queue `room` holds with the listener's edits from `published` to `local` made on
/// it, as when the room changed while the edits waited to be sent: a song taken out here is
/// taken out there, and a song added here goes after the song it follows here, or in front. A
/// song moved here is taken out and added again where it went. `room` says of each song whether
/// its entry may be one `published` names; one that may not is left as it is, so a song taken out
/// here never takes out another member's copy of it.
pub(crate) fn rebase(
    published: &[TrackId],
    local: &[TrackId],
    room: &[(TrackId, bool)],
) -> Vec<TrackId> {
    let matched = common(published, local);
    let mut taken = vec![false; published.len()];
    for at in matched.iter().flatten() {
        taken[*at] = true;
    }
    // the room's songs, and whether each stands apart from what was published: added here, or
    // queued by someone else meanwhile
    let mut target: Vec<(TrackId, bool)> =
        room.iter().map(|(id, ours)| (id.clone(), !ours)).collect();
    // the room's copy of the published song at `at`, counting the copies before it that are
    // still there: every one while songs are taken out back to front, then only those kept
    let nth = |target: &[(TrackId, bool)], at: usize, kept_only: bool| {
        let id = &published[at];
        let copy = (0..at)
            .filter(|&before| published[before] == *id && (taken[before] || !kept_only))
            .count();
        target
            .iter()
            .enumerate()
            .filter(|(_, (song, added))| !added && song == id)
            .nth(copy)
            .map(|(place, _)| place)
    };
    for at in (0..published.len()).rev().filter(|&at| !taken[at]) {
        if let Some(place) = nth(&target, at, false) {
            target.remove(place);
        }
    }
    let mut after: Option<usize> = None;
    for (id, at) in local.iter().zip(&matched) {
        match at {
            Some(at) => {
                if let Some(place) = nth(&target, *at, true) {
                    after = Some(place);
                }
            }
            None => {
                let place = after.map_or(0, |after| after + 1);
                target.insert(place, (id.clone(), true));
                after = Some(place);
            }
        }
    }
    target.into_iter().map(|(id, _)| id).collect()
}

/// For each song of `local`, the place in `published` it stays at, pairing the longest run of
/// songs both keep in the same order, so a copy taken out is told from one kept.
pub(crate) fn common(published: &[TrackId], local: &[TrackId]) -> Vec<Option<usize>> {
    let (rows, columns) = (published.len(), local.len());
    // longest[i][j]: how many songs `published[i..]` and `local[j..]` keep in common
    let mut longest = vec![vec![0usize; columns + 1]; rows + 1];
    for i in (0..rows).rev() {
        for j in (0..columns).rev() {
            longest[i][j] = match published[i] == local[j] {
                true => longest[i + 1][j + 1] + 1,
                false => longest[i + 1][j].max(longest[i][j + 1]),
            };
        }
    }
    let mut matched = vec![None; columns];
    let (mut i, mut j) = (0, 0);
    while i < rows && j < columns {
        if published[i] == local[j] {
            matched[j] = Some(i);
            i += 1;
            j += 1;
        } else if longest[i + 1][j] >= longest[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    matched
}

/// The commands that turn the room's hand-queued `room` into `local`: what went is removed by
/// entry, the rest is put in order, and each run of new songs is queued right after the entry
/// it follows here, so it lands in the same place for everyone. When `capped`, `local` is only
/// the start of the queue here, so the room's entries after the last one it names stay.
fn queue_ops(
    room: &[(String, TrackId)],
    local: &[TrackId],
    capped: bool,
    track: &impl Fn(&TrackId) -> Option<WireTrack>,
) -> Vec<Op> {
    let mut ops = Vec::new();
    // each song here takes the first of the room's entries for it not yet taken
    let mut taken = vec![false; room.len()];
    let matched: Vec<Option<usize>> = local
        .iter()
        .map(|id| {
            let at = room
                .iter()
                .enumerate()
                .position(|(at, (_, song))| !taken[at] && song == id)?;
            taken[at] = true;
            Some(at)
        })
        .collect();
    // past the last entry named here, a capped list says nothing of what the room holds
    let reach = match capped {
        true => taken
            .iter()
            .rposition(|kept| *kept)
            .map_or(0, |last| last + 1),
        false => room.len(),
    };
    let removed: Vec<String> = room[..reach]
        .iter()
        .zip(&taken)
        .filter(|(_, kept)| !**kept)
        .map(|((entry, _), _)| entry.clone())
        .collect();
    if !removed.is_empty() {
        ops.push(Op::Remove { entries: removed });
    }
    let kept: Vec<usize> = matched.iter().flatten().copied().collect();
    if kept.windows(2).any(|pair| pair[0] > pair[1]) {
        ops.push(Op::Reorder {
            entries: kept.iter().map(|&at| room[at].0.clone()).collect(),
        });
    }
    let any_kept = !kept.is_empty();
    let mut after: Option<String> = None;
    let mut run = Vec::new();
    for (id, at) in local.iter().zip(&matched) {
        match at {
            Some(at) => {
                ops.extend(enqueue(std::mem::take(&mut run), after.take(), any_kept));
                after = Some(room[*at].0.clone());
            }
            None => run.extend(track(id)),
        }
    }
    ops.extend(enqueue(run, after, any_kept));
    ops
}

/// The commands that queue `run` right after the entry `after`, or with none, in front of what
/// is kept or, when nothing is, at the end. A run longer than one command takes goes in several,
/// the last part first where each lands right after the same place, so they read in order.
fn enqueue(run: Vec<WireTrack>, after: Option<String>, any_kept: bool) -> Vec<Op> {
    let next = after.is_none() && any_kept;
    let mut parts: Vec<Vec<WireTrack>> = run.chunks(MAX_TRACKS).map(<[_]>::to_vec).collect();
    if after.is_some() || next {
        parts.reverse();
    }
    parts
        .into_iter()
        .map(|tracks| Op::Enqueue {
            tracks,
            next,
            after: after.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::wire::WireEntry;
    use super::*;

    fn id(id: &str) -> TrackId {
        TrackId::Provider(id.to_owned())
    }

    fn wire(id: &str) -> WireTrack {
        WireTrack {
            id: id.to_owned(),
            name: id.to_owned(),
            duration: 200_000,
            ..WireTrack::default()
        }
    }

    fn found(track: &TrackId) -> Option<WireTrack> {
        track.provider().map(wire)
    }

    /// A room playing `e1:a`, with `queue` and `context` as (entry, song) pairs.
    fn room(queue: &[(&str, &str)], context: &[(&str, &str)]) -> Mirror {
        let mut mirror = Mirror::default();
        let entry = |(entry, song): &(&str, &str)| WireEntry {
            entry: (*entry).to_owned(),
            by: None,
            track: wire(song),
        };
        let whole = mirror.replace(State {
            revision: 5,
            current: Some("e1".into()),
            playing: true,
            position: 0,
            at: 0,
            queue: Some(queue.iter().map(|(entry, _)| (*entry).to_owned()).collect()),
            context: Some(
                context
                    .iter()
                    .map(|(entry, _)| (*entry).to_owned())
                    .collect(),
            ),
            tracks: std::iter::once(&("e1", "a"))
                .chain(queue)
                .chain(context)
                .map(entry)
                .collect(),
        });
        assert!(whole.is_ok());
        mirror
    }

    fn local(current: &str, queued: &[&str], context: &[&str]) -> Local {
        Local {
            current: Now::Song(id(current)),
            playing: true,
            queued: queued.iter().map(|song| id(song)).collect(),
            context: context.iter().map(|song| id(song)).collect(),
            capped: false,
        }
    }

    /// Moving the room on names the entry it plays and leaves the next one to the room, as a song
    /// playing out does. A room that plays nothing has nothing to move on from.
    #[test]
    fn moving_on_names_the_entry_playing_and_lets_the_room_pick_the_next() {
        let mirror = room(&[("e2", "x")], &[("e3", "b")]);
        assert_eq!(
            mirror.moving_on(true),
            Some(Op::Advance {
                from: Some("e1".into()),
                to: None,
                position: 0,
                playing: true,
            })
        );
        assert!(matches!(
            mirror.moving_on(false),
            Some(Op::Advance { playing: false, .. })
        ));
        assert_eq!(Mirror::default().moving_on(true), None);
    }

    /// The host taking the room off a song held here moves it only with a song the room can
    /// play. A file on this disk plans nothing and a play of the held song itself moves nothing,
    /// so the hold stays and the room is still moved on once the held song would have played
    /// out. A song the room holds, or one it is sent, is a move that ends the hold.
    #[test]
    fn only_a_song_the_room_can_play_takes_it_off_a_held_song() {
        let mirror = room(&[("e2", "x")], &[("e3", "b")]);
        let taken = Changed {
            track: true,
            playback: true,
            ..Changed::default()
        };
        let file = Local {
            current: Now::of(Some(&TrackId::Local("C:/Music/f.flac".into()))),
            playing: true,
            queued: vec![id("x")],
            context: vec![id("b")],
            capped: false,
        };
        assert_eq!(mirror.plan(&file, taken, 0, found), vec![]);

        let played = Changed {
            playback: true,
            ..Changed::default()
        };
        let same = mirror.plan(&local("a", &["x"], &["b"]), played, 0, found);
        assert!(!same.is_empty() && !same.iter().any(Op::moves));

        let queued = mirror.plan(&local("x", &[], &["b"]), taken, 0, found);
        assert!(queued.iter().any(Op::moves));
        let fresh = mirror.plan(&local("n", &["x"], &["b"]), taken, 0, found);
        assert!(fresh.iter().any(Op::moves));

        assert!(mirror.moving_on(true).is_some_and(|op| op.moves()));
    }

    /// A pause names the entry it is meant for, and says nothing of the queue.
    #[test]
    fn a_pause_is_one_scoped_command() {
        let mirror = room(&[("e2", "x")], &[("e3", "b")]);
        let mut here = local("a", &["x"], &["b"]);
        here.playing = false;
        let ops = mirror.plan(
            &here,
            Changed {
                playback: true,
                ..Changed::default()
            },
            42_000,
            found,
        );
        assert_eq!(
            ops,
            [Op::Set {
                from: "e1".into(),
                playing: false,
                position: 42_000,
            }]
        );
    }

    /// Queueing a song here adds that one song, rather than sending the whole queue that would
    /// overwrite what someone else queued meanwhile.
    #[test]
    fn queueing_sends_only_the_new_song() {
        let mirror = room(&[("e2", "x")], &[]);
        let ops = mirror.plan(
            &local("a", &["x", "y"], &[]),
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Enqueue {
                tracks: vec![wire("y")],
                next: false,
                after: Some("e2".into()),
            }]
        );
    }

    /// Taking one of two copies of a song out removes one entry, and playing it next lands it in
    /// front.
    #[test]
    fn duplicates_and_play_next_keep_their_entries() {
        let mirror = room(&[("e2", "x"), ("e3", "x")], &[]);
        let ops = mirror.plan(
            &local("a", &["y", "x"], &[]),
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [
                Op::Remove {
                    entries: vec!["e3".into()],
                },
                Op::Enqueue {
                    tracks: vec![wire("y")],
                    next: true,
                    after: None,
                },
            ]
        );
    }

    /// Dragging songs around reorders the room's entries by id.
    #[test]
    fn reordering_names_entries() {
        let mirror = room(&[("e2", "x"), ("e3", "y")], &[]);
        let ops = mirror.plan(
            &local("a", &["y", "x"], &[]),
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Reorder {
                entries: vec!["e3".into(), "e2".into()],
            }]
        );
    }

    /// Skipping to a queued song moves the room to that entry, from the one it expects to be
    /// playing, so a skip racing someone else's is refused instead of skipping twice.
    #[test]
    fn skipping_advances_to_the_entry() {
        let mirror = room(&[("e2", "x")], &[("e3", "b"), ("e4", "c")]);
        let ops = mirror.plan(
            &local("x", &[], &["b", "c"]),
            Changed {
                track: true,
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Advance {
                from: Some("e1".into()),
                to: Some("e2".into()),
                position: 0,
                playing: true,
            }]
        );
    }

    /// Starting a song the room does not have starts it with its collection, and keeps what was
    /// queued by hand.
    #[test]
    fn a_new_song_starts_with_its_collection() {
        let mirror = room(&[("e2", "x")], &[("e3", "b")]);
        let ops = mirror.plan(
            &local("n", &["x"], &["n2", "n3"]),
            Changed {
                track: true,
                context: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Start {
                track: wire("n"),
                context: vec![wire("n2"), wire("n3")],
                position: 0,
                playing: true,
            }]
        );
    }

    /// A file on this disk is never offered to the room, which keeps playing what it played.
    #[test]
    fn a_local_file_is_not_shared() {
        let mirror = room(&[], &[]);
        let here = Local {
            current: Now::of(Some(&TrackId::Local("C:/Music/a.flac".into()))),
            playing: true,
            queued: vec![],
            context: vec![],
            capped: false,
        };
        let ops = mirror.plan(
            &here,
            Changed {
                track: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert!(ops.is_empty());
    }

    /// Pausing or seeking a file or station here never pauses or seeks the room's song, which
    /// it is not.
    #[test]
    fn playback_of_something_unshared_leaves_the_room_alone() {
        let mirror = room(&[], &[]);
        for id in [
            TrackId::Local("C:/Music/a.flac".into()),
            TrackId::Station("https://radio.example/stream".into()),
        ] {
            let mut here = Local {
                current: Now::of(Some(&id)),
                playing: false,
                queued: vec![],
                context: vec![],
                capped: false,
            };
            for changed in [
                Changed {
                    playback: true,
                    ..Changed::default()
                },
                Changed {
                    track: true,
                    playback: true,
                    ..Changed::default()
                },
            ] {
                assert!(mirror.plan(&here, changed, 7_000, found).is_empty());
                here.playing = true;
            }
        }
    }

    /// The room's last song playing out here moves the room on, once; nothing playing here for
    /// any other reason leaves the room as it is.
    #[test]
    fn a_song_that_played_out_moves_the_room_on() {
        let mirror = room(&[], &[]);
        let nothing = Local {
            current: Now::Nothing,
            playing: false,
            queued: vec![],
            context: vec![],
            capped: false,
        };
        let ended = Changed {
            track: true,
            ended: true,
            ..Changed::default()
        };
        assert_eq!(
            mirror.plan(&nothing, ended, 0, found),
            [Op::Advance {
                from: Some("e1".into()),
                to: None,
                position: 0,
                playing: false,
            }]
        );
        let stopped = Changed {
            track: true,
            ..Changed::default()
        };
        assert!(mirror.plan(&nothing, stopped, 0, found).is_empty());
    }

    /// A song put between two queued ones lands right after the first of them for everyone,
    /// rather than at the end of the queue.
    #[test]
    fn a_song_queued_in_the_middle_lands_there() {
        let mirror = room(&[("e2", "x"), ("e3", "y")], &[]);
        let ops = mirror.plan(
            &local("a", &["x", "s", "y"], &[]),
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Enqueue {
                tracks: vec![wire("s")],
                next: false,
                after: Some("e2".into()),
            }]
        );
    }

    /// More songs than one command carries go in parts that land in order: the last part first,
    /// each right after the same entry.
    #[test]
    fn many_songs_go_in_parts_that_keep_their_order() {
        let mirror = room(&[("e2", "x"), ("e3", "y")], &[]);
        let many: Vec<String> = (0..MAX_TRACKS + 6).map(|n| format!("s{n}")).collect();
        let queued: Vec<&str> = std::iter::once("x")
            .chain(many.iter().map(String::as_str))
            .chain(std::iter::once("y"))
            .collect();
        let ops = mirror.plan(
            &local("a", &queued, &[]),
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        let parts: Vec<(Vec<String>, Option<String>)> = ops
            .iter()
            .map(|op| match op {
                Op::Enqueue { tracks, after, .. } => (
                    tracks.iter().map(|track| track.id.clone()).collect(),
                    after.clone(),
                ),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].0, many[MAX_TRACKS..]);
        assert_eq!(parts[1].0, many[..MAX_TRACKS]);
        assert!(
            parts
                .iter()
                .all(|(_, after)| after.as_deref() == Some("e2"))
        );
        // played back the way the server places them, they read as queued here
        let mut placed = vec!["x".to_owned(), "y".to_owned()];
        for (tracks, _) in parts {
            placed.splice(1..1, tracks);
        }
        assert_eq!(placed, queued);
    }

    /// An update that skips a revision is refused, so the app reads the whole room instead of
    /// building on one it missed part of.
    #[test]
    fn a_missing_revision_is_a_gap() {
        let mut mirror = room(&[], &[]);
        let next = |revision| State {
            revision,
            current: Some("e1".into()),
            playing: false,
            position: 10,
            at: 1,
            queue: None,
            context: None,
            tracks: vec![],
        };
        assert_eq!(mirror.update(next(7)), Err(Gap));
        assert_eq!(mirror.update(next(6)), Ok(false));
        assert!(!mirror.shared().playing);
        assert_eq!(mirror.shared().track_id(), Some(&id("a")));
    }

    #[test]
    fn a_queue_echo_does_not_claim_a_remote_advance_between_copies() {
        let mut mirror = room(&[("e2", "a")], &[]);
        let update = |revision| State {
            revision,
            current: Some("e2".into()),
            playing: true,
            position: 0,
            at: 1,
            queue: Some(vec![]),
            context: None,
            tracks: vec![],
        };
        assert_eq!(mirror.update(update(6)), Ok(true));
        assert_eq!(mirror.update(update(7)), Ok(false));
    }

    /// A song no provider here could play is left out of what plays, without taking it from
    /// the room.
    #[test]
    fn an_unplayable_entry_is_left_out_here() {
        let mut mirror = Mirror::default();
        let whole = mirror.replace(State {
            revision: 1,
            current: Some("e1".into()),
            playing: true,
            position: 0,
            at: 0,
            queue: Some(vec!["e2".into(), "e3".into()]),
            context: Some(vec![]),
            tracks: vec![
                WireEntry {
                    entry: "e1".into(),
                    by: None,
                    track: wire("a"),
                },
                WireEntry {
                    entry: "e2".into(),
                    by: None,
                    track: wire("/etc/passwd"),
                },
                WireEntry {
                    entry: "e3".into(),
                    by: None,
                    track: wire("c"),
                },
            ],
        });
        assert!(whole.is_ok());
        let shared = mirror.shared();
        assert_eq!(shared.upcoming.len(), 1);
        // a pause here does not ask the room to drop the song this app could not show
        let ops = mirror.plan(
            &Local {
                current: Now::Song(id("a")),
                playing: false,
                queued: vec![id("c")],
                context: vec![],
                capped: false,
            },
            Changed {
                playback: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert!(matches!(ops.as_slice(), [Op::Set { .. }]));
    }

    /// Skipping to the next copy of the song playing moves the room on to that entry, rather
    /// than taking it out of the queue as if it had gone.
    #[test]
    fn skipping_to_the_same_song_again_advances() {
        let mirror = room(&[("e2", "a"), ("e3", "x")], &[]);
        let ops = mirror.plan(
            &local("a", &["x"], &[]),
            Changed {
                track: true,
                row: true,
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Advance {
                from: Some("e1".into()),
                to: Some("e2".into()),
                position: 0,
                playing: true,
            }]
        );
    }

    /// With more songs queued here than the room takes, playing one next queues it without
    /// taking out the room's last entry, which only fell out of what this app shares.
    #[test]
    fn a_capped_queue_never_takes_out_what_fell_off_its_end() {
        let mirror = room(&[("e2", "x"), ("e3", "y"), ("e4", "z")], &[]);
        let mut here = local("a", &["n", "x", "y"], &[]);
        here.capped = true;
        let ops = mirror.plan(
            &here,
            Changed {
                queue: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Enqueue {
                tracks: vec![wire("n")],
                next: true,
                after: None,
            }]
        );
    }

    /// A collection names the entry it was built for, so the room refuses it once another
    /// song took over.
    #[test]
    fn a_collection_names_its_song() {
        let mirror = room(&[], &[("e2", "b")]);
        let ops = mirror.plan(
            &local("a", &[], &["c"]),
            Changed {
                context: true,
                ..Changed::default()
            },
            0,
            found,
        );
        assert_eq!(
            ops,
            [Op::Context {
                tracks: vec![wire("c")],
                from: Some("e1".into()),
            }]
        );
    }

    /// A room said to be whole that leaves out a list is refused, and the room held stays.
    #[test]
    fn a_partial_room_is_refused() {
        let mut mirror = room(&[("e2", "x")], &[]);
        let partial = State {
            revision: 9,
            current: None,
            playing: false,
            position: 0,
            at: 0,
            queue: None,
            context: Some(vec![]),
            tracks: vec![],
        };
        assert_eq!(mirror.replace(partial), Err(Partial));
        assert_eq!(mirror.shared().upcoming.len(), 1);
    }

    /// Edits made here while the room changed are made again on the room as it is now: what
    /// someone else queued stays, a song taken out here goes, and one added here lands after
    /// the song it follows here.
    #[test]
    fn edits_made_meanwhile_are_made_on_the_room_as_it_is() {
        let ids = |songs: &[&str]| songs.iter().map(|song| id(song)).collect::<Vec<_>>();
        let known = |songs: &[&str]| {
            songs
                .iter()
                .map(|song| (id(song), true))
                .collect::<Vec<_>>()
        };
        let rebased = rebase(
            &ids(&["x", "y", "z"]),
            &ids(&["x", "b", "z"]),
            &[
                (id("c"), false),
                (id("x"), true),
                (id("y"), true),
                (id("z"), true),
            ],
        );
        assert_eq!(rebased, ids(&["c", "x", "b", "z"]));
        // of two copies, the one taken out here is the one taken out there
        let rebased = rebase(
            &ids(&["x", "y", "x"]),
            &ids(&["y", "x"]),
            &known(&["x", "y", "x"]),
        );
        assert_eq!(rebased, ids(&["y", "x"]));
        // a song added in front of everything stays in front
        let rebased = rebase(&ids(&["x"]), &ids(&["b", "x"]), &known(&["x", "c"]));
        assert_eq!(rebased, ids(&["b", "x", "c"]));
    }

    /// Edits kept for a link that dropped while commands were out are made against what was
    /// published, so a command whose answer never came is not sent again: a song it queued that
    /// the room never took stays out, while songs queued here after it, however late, go in.
    #[test]
    fn unsent_edits_never_resend_a_command_still_out() {
        let ids = |songs: &[&str]| songs.iter().map(|song| id(song)).collect::<Vec<_>>();
        let room = [(id("a"), true)];
        // `b` went out unanswered; `c` was queued after it, and `d` while the room loaded
        let published = ids(&["a", "b"]);
        assert_eq!(
            rebase(&published, &ids(&["a", "b", "c"]), &room),
            ids(&["a", "c"])
        );
        assert_eq!(
            rebase(&published, &ids(&["a", "b", "c", "d"]), &room),
            ids(&["a", "c", "d"])
        );
    }

    /// A song taken out here while someone else replaced its entry with another copy of it
    /// leaves that copy alone: the edit named an entry that is already gone.
    #[test]
    fn a_removal_never_takes_out_a_replacement_entry() {
        let mut mirror = room(&[("e2", "x")], &[]);
        let known = mirror.queued_entries();
        let replaced = mirror.update(State {
            revision: 6,
            current: Some("e1".into()),
            playing: true,
            position: 0,
            at: 0,
            queue: Some(vec!["e3".into()]),
            context: None,
            tracks: vec![WireEntry {
                entry: "e3".into(),
                by: Some("m2".into()),
                track: wire("x"),
            }],
        });
        assert!(replaced.is_ok());
        let standing = mirror.standing(&known, "m1");
        assert_eq!(standing, vec![(id("x"), false)]);
        assert_eq!(rebase(&[id("x")], &[], &standing), vec![id("x")]);
        // the entry published is still there, so it goes
        let mirror = room(&[("e2", "x")], &[]);
        let standing = mirror.standing(&known, "m1");
        assert_eq!(rebase(&[id("x")], &[], &standing), Vec::<TrackId>::new());
    }
}
