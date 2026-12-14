//! This app's copy of the room, kept revision by revision from what the server sends, and the
//! commands that carry a change made here into it. Neither touches gpui, so the rules about how
//! a listener's edit becomes a command are tested on their own.

use std::collections::HashMap;

use music::{Track, TrackId};

use super::wire::{Op, State, WireTrack};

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
    pub current: Option<TrackId>,
    pub playing: bool,
    pub queued: Vec<TrackId>,
    pub context: Vec<TrackId>,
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

        if changed.track && local.current.as_ref() != current_song {
            let Some(id) = &local.current else {
                // a file on this disk or nothing at all: the room keeps what it plays
                return ops;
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
        {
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
/// entry, what came is queued, and the rest is put in order.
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
    let added: Vec<WireTrack> = local
        .iter()
        .zip(&matched)
        .filter(|(_, at)| at.is_none())
        .filter_map(|(id, _)| track(id))
        .collect();
    if !added.is_empty() {
        // songs put ahead of everything already queued go first, the rest after it
        let first_kept = matched.iter().position(Option::is_some);
        let last_added = matched.iter().rposition(Option::is_none);
        let next = match (first_kept, last_added) {
            (Some(kept), Some(added)) => added < kept,
            _ => false,
        };
        ops.push(Op::Enqueue {
            tracks: added,
            next,
        });
    }
    let kept: Vec<usize> = matched.iter().flatten().copied().collect();
    if kept.windows(2).any(|pair| pair[0] > pair[1]) {
        ops.push(Op::Reorder {
            entries: kept.iter().map(|&at| room[at].0.clone()).collect(),
        });
    }
    ops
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
            current: Some(id(current)),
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
            current: Some(TrackId::Local("C:/Music/a.flac".into())),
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
                current: Some(id("a")),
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
