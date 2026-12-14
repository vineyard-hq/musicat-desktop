//! This app's copy of the room, kept revision by revision from what the server sends, and the
//! commands that carry a change made here into it. Neither touches gpui, so the rules about how
//! a listener's edit becomes a command are tested on their own.

use std::collections::HashMap;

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
    #[allow(dead_code)]
    pub by: Option<String>,
}

/// An update that does not follow the revision this app holds, so the room has to be read whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gap;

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

    /// Takes the whole room, as the server sends it on joining or after a gap.
    pub fn replace(&mut self, state: State) {
        self.entries.clear();
        self.queue.clear();
        self.context.clear();
        self.revision = 0;
        self.apply(state);
    }

    /// Takes one update, which has to follow the revision held here.
    pub fn update(&mut self, state: State) -> Result<(), Gap> {
        if state.revision != self.revision + 1 {
            return Err(Gap);
        }
        self.apply(state);
        Ok(())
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

    fn song(&self, entry: &str) -> Option<&TrackId> {
        self.entries.get(entry)?.track.id.as_ref()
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
        if changed.track && here != current_song {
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
            ops.extend(queue_ops(&queue, &local.queued, &track));
        }
        // a song picked from the collection slides its stretch on, and what follows is said
        let started = matches!(ops.first(), Some(Op::Start { .. }));
        if !started && (changed.context || current != self.current) {
            let held: Vec<&TrackId> = context.iter().map(|(_, song)| song).collect();
            if held != local.context.iter().collect::<Vec<_>>() {
                ops.push(Op::Context {
                    tracks: local.context.iter().filter_map(&track).collect(),
                });
            }
        }
        ops
    }

    /// The entries `list` names that this app holds a song for, with the song's id.
    fn listed(&self, list: &[String]) -> Vec<(String, TrackId)> {
        list.iter()
            .filter_map(|entry| Some((entry.clone(), self.song(entry)?.clone())))
            .collect()
    }
}

/// The commands that turn the room's hand-queued `room` into `local`: what went is removed by
/// entry, the rest is put in order, and each run of new songs is queued right after the entry
/// it follows here, so it lands in the same place for everyone.
fn queue_ops(
    room: &[(String, TrackId)],
    local: &[TrackId],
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
    let removed: Vec<String> = room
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
        mirror.replace(State {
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
        mirror
    }

    fn local(current: &str, queued: &[&str], context: &[&str]) -> Local {
        Local {
            current: Now::Song(id(current)),
            playing: true,
            queued: queued.iter().map(|song| id(song)).collect(),
            context: context.iter().map(|song| id(song)).collect(),
        }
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
        assert_eq!(mirror.update(next(6)), Ok(()));
        assert!(!mirror.shared().playing);
        assert_eq!(mirror.shared().track_id(), Some(&id("a")));
    }

    /// A song no provider here could play is left out of what plays, without taking it from
    /// the room.
    #[test]
    fn an_unplayable_entry_is_left_out_here() {
        let mut mirror = Mirror::default();
        mirror.replace(State {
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
        let shared = mirror.shared();
        assert_eq!(shared.upcoming.len(), 1);
        // a pause here does not ask the room to drop the song this app could not show
        let ops = mirror.plan(
            &Local {
                current: Now::Song(id("a")),
                playing: false,
                queued: vec![id("c")],
                context: vec![],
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
}
