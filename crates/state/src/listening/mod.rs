//! Listen together: listening along with other Musicat accounts through the listen together
//! server (musicat-sessions). One listener starts a session and shares its six-digit code,
//! others join with it, and whatever anyone in the session plays, pauses, seeks to or queues
//! plays the same way for everyone. Local files are never shared.
//!
//! The server holds the room and orders every change into one revision. This app sends what the
//! listener changed as small commands named by the room's own entry ids, hears every change back
//! as an update, and brings playback here in step with it. A command the server refuses is
//! answered with `rejected`, and playback here is put back to the room as it stands.
//!
//! Joining puts the listener's own queue aside and stops cross-device sync until the session is
//! over, when the queue comes back where it was.

mod link;
mod mirror;
mod wire;

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use gpui::{App, Context, Entity, Task};
use music::features::{ListenTicket, ListenTogether};
use music::{Track, TrackId};
use tokio::sync::mpsc::Receiver;

pub use wire::Member;

use crate::playback::Hold;
use crate::{Io, Outcome, Playback, Queue, Session, SessionEvent, SessionState, Shelf, Toasts};
use link::{Heard, Link};
use mirror::{Changed, Local, Mirror, Now, Playhead, Shared, common, rebase};
use wire::{Op, Reason, Reply, Request, Token, WireTrack};

/// How many digits a session code has.
pub const CODE_LENGTH: usize = 6;
/// Points a development build at another listen together server than the one the Musicat API
/// names, as one run locally while working on it. The ticket still comes from the API, so the
/// server has to share the API's secret. A release build never reads it.
#[cfg(debug_assertions)]
const SERVER: &str = "MUSICAT_LISTEN_TOGETHER_URL";
/// How many songs queued by hand are shared. The server keeps no more queued by hand either. The
/// collection's `WINDOW` after them is capped on its own, so a full hand queue never pushes it out.
const UPCOMING: usize = 100;
/// How many of the collection's upcoming tracks are shared after the ones queued by hand. The
/// rest follow as playback reaches them, so starting a song from a big library does not hand the
/// session all of it.
const WINDOW: usize = 20;
/// How far playback here may stray from the session's before it is moved back in step.
const DRIFT: Duration = Duration::from_millis(250);
/// How far it may stray when the session pauses or resumes, or a track here has just loaded,
/// which is when a seek goes unheard or nearly so.
const NUDGE: Duration = Duration::from_millis(80);
/// How near its end the track here may be for the session's move to the next one to wait for
/// it to play out here, rather than cut it short with a load. It is also how long that wait may
/// last.
const LATE: Duration = Duration::from_secs(5);
/// How often playback here is compared with the session's.
const CHECK: Duration = Duration::from_secs(2);
/// How many readings of the server's clock are kept. The one that took the shortest round trip
/// is trusted.
const SAMPLES: usize = 8;
/// How many times a dropped connection is tried again before the session is given up.
const RETRIES: u32 = 8;
/// How long a command may wait for its answer before the link counts as lost.
const ANSWER: Duration = Duration::from_secs(10);
/// How many times an end goes out unanswered before this app gives up on it and leaves.
const END_TRIES: u32 = 3;
/// How long the session's song may wait for this app's own copy of it, cover and all, before it
/// plays without a cover.
const OWN_WAIT: Duration = Duration::from_secs(2);
/// How many of the session's songs one read of this app's own copies asks for.
const OWN_BATCH: usize = 25;
/// How long a read of own copies that failed waits before it is tried again, doubled with every
/// failure in a row up to `OWN_RETRIES` times.
const OWN_RETRY: Duration = Duration::from_secs(10);
const OWN_RETRIES: u32 = 5;

/// The session the listener is in, as the server last described it.
#[derive(Clone, Debug)]
pub struct Room {
    pub code: String,
    /// The slug of the provider the session plays from.
    pub provider: String,
    pub members: Vec<Member>,
    /// The id the server knows this app's seat by.
    you: String,
    /// What a reconnect proves the seat with, as the latest `joined` gave it.
    resume: Token,
}

impl Room {
    /// Whether this app hosts the session, so it may end it for everyone.
    pub fn hosting(&self) -> bool {
        self.members
            .iter()
            .any(|member| member.host && member.id == self.you)
    }

    pub fn host(&self) -> Option<&Member> {
        self.members.iter().find(|member| member.host)
    }

    pub fn is_you(&self, member: &Member) -> bool {
        member.id == self.you
    }

    /// Whether this app says when a song played out and the room moves on: the host, or while
    /// the host's connection is away, the first member still here. Anyone else saying so too
    /// would be refused as stale, but would also pull the room's collection to their own.
    fn announces(&self) -> bool {
        match self.host() {
            Some(host) if !host.away => host.id == self.you,
            _ => self
                .members
                .iter()
                .find(|member| !member.away)
                .is_some_and(|member| member.id == self.you),
        }
    }
}

/// What a new list of members changed against the one before it, for the log: how many came,
/// how many went and whether the session has another host. It counts members and holds no
/// name or id of one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Turnover {
    joined: usize,
    left: usize,
    /// Whether someone hosts now who did not before.
    rehosted: bool,
}

impl Turnover {
    fn between(before: &[Member], after: &[Member]) -> Self {
        let seated = |members: &[Member], id: &str| members.iter().any(|member| member.id == id);
        let host = |members: &[Member]| {
            members
                .iter()
                .find(|member| member.host)
                .map(|member| member.id.clone())
        };
        let hosts = host(after);
        Self {
            joined: after
                .iter()
                .filter(|member| !seated(before, &member.id))
                .count(),
            left: before
                .iter()
                .filter(|member| !seated(after, &member.id))
                .count(),
            rehosted: hosts.is_some() && hosts != host(before),
        }
    }
}

/// The session's song playback here is held for, as the player's controls show it: they go dim
/// and say what they wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldSong<'a> {
    /// The song's name, when this app knows it.
    pub name: Option<&'a str>,
    /// Whether moving to another song waits too. Only the host may move the session off a song
    /// that cannot play here, so for everyone else the whole transport waits.
    pub moving_on: bool,
}

/// What the listener asked for: a session of their own, or the one a code names.
#[derive(Clone)]
enum Intent {
    Create,
    Join(String),
}

/// What playback here looked like when it was last shared or brought in step, so a change made
/// here can be told apart from one the session made.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark {
    /// The current track, a file or station included, which the room never hears of.
    track: Option<TrackId>,
    /// The place in the queue that plays, so moving on to another copy of the same song counts
    /// as another track.
    row: Option<String>,
    playing: bool,
    /// The shared upcoming tracks, and whether each was queued by hand.
    upcoming: Vec<(TrackId, bool)>,
}

impl Mark {
    fn queued(&self) -> Vec<TrackId> {
        self.upcoming
            .iter()
            .filter(|(_, queued)| *queued)
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn context(&self) -> Vec<TrackId> {
        self.upcoming
            .iter()
            .filter(|(_, queued)| !*queued)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// This mark with `queued` as its hand queue, the collection left as it was.
    fn with_queued(mut self, queued: Vec<TrackId>) -> Self {
        let context = self.context().into_iter().map(|id| (id, false));
        self.upcoming = capped(queued.into_iter().map(|id| (id, true)).chain(context)).collect();
        self
    }
}

/// Local playback as last shared with or aligned to the session, so the next position tick
/// knows whether the listener changed anything worth publishing.
#[derive(Clone, Debug, Default)]
struct PublishBaseline {
    mark: Option<Mark>,
    /// `Playback::seeks` when playback was last shared or brought in step.
    seeks: u64,
    /// `Playback::ends` then, so a track playing out is told apart from the listener moving on.
    ends: u64,
    /// Whether a track this app moved the session to is loading. The session hears it as paused
    /// until it plays here, and then where it is heard from.
    starting: bool,
    /// The move this app made to a song while it loaded here, so heard as paused, bound to the
    /// room's own echo of it. Bringing playback in step leaves it, so a failure while it loads,
    /// answered or not, is still known to be meant to play.
    launch: Launch,
    /// The room's hand-queued entries then, so an entry someone else queued since is told apart
    /// from the ones `mark` stands for.
    entries: HashSet<String>,
}

impl PublishBaseline {
    /// Clears the baseline when leaving or dropping a session.
    fn clear(&mut self) {
        self.mark = None;
        self.starting = false;
        self.launch = Launch::No;
        self.entries.clear();
    }

    /// Records `mark` and counters after applying or rejecting a session state so the next tick
    /// treats unchanged local playback as already accounted for.
    fn record(&mut self, mark: Mark, seeks: u64, ends: u64, entries: HashSet<String>) {
        self.mark = Some(mark);
        self.seeks = seeks;
        self.ends = ends;
        self.starting = false;
        self.entries = entries;
    }

    /// Records what this app just published, keeping `starting` set while a picked track loads.
    fn published(
        &mut self,
        mark: Mark,
        seeks: u64,
        ends: u64,
        starting: bool,
        entries: HashSet<String>,
    ) {
        self.mark = Some(mark);
        self.seeks = seeks;
        self.ends = ends;
        self.starting = starting;
        self.entries = entries;
    }

    /// Takes the song held for as what was last shared, so whatever plays here now goes out as a
    /// move off it, even the song the queue here moved on to by itself when that one failed.
    fn moved_off(&mut self, song: TrackId) {
        if let Some(before) = self.mark.as_mut() {
            before.track = Some(song);
            before.row = None;
        }
    }

    /// Says what of playback here goes out, as `changes` does. While the host takes the session
    /// off the song `off` held here, the answer is made on a copy that takes that song as last
    /// shared, handed back to be kept once the room moved off it, and this baseline stays as it
    /// was. A track that played out here meanwhile is one the room never heard, as a file on
    /// this disk, so it never moves the room off the held song, and is taken as heard.
    fn look(
        &mut self,
        off: Option<&TrackId>,
        mark: &Mark,
        counts: (u64, u64),
        loading: bool,
        announces: bool,
    ) -> Look {
        let (seeks, ends) = counts;
        let Some(song) = off else {
            return match self.changes(mark, seeks, ends, loading, announces) {
                Some(changed) => Look::Changed(changed, None),
                None => Look::Unchanged,
            };
        };
        if ends != self.ends {
            // taken as heard, so the host's next change still takes the session over
            self.ends = ends;
            return Look::PlayedOut(song.clone());
        }
        let mut moved = self.clone();
        moved.moved_off(song.clone());
        match moved.changes(mark, seeks, ends, loading, announces) {
            Some(changed) => Look::Changed(changed, Some(Box::new(moved))),
            None => Look::Unchanged,
        }
    }

    /// Says what of the current local playback should be published, or `None` when nothing
    /// changed worth sharing. A track that played out is said only by the member that
    /// `announces`; anyone else advances its baseline once the next track loaded.
    fn changes(
        &mut self,
        mark: &Mark,
        seeks: u64,
        ends: u64,
        loading: bool,
        announces: bool,
    ) -> Option<Changed> {
        let ended = ends != self.ends;
        if ended && !announces {
            if !loading {
                self.mark = Some(mark.clone());
                self.seeks = seeks;
                self.ends = ends;
            }
            return None;
        }
        let started = self.starting && !loading;
        let same = self.mark.as_ref() == Some(mark) && seeks == self.seeks;
        // the next track is heard only once it loads, and that is the moment worth sharing
        if (same && !ended && !started) || (ended && loading) {
            return None;
        }
        let Some(before) = &self.mark else {
            // with nothing shared yet, which place plays says nothing
            return Some(Changed {
                track: true,
                row: false,
                playback: true,
                queue: true,
                context: true,
                ended,
            });
        };
        let row = before.row != mark.row;
        Some(Changed {
            track: ended || row || before.track != mark.track,
            row,
            playback: started || before.playing != mark.playing || seeks != self.seeks,
            queue: before.queued() != mark.queued(),
            context: before.context() != mark.context(),
            ended,
        })
    }
}

/// The room entry playback here was last brought in step with, and the place in the queue here
/// that played it, so the room moving on to another copy of the same song is told apart from a
/// pause or seek of the one playing.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Applied {
    entry: String,
    row: Option<String>,
}

/// The session's song that cannot play here, and playback here as it was held for it, so the
/// listener playing or moving on is told apart from the hold. A queue edit is not such a change:
/// it waits, unsent, until the session moves on.
#[derive(Clone, Debug)]
struct Held {
    song: TrackId,
    /// The song's name, as the room or this account's copy gave it, for the controls to say what
    /// they wait for.
    name: Option<String>,
    mark: Mark,
    /// The rows queued by hand here, in the order of the hand queue last taken as shared, so
    /// the songs playback here moved past are told apart from edits still waiting to go out.
    rows: Vec<String>,
    /// Whether this app already asked the room once to play the song it started here, which
    /// failed before it played, so the members who can play it are never kept waiting for it.
    resumed: bool,
}

/// How many room states a start waits through for its answer before it is given up.
const HEARD: usize = 16;

/// Whether the room is meant to play a song it shows paused: one this app moved it to, heard as
/// paused only while it loaded here, which may fail before it plays. The start is bound to the
/// command that made it and to the room's own echo of that command, by the revision its answer
/// names, so a pause or seek anyone made, before or after, is never taken for it. The room's
/// clock then runs from that pause, so a held song is still moved on from once it would have
/// played out. A pause anyone made on purpose stays a pause.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Launch {
    /// No start of this app's is waiting to play.
    #[default]
    No,
    /// Command `command` moved the room to `song`, paused. `revision` is the room's revision
    /// after it once answered, and `heard` the room states heard since it went out, so its echo
    /// is found whether the answer or the echo comes first.
    Sent {
        song: TrackId,
        command: u64,
        revision: Option<u64>,
        heard: Vec<Playhead>,
    },
    /// The room's echo of the start showed `song` on `entry`, paused at `position` in
    /// milliseconds, stamped `at` on the server's clock, and nothing played, paused, sought or
    /// moved the room since.
    From {
        song: TrackId,
        entry: String,
        position: u64,
        at: u64,
    },
}

impl Launch {
    /// Follows a batch of this app's commands that went out: `plays`, the command among them
    /// that plays, pauses, seeks or moves the room, if any, `starting` while it starts `song`
    /// loading here. A start is waited for anew; anything else that plays the room ends it, and a
    /// batch that only edits the queue leaves it as it was.
    fn published(&mut self, plays: Option<u64>, starting: bool, song: Option<&TrackId>) {
        let Some(command) = plays else {
            return;
        };
        *self = match (starting, song) {
            (true, Some(song)) => Launch::Sent {
                song: song.clone(),
                command,
                revision: None,
                heard: Vec::new(),
            },
            _ => Launch::No,
        };
    }

    /// The song this app started, while it is still meant to play.
    fn song(&self) -> Option<&TrackId> {
        match self {
            Launch::No => None,
            Launch::Sent { song, .. } | Launch::From { song, .. } => Some(song),
        }
    }

    /// Follows the room as one of its revisions, `head`, left it, whoever made it. The start's
    /// own echo binds it; anything after that plays, pauses elsewhere, seeks or moves the room
    /// ends it. A state stamped anew at the same spot, such as a queue edit, keeps it.
    fn hear(&mut self, head: Playhead) {
        match self {
            Launch::No => {}
            Launch::Sent {
                revision: None,
                heard,
                ..
            } => {
                heard.push(head);
                if heard.len() > HEARD {
                    *self = Launch::No;
                }
            }
            Launch::Sent {
                revision: Some(revision),
                song,
                ..
            } => match head.revision.cmp(revision) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => *self = Launch::echoed(song, head),
                // its own state went by unheard, as over a gap read whole
                std::cmp::Ordering::Greater => *self = Launch::No,
            },
            Launch::From {
                entry, position, ..
            } => {
                if head.playing
                    || head.position != *position
                    || head.entry.as_deref() != Some(entry.as_str())
                {
                    *self = Launch::No;
                }
            }
        }
    }

    /// Takes the answer to command `command`, which left the room at `revision`.
    fn answered(&mut self, command: u64, revision: u64) {
        let Launch::Sent {
            command: sent,
            revision: answer,
            heard,
            ..
        } = self
        else {
            return;
        };
        if *sent != command {
            return;
        }
        *answer = Some(revision);
        for head in std::mem::take(heard) {
            self.hear(head);
        }
    }

    /// Ends a start whose command the room refused, or that went out on a link since lost, so
    /// its answer never comes.
    fn refused(&mut self, command: Option<u64>) {
        if let Launch::Sent { command: sent, .. } = self
            && command.is_none_or(|command| command == *sent)
        {
            *self = Launch::No;
        }
    }

    /// The start as the room's own echo of it, `head`, shows it: paused on an entry of `song`.
    fn echoed(song: &TrackId, head: Playhead) -> Launch {
        match (
            head.entry,
            head.song.as_ref() == Some(song) && !head.playing,
        ) {
            (Some(entry), true) => Launch::From {
                song: song.clone(),
                entry,
                position: head.position,
                at: head.at,
            },
            _ => Launch::No,
        }
    }

    /// Where the clock of `song`, which the room shows paused on `entry` at `position`, runs
    /// from as `(position, at)`, when that pause is only this app's start.
    fn paused_at(&self, entry: &str, song: &TrackId, position: u64) -> Option<(u64, u64)> {
        match self {
            Launch::From {
                song: started,
                entry: from,
                position: at_position,
                at,
            } if started == song && from == entry && *at_position == position => {
                Some((position, *at))
            }
            _ => None,
        }
    }
}

/// What a look at playback here found to tell the room.
#[derive(Debug)]
enum Look {
    /// Nothing worth sharing.
    Unchanged,
    /// Something the room never heard played out here while the host took the session off the
    /// held song, which stays held.
    PlayedOut(TrackId),
    /// What changed, and for a host taking the session off a held song, the baseline to keep
    /// once the room moved off it.
    Changed(Changed, Option<Box<PublishBaseline>>),
}

/// Hand-queue edits made here and not sent yet: the queue as last published and the room's
/// entries then. The queue here is read again each time they are made on the room as it stands,
/// so an edit made while they wait goes out with them, until playback here is brought in step.
struct Edits {
    published: Vec<TrackId>,
    known: HashSet<String>,
}

/// The listener's listen together session: the link to the server, the room it reports, and the
/// work of keeping playback here and in the session the same.
pub struct Listening {
    playback: Entity<Playback>,
    queue: Entity<Queue>,
    session: Entity<Session>,
    io: Io,
    room: Option<Room>,
    /// What the listener asked for, which a reconnect asks again.
    intent: Option<Intent>,
    link: Option<Link>,
    hearing: Option<Task<()>>,
    /// The ticket being asked of the Musicat API.
    ticketing: Option<Task<()>>,
    /// The streaming sign-in a ticket was asked for, so one that comes back after another
    /// sign-in took its place is never used.
    epoch: Option<u64>,
    /// Whether this app is switching to the session's provider, which starts with a sign-out of
    /// the one before that must not end the session.
    switching: bool,
    /// Whether a start or join is waiting for the server's answer.
    asking: bool,
    /// The wait before a dropped connection is tried again.
    retry: Option<Task<()>>,
    retries: u32,
    /// The room as the server last described it.
    mirror: Mirror,
    /// Since when the whole room was asked for again after an update went missing. A room that
    /// does not come back within `ANSWER` reconnects.
    resyncing: Option<Instant>,
    /// A state to bring playback in step with once the session's provider is signed in here.
    waiting: Option<Shared>,
    baseline: PublishBaseline,
    /// Whether playback was loading when last looked at, so a load finishing is noticed.
    loading: bool,
    /// Since when the session's next track waits for the one here to play out.
    deferred: Option<Instant>,
    /// The commands sent and not answered yet, and when the first of them went. Nothing more
    /// is sent until all are answered, so every command names entries the app already knows.
    pending: Vec<u64>,
    pending_since: Option<Instant>,
    /// The id the next command goes out with.
    next_command: u64,
    /// Whether, while commands were pending, one was refused or someone else changed the room,
    /// so playback here is put back to the room once they are all answered.
    behind: bool,
    /// Round trips and clock offsets of the latest pings, in milliseconds.
    clock: VecDeque<(u64, i64)>,
    /// Compares playback here with the session's every few seconds while in one.
    checking: Option<Task<()>>,
    code_shown: bool,
    join_shown: bool,
    /// This app's own copies of session tracks from a provider whose artwork is private, read by
    /// id so their covers load with this account. `None` marks a track that could not be read.
    own: HashMap<TrackId, Option<Track>>,
    /// The read of those copies under way, and the songs it asked for.
    reading: Option<Task<()>>,
    asked: Vec<TrackId>,
    /// When a read that failed may be tried again, and how many failed in a row.
    read_after: Option<Instant>,
    read_failures: u32,
    /// Since when the session's song waits for this app's own copy of it.
    waited: Option<Instant>,
    /// The listener's own queue, put aside until the session is over.
    hold: Option<Hold>,
    /// Since when this app, hosting, waits for the server to confirm the session ended. The
    /// session stays until `ended` arrives, and an end asked for while the connection is down
    /// goes out once it is back.
    ending: Option<Instant>,
    /// How many times the end went out without an answer, which a reconnect does not reset.
    end_tries: u32,
    /// Since when the end sent on the link open now waits for its answer.
    end_sent: Option<Instant>,
    /// Edits made here while commands waited for their answer, made again on the room until the
    /// next baseline holds the room's queue, so those edits still go out.
    rebased: Option<Edits>,
    /// The room entry last brought in step with here.
    applied: Option<Applied>,
    /// `Playback::fails` when last looked at, so a track that failed to load here is noticed
    /// once.
    fails: u64,
    /// Whether a failure to load waited for commands still unanswered, when the room may not
    /// show yet the song this app moved it to.
    failed_in_flight: bool,
    /// The session's songs that failed to load here, or whose copy here is not playable. They
    /// are not loaded again, so a failure of this app's own, such as a region or a network, never
    /// takes the song from the others.
    unplayable: HashSet<TrackId>,
    /// The song playback here is held for while the session plays it.
    held: Option<Held>,
    /// The room entry whose copy here, shorter than the session's, waits paused at its end for
    /// the session to move on, told apart from a pause of the listener's.
    parked: Option<String>,
}

impl Listening {
    pub fn new(
        playback: Entity<Playback>,
        queue: Entity<Queue>,
        session: Entity<Session>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&playback, |this, _, cx| this.on_playback(cx))
            .detach();
        // the session hears the position and is kept in step with it
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| this.on_playback(cx))
            .detach();
        cx.observe(&queue, |this, _, cx| this.publish(cx)).detach();
        cx.subscribe(&session, |this, _, event, cx| this.on_session(event, cx))
            .detach();
        cx.on_app_quit(|this, _| this.quit()).detach();
        Self {
            playback,
            queue,
            session,
            io,
            room: None,
            intent: None,
            link: None,
            hearing: None,
            ticketing: None,
            epoch: None,
            switching: false,
            asking: false,
            retry: None,
            retries: 0,
            mirror: Mirror::default(),
            resyncing: None,
            waiting: None,
            baseline: PublishBaseline::default(),
            loading: false,
            deferred: None,
            pending: Vec::new(),
            pending_since: None,
            next_command: 0,
            behind: false,
            clock: VecDeque::new(),
            checking: None,
            code_shown: false,
            join_shown: false,
            own: HashMap::new(),
            reading: None,
            asked: Vec::new(),
            read_after: None,
            read_failures: 0,
            waited: None,
            hold: None,
            ending: None,
            end_tries: 0,
            end_sent: None,
            rebased: None,
            applied: None,
            fails: 0,
            failed_in_flight: false,
            unplayable: HashSet::new(),
            held: None,
            parked: None,
        }
    }

    /// Whether a session can be started or joined: a streaming provider is signed in and the
    /// Musicat API says this account may listen together.
    pub fn available(&self, cx: &App) -> bool {
        self.session.read(cx).client().is_some() && self.feature(cx).is_some()
    }

    /// The session the listener is in.
    pub fn room(&self) -> Option<&Room> {
        self.room.as_ref()
    }

    /// Whether a start or join is on its way.
    pub fn asking(&self) -> bool {
        self.asking && self.room.is_none()
    }

    /// The session's song playback here is held for, while it cannot play here. Play and pause
    /// wait for everyone, and moving on waits for everyone but the host.
    pub fn held(&self) -> Option<HeldSong<'_>> {
        let held = self.held.as_ref()?;
        Some(HeldSong {
            name: held.name.as_deref(),
            moving_on: !self.room.as_ref().is_some_and(Room::hosting),
        })
    }

    /// [`Self::held`] as it reaches the player's controls, which wait for it only while they
    /// steer this app's own playback: another device that has playback plays on untouched by
    /// the hold, so its controls stay as they are.
    pub fn held_here(&self, playback: &Playback, cx: &App) -> Option<HeldSong<'_>> {
        if playback.steered(cx).is_some() {
            return None;
        }
        self.held()
    }

    /// Whether the connection dropped and is being made again.
    pub fn reconnecting(&self) -> bool {
        self.room.is_some() && (self.retry.is_some() || self.asking)
    }

    /// Starts a session on the current provider. Its code shows once the server hands it out.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.room.is_some() || self.asking {
            return;
        }
        let session = self.session.read(cx);
        if session
            .provider_slug()
            .filter(|_| session.client().is_some())
            .is_none()
        {
            return Toasts::show(Outcome::Info, "toast-session-needs-provider", cx);
        }
        self.code_shown = true;
        self.intent = Some(Intent::Create);
        self.connect(cx);
    }

    /// Joins the session `code` names. The server checks that this app has an account for its
    /// provider, and the app switches to it when another one is current.
    pub fn join(&mut self, code: &str, cx: &mut Context<Self>) {
        let code: String = code.chars().filter(char::is_ascii_digit).collect();
        if code.len() != CODE_LENGTH || self.asking {
            return;
        }
        if self.room.as_ref().is_some_and(|room| room.code == code) {
            return;
        }
        // a listener signed in nowhere has nothing to play the session on, and would sit in it
        // hearing none of it
        let session = self.session.read(cx);
        if session
            .provider_slug()
            .filter(|_| session.client().is_some())
            .is_none()
        {
            return Toasts::show(Outcome::Info, "toast-session-join-needs-provider", cx);
        }
        // moving to another session leaves this one at once, best effort, as when the app
        // quits. A host leaving hands the session on rather than ending it for everyone, which
        // only the host's own end does.
        if self.room.is_some() {
            if let Some(link) = &self.link {
                link.send(Request::Leave);
            }
            self.reset(cx);
        }
        self.intent = Some(Intent::Join(code));
        self.connect(cx);
    }

    /// Leaves the session. The host ends it for everyone, which is what its button says; anyone
    /// else leaves on their own. Leaving is best effort: a leave that never reaches the server
    /// ends with the seat's grace period there.
    pub fn leave(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.room.as_ref() else {
            if self.asking {
                // a join on its way is taken back, in case the server seats it meanwhile
                if let Some(link) = &self.link {
                    link.send(Request::Leave);
                }
                self.reset(cx);
            }
            return;
        };
        if room.hosting() {
            return self.end(cx);
        }
        log::info!("listening: leaving the session");
        if let Some(link) = &self.link {
            link.send(Request::Leave);
        }
        self.reset(cx);
        Toasts::show(Outcome::Done, "toast-session-left", cx);
    }

    /// Whether this app, hosting, waits for the server to confirm the session ended.
    pub fn ending(&self) -> bool {
        self.ending.is_some() && self.room.is_some()
    }

    /// Ends the session for everyone. It is over here only once the server says `ended`: an end
    /// that cannot go out now goes out once the connection is back, and one that goes
    /// unanswered reconnects and is sent again, up to `END_TRIES` times.
    fn end(&mut self, cx: &mut Context<Self>) {
        if self.ending.is_none() {
            log::info!("listening: ending the session");
        }
        self.ending.get_or_insert_with(Instant::now);
        self.send_end(cx);
        cx.notify();
    }

    /// Sends the end asked for once the link holds the seat. An end already out waits for its
    /// answer, which the timeout and reconnect paths try again, and one asked for while the seat
    /// is being taken back goes out once `joined` says it is, so only a real try counts.
    fn send_end(&mut self, cx: &mut Context<Self>) {
        let seated = self.link.is_some() && self.room.is_some() && !self.asking;
        if !end_due(self.ending, self.end_sent, seated, self.end_tries) {
            return;
        }
        let Some(link) = &self.link else {
            return;
        };
        if !link.send(Request::End) {
            return self.lost(cx);
        }
        self.end_tries += 1;
        self.end_sent = Some(Instant::now());
    }

    /// Gives up on an end the server never answered: this app leaves the session, best effort,
    /// and the listener's own queue comes back.
    fn end_unanswered(&mut self, cx: &mut Context<Self>) {
        log::warn!("listening: the session's end went unanswered, leaving it");
        if let Some(link) = &self.link {
            link.send(Request::Leave);
        }
        self.reset(cx);
        Toasts::show(Outcome::Failed, "toast-session-end-unanswered", cx);
    }

    /// Removes the member `id` from the session this app hosts. The server refuses it from
    /// anyone who does not host. A link that cannot take it is made again, and the host can
    /// try once more.
    pub fn kick(&mut self, id: &str, cx: &mut Context<Self>) {
        let hosting = self.room.as_ref().is_some_and(Room::hosting);
        let Some(link) = self.link.as_ref().filter(|_| hosting) else {
            return;
        };
        log::info!("listening: removing a member from the session");
        let kick = Request::Kick {
            member: id.to_owned(),
        };
        if !link.send(kick) {
            self.lost(cx);
        }
    }

    /// Lets go of the link as the app quits, leaving the session first, within the time the app
    /// gives quitting. The queue put aside stays saved for the next launch.
    fn quit(&mut self) -> impl Future<Output = ()> + use<> {
        let link = self.link.take();
        if let (Some(link), true) = (&link, self.room.is_some()) {
            link.send(Request::Leave);
        }
        async move {
            if let Some(link) = link {
                link.shut().await;
            }
        }
    }

    /// Whether the code of the session this app is in is on show.
    pub fn code_shown(&self) -> bool {
        self.code_shown && self.room.is_some()
    }

    pub fn show_code(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.code_shown = shown;
        cx.notify();
    }

    /// Whether the dialog that takes a code to join is open.
    pub fn join_shown(&self) -> bool {
        self.join_shown
    }

    pub fn show_join(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.join_shown = shown;
        cx.notify();
    }

    /// The Musicat API's listen together tickets, when this account has them.
    fn feature(&self, cx: &App) -> Option<std::sync::Arc<dyn ListenTogether>> {
        self.session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn ListenTogether>()
    }

    /// The listener's name and picture, as the ticket shows them to the others. A self-hosted
    /// server's picture url carries its credentials, so it is left out.
    fn me(&self, cx: &App) -> (Option<String>, Option<String>) {
        let session = self.session.read(cx);
        match session.state() {
            SessionState::SignedIn(profile) => (
                Some(profile.display_name.clone()),
                profile.avatar.clone().filter(|_| session.public_art()),
            ),
            _ => (None, None),
        }
    }

    /// The request that seats this app: a new session, the one a code names, or after a dropped
    /// connection the seat it held, which never seats it anew.
    fn first_request(&self, cx: &App) -> Option<Request> {
        let session = self.session.read(cx);
        let current = session
            .provider_slug()
            .filter(|_| session.client().is_some());
        let mut providers: Vec<String> = session
            .connected()
            .map(|info| info.slug.to_owned())
            .collect();
        // a guest session plays without an account stored, and counts while it is current
        if let Some(current) = current
            && !providers.iter().any(|slug| slug == current)
        {
            providers.push(current.to_owned());
        }
        seat_request(
            self.room.as_ref(),
            self.intent.as_ref()?,
            current,
            providers,
        )
    }

    /// Asks the Musicat API for a ticket, then opens the link with it. Every connection takes a
    /// fresh ticket, since the server takes each one once.
    fn connect(&mut self, cx: &mut Context<Self>) {
        let Some(feature) = self.feature(cx) else {
            self.reset(cx);
            return Toasts::show(Outcome::Info, "toast-session-needs-server", cx);
        };
        let (name, picture) = self.me(cx);
        let epoch = self.session.read(cx).streaming_epoch();
        self.epoch = epoch;
        self.asking = true;
        self.ticketing = Some(self.io.load(
            async move { feature.ticket(name.as_deref(), picture.as_deref()).await },
            move |this: &mut Self, ticket, cx| {
                this.ticketing = None;
                // a ticket asked for by the account before another signed in is never used
                if this.session.read(cx).streaming_epoch() != epoch {
                    return this.abandon(cx);
                }
                match ticket {
                    Ok(ticket) => this.open(ticket, cx),
                    Err(error) => {
                        log::warn!("listening: cannot get a ticket: {error:#}");
                        this.lost(cx);
                    }
                }
            },
            cx,
        ));
        cx.notify();
    }

    /// Opens the link with `ticket` and asks for the seat.
    fn open(&mut self, ticket: ListenTicket, cx: &mut Context<Self>) {
        let Some(first) = self.first_request(cx) else {
            return self.reset(cx);
        };
        #[cfg(debug_assertions)]
        let url = std::env::var(SERVER)
            .ok()
            .map(|forced| forced.trim().to_owned())
            .filter(|forced| !forced.is_empty())
            .unwrap_or(ticket.url);
        #[cfg(not(debug_assertions))]
        let url = ticket.url;
        // a ticket never crosses the network in the clear, whatever named the address
        if !ListenTicket::safe_url(&url) {
            log::warn!("listening: the server's address is not a secure websocket");
            self.reset(cx);
            return Toasts::show(Outcome::Failed, "toast-session-failed", cx);
        }
        let (link, heard) = Link::open(&self.io, url, ticket.ticket, first);
        self.link = Some(link);
        self.pending.clear();
        self.pending_since = None;
        self.hearing = Some(self.listen(heard, cx));
        cx.notify();
    }

    fn listen(&mut self, mut heard: Receiver<Heard>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(first) = heard.recv().await {
                let lost = this.update(cx, |this, cx| {
                    let mut lost = false;
                    for one in
                        std::iter::once(first).chain(std::iter::from_fn(|| heard.try_recv().ok()))
                    {
                        match one {
                            Heard::Reply(reply) => this.on_reply(*reply, cx),
                            Heard::Lost => lost = true,
                        }
                    }
                    if lost {
                        this.lost(cx);
                    }
                    lost
                });
                if !matches!(lost, Ok(false)) {
                    break;
                }
            }
        })
    }

    fn on_reply(&mut self, reply: Reply, cx: &mut Context<Self>) {
        match reply {
            Reply::Welcome { .. } => {}
            Reply::Joined {
                code,
                provider,
                you,
                resume,
                members,
                state,
            } => self.joined(
                Room {
                    code,
                    provider,
                    members,
                    you,
                    resume,
                },
                state,
                cx,
            ),
            Reply::Members { members } => self.note_members(members),
            Reply::Update { by, state } => {
                if self.resyncing.is_some() {
                    return;
                }
                let Ok(moved) = self.mirror.update(state) else {
                    log::info!("listening: missed part of the room, reading it again");
                    return self.resync(cx);
                };
                self.baseline.launch.hear(self.mirror.playhead());
                let ours = self.room.as_ref().is_some_and(|room| room.you == by);
                match (ours, self.pending.is_empty()) {
                    // A queue-only echo may carry a remote advance we still need to follow.
                    (true, _) if moved => self.bind_own(),
                    (true, _) => {}
                    (false, true) => self.follow_room(cx),
                    (false, false) => self.behind = true,
                }
            }
            Reply::Snapshot { state } => {
                if self.mirror.replace(state).is_err() {
                    log::warn!("listening: the room came back incomplete, reconnecting");
                    return self.lost(cx);
                }
                self.baseline.launch.hear(self.mirror.playhead());
                self.resyncing = None;
                match self.pending.is_empty() {
                    true => self.follow_room(cx),
                    false => self.behind = true,
                }
            }
            Reply::Ack { id, revision } => {
                self.baseline.launch.answered(id, revision);
                self.answered(id, cx);
            }
            Reply::Rejected { id, reason } => {
                self.baseline.launch.refused(Some(id));
                log::info!("listening: the room refused a change: {reason:?}");
                if reason == Reason::QueueFull {
                    Toasts::show(Outcome::Info, "toast-session-queue-full", cx);
                }
                self.behind = true;
                self.answered(id, cx);
            }
            Reply::Pong { t, now } => self.sample(t, now),
            Reply::Ended => {
                log::info!("listening: the host ended the session");
                self.reset(cx);
                Toasts::show(Outcome::Info, "toast-session-ended", cx);
            }
            Reply::Kicked => {
                log::info!("listening: the host removed this app from the session");
                self.reset(cx);
                Toasts::show(Outcome::Info, "toast-session-kicked", cx);
            }
            Reply::Replaced => {
                // this account went on listening from another device
                log::info!("listening: the seat moved to another device");
                self.reset(cx);
                Toasts::show(Outcome::Info, "toast-session-left", cx);
            }
            Reply::Error { reason, provider } => self.refused(reason, provider, cx),
        }
        cx.notify();
    }

    /// Says in the log what session this app just joined, since every line after it is read
    /// against that. Members are counted and never named: a name comes from an account, and the
    /// log is what a listener hands over when something goes wrong.
    fn note_joined(&self) {
        let Some(room) = &self.room else {
            return;
        };
        log::info!(
            "listening: joined a session of {} on {} as {}",
            room.members.len(),
            room.provider,
            match room.hosting() {
                true => "the host",
                false => "a member",
            }
        );
    }

    /// Keeps the session's members, and says in the log what changed among them.
    fn note_members(&mut self, members: Vec<Member>) {
        let Some(room) = self.room.as_mut() else {
            return;
        };
        let before = std::mem::replace(&mut room.members, members);
        self.note_turnover(&before);
    }

    /// Says in the log how many came and went since the members were `before` and whether the
    /// host changed, since what a member does is read against the list.
    fn note_turnover(&self, before: &[Member]) {
        let Some(room) = &self.room else {
            return;
        };
        let turnover = Turnover::between(before, &room.members);
        let seated = room.members.len();
        if turnover.joined > 0 {
            log::info!(
                "listening: {} joined, {seated} in the session",
                turnover.joined
            );
        }
        if turnover.left > 0 {
            log::info!("listening: {} left, {seated} in the session", turnover.left);
        }
        if turnover.rehosted {
            log::info!(
                "listening: {} hosts the session now",
                match room.hosting() {
                    true => "this app",
                    false => "another member",
                }
            );
        }
    }

    /// Binds the room entry this app's own command moved to to the place here it published,
    /// so the room moving on from it is told apart from the echo, and a later move to another
    /// copy of the same song switches here rather than being taken for a pause.
    fn bind_own(&mut self) {
        let shared = self.mirror.shared();
        let current = shared
            .current
            .as_ref()
            .and_then(|(entry, track)| Some((entry.as_str(), track.id.as_ref()?)));
        if let Some(applied) = own_echo(current, self.baseline.mark.as_ref()) {
            self.applied = Some(applied);
        }
    }

    /// Takes the seat the server gave: the whole room, and on first joining, the listener's own
    /// queue put aside. Joining someone else's session adopts the room as it is and never shares
    /// what played here; starting one shares it.
    fn joined(&mut self, room: Room, state: wire::State, cx: &mut Context<Self>) {
        // a room without its queue or collection cannot stand for the session, so the seat is
        // asked for again rather than taken over playback here
        if !state.is_whole() {
            log::warn!("listening: the session came back incomplete");
            return self.lost(cx);
        }
        let first = self.room.is_none();
        let creating = matches!(self.intent, Some(Intent::Create));
        self.asking = false;
        self.retries = 0;
        self.retry = None;
        let before = self.room.replace(room).map(|room| room.members);
        self.mirror.replace(state).ok();
        self.baseline.launch.hear(self.mirror.playhead());
        self.resyncing = None;
        self.behind = false;
        if first {
            let hold = self
                .playback
                .update(cx, |playback, cx| playback.begin_together(!creating, cx));
            self.hold = Some(hold);
            self.note_joined();
        }
        // a seat taken back is told the members as they are now and is left out of the list
        // sent to the others, so whoever came or went while it was away is counted here
        if let Some(before) = &before {
            self.note_turnover(before);
        }
        self.follow_provider(cx);
        // the room's own state wins; an idle room stays idle until someone here picks a song,
        // except for the listener who just opened it, whose playback is the room's first
        match (self.mirror.idle(), first && creating) {
            (false, _) => self.follow_room(cx),
            (true, true) => {
                self.baseline.clear();
                self.publish(cx);
            }
            // a seat taken back keeps the edits that never went out, and sends them
            (true, false) => {
                self.follow_room(cx);
                self.publish(cx);
            }
        }
        self.checking = Some(self.check_every(cx));
        // an end asked for while the connection was down goes out now the seat is back
        self.send_end(cx);
    }

    /// Says why the server turned down a start or join. A refusal of anything else only goes to
    /// the log, since the session carries on.
    fn refused(&mut self, reason: Reason, provider: Option<String>, cx: &mut Context<Self>) {
        if !self.asking {
            log::warn!("listening: the server refused a request: {reason:?}");
            // an end from a seat that no longer hosts is refused, and the session carries on
            if reason == Reason::Forbidden && self.ending.take().is_some() {
                self.end_tries = 0;
                self.end_sent = None;
                Toasts::show(Outcome::Failed, "toast-session-end-failed", cx);
            }
            return;
        }
        // a seat asked back after a dropped connection is never traded for a new one: whatever
        // the refusal, the session is given up and the listener's own queue comes back
        let rejoining = self.room.is_some();
        self.reset(cx);
        let key = match reason {
            Reason::NotFound if rejoining => "toast-session-ended",
            Reason::NotFound => "toast-session-not-found",
            Reason::Gone => "toast-session-lost",
            Reason::Full => "toast-session-full",
            Reason::RateLimited => "toast-session-rate-limited",
            Reason::TooMany => "toast-session-too-many",
            Reason::Provider => {
                let slug = provider.unwrap_or_default();
                let name = self
                    .session
                    .read(cx)
                    .account(&slug)
                    .map_or_else(|| slug.clone(), |(name, _)| name.to_owned());
                return Toasts::about(Outcome::Failed, "toast-session-provider", name, cx);
            }
            Reason::Unauthorized
            | Reason::Busy
            | Reason::Version
            | Reason::Unsupported
            | Reason::Forbidden
            | Reason::Stale
            | Reason::QueueFull
            | Reason::Invalid
            | Reason::Unknown => "toast-session-failed",
        };
        Toasts::show(Outcome::Failed, key, cx);
    }

    /// Tries a dropped connection again with a fresh ticket, a little later each time, or gives
    /// up on it. The seat waits on the server for a minute, host role and all.
    fn lost(&mut self, cx: &mut Context<Self>) {
        // what the listener edited after the commands still out was never sent, and goes out
        // on the room as it stands once the seat is back; the commands themselves never do
        if !self.pending.is_empty() {
            self.stage_unsent(cx);
        }
        self.link = None;
        self.hearing = None;
        self.pending.clear();
        self.pending_since = None;
        self.baseline.launch.refused(None);
        // an end out on the link lost waits no more, and goes out again once the seat is back
        self.end_sent = None;
        // the seat taken back reads the whole room
        self.resyncing = None;
        // a wait at the end is taken up again from the room read once the seat is back
        self.parked = None;
        if self.room.is_none() {
            if self.asking {
                self.reset(cx);
                Toasts::show(Outcome::Failed, "toast-session-unreachable", cx);
            }
            return;
        }
        match give_up(self.ending, self.end_tries, self.retries) {
            Some(GiveUp::End) => return self.end_unanswered(cx),
            Some(GiveUp::Session) => {
                self.reset(cx);
                return Toasts::show(Outcome::Failed, "toast-session-lost", cx);
            }
            None => {}
        }
        let wait = Duration::from_secs(1 << self.retries.min(4));
        self.retries += 1;
        self.asking = false;
        log::info!("listening: connection lost, trying again in {wait:?}");
        self.retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                this.retry = None;
                if this.room.is_some() {
                    this.connect(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Drops the session and everything kept about it, and puts the listener's own queue back.
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.room = None;
        self.intent = None;
        self.link = None;
        self.hearing = None;
        self.ticketing = None;
        self.epoch = None;
        self.switching = false;
        self.asking = false;
        self.retry = None;
        self.retries = 0;
        self.mirror = Mirror::default();
        self.resyncing = None;
        self.waiting = None;
        self.baseline.clear();
        self.checking = None;
        self.deferred = None;
        self.loading = false;
        self.clock.clear();
        self.pending.clear();
        self.pending_since = None;
        self.behind = false;
        self.code_shown = false;
        self.ending = None;
        self.end_tries = 0;
        self.end_sent = None;
        self.rebased = None;
        self.applied = None;
        self.parked = None;
        self.forget_own();
        let hold = self.hold.take();
        self.playback
            .update(cx, |playback, cx| playback.end_together(hold, cx));
        cx.notify();
    }

    /// Forgets the collections `gone` names in the listener's own queue while a session has it
    /// put aside, where the queue itself cannot reach it.
    pub(crate) fn forget_held_origins(&mut self, gone: fn(&crate::Origin) -> bool) {
        if let Some(hold) = self.hold.as_mut() {
            hold.forget_origins(gone);
        }
    }

    /// Drops the session, or the start or join on its way, because the account signed out. The
    /// seat is given up, and the queue put aside is not brought back, since it belongs to the
    /// account that went.
    fn abandon(&mut self, cx: &mut Context<Self>) {
        let seated = self.room.is_some();
        // a seat on its way is given up too, in case the server took the join before the
        // link was let go
        if let Some(link) = &self.link {
            link.send(Request::Leave);
        }
        self.hold = None;
        self.reset(cx);
        if seated {
            Toasts::show(Outcome::Info, "toast-session-left", cx);
        }
    }

    /// Forgets the copies of the session's songs read with this account, and any read of them
    /// under way.
    fn forget_own(&mut self) {
        // what could not play under the account before may play under this one
        self.unplayable.clear();
        self.held = None;
        self.own.clear();
        self.reading = None;
        self.asked.clear();
        self.read_after = None;
        self.read_failures = 0;
        self.waited = None;
    }

    /// Asks for the whole room after an update went missing. A link that cannot take the
    /// request is made again, which reads the whole room too.
    fn resync(&mut self, cx: &mut Context<Self>) {
        match self
            .link
            .as_ref()
            .is_some_and(|link| link.send(Request::Resync))
        {
            true => self.resyncing = Some(Instant::now()),
            false => self.lost(cx),
        }
    }

    /// Notes the answer to command `id`. Once every command is answered, playback here is put
    /// back to the room if one was refused or someone else changed it meanwhile, and whatever
    /// the listener changed since goes out.
    fn answered(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending.retain(|pending| *pending != id);
        if !self.pending.is_empty() {
            return;
        }
        self.pending_since = None;
        // the room as the commands left it can differ from what was meant, as when a song was
        // queued after an entry someone else just took out, and then the room's order wins
        let diverged = self
            .baseline
            .mark
            .as_ref()
            .is_some_and(|mark| mark.upcoming != self.room_upcoming());
        if std::mem::take(&mut self.behind) || diverged {
            // the queue the listener edited while the answers were on their way keeps those
            // edits, made again on the room as it is now, whatever plays there
            self.stage_unsent(cx);
            self.follow_room(cx);
        }
        self.publish(cx);
    }

    /// Keeps the hand-queue edits made here since the last publish, which nothing sent, to be
    /// made again on the room before playback here is brought in step with it. Edits kept
    /// already stay as they were, with the room's entries as they stood then.
    fn stage_unsent(&mut self, cx: &App) {
        if self.rebased.is_some() {
            return;
        }
        let Some(published) = self.baseline.mark.as_ref().map(Mark::queued) else {
            return;
        };
        if published != self.mark(cx).queued() {
            self.rebased = Some(Edits {
                published,
                known: self.baseline.entries.clone(),
            });
        }
    }

    /// `upcoming`, the room's, with its hand queue edited as the listener edited it meanwhile,
    /// when edits wait to go out. Those edits then go out as commands of their own.
    fn rebased_upcoming(&self, upcoming: Vec<(Track, bool)>, cx: &App) -> Vec<(Track, bool)> {
        let Some(edits) = &self.rebased else {
            return upcoming;
        };
        let you = self.room.as_ref().map_or("", |room| room.you.as_str());
        let (queued, context): (Vec<_>, Vec<_>) =
            upcoming.into_iter().partition(|(_, queued)| *queued);
        let room = self.mirror.standing(&edits.known, you);
        let mut songs: HashMap<TrackId, Track> = local_songs(self.queue.read(cx));
        songs.extend(
            queued
                .into_iter()
                .filter_map(|(track, _)| Some((track.id.clone()?, track))),
        );
        // the queue here as it is now, so an edit made while these waited is kept too
        let here = self.mark(cx).queued();
        rebase(&edits.published, &here, &room)
            .iter()
            .filter_map(|id| Some((songs.get(id)?.clone(), true)))
            .chain(context)
            .collect()
    }

    /// Makes the hand queue here the one `upcoming` holds, keeping the collection that plays
    /// here when the room is idle or its current song cannot play here.
    fn keep_edits(&mut self, upcoming: Vec<(Track, bool)>, cx: &mut Context<Self>) {
        let context: Vec<(Track, bool)> = self
            .queue
            .read(cx)
            .shared_upcoming(WINDOW)
            .filter(|(_, queued)| !queued)
            .map(|(track, _)| (track.clone(), false))
            .collect();
        let tracks = upcoming
            .into_iter()
            .filter(|(_, queued)| *queued)
            .chain(context)
            .collect();
        self.queue
            .update(cx, |queue, cx| queue.share_upcoming(tracks, cx));
    }

    /// The room's upcoming songs as playback here would show them, each with whether it was
    /// queued by hand.
    fn room_upcoming(&self) -> Vec<(TrackId, bool)> {
        let shared = self.mirror.shared();
        let (queued, context): (Vec<_>, Vec<_>) =
            shared.upcoming.iter().partition(|(_, queued)| *queued);
        let upcoming = queued
            .into_iter()
            .chain(context.into_iter().take(WINDOW))
            .filter_map(|(track, queued)| Some((track.id.clone()?, *queued)))
            .filter(|(id, _)| !id.is_local());
        capped(upcoming).collect()
    }

    /// Brings playback here in step with the room as the mirror holds it.
    fn follow_room(&mut self, cx: &mut Context<Self>) {
        let mut shared = self.mirror.shared();
        if shared.current.is_none() {
            // the room stopped: what was shared before plays on here only until it is changed,
            // and nothing still waiting to come up from an earlier state starts after all. Edits
            // to the hand queue still waiting to go out are kept, to go out on the next look.
            self.waiting = None;
            self.waited = None;
            self.deferred = None;
            // nothing is held for once the room plays nothing
            self.release(cx);
            self.stage_unsent(cx);
            if self.rebased.is_some() {
                shared.upcoming = self.rebased_upcoming(shared.upcoming, cx);
                self.keep_edits(shared.upcoming, cx);
            }
            self.settle_baseline(cx);
            return;
        }
        // the hand queue is made from the room's when it is applied, which may be a while yet
        // for a song waiting for its cover or for the one here to play out
        self.waiting = Some(shared);
        self.catch_up(cx);
    }

    /// Takes playback here as it is for what was last shared, so nothing is sent until the
    /// listener changes it.
    fn settle_baseline(&mut self, cx: &mut Context<Self>) {
        let mut mark = self.mark(cx);
        // edits made again on the room have not reached it yet, and go out on the next look
        if self.rebased.take().is_some() {
            let context = mark.context().into_iter().map(|id| (id, false));
            let queued = self
                .room_upcoming()
                .into_iter()
                .filter(|(_, queued)| *queued);
            mark.upcoming = capped(queued.chain(context)).collect();
        }
        let (seeks, ends) = {
            let playback = self.playback.read(cx);
            (playback.seeks(), playback.ends())
        };
        self.baseline
            .record(mark, seeks, ends, self.mirror.queued_entries());
    }

    /// Follows playback here: a state waiting for its track to come up, a change to share, and a
    /// track that just loaded, which is brought in step while a seek still costs nothing heard.
    fn on_playback(&mut self, cx: &mut Context<Self>) {
        // a preview is heard here alone, and the session hears again once it is over
        if self.playback.read(cx).previewing().is_some() {
            return;
        }
        self.notice_failure(cx);
        let loading = self.playback.read(cx).is_loading();
        let loaded = std::mem::replace(&mut self.loading, loading) && !loading;
        if self.waiting.is_some() {
            self.catch_up(cx);
        }
        self.publish(cx);
        if loaded {
            self.realign(NUDGE, cx);
        }
    }

    /// Leaves the session when the listener signs out or moves to another provider than the
    /// session's, and brings playback in step once the session's provider is signed in. A
    /// sign-out drops a start or join still on its way too, so nothing asked for one account is
    /// used for the next.
    fn on_session(&mut self, event: &SessionEvent, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let room = self.room.as_ref().map(|room| room.provider.as_str());
        let ours = room.is_some() && session.provider_slug() == room;
        let signed = signed(
            event,
            Seat {
                seated: room.is_some(),
                starting: self.asking || self.ticketing.is_some() || self.retry.is_some(),
                switching: self.switching,
                ours,
                gone: !session.is_pending() && (!ours || session.client().is_none()),
            },
        );
        if matches!(event, SessionEvent::SignedOut) {
            self.switching = false;
        }
        match signed {
            Signed::Stay => {}
            Signed::Abandon => self.abandon(cx),
            Signed::Leave => self.leave(cx),
            Signed::Reread => {
                // copies read by the account signed in before must not show under this one
                self.forget_own();
                cx.notify();
                let shared = self.mirror.shared();
                self.read_own(&shared, cx);
                self.catch_up(cx);
            }
            Signed::CatchUp => self.catch_up(cx),
        }
    }

    /// Switches to the session's provider when another one is current here. The server already
    /// checked that this app has an account for it.
    fn follow_provider(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.room.as_ref().map(|room| room.provider.clone()) else {
            return;
        };
        if self.session.read(cx).provider_slug() == Some(provider.as_str()) {
            return;
        }
        log::info!("listening: switching to {provider} for the session");
        self.session
            .update(cx, |session, cx| session.switch(&provider, cx));
        // the switch signs the provider before out, which is no reason to leave
        self.switching = self.session.read(cx).provider_slug() == Some(provider.as_str());
    }

    /// Whether the session's provider is the one signed in here, so its tracks can play.
    fn ready(&self, cx: &App) -> bool {
        let Some(room) = &self.room else {
            return false;
        };
        let session = self.session.read(cx);
        session.provider_slug() == Some(room.provider.as_str())
            && matches!(session.state(), SessionState::SignedIn(_))
    }

    /// Brings playback in step with the state waiting for it, once that can play here. Where
    /// the provider's artwork is private, the song waits up to `OWN_WAIT` for this app's own copy
    /// of it, cover and all, and then plays without one until the copy comes.
    fn catch_up(&mut self, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        let Some(state) = self.waiting.take() else {
            return;
        };
        self.read_own(&state, cx);
        // a track that plays here already, as one this app started does, needs no copy first
        let current = state.track_id();
        let here = self
            .queue
            .read(cx)
            .current()
            .and_then(|track| track.id.clone());
        let failed = self.read_after.is_some();
        // only a cover that could not travel is worth holding the song for; album and artist
        // links fill in once the copy comes
        let private = !self.session.read(cx).public_art();
        if private
            && !failed
            && current.is_some_and(|id| here.as_ref() != Some(id) && self.unread(id))
        {
            let since = *self.waited.get_or_insert_with(Instant::now);
            if since.elapsed() < OWN_WAIT {
                self.waiting = Some(state);
                return;
            }
        }
        self.waited = None;
        let state = self.with_own(state, private);
        self.apply(state, cx);
    }

    /// Whether this app still needs its own copy of track `id`, which carries what the session
    /// does not: the album and artists to link to, and where the provider's artwork is private,
    /// the cover.
    fn unread(&self, id: &TrackId) -> bool {
        id.provider().is_some() && !self.own.contains_key(id)
    }

    /// Reads with this app's own account the songs of `state` it has no copy of, `OWN_BATCH` at
    /// a time, the one playing first: a read of songs further on gives way to it. Once read,
    /// they replace the session's copies in the queue. A song the account does not know is
    /// remembered as such; a read that failed is tried again later rather than at once, so a
    /// provider that is down is not asked again and again.
    fn read_own(&mut self, state: &Shared, cx: &mut Context<Self>) {
        let current = state.track_id().filter(|id| self.unread(id)).cloned();
        if let Some(id) = &current
            && self.reading.is_some()
            && !self.asked.contains(id)
        {
            self.reading = None;
            self.asked.clear();
        }
        if self.reading.is_some() || self.read_after.is_some_and(|after| Instant::now() < after) {
            return;
        }
        let asked: Vec<TrackId> = match current {
            Some(id) => vec![id],
            None => {
                let mut seen = HashSet::new();
                state
                    .upcoming
                    .iter()
                    .filter_map(|(track, _)| track.id.clone())
                    .filter(|id| self.unread(id) && seen.insert(id.clone()))
                    .take(OWN_BATCH)
                    .collect()
            }
        };
        if asked.is_empty() {
            return;
        }
        let session = self.session.read(cx);
        let Some(client) = session.client() else {
            return;
        };
        let epoch = session.streaming_epoch();
        let ids: Vec<String> = asked.iter().map(TrackId::to_string).collect();
        self.asked = asked.clone();
        self.reading = Some(self.io.load(
            async move { client.tracks_by_id(&ids).await },
            move |this: &mut Self, read, cx| {
                this.reading = None;
                this.asked.clear();
                // copies read by an account that has since gone are not this one's to show
                if this.session.read(cx).streaming_epoch() != epoch {
                    return;
                }
                match read {
                    Ok(mut read) => {
                        this.read_after = None;
                        this.read_failures = 0;
                        for id in asked {
                            let track = read.remove(&id.to_string());
                            this.own.insert(id, track);
                        }
                    }
                    Err(error) => {
                        log::warn!("listening: cannot read the session's tracks: {error:#}");
                        let wait = OWN_RETRY * (1 << this.read_failures.min(OWN_RETRIES));
                        this.read_failures += 1;
                        this.read_after = Some(Instant::now() + wait);
                    }
                }
                this.keep_own(cx);
                let own = &this.own;
                this.queue.update(cx, |queue, cx| {
                    queue.refresh(|id| own.get(id).and_then(Option::as_ref), cx)
                });
                // playback keeps a copy of its track, which may have moved on to one just read
                let playing = this
                    .playback
                    .read(cx)
                    .track()
                    .and_then(|track| track.id.clone());
                if let Some(Some(copy)) = playing.and_then(|id| this.own.get(&id)).cloned() {
                    this.playback
                        .update(cx, |playback, cx| playback.refresh_track(&copy, cx));
                }
                let shared = this.mirror.shared();
                this.read_own(&shared, cx);
                this.catch_up(cx);
            },
            cx,
        ));
    }

    /// Lets go of the copies of songs the room no longer holds and that no longer play here, so
    /// they stay as many as the room has.
    fn keep_own(&mut self, cx: &App) {
        let shared = self.mirror.shared();
        let playing = self
            .playback
            .read(cx)
            .track()
            .and_then(|track| track.id.clone());
        let kept: HashSet<&TrackId> = shared
            .track()
            .into_iter()
            .chain(shared.upcoming.iter().map(|(track, _)| track))
            .filter_map(|track| track.id.as_ref())
            .chain(playing.as_ref())
            .collect();
        self.own.retain(|id, _| kept.contains(id));
    }

    /// `state` with this app's own copy of each track it read. When the provider's artwork is
    /// `private`, any other track shows no cover rather than whatever url another member sent.
    fn with_own(&self, mut state: Shared, private: bool) -> Shared {
        let own = |track: Track| match track.id.as_ref().and_then(|id| self.own.get(id)) {
            Some(Some(copy)) => copy.clone(),
            _ if private => Track {
                cover: None,
                ..track
            },
            _ => track,
        };
        state.current = state.current.map(|(entry, track)| (entry, own(track)));
        state.upcoming = state
            .upcoming
            .into_iter()
            .map(|(track, queued)| (own(track), queued))
            .collect();
        state
    }

    /// Plays what `state` says, from where the session is now. Only what differs is touched, so
    /// a pause from another member does not reload the track here.
    fn apply(&mut self, mut state: Shared, cx: &mut Context<Self>) {
        let Some(track) = state.track().cloned() else {
            return;
        };
        let Some(id) = track.id.clone() else {
            return;
        };
        let Some(entry) = state.current.as_ref().map(|(entry, _)| entry.clone()) else {
            return;
        };
        // a song that failed here, or that this account's copy says will not play, is not
        // loaded: the session stays on it for the others, and this app waits for the next one
        if !track.playable || self.unplayable.contains(&id) {
            self.unplayable.insert(id.clone());
            return self.stay_on(id, cx);
        }
        // a copy that already ended early here stays held through a queue edit or a read of the
        // room, rather than be loaded again only to end at once; a seek back into it lets go
        let held = self.held.as_ref().map(|held| &held.song);
        if still_over(
            held,
            &id,
            state.playing,
            self.unclamped(&state),
            track.duration,
        ) {
            return self.stay_on(id, cx);
        }
        self.release(cx);
        if state.playing && self.finishing(&id, cx) {
            self.waiting = Some(state);
            return;
        }
        // edits made here that never went out, while this state waited included, are made on
        // the room's hand queue now, so taking it over keeps them
        self.stage_unsent(cx);
        state.upcoming = self.rebased_upcoming(state.upcoming, cx);
        let at = self.expected(&state);
        let queue = self.queue.clone();
        let current = queue.read(cx).current().and_then(|track| track.id.clone());
        let row = queue.read(cx).current_uid().map(str::to_owned);
        let switch = switches(
            current.as_ref(),
            row.as_deref(),
            &id,
            &entry,
            self.applied.as_ref(),
        );
        let next = state.upcoming.clone();
        let upcoming = ids(&next);
        let shown = upcoming_ids(queue.read(cx));
        // the copy here may be shorter than the session's, and over already: it is loaded
        // paused at its end rather than only to end at once, which would play the next song
        // here ahead of everyone. One already waiting there stays so through a queue edit, and
        // one that would be sought off its end waits instead, while one playing out on its own
        // is left to.
        let announces = self.room.as_ref().is_some_and(Room::announces);
        let here = self.playback.read(cx);
        let waits = switch || !here.wants_playing() || apart(here.live_position(), at) > DRIFT;
        let over = waits
            && waits_at_end(
                state.playing,
                announces,
                self.unclamped(&state),
                track.duration,
            );
        if over {
            log::debug!("listening: the copy here is already over, waiting for the session");
        }
        self.parked = over.then(|| entry.clone());
        let playing = state.playing && !over;
        let mut refused = false;
        self.playback.update(cx, |playback, cx| {
            playback.locally(cx, |playback, cx| {
                if switch {
                    // a track this queue already has is moved on to, so the rest of it stays
                    let upcoming_index = queue.read(cx).upcoming_index(&id);
                    let share = |cx: &mut Context<Playback>| {
                        queue.update(cx, |queue, cx| queue.share_upcoming(next, cx));
                    };
                    if apply_track_switch(
                        &mut (&mut *playback, &mut *cx),
                        upcoming_index,
                        playing,
                        |(playback, cx), index| {
                            playback.play_upcoming_at(index, at, Some(false), cx)
                        },
                        |(playback, cx)| {
                            playback.start_at(vec![track], 0, None, at, Some(false), cx)
                        },
                        |(playback, cx)| playback.pause(cx),
                        |(_, cx)| share(cx),
                    ) {
                        log::info!("listening: playing {id} from {at:?} for the session");
                    } else {
                        refused = true;
                    }
                    return;
                }
                if upcoming != shown {
                    queue.update(cx, |queue, cx| queue.share_upcoming(next, cx));
                }
                let toggled = playing != playback.wants_playing();
                match (playing, toggled) {
                    (true, true) => playback.resume(cx),
                    (false, true) => playback.pause(cx),
                    _ => {}
                }
                // a pause or resume lands on the exact spot, where a seek costs nothing heard
                let tolerance = match toggled || !playing {
                    true => NUDGE,
                    false => DRIFT,
                };
                if !playback.is_loading() && apart(playback.live_position(), at) > tolerance {
                    playback.seek(at, cx);
                }
            })
        });
        // A refused switch leaves the old queue untouched. Apply just the rebased hand queue
        // before recording the baseline, or the next publish could remove another member's edits.
        if refused && self.rebased.is_some() {
            self.keep_edits(state.upcoming, cx);
        }
        // Record the resulting local playback, including unchanged playback after a refused
        // switch, so the next position tick does not send the old song back.
        self.deferred = None;
        self.settle_baseline(cx);
        // a refused switch still plays the entry before, and moves on once the room says again
        if !refused {
            self.applied = Some(Applied {
                entry,
                row: self.queue.read(cx).current_uid().map(str::to_owned),
            });
        }
    }

    /// Whether the session has moved on to `id` while the track before it still plays out here,
    /// so it is left to end on its own, the way it does gaplessly, rather than cut short by a
    /// load. That waits no longer than `LATE`, in case the track here has stalled.
    fn finishing(&mut self, id: &TrackId, cx: &App) -> bool {
        let queue = self.queue.read(cx);
        let playback = self.playback.read(cx);
        let next = queue
            .chosen_upcoming()
            .next()
            .and_then(|track| track.id.as_ref());
        let Some(total) = queue.current().map(|track| track.duration) else {
            return false;
        };
        let near = !total.is_zero() && total.saturating_sub(playback.live_position()) < LATE;
        if next != Some(id) || !near || !playback.wants_playing() || playback.is_loading() {
            return false;
        }
        let since = *self.deferred.get_or_insert_with(Instant::now);
        since.elapsed() < LATE
    }

    /// Tells the room what the listener changed here: another track, play or pause, a seek, or
    /// the queue. Nothing goes out while earlier commands wait for their answer, so each one
    /// names entries the app already heard of.
    fn publish(&mut self, cx: &mut Context<Self>) {
        // a preview is heard here alone, so nothing derived from it reaches the room, whichever
        // change asked for a publish
        if self.room.is_none()
            || self.playback.read(cx).previewing().is_some()
            || self.asking
            || self.resyncing.is_some()
            || self.waiting.is_some()
            || !self.pending.is_empty()
            || !self.ready(cx)
        {
            return;
        }
        if self.link.is_none() || self.notice_failure(cx) {
            return;
        }
        let taking_over = match self.keep_hold(cx) {
            HoldGate::Free => None,
            HoldGate::Held => return,
            HoldGate::TakeOver(song) => Some(song),
        };
        self.trim_overflow(cx);
        let mark = self.mark(cx);
        let (seeks, ends, loading, position) = {
            let playback = self.playback.read(cx);
            (
                playback.seeks(),
                playback.ends(),
                playback.is_loading(),
                playback.live_position().as_millis() as u64,
            )
        };
        let announces = self.room.as_ref().is_some_and(Room::announces);
        // a copy here shorter than the session's played out while the session's song still runs:
        // said, the end would move everyone else on early. It is taken as heard and playback
        // held, and `carry_on` moves the session on once its own song would have played out.
        if taking_over.is_none()
            && announces
            && let Some(song) = self.ended_early(ends, &mark)
        {
            log::info!("listening: the copy here ended before the session's song, holding");
            self.baseline.ends = ends;
            return self.stay_on(song, cx);
        }
        // the host taking over is told apart from the held song, so whatever plays here goes out
        // as a move off it. That is made on a copy, kept only once the room is moved off.
        let look = self.baseline.look(
            taking_over.as_ref(),
            &mark,
            (seeks, ends),
            loading,
            announces,
        );
        let (changed, moved_off) = match look {
            Look::Unchanged => {
                if taking_over.is_some() {
                    self.hold_where(mark);
                }
                return;
            }
            Look::PlayedOut(song) => {
                log::info!(
                    "listening: something the session never heard played out, still on {song}"
                );
                return self.stay_on(song, cx);
            }
            Look::Changed(changed, moved_off) => (changed, moved_off),
        };
        // nothing plays while the track loads here, so the others load it paused and play once
        // this app says it does
        let starting = loading && mark.playing;
        let playing = mark.playing && !loading;
        // the server stamps the change as it arrives, by when the track has moved on that far
        let lead = match playing {
            true => self.one_way(),
            false => 0,
        };
        let queued = mark.queued();
        let capped = queued_here(self.queue.read(cx)) > queued.len();
        // the queue here never took in the room's while held, so a host taking over makes the
        // edits made here on the room's hand queue as it stands, never taking out a song another
        // member queued meanwhile
        let (queued, capped) = match taking_over {
            Some(_) => self.on_room(queued, capped),
            None => (queued, capped),
        };
        let local = Local {
            current: Now::of(mark.track.as_ref()),
            playing,
            queued,
            context: mark.context(),
            capped,
        };
        let public = self.session.read(cx).public_art();
        let songs = local_songs(self.queue.read(cx));
        let ops = self.mirror.plan(&local, changed, position + lead, |id| {
            WireTrack::of(songs.get(id)?, public)
        });
        log::debug!(
            "listening: {changed:?} here, {} changes for the room",
            ops.len()
        );
        // only a move of the room ends the hold: a file on this disk or a station plays here
        // alone, and the room stays on the held song, which this app still moves on once it
        // would have played out. Nothing goes out, so a song queued meanwhile still waits.
        if let Some(song) = &taking_over
            && !ops.iter().any(Op::moves)
        {
            log::info!("listening: the host played something the session cannot, still on {song}");
            return self.hold_where(mark);
        }
        let plays = ops
            .iter()
            .position(|op| matches!(op, Op::Start { .. } | Op::Advance { .. } | Op::Set { .. }))
            .map(|at| self.next_command + 1 + at as u64);
        let song = mark.track.clone();
        // a batch the link refused never went out: the baseline stays as it was, so the edits
        // are still told apart from it and go out on the room once the seat is back
        if !self.send(ops, cx) {
            return;
        }
        if let Some(song) = taking_over {
            log::info!("listening: the host moved the session off {song}, which cannot play here");
            self.release(cx);
        }
        let entries = self.mirror.queued_entries();
        if let Some(moved_off) = moved_off {
            self.baseline = *moved_off;
        }
        self.baseline
            .published(mark, seeks, ends, starting, entries);
        self.baseline
            .launch
            .published(plays, starting, song.as_ref());
    }

    /// Sends `ops` to the room as commands, each answered on its own. Answers `false` when the
    /// link refused them, which is then made again.
    fn send(&mut self, ops: Vec<Op>, cx: &mut Context<Self>) -> bool {
        let Some(link) = &self.link else {
            return false;
        };
        let first = self.next_command + 1;
        let commands: Vec<Request> = ops
            .into_iter()
            .zip(first..)
            .map(|(op, id)| Request::Command { id, op })
            .collect();
        let count = commands.len() as u64;
        if !link.send_all(commands) {
            self.lost(cx);
            return false;
        }
        self.next_command += count;
        self.pending.extend(first..first + count);
        if !self.pending.is_empty() {
            self.pending_since = Some(Instant::now());
        }
        true
    }

    /// Notices a track that failed to load here. When it is the session's song, or the one this
    /// app moved the session to while that waited for its answer, the failure is
    /// this app's own, such as a region or a network, and not the session's: the song is not
    /// loaded again and playback here is held for it, rather than move on and take everyone
    /// else off it. A failure while held, as of the song playback here moved on to by itself,
    /// keeps the hold. Answers whether playback here is held.
    fn notice_failure(&mut self, cx: &mut Context<Self>) -> bool {
        let playback = self.playback.read(cx);
        let fails = playback.fails();
        if self.fails == fails || self.room.is_none() {
            self.fails = fails;
            self.failed_in_flight = false;
            return false;
        }
        // the room may not show yet the song this app just moved it to, so a failure waits for
        // the answers rather than be taken for one of a song the session left
        if !self.pending.is_empty() {
            self.failed_in_flight = true;
            return false;
        }
        self.fails = fails;
        let moved_to = match std::mem::take(&mut self.failed_in_flight) {
            true => self
                .baseline
                .mark
                .as_ref()
                .and_then(|mark| mark.track.as_ref()),
            false => None,
        };
        let shared = self.mirror.shared();
        let failed = playback.given_up().cloned();
        let Some(song) = held_for(
            failed.as_ref(),
            shared.track_id(),
            self.held.as_ref().map(|held| &held.song),
            moved_to,
        ) else {
            return false;
        };
        // only the song that failed is one that cannot play here: another failing while a song
        // that ended early is held keeps the hold, and never silences that song
        if cannot_play(failed.as_ref(), &song) {
            self.unplayable.insert(song.clone());
        }
        // only a start of this very song stays meant to play
        if self.baseline.launch.song() != Some(&song) {
            self.baseline.launch = Launch::No;
        }
        self.stay_on(song, cx);
        true
    }

    /// The session's song, when the copy of it that played here last ended with the `ends`
    /// count while the session still has more than `LATE` of it to come, and playback here has
    /// only moved on by itself since, to `now`. Anything the listener changed meanwhile, a song
    /// picked or queued while a command waited for its answer, goes out as usual instead, so it
    /// is never held back or lost.
    fn ended_early(&self, ends: u64, now: &Mark) -> Option<TrackId> {
        if ends == self.baseline.ends {
            return None;
        }
        let shared = self.mirror.shared();
        let song = shared.track_id()?;
        let before = self.baseline.mark.as_ref()?;
        let total = shared.track()?.duration;
        (shared.playing
            && before.track.as_ref() == Some(song)
            && moved_on_by_itself(before, now)
            && ends_early(self.unclamped(&shared), total))
        .then(|| song.clone())
    }

    /// Holds playback here while the session plays `song`, which cannot play here. Playback is
    /// paused where it stands, which after a failure is the song the queue moved on to, so nothing
    /// of it goes to the session. The hold lasts until the session moves on. Where playback here
    /// stands is taken as shared when the hold begins or playback here moved on, since the queue
    /// moving with it is no edit, but not when only play was pressed, so a song queued meanwhile
    /// still waits to go out.
    fn stay_on(&mut self, song: TrackId, cx: &mut Context<Self>) {
        let mark = self.mark(cx);
        let (moved, rows, resumed) = match &self.held {
            Some(held) if held.song == song => (
                held.mark.track != mark.track || held.mark.row != mark.row,
                Some(held.rows.clone()),
                held.resumed,
            ),
            _ => {
                log::info!(
                    "listening: {song} cannot play here, holding playback until the session moves on"
                );
                (true, None, false)
            }
        };
        if self.playback.read(cx).wants_playing() {
            self.playback.update(cx, |playback, cx| {
                playback.locally(cx, |playback, cx| playback.pause(cx))
            });
        }
        self.deferred = None;
        let rows = match (moved, rows) {
            (true, Some(rows)) => self.settle_past(rows, cx),
            (true, None) => {
                self.settle_baseline(cx);
                queued_rows(self.queue.read(cx))
            }
            (false, rows) => rows.unwrap_or_default(),
        };
        let name = self.song_name(&song, cx);
        self.held = Some(Held {
            song,
            name,
            mark: self.mark(cx),
            rows,
            resumed,
        });
        cx.notify();
    }

    /// The name of `song`, as the room shows it or this account's copy has it, for the
    /// controls held for it.
    fn song_name(&self, song: &TrackId, cx: &App) -> Option<String> {
        let shared = self.mirror.shared();
        let named = |track: &Track| (track.id.as_ref() == Some(song)).then(|| track.name.clone());
        if let Some(name) = shared.track().and_then(named) {
            return Some(name);
        }
        if let Some(Some(copy)) = self.own.get(song) {
            return Some(copy.name.clone());
        }
        self.queue.read(cx).current().and_then(named)
    }

    /// Lets go of the hold, and tells the controls held for it.
    fn release(&mut self, cx: &mut Context<Self>) {
        if self.held.take().is_some() {
            cx.notify();
        }
    }

    /// Takes where playback here moved to while held as shared, with the hand queue last
    /// shared less only the songs playback here moved past, the `rows` the hold knew of, so a
    /// song queued while held still waits to go out. Answers the rows the hold knows of now.
    fn settle_past(&mut self, rows: Vec<String>, cx: &mut Context<Self>) -> Vec<String> {
        let published = self.baseline.mark.as_ref().map(Mark::queued);
        self.settle_baseline(cx);
        let here = queued_rows(self.queue.read(cx));
        // a hand queue the rows no longer line up with is taken as it is here
        let Some(published) = published.filter(|published| published.len() == rows.len()) else {
            return here;
        };
        let past = passed(&rows, &here);
        let left = published.into_iter().skip(past).collect();
        self.baseline.mark = self.baseline.mark.take().map(|mark| mark.with_queued(left));
        rows.into_iter().skip(past).collect()
    }

    /// Keeps playback here held while the session plays a song that cannot play here, and
    /// answers whether what the listener changed may go to the session. Only the host may move
    /// the session off such a song, by playing or picking a song here the room can play, which
    /// then plays for everyone, with any song queued meanwhile. Anyone else is held again, so no member takes
    /// the others off a song they have. A queue edit alone waits for the session to move on.
    fn keep_hold(&mut self, cx: &mut Context<Self>) -> HoldGate {
        let Some(held) = &self.held else {
            return HoldGate::Free;
        };
        let hosting = self.room.as_ref().is_some_and(Room::hosting);
        let song = held.song.clone();
        match on_hold(&held.mark, &self.mark(cx), &song, hosting) {
            OnHold::Unchanged => HoldGate::Held,
            OnHold::Again => {
                self.stay_on(song, cx);
                HoldGate::Held
            }
            OnHold::TakenOver => HoldGate::TakeOver(song),
        }
    }

    /// `here`, the hand queue here, with the edits made since it was last shared made on the
    /// room's hand queue as it stands, and whether it is only the start of the queue here, as
    /// [`taken_over`] says.
    fn on_room(&self, here: Vec<TrackId>, capped: bool) -> (Vec<TrackId>, bool) {
        let (published, known) = match &self.rebased {
            Some(edits) => (edits.published.clone(), &edits.known),
            None => (
                self.baseline
                    .mark
                    .as_ref()
                    .map(Mark::queued)
                    .unwrap_or_default(),
                &self.baseline.entries,
            ),
        };
        let you = self.room.as_ref().map_or("", |room| room.you.as_str());
        let room = self.mirror.standing(known, you);
        taken_over(&published, &here, capped, &room)
    }

    /// Keeps the hold after the host played something the room cannot be moved to, taking
    /// `mark` as where playback here stands for it, so it is not looked at again until the host
    /// changes something else.
    fn hold_where(&mut self, mark: Mark) {
        if let Some(held) = self.held.as_mut() {
            held.mark = mark;
        }
    }

    /// Moves the session on from a song that cannot play here once it would have played out,
    /// when this app is the one that says a song ended. Its end is never heard here, and nobody
    /// else says it, so the session would otherwise stand still on it. Once the room answers,
    /// playback here is brought in step with where it went.
    fn carry_on(&mut self, cx: &mut Context<Self>) {
        if self.held.is_none() {
            return;
        }
        if self.asking || self.resyncing.is_some() || !self.pending.is_empty() || !self.ready(cx) {
            return;
        }
        if self.resume_launch(cx) || !self.room.as_ref().is_some_and(Room::announces) {
            return;
        }
        let state = self.mirror.shared();
        let Some(song) = self.held.as_ref().map(|held| held.song.clone()) else {
            return;
        };
        // a song this app started that failed before it played runs on the room's clock from
        // where the room's echo of the start showed it paused, and moves on playing, as it was
        // meant to
        let clock = match &state.current {
            Some((entry, track)) if track.id.as_ref() == Some(&song) => match state.playing {
                true => Some((state.position, state.at)),
                false => self.baseline.launch.paused_at(entry, &song, state.position),
            },
            _ => None,
        };
        let over = clock.is_some_and(|(position, at)| {
            self.past_end(&Shared {
                playing: true,
                position,
                at,
                ..state.clone()
            })
        });
        if !moves_on(&song, state.track_id(), clock.is_some(), over) {
            return;
        }
        let Some(op) = self.mirror.moving_on(true) else {
            return;
        };
        log::info!("listening: the session's song played out without playing here, moving it on");
        if self.send(vec![op], cx) {
            self.behind = true;
        }
    }

    /// Asks the room, once, to play the song this app started that failed here before it played,
    /// which the room shows paused only because it loaded here. Whoever started it, host or not,
    /// the members who can play it then do, and the one that says a song ended moves the room on
    /// as usual. The ask names the exact entry, and is never made once anyone played, paused
    /// elsewhere, sought or moved the room on, nor made again. Answers whether it went out.
    fn resume_launch(&mut self, cx: &mut Context<Self>) -> bool {
        let state = self.mirror.shared();
        let Some(held) = self.held.as_mut().filter(|held| !held.resumed) else {
            return false;
        };
        let Some(op) = resumed(&self.baseline.launch, &held.song, &state) else {
            return false;
        };
        let song = held.song.clone();
        held.resumed = true;
        log::info!("listening: {song} failed here before it played, playing it for the others");
        self.send(vec![op], cx)
    }

    /// Takes out the songs queued here that the room's full hand queue has no place for, and
    /// says so, rather than keep them here unshared to play for everyone once a place frees up.
    /// Only those rows go: the room's entries, the collection and everything else stay as they
    /// are.
    fn trim_overflow(&mut self, cx: &mut Context<Self>) {
        let queue = self.queue.read(cx);
        if queued_here(queue) <= UPCOMING {
            return;
        }
        let published = self
            .baseline
            .mark
            .as_ref()
            .map(Mark::queued)
            .unwrap_or_default();
        // each row by its uid, so taking one out never touches another holding the same song
        let (rows, here): (Vec<String>, Vec<TrackId>) = shared_rows(queue)
            .filter(|(_, _, queued)| *queued)
            .filter_map(|(row, track, _)| Some((row.to_owned(), track.id.clone()?)))
            .unzip();
        let over = overflow(&published, &here);
        if over.is_empty() {
            return;
        }
        let over: HashSet<&str> = over.into_iter().map(|at| rows[at].as_str()).collect();
        self.queue
            .update(cx, |queue, cx| queue.remove_upcoming_rows(&over, cx));
        Toasts::show(Outcome::Info, "toast-session-queue-full", cx);
    }

    fn mark(&self, cx: &App) -> Mark {
        let queue = self.queue.read(cx);
        Mark {
            track: queue.current().and_then(|track| track.id.clone()),
            row: queue.current_uid().map(str::to_owned),
            playing: self.playback.read(cx).wants_playing(),
            upcoming: upcoming_ids(queue),
        }
    }

    /// Compares playback here with the session's every `CHECK`. A state held back for the track
    /// here to play out is tried again first, so a track that stalled and stopped notifying
    /// cannot hold it past `LATE`. A command, end or read of the whole room unanswered for
    /// `ANSWER` drops the link, which reconnects to the room as it stands, however many pongs
    /// still come.
    fn check_every(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CHECK).await;
                let alive = this.update(cx, |this, cx| {
                    if this.link.is_some() {
                        match overdue(
                            Waits {
                                pending: this.pending_since,
                                ending: this.end_sent,
                                resyncing: this.resyncing,
                            },
                            this.end_tries,
                        ) {
                            Overdue::No => {}
                            Overdue::End => return this.end_unanswered(cx),
                            Overdue::Room => {
                                log::warn!("listening: the room stopped answering");
                                return this.lost(cx);
                            }
                        }
                    }
                    this.carry_on(cx);
                    match this.waiting.is_some() {
                        true => this.catch_up(cx),
                        false => this.realign(DRIFT, cx),
                    }
                    // copies whose read failed are asked for again once their wait is over
                    if this.room.is_some() && this.ready(cx) {
                        let shared = this.mirror.shared();
                        this.read_own(&shared, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    /// Moves playback back in step with the session when it strayed further than `tolerance`, as
    /// after a stall while the track buffered here.
    fn realign(&mut self, tolerance: Duration, cx: &mut Context<Self>) {
        if self.asking || self.waiting.is_some() || !self.pending.is_empty() || !self.ready(cx) {
            return;
        }
        let state = self.mirror.shared();
        let Some(id) = state.track_id() else {
            return;
        };
        let current = self.queue.read(cx).current();
        let total = current.map_or(Duration::ZERO, |track| track.duration);
        let current = current.and_then(|track| track.id.as_ref());
        let playback = self.playback.read(cx);
        if current != Some(id) || playback.is_loading() {
            return;
        }
        let entry = state.current.as_ref().map(|(entry, _)| entry.as_str());
        let parked = self
            .parked
            .as_deref()
            .is_some_and(|parked| Some(parked) == entry)
            && self.link.is_some()
            && self.resyncing.is_none()
            && self.held.is_none();
        let announces = self.room.as_ref().is_some_and(Room::announces);
        // a copy waiting at its end plays it out once this app is the one that says a song
        // ended, as when the host left, or the session would stand still on it. A pause of the
        // listener's is never taken for that wait.
        if plays_out(
            state.playing,
            playback.wants_playing(),
            parked,
            announces,
            self.unclamped(&state),
            total,
        ) {
            log::info!(
                "listening: the copy here waited at its end, playing it out for the session"
            );
            self.parked = None;
            self.playback.update(cx, |playback, cx| {
                playback.locally(cx, |playback, cx| playback.resume(cx))
            });
            return self.settle_baseline(cx);
        }
        if playback.wants_playing() != state.playing {
            return;
        }
        // a session state from before its track played out says nothing of where it is now
        if self.past_end(&state) {
            return;
        }
        let at = self.expected(&state);
        let drift = apart(playback.live_position(), at);
        if drift <= tolerance {
            return;
        }
        // the copy here may be shorter than the session's, and seeking off its end would play
        // the next song here ahead of everyone, so it waits paused for the session to move on.
        // A copy playing out on its own is left to, so its last moments are never cut.
        if waits_at_end(state.playing, announces, self.unclamped(&state), total) {
            log::info!(
                "listening: the copy here is shorter than the session's, waiting at its end"
            );
            self.parked = state.current.as_ref().map(|(entry, _)| entry.clone());
            self.playback.update(cx, |playback, cx| {
                playback.locally(cx, |playback, cx| playback.pause(cx))
            });
            return self.settle_baseline(cx);
        }
        log::info!("listening: {drift:?} out of step, seeking to {at:?}");
        self.playback.update(cx, |playback, cx| {
            playback.locally(cx, |playback, cx| playback.seek(at, cx))
        });
        self.baseline.seeks = self.playback.read(cx).seeks();
    }

    /// Where the session's track is now, going by when the server took `state`.
    fn expected(&self, state: &Shared) -> Duration {
        let at = self.unclamped(state);
        match state.track().map(|track| track.duration) {
            Some(total) if !total.is_zero() => at.min(total),
            _ => at,
        }
    }

    fn unclamped(&self, state: &Shared) -> Duration {
        let mut at = state.position;
        if state.playing {
            at += self.server_now().saturating_sub(state.at);
        }
        Duration::from_millis(at)
    }

    /// Whether `state`'s track would have played out by now, so the session has moved past it.
    fn past_end(&self, state: &Shared) -> bool {
        state
            .track()
            .map(|track| track.duration)
            .is_some_and(|total| !total.is_zero() && self.unclamped(state) >= total)
    }

    /// Half the round trip of the clock reading that is trusted: how long a message takes to
    /// reach the server, in milliseconds.
    fn one_way(&self) -> u64 {
        self.clock.iter().map(|(trip, _)| *trip).min().unwrap_or(0) / 2
    }

    /// Notes a reading of the server's clock taken by a ping sent at `t`.
    fn sample(&mut self, t: u64, now: u64) {
        let here = link::now();
        let trip = here.saturating_sub(t);
        let offset = now as i64 + (trip / 2) as i64 - here as i64;
        self.clock.push_back((trip, offset));
        if self.clock.len() > SAMPLES {
            self.clock.pop_front();
        }
    }

    /// The server's clock now, going by the reading with the shortest round trip.
    fn server_now(&self) -> u64 {
        let offset = self
            .clock
            .iter()
            .min_by_key(|(trip, _)| *trip)
            .map_or(0, |(_, offset)| *offset);
        link::now().saturating_add_signed(offset)
    }
}

/// What a change of sign-in means for the session.
#[derive(Debug, PartialEq, Eq)]
enum Signed {
    /// Nothing changes.
    Stay,
    /// The account signed out: the session, or the start or join on its way, goes, and the
    /// queue put aside is not brought back.
    Abandon,
    /// Another provider than the session's is current, so the listener leaves.
    Leave,
    /// The session's provider signed in, so its songs are read with this account and playback
    /// brought in step.
    Reread,
    /// The session's provider reconnected.
    CatchUp,
}

/// Where the listener stands when the sign-in changes.
#[derive(Clone, Copy)]
struct Seat {
    /// In a session.
    seated: bool,
    /// Starting, joining or reconnecting to one.
    starting: bool,
    /// Switching to the session's provider, which signs the one before out.
    switching: bool,
    /// The session's provider is the current one.
    ours: bool,
    /// The current provider settled on not being the session's, or has no account.
    gone: bool,
}

fn signed(event: &SessionEvent, seat: Seat) -> Signed {
    match event {
        SessionEvent::SignedOut if seat.switching && seat.seated && seat.ours => Signed::Stay,
        SessionEvent::SignedOut if seat.seated || seat.starting => Signed::Abandon,
        _ if !seat.seated => Signed::Stay,
        SessionEvent::SignedIn if seat.ours => Signed::Reread,
        SessionEvent::Reconnected if seat.ours => Signed::CatchUp,
        _ if seat.gone => Signed::Leave,
        _ => Signed::Stay,
    }
}

/// The request that seats this app. A dropped connection asks back the seat `room` holds, with
/// its token, and never joins by code, so a seat removed meanwhile or a code handed to another
/// session is never joined without the listener deciding to.
fn seat_request(
    room: Option<&Room>,
    intent: &Intent,
    current: Option<&str>,
    providers: Vec<String>,
) -> Option<Request> {
    let provider = current.map(str::to_owned);
    match (room, intent) {
        (Some(room), _) => Some(Request::Resume {
            code: room.code.clone(),
            member: room.you.clone(),
            token: room.resume.clone(),
            providers,
            provider,
            features: Vec::new(),
        }),
        (None, Intent::Join(code)) => Some(Request::Join {
            code: code.clone(),
            providers,
            provider,
            features: Vec::new(),
        }),
        (None, Intent::Create) => Some(Request::Create {
            provider: current?.to_owned(),
            features: Vec::new(),
        }),
    }
}

/// The songs of `queue` a command may name, by id: the current one and what the room sees of
/// what follows.
fn local_songs(queue: &Queue) -> HashMap<TrackId, Track> {
    queue
        .current()
        .into_iter()
        .chain(capped(shared(queue)).map(|(track, _)| track))
        .filter_map(|track| Some((track.id.clone()?, track.clone())))
        .collect()
}

/// The rows of what the room may hear of `queue`'s hand queue, in order, as `upcoming_ids` caps it.
fn queued_rows(queue: &Queue) -> Vec<String> {
    shared_rows(queue)
        .filter(|(_, _, queued)| *queued)
        .map(|(row, _, _)| row.to_owned())
        .take(UPCOMING)
        .collect()
}

/// How many songs are queued by hand here that the room could be told of, however many it takes.
fn queued_here(queue: &Queue) -> usize {
    shared(queue).filter(|(_, queued)| *queued).count()
}

/// What the room may hear of `queue`'s upcoming songs, uncapped: every song queued by hand and the
/// collection's next `WINDOW`, each with whether it was queued by hand. Songs without an id and
/// files on this disk are left out.
fn shared(queue: &Queue) -> impl Iterator<Item = (&Track, bool)> {
    shared_rows(queue).map(|(_, track, queued)| (track, queued))
}

/// [`shared`] with the uid of each row in the queue here.
fn shared_rows(queue: &Queue) -> impl Iterator<Item = (&str, &Track, bool)> {
    queue
        .shared_upcoming_rows(WINDOW)
        .filter(|(_, track, _)| track.id.as_ref().is_some_and(|id| !id.is_local()))
}

/// `upcoming` with no more than `UPCOMING` of its songs queued by hand, and every song of the
/// collection, which is capped at `WINDOW` before it comes here. The two caps stand apart, so a
/// full hand queue never pushes the collection out and reads as the listener clearing it.
fn capped<T>(upcoming: impl Iterator<Item = (T, bool)>) -> impl Iterator<Item = (T, bool)> {
    let mut left = UPCOMING;
    upcoming.filter(move |(_, queued)| match queued {
        false => true,
        true if left == 0 => false,
        true => {
            left -= 1;
            true
        }
    })
}

/// Where in `here`, the songs queued by hand here, sit the new ones the room's `UPCOMING` has no
/// place for: songs `published`, the hand queue as last shared, does not name, past the places
/// the room's own entries leave, wherever they were put. The room would refuse them, so they
/// would wait unshared and later play for everyone without anyone being told. Every entry kept
/// from `published`, each copy of a song included, stays, so nothing another member queued is
/// taken out, and of the new songs the first ones put in order keep the places left.
fn overflow(published: &[TrackId], here: &[TrackId]) -> Vec<usize> {
    let mut matched = common(published, here);
    // Match in order first to distinguish duplicate insertions. A reorder can
    // leave existing copies outside that sequence, so pair those up too.
    let mut used = vec![false; published.len()];
    for &index in matched.iter().flatten() {
        used[index] = true;
    }
    for (slot, song) in matched.iter_mut().zip(here) {
        if slot.is_none()
            && let Some(index) = published
                .iter()
                .enumerate()
                .position(|(i, id)| !used[i] && id == song)
        {
            used[index] = true;
            *slot = Some(index);
        }
    }
    let mut left = UPCOMING.saturating_sub(matched.iter().flatten().count());
    matched
        .iter()
        .enumerate()
        .filter(|(_, kept)| kept.is_none())
        .filter_map(|(at, _)| match left {
            0 => Some(at),
            _ => {
                left -= 1;
                None
            }
        })
        .collect()
}

/// The ids of what the room sees of `queue`'s upcoming tracks: those queued by hand and the next
/// `WINDOW` of the collection's, each with whether it was queued by hand.
fn upcoming_ids(queue: &Queue) -> Vec<(TrackId, bool)> {
    let upcoming = shared(queue).filter_map(|(track, queued)| Some((track.id.clone()?, queued)));
    capped(upcoming).collect()
}

/// The ids of `tracks`, and whether each was queued by hand.
fn ids(tracks: &[(Track, bool)]) -> Vec<(TrackId, bool)> {
    tracks
        .iter()
        .filter_map(|(track, queued)| Some((track.id.clone()?, *queued)))
        .collect()
}

/// Whether bringing playback here in step with the room's entry `entry`, of song `to`, moves on
/// to another track: another song, or another copy of the one playing, when the room moved on
/// from the entry last `applied` while the place here that played it, `row`, still plays. A
/// pause or seek keeps the entry, and a move made here moved the place, so neither reloads.
fn switches(
    here: Option<&TrackId>,
    row: Option<&str>,
    to: &TrackId,
    entry: &str,
    applied: Option<&Applied>,
) -> bool {
    here != Some(to)
        || applied.is_some_and(|applied| applied.entry != entry && applied.row.as_deref() == row)
}

/// The entry to take as applied once the room echoes this app's own command: the room's
/// `current` entry, bound to the place here last published, when the room plays the song
/// published. The published place is the one the command was made from, so a move made here
/// since still reads as one of its own.
fn own_echo(current: Option<(&str, &TrackId)>, published: Option<&Mark>) -> Option<Applied> {
    let (entry, song) = current?;
    let published = published?;
    (published.track.as_ref() == Some(song)).then(|| Applied {
        entry: entry.to_owned(),
        row: published.row.clone(),
    })
}

/// Applies a session track switch: moves on to an existing upcoming entry or starts the new track,
/// and pauses or installs the session's upcoming tracks only when playback accepted the switch.
fn apply_track_switch<C>(
    ctx: &mut C,
    upcoming_index: Option<usize>,
    playing: bool,
    play_upcoming: impl FnOnce(&mut C, usize) -> bool,
    start: impl FnOnce(&mut C) -> bool,
    pause: impl FnOnce(&mut C),
    share_upcoming: impl FnOnce(&mut C),
) -> bool {
    let started = match upcoming_index {
        Some(index) => play_upcoming(ctx, index),
        None => start(ctx),
    };
    if !started {
        return false;
    }
    if !playing {
        pause(ctx);
    }
    share_upcoming(ctx);
    true
}

/// Since when each kind of answer has been waited for on an open link.
#[derive(Clone, Copy, Default)]
struct Waits {
    pending: Option<Instant>,
    ending: Option<Instant>,
    resyncing: Option<Instant>,
}

/// What a wait for an answer that ran past `ANSWER` calls for.
#[derive(Debug, PartialEq, Eq)]
enum Overdue {
    No,
    /// The end went out as often as it may, so this app leaves instead.
    End,
    /// The room stopped answering, so the link is made again.
    Room,
}

fn overdue(waits: Waits, end_tries: u32) -> Overdue {
    let late = |since: Option<Instant>| since.is_some_and(|at| at.elapsed() > ANSWER);
    match (
        late(waits.ending),
        late(waits.pending) || late(waits.resyncing),
    ) {
        (true, _) if end_spent(waits.ending, end_tries) => Overdue::End,
        (true, _) | (_, true) => Overdue::Room,
        _ => Overdue::No,
    }
}

/// Whether the end asked for goes out now: none is out waiting for its answer, the link holds
/// the seat, and it has not gone out `END_TRIES` times already.
fn end_due(ending: Option<Instant>, sent: Option<Instant>, seated: bool, end_tries: u32) -> bool {
    ending.is_some() && sent.is_none() && seated && !end_spent(ending, end_tries)
}

/// Whether an end under way went out unanswered `END_TRIES` times, so it is never sent again.
fn end_spent(ending: Option<Instant>, end_tries: u32) -> bool {
    ending.is_some() && end_tries >= END_TRIES
}

/// What a dropped connection gives up on instead of trying again.
#[derive(Debug, PartialEq, Eq)]
enum GiveUp {
    /// The end asked for was never confirmed, which the listener is told as such.
    End,
    /// The session could not be reached again.
    Session,
}

/// Whether a dropped connection is given up: an end lost with its link as often as it may go is
/// never sent once more, and once the reconnects run out, an end still unconfirmed is reported
/// as unanswered rather than as a lost session.
fn give_up(ending: Option<Instant>, end_tries: u32, retries: u32) -> Option<GiveUp> {
    match (end_spent(ending, end_tries), retries >= RETRIES) {
        (true, _) => Some(GiveUp::End),
        (false, true) if ending.is_some() => Some(GiveUp::End),
        (false, true) => Some(GiveUp::Session),
        (false, false) => None,
    }
}

/// The session's song a track that failed to load here holds playback for: the one the session
/// plays, when that is what failed, or while playback is held already, the song held for,
/// whatever failed since, as the song the queue here moved on to by itself.
/// `moved_to` is the song this app moved the session to when the failure waited for the
/// answer, which the room may not show yet, and counts as the session's own.
fn held_for(
    failed: Option<&TrackId>,
    playing: Option<&TrackId>,
    held: Option<&TrackId>,
    moved_to: Option<&TrackId>,
) -> Option<TrackId> {
    match (failed, held) {
        (Some(failed), _) if playing == Some(failed) => Some(failed.clone()),
        (_, Some(held)) => Some(held.clone()),
        (Some(failed), None) if moved_to == Some(failed) && !failed.is_local() => {
            Some(failed.clone())
        }
        _ => None,
    }
}

/// Whether what the listener changed here may go to the session while playback here may be held.
enum HoldGate {
    /// Nothing is held: changes go out as usual.
    Free,
    /// Playback here is held, and nothing goes out.
    Held,
    /// The host played or picked something while held for this song. The hold ends only once
    /// that moves the room off it.
    TakeOver(TrackId),
}

/// What a look at playback here calls for while it is held for a song that cannot play here.
#[derive(Debug, PartialEq, Eq)]
enum OnHold {
    /// Nothing played or moved on since the hold, though the queue may have been edited.
    Unchanged,
    /// A member changed something, which is undone, since only the host moves the session off.
    Again,
    /// The host played or picked something, which the session plays now.
    TakenOver,
}

/// A host playing the held `song` again in the place it was held in resumes the song that
/// cannot play here rather than pick it anew, so it is held again and never restarts the song
/// for everyone.
fn on_hold(held: &Mark, now: &Mark, song: &TrackId, hosting: bool) -> OnHold {
    let place = held.track == now.track && held.row == now.row;
    let still = place && held.playing == now.playing;
    let resumed = place && now.track.as_ref() == Some(song);
    match (still, hosting && !resumed) {
        (true, _) => OnHold::Unchanged,
        (false, false) => OnHold::Again,
        (false, true) => OnHold::TakenOver,
    }
}

/// How many of the `held` rows, from the first, playback here moved past: those no longer in
/// the hand queue `here`, up to the first one still in it. Playback takes the hand queue from
/// its front, so a song taken out behind one still queued is an edit, not one moved past.
fn passed(held: &[String], here: &[String]) -> usize {
    held.iter().take_while(|row| !here.contains(row)).count()
}

/// The hand queue a host taking the session off a held song shares: the edits from
/// `published` to `here` made on `room`, the room's hand queue as [`Mirror::standing`] gives it,
/// so a song another member queued while playback here was held stays. No more than `UPCOMING`
/// go, with whether that is only the start of the queue, as `capped` already says of `here`.
fn taken_over(
    published: &[TrackId],
    here: &[TrackId],
    capped: bool,
    room: &[(TrackId, bool)],
) -> (Vec<TrackId>, bool) {
    let mut queued = rebase(published, here, room);
    let capped = capped || queued.len() > UPCOMING;
    queued.truncate(UPCOMING);
    (queued, capped)
}

/// The one command that plays the held `song` for everyone who can, when this app started it and
/// it failed here before it played: the room still shows it paused where its echo of the start
/// showed it, on the entry it was started as, so the pause is only that load's. `None` while
/// that echo is not heard yet, once the launch is no longer meant to play, as after anyone
/// played, paused elsewhere or sought, or when the room shows another entry or song.
fn resumed(launch: &Launch, song: &TrackId, state: &Shared) -> Option<Op> {
    let (entry, track) = state.current.as_ref()?;
    if track.id.as_ref() != Some(song) || state.playing {
        return None;
    }
    launch.paused_at(entry, song, state.position)?;
    Some(Op::Set {
        from: entry.clone(),
        playing: true,
        position: state.position,
    })
}

/// Whether the session is moved on from the song `held` that cannot play here: it is still the
/// one the session plays, `running` as it plays on or was meant to, and would have played out by
/// now.
fn moves_on(held: &TrackId, playing: Option<&TrackId>, running: bool, over: bool) -> bool {
    playing == Some(held) && running && over
}

/// Whether playback here waits paused at the end of its copy of the session's song, `total`
/// long, rather than play or seek it, while the session, `playing`, stands `at` in the song: the
/// copy here is shorter than the session's and over already. The member that `announces` ends
/// plays its copy out instead; an end that comes early is then held rather than said, and the
/// session moved on once its own song would have played out.
fn waits_at_end(playing: bool, announces: bool, at: Duration, total: Duration) -> bool {
    playing && !announces && !total.is_zero() && at >= total
}

/// Whether a copy here that waits paused at its end, while the session plays past it, is now
/// played out, because this app is the one that says a song ended. Only a copy `parked` there
/// by that wait is, never one the listener paused.
fn plays_out(
    playing: bool,
    here: bool,
    parked: bool,
    announces: bool,
    at: Duration,
    total: Duration,
) -> bool {
    playing && !here && parked && announces && !total.is_zero() && at >= total
}

/// Whether a copy that played out here ended early for the session, whose song is `total` long
/// and stands `at`: more than `LATE` of it is still to come, as when the copy here is shorter. A
/// song of no known length never ends early, and copies a few seconds apart, as services round
/// them, end as usual.
fn ends_early(at: Duration, total: Duration) -> bool {
    !total.is_zero() && at + LATE < total
}

/// Whether the song playback here is held for, `song`, is one that cannot play here, after the
/// track that `failed`: only when that is the song itself. Another song failing while a song
/// that ended early is held keeps the hold but never takes that song from later plays.
fn cannot_play(failed: Option<&TrackId>, song: &TrackId) -> bool {
    failed == Some(song)
}

/// Whether playback here went from `before` to `now` only by moving on to the next song by
/// itself: the first song that followed is playing as the one before did, and what follows it
/// is what followed then,
/// though the collection's window may have taken in more at its end. A song queued by hand at
/// the end is the listener's edit, never the window's.
fn moved_on_by_itself(before: &Mark, now: &Mark) -> bool {
    let Some(((next, _), rest)) = before.upcoming.split_first() else {
        return false;
    };
    now.track.as_ref() == Some(next)
        && now.playing == before.playing
        && now.upcoming.starts_with(rest)
        && now.upcoming[rest.len()..].iter().all(|(_, queued)| !queued)
}

/// Whether playback held for `held` stays held as the room plays `song` from `at`: it is the
/// same song, the session still plays it, and the copy here, `total` long, would be over.
fn still_over(
    held: Option<&TrackId>,
    song: &TrackId,
    playing: bool,
    at: Duration,
    total: Duration,
) -> bool {
    held == Some(song) && playing && !total.is_zero() && at >= total
}

fn apart(a: Duration, b: Duration) -> Duration {
    a.abs_diff(b)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use music::TrackId;

    use std::time::{Duration, Instant};

    use super::{
        ANSWER, Applied, Changed, END_TRIES, GiveUp, HEARD, Intent, Launch, Look, Mark, Member,
        OnHold, Overdue, PublishBaseline, RETRIES, Request, Room, Seat, SessionEvent, Signed,
        Turnover, UPCOMING, Waits, apply_track_switch, cannot_play, capped, end_due, end_spent,
        ends_early, give_up, held_for, moved_on_by_itself, moves_on, on_hold, overdue, overflow,
        own_echo, passed, plays_out, resumed, seat_request, signed, still_over, switches,
        taken_over, waits_at_end,
    };
    use crate::listening::mirror::{Local, Mirror, Now};
    use crate::listening::wire::{Op, State, WireEntry, WireTrack};

    fn mark(track: &str, playing: bool, upcoming: &[(&str, bool)]) -> Mark {
        Mark {
            track: Some(TrackId::Provider(track.to_owned())),
            row: Some(track.to_owned()),
            playing,
            upcoming: upcoming
                .iter()
                .map(|(id, queued)| (TrackId::Provider((*id).to_owned()), *queued))
                .collect(),
        }
    }

    #[test]
    fn session_switch_only_pauses_and_replaces_the_queue_after_acceptance() {
        for index in [None, Some(2)] {
            for accepted in [false, true] {
                let mut events = Vec::new();
                let applied = apply_track_switch(
                    &mut events,
                    index,
                    false,
                    |events, row| {
                        assert_eq!(row, 2);
                        events.push("upcoming");
                        accepted
                    },
                    |events| {
                        events.push("start");
                        accepted
                    },
                    |events| events.push("pause"),
                    |events| events.push("share"),
                );
                assert_eq!(applied, accepted);
                let mut expected = vec![if index.is_some() { "upcoming" } else { "start" }];
                if accepted {
                    expected.extend(["pause", "share"]);
                }
                assert_eq!(events, expected);
            }
        }
    }

    /// Playback recorded as the room's after it was applied, or after a refused switch, is not
    /// sent back, while a change the listener makes afterwards is, as only the kind it was.
    #[test]
    fn recorded_playback_is_not_sent_back() {
        let old = mark("old", true, &[("next", false)]);
        let mut baseline = PublishBaseline::default();
        baseline.record(old.clone(), 3, 1, HashSet::new());
        assert_eq!(baseline.changes(&old, 3, 1, false, false), None);
        assert_eq!(baseline.changes(&old, 3, 1, false, true), None);

        // a load this app started that the room then refused does not overwrite it once loaded
        baseline.published(old.clone(), 3, 1, true, HashSet::new());
        baseline.record(old.clone(), 3, 1, HashSet::new());
        assert_eq!(baseline.changes(&old, 3, 1, false, true), None);

        let paused = mark("old", false, &[("next", false)]);
        assert_eq!(
            baseline.changes(&paused, 3, 1, false, false),
            Some(Changed {
                playback: true,
                ..Changed::default()
            })
        );
        let queued = mark("old", true, &[("mine", true), ("next", false)]);
        assert_eq!(
            baseline.changes(&queued, 3, 1, false, false),
            Some(Changed {
                queue: true,
                ..Changed::default()
            })
        );
    }

    /// Signing out ends the session, and a start or join still on its way, so neither the ticket
    /// nor the queue put aside of one account ever reaches the next. Only the sign-out a switch
    /// to the session's own provider starts with is no reason to leave.
    #[test]
    fn signing_out_abandons_the_session_and_what_is_on_its_way() {
        let seat = Seat {
            seated: false,
            starting: false,
            switching: false,
            ours: false,
            gone: true,
        };
        let out = &SessionEvent::SignedOut;
        let seated = Seat {
            seated: true,
            ours: true,
            ..seat
        };
        let starting = Seat {
            starting: true,
            ..seat
        };
        assert_eq!(signed(out, seated), Signed::Abandon);
        assert_eq!(signed(out, starting), Signed::Abandon);
        assert_eq!(signed(out, seat), Signed::Stay);
        let switching = Seat {
            switching: true,
            ..seated
        };
        assert_eq!(signed(out, switching), Signed::Stay);
        // a switch to another provider than the session's is no excuse
        assert_eq!(
            signed(
                out,
                Seat {
                    ours: false,
                    ..switching
                }
            ),
            Signed::Abandon
        );
        // the next account signing in finds nothing of the last one's session
        assert_eq!(signed(&SessionEvent::SignedIn, starting), Signed::Stay);
        assert_eq!(signed(&SessionEvent::SignedIn, seated), Signed::Reread);
        assert_eq!(
            signed(
                &SessionEvent::SignedIn,
                Seat {
                    ours: false,
                    ..seated
                }
            ),
            Signed::Leave
        );
    }

    /// A dropped connection only ever asks back the seat it held, with that seat's token, even
    /// when the listener first joined by code; a code alone seats this app only before it holds
    /// a seat, as the listener asked.
    #[test]
    fn a_reconnect_asks_back_its_own_seat_and_never_joins() {
        let providers = || vec!["youtube".to_owned()];
        let join = Intent::Join("123456".into());
        let room = Room {
            code: "123456".into(),
            provider: "youtube".into(),
            members: Vec::new(),
            you: "m2".into(),
            resume: serde_json::from_value(serde_json::json!("secret")).unwrap(),
        };
        for intent in [&join, &Intent::Create] {
            let Some(Request::Resume {
                code,
                member,
                token,
                ..
            }) = seat_request(Some(&room), intent, Some("youtube"), providers())
            else {
                panic!("a seated app resumes");
            };
            assert_eq!((code.as_str(), member.as_str()), ("123456", "m2"));
            assert_eq!(token, room.resume);
        }
        assert!(matches!(
            seat_request(None, &join, Some("youtube"), providers()),
            Some(Request::Join { code, .. }) if code == "123456"
        ));
        assert!(seat_request(None, &Intent::Create, None, providers()).is_none());
        assert!(
            !format!("{room:?}").contains("secret"),
            "the token stays out of logs"
        );
    }

    /// A song playing out is said once, by the member that announces; the others only note it,
    /// so two members never both move the room on.
    #[test]
    fn only_the_announcer_says_a_song_ended() {
        let first = mark("a", true, &[("b", false)]);
        let next = mark("b", true, &[]);
        let mut member = PublishBaseline::default();
        member.record(first.clone(), 0, 0, HashSet::new());
        assert_eq!(member.changes(&next, 0, 1, false, false), None);
        assert_eq!(member.changes(&next, 0, 1, false, false), None);

        let mut host = PublishBaseline::default();
        host.record(first, 0, 0, HashSet::new());
        assert_eq!(
            host.changes(&next, 0, 1, true, true),
            None,
            "wait for the load"
        );
        let changed = host.changes(&next, 0, 1, false, true).unwrap();
        assert!(changed.track);
    }

    /// The log counts who came and went and notes a new host, and says nothing when the list
    /// only repeats itself or the session is left without a host.
    #[test]
    fn member_turnover_counts_arrivals_departures_and_a_new_host() {
        let member = |id: &str, host: bool| Member {
            id: id.to_owned(),
            name: String::new(),
            image: None,
            host,
            away: false,
        };
        let before = [member("a", true), member("b", false)];

        let same = Turnover::between(&before, &before);
        assert_eq!(same, Turnover::default());

        let grown = [member("a", true), member("b", false), member("c", false)];
        let came = Turnover::between(&before, &grown);
        assert_eq!((came.joined, came.left, came.rehosted), (1, 0, false));

        let handed = [member("b", true), member("c", false)];
        let moved = Turnover::between(&before, &handed);
        assert_eq!((moved.joined, moved.left, moved.rehosted), (1, 1, true));

        let hostless = [member("b", false)];
        let orphaned = Turnover::between(&before, &hostless);
        assert_eq!(
            (orphaned.joined, orphaned.left, orphaned.rehosted),
            (0, 1, false)
        );
    }

    /// A read of the whole room that never comes back reconnects, however alive the link looks,
    /// and an end sent `END_TRIES` times is given up rather than sent again, whether its answer
    /// timed out or its link closed first.
    #[test]
    fn unanswered_waits_never_stall_the_session() {
        let late = Instant::now().checked_sub(ANSWER + Duration::from_secs(1));
        let fresh = Some(Instant::now());
        assert_eq!(overdue(Waits::default(), 0), Overdue::No);
        let resyncing = Waits {
            resyncing: late,
            ..Waits::default()
        };
        assert_eq!(overdue(resyncing, 0), Overdue::Room);
        let waiting = Waits {
            resyncing: fresh,
            ..Waits::default()
        };
        assert_eq!(overdue(waiting, 0), Overdue::No);

        let ending = Waits {
            ending: late,
            ..Waits::default()
        };
        assert_eq!(overdue(ending, END_TRIES - 1), Overdue::Room);
        assert_eq!(overdue(ending, END_TRIES), Overdue::End);
        // a link lost before the answer was due counts against the same budget, and the last
        // try still waits for its answer while its link is open
        assert!(!end_spent(fresh, END_TRIES - 1));
        assert!(end_spent(fresh, END_TRIES));
        assert!(!end_spent(None, END_TRIES));
        let last = Waits {
            ending: fresh,
            ..Waits::default()
        };
        assert_eq!(overdue(last, END_TRIES), Overdue::No);
    }

    fn song(id: &str) -> TrackId {
        TrackId::Provider(id.to_owned())
    }

    /// A hand queue filling up to the room's cap never pushes the collection out, so queueing
    /// the last song that fits says nothing of the collection, and the room's is never cleared.
    #[test]
    fn a_full_hand_queue_keeps_the_collection() {
        let names: Vec<String> = (0..=UPCOMING).map(|n| format!("q{n}")).collect();
        let upcoming = |queued: usize| {
            let songs = names[..queued].iter().map(|name| (song(name), true));
            capped(songs.chain([(song("c"), false)])).collect::<Vec<_>>()
        };
        let before = Mark {
            upcoming: upcoming(UPCOMING - 1),
            ..mark("a", true, &[])
        };
        let full = Mark {
            upcoming: upcoming(UPCOMING),
            ..mark("a", true, &[])
        };
        assert_eq!(full.context(), [song("c")]);
        assert_eq!(full.queued().len(), UPCOMING);
        let mut baseline = PublishBaseline::default();
        baseline.record(before, 0, 0, HashSet::new());
        assert_eq!(
            baseline.changes(&full, 0, 0, false, false),
            Some(Changed {
                queue: true,
                ..Changed::default()
            })
        );
        // one more than the room takes is left out, the collection still kept
        let over = upcoming(UPCOMING + 1);
        assert_eq!(over.len(), UPCOMING + 1);
        assert_eq!(over.last(), Some(&(song("c"), false)));
    }

    /// New songs the room's full hand queue has no place for are the ones taken out, wherever
    /// they were put, so they never wait unshared to play later; every room entry stays, so
    /// nothing another member queued is taken out.
    #[test]
    fn only_songs_the_room_never_held_overflow() {
        let room: Vec<TrackId> = (0..UPCOMING).map(|n| song(&format!("r{n}"))).collect();
        let appended: Vec<TrackId> = room.iter().cloned().chain([song("new")]).collect();
        assert_eq!(overflow(&room, &appended), [UPCOMING]);
        // a song played next into a full room has no place either, wherever it was put
        let next: Vec<TrackId> = [song("new")].into_iter().chain(room.clone()).collect();
        assert_eq!(overflow(&room, &next), [0]);
        // A move and Play Next can both wait behind a pending pause.
        let mut reordered = next;
        let first = reordered.remove(1);
        reordered.insert(UPCOMING - 1, first);
        assert_eq!(overflow(&room, &reordered), [0]);
        // of an album queued into a room with space for some of it, the rest overflows
        let some = &room[..90];
        let album: Vec<TrackId> = (0..30).map(|n| song(&format!("s{n}"))).collect();
        let here: Vec<TrackId> = some.iter().chain(&album).cloned().collect();
        assert_eq!(overflow(some, &here), (UPCOMING..120).collect::<Vec<_>>());
        // another copy of a song the room holds is still a song it never held
        let copy: Vec<TrackId> = room.iter().cloned().chain([song("r0")]).collect();
        assert_eq!(overflow(&room, &copy), [UPCOMING]);
    }

    /// A song played next into a full room whose queue holds copies of one song is the one taken
    /// out, never one of the room's copies, even when it is another copy of that song.
    #[test]
    fn a_full_room_keeps_its_copies_of_a_song() {
        let room: Vec<TrackId> = (0..UPCOMING)
            .map(|n| song(&format!("r{}", n.min(2))))
            .collect();
        let next: Vec<TrackId> = [song("r2")].into_iter().chain(room.clone()).collect();
        let over = overflow(&room, &next);
        assert_eq!(over.len(), 1);
        let kept: Vec<TrackId> = next
            .iter()
            .enumerate()
            .filter(|(at, _)| !over.contains(at))
            .map(|(_, id)| id.clone())
            .collect();
        assert_eq!(kept, room);
        // with a place free, the song played next keeps it
        assert!(overflow(&room[1..], &next[..UPCOMING]).is_empty());
    }

    /// Three copies of one song: moving on here from the first to the second binds the room's
    /// echo of it to the place here that plays, so the room then moving on to the third
    /// switches here once, and a pause or seek of the second does not.
    #[test]
    fn a_room_move_after_an_own_move_between_copies_switches_once() {
        let a = song("a");
        let mut applied = Applied {
            entry: "e1".into(),
            row: Some("row1".into()),
        };
        // the listener moved on to row2 here, and published it
        let published = Mark {
            row: Some("row2".into()),
            ..mark("a", true, &[("a", true)])
        };
        assert!(!switches(Some(&a), Some("row2"), &a, "e2", Some(&applied)));
        // before the fix the echo left `applied` at e1, and e3 then never switched
        assert!(!switches(Some(&a), Some("row2"), &a, "e3", Some(&applied)));
        applied = own_echo(Some(("e2", &a)), Some(&published)).expect("the echo binds");
        assert_eq!(
            applied,
            Applied {
                entry: "e2".into(),
                row: Some("row2".into()),
            }
        );
        assert!(!switches(Some(&a), Some("row2"), &a, "e2", Some(&applied)));
        assert!(switches(Some(&a), Some("row2"), &a, "e3", Some(&applied)));
        // an echo of a song not published here binds nothing
        assert_eq!(own_echo(Some(("e9", &song("b"))), Some(&published)), None);
    }

    /// A host whose end is still unconfirmed when the reconnects run out is told the end went
    /// unanswered, not that the session was lost.
    #[test]
    fn an_end_never_confirmed_is_reported_as_unanswered() {
        let asked = Some(Instant::now());
        assert_eq!(give_up(asked, 0, RETRIES), Some(GiveUp::End));
        assert_eq!(give_up(asked, END_TRIES, 0), Some(GiveUp::End));
        assert_eq!(give_up(None, 0, RETRIES), Some(GiveUp::Session));
        assert_eq!(give_up(asked, 1, RETRIES - 1), None);
        assert_eq!(give_up(None, 0, 0), None);
    }

    /// The room moving on to another copy of the song playing switches to it here, even while
    /// it loads or plays within the drift; a pause or seek of the same entry, or the room
    /// catching up with a move made here, does not reload it.
    #[test]
    fn another_copy_of_the_same_song_is_switched_to() {
        let a = song("a");
        let applied = Applied {
            entry: "e1".into(),
            row: Some("row1".into()),
        };
        let switch =
            |row: &str, entry: &str| switches(Some(&a), Some(row), &a, entry, Some(&applied));
        assert!(switch("row1", "e2"), "the room's advance to e2 is applied");
        assert!(!switch("row1", "e1"), "a pause or seek keeps the track");
        assert!(!switch("row2", "e2"), "a move made here is not made again");
        assert!(switches(Some(&a), Some("row1"), &song("b"), "e1", None));
        assert!(!switches(Some(&a), Some("row1"), &a, "e2", None));
    }

    /// An end goes out only on a link that holds the seat, once while its answer is awaited, and
    /// no more than `END_TRIES` times, so connections that never seat this app spend none.
    #[test]
    fn an_end_goes_out_once_per_seat() {
        let asked = Some(Instant::now());
        assert!(end_due(asked, None, true, 0));
        assert!(!end_due(None, None, true, 0), "no end was asked for");
        assert!(!end_due(asked, None, false, 0), "the seat is not back yet");
        assert!(!end_due(asked, asked, true, 1), "one is out already");
        assert!(end_due(asked, None, true, END_TRIES - 1));
        assert!(!end_due(asked, None, true, END_TRIES));
    }
    /// A song that fails to load here holds playback for it only when it is the session's own,
    /// and a failure while held, as of the song the queue moved on to, keeps the same hold.
    #[test]
    fn a_failure_holds_for_the_sessions_song_only() {
        let (a, b) = (song("a"), song("b"));
        assert_eq!(held_for(Some(&a), Some(&a), None, None), Some(a.clone()));
        assert_eq!(held_for(Some(&b), Some(&a), None, None), None);
        assert_eq!(held_for(None, Some(&a), None, None), None);
        assert_eq!(
            held_for(Some(&b), Some(&a), Some(&a), None),
            Some(a.clone())
        );
    }

    /// A song this app moved the session to that fails before the room answers is the
    /// session's own, though the room still shows the song before, so it is held for rather
    /// than skipped for everyone. A file on this disk never is.
    #[test]
    fn a_failure_before_the_room_answers_holds_for_the_song_moved_to() {
        let (a, b) = (song("a"), song("b"));
        assert_eq!(
            held_for(Some(&b), Some(&a), None, Some(&b)),
            Some(b.clone())
        );
        assert_eq!(held_for(Some(&b), Some(&a), None, Some(&a)), None);
        let file = TrackId::Local("C:/Music/f.flac".into());
        assert_eq!(held_for(Some(&file), Some(&a), None, Some(&file)), None);
    }

    /// While held, a member who plays or skips is held again, and the host who does moves the
    /// session on.
    #[test]
    fn only_the_host_moves_the_session_off_a_held_song() {
        let a = song("a");
        let held = mark("b", false, &[("c", false)]);
        let played = mark("b", true, &[("c", false)]);
        assert_eq!(on_hold(&held, &held, &a, false), OnHold::Unchanged);
        assert_eq!(on_hold(&held, &held, &a, true), OnHold::Unchanged);
        assert_eq!(on_hold(&held, &played, &a, false), OnHold::Again);
        assert_eq!(on_hold(&held, &played, &a, true), OnHold::TakenOver);
        let skipped = mark("c", false, &[]);
        assert_eq!(on_hold(&held, &skipped, &a, false), OnHold::Again);
        assert_eq!(on_hold(&held, &skipped, &a, true), OnHold::TakenOver);
    }

    /// A host pressing play on the held song itself, where a load refused at once left it,
    /// resumes it rather than pick it anew, so it is held again and never restarts the song
    /// for everyone. Another copy of it queued here is a pick of its own.
    #[test]
    fn a_host_resuming_the_held_song_is_held_again() {
        let a = song("a");
        let held = mark("a", false, &[("c", false)]);
        let resumed = mark("a", true, &[("c", false)]);
        assert_eq!(on_hold(&held, &resumed, &a, true), OnHold::Again);
        let mut other = resumed;
        other.row = Some("another".into());
        assert_eq!(on_hold(&held, &other, &a, true), OnHold::TakenOver);
    }

    /// Of the hand queue held for, only the rows playback here moved past from its front count
    /// as gone: a song queued behind them while held is still an edit waiting to go out.
    #[test]
    fn a_song_queued_while_held_outlives_a_skip() {
        let rows = |names: &[&str]| names.iter().map(|&row| row.to_owned()).collect::<Vec<_>>();
        // Y was queued when the hold began, X queued behind it meanwhile, then Y skipped to
        assert_eq!(passed(&rows(&["y"]), &rows(&["x"])), 1);
        assert_eq!(passed(&rows(&["y", "z"]), &rows(&["z", "x"])), 1);
        // a song taken out behind one still queued is an edit, not one moved past
        assert_eq!(passed(&rows(&["y", "z"]), &rows(&["y"])), 0);
        assert_eq!(passed(&rows(&[]), &rows(&["x"])), 0);
        let shared = mark("b", false, &[("y", true), ("c", false)]);
        let left: Vec<TrackId> = shared.queued().into_iter().skip(1).collect();
        let baseline = shared.with_queued(left);
        let here = mark("y", false, &[("x", true), ("c", false)]);
        assert!(baseline.queued() != here.queued());
        assert_eq!(baseline.context(), here.context());
    }

    /// A song queued while held is no move: the host keeps the session on the held song, and
    /// the edit waits, unsent, for the session to move on.
    #[test]
    fn a_queue_edit_while_held_neither_takes_over_nor_counts_as_shared() {
        let held = mark("b", false, &[("c", false)]);
        let queued = mark("b", false, &[("x", true), ("c", false)]);
        assert_eq!(on_hold(&held, &queued, &song("a"), true), OnHold::Unchanged);
        assert_eq!(
            on_hold(&held, &queued, &song("a"), false),
            OnHold::Unchanged
        );
    }

    /// The host taking over plays what is here for everyone: the song the queue moved on to
    /// after the failure goes out as a move off the held song, playing.
    #[test]
    fn a_host_taking_over_shares_the_song_here_as_a_move() {
        let mut baseline = PublishBaseline::default();
        let held = mark("b", false, &[("c", false)]);
        baseline.record(held, 0, 0, HashSet::new());
        baseline.moved_off(song("a"));
        let changed = baseline
            .changes(&mark("b", true, &[("c", false)]), 0, 0, false, false)
            .unwrap();
        assert!(changed.track && changed.playback);
        assert!(!changed.queue && !changed.ended);
    }

    /// A member who does not say when songs end takes a track playing out here into the
    /// baseline itself, so what the listener changes next still goes out.
    #[test]
    fn a_track_played_out_here_is_kept_in_the_baseline() {
        let mut baseline = PublishBaseline::default();
        baseline.record(mark("a", true, &[]), 0, 0, HashSet::new());
        let next = mark("b", true, &[]);
        assert!(matches!(
            baseline.look(None, &next, (0, 1), false, false),
            Look::Unchanged
        ));
        assert_eq!(baseline.ends, 1);
        let paused = mark("b", false, &[]);
        assert!(matches!(
            baseline.look(None, &paused, (0, 1), false, false),
            Look::Changed(changed, None) if changed.playback && !changed.track
        ));
    }

    /// A host taking the session off a held song looks on a copy, and a file that played out
    /// here meanwhile never moves the room: the hold stays until the held song would end.
    #[test]
    fn a_takeover_looks_on_a_copy_and_never_ends_the_held_song_early() {
        let a = song("a");
        let mut baseline = PublishBaseline::default();
        let held = mark("b", false, &[]);
        baseline.record(held.clone(), 0, 0, HashSet::new());
        let played = mark("b", true, &[]);
        let Look::Changed(changed, Some(moved)) =
            baseline.look(Some(&a), &played, (0, 0), false, true)
        else {
            panic!("the host playing here takes the session over");
        };
        assert!(changed.track && !changed.ended);
        assert_eq!(baseline.mark.as_ref(), Some(&held));
        assert_eq!(moved.mark.as_ref().and_then(|mark| mark.row.clone()), None);
        let after_file = mark("c", true, &[]);
        assert!(matches!(
            baseline.look(Some(&a), &after_file, (0, 1), false, true),
            Look::PlayedOut(song) if song == a
        ));
        // the end is taken as heard, so the host's next pick still takes the session over
        assert_eq!(baseline.ends, 1);
        assert_eq!(baseline.mark.as_ref(), Some(&held));
        assert!(matches!(
            baseline.look(Some(&a), &after_file, (0, 1), false, true),
            Look::Changed(changed, Some(_)) if changed.track && !changed.ended
        ));
    }

    /// A member whose copy of the session's song is shorter waits at its end once the session
    /// is past it, but the one that announces ends plays it out, or nobody would move the
    /// session on. A paused session, a copy of unknown length or one not over yet plays as usual.
    #[test]
    fn only_a_member_that_does_not_announce_waits_at_the_end_of_a_shorter_copy() {
        let (at, total) = (Duration::from_secs(201), Duration::from_secs(200));
        assert!(waits_at_end(true, false, at, total));
        assert!(waits_at_end(true, false, total, total));
        assert!(!waits_at_end(true, true, at, total));
        assert!(!waits_at_end(false, false, at, total));
        assert!(!waits_at_end(true, false, at, Duration::ZERO));
        assert!(!waits_at_end(true, false, Duration::from_secs(199), total));
    }

    /// A copy waiting at its end is played out once this app says songs ended, as when the host
    /// left, so the session never stands still. A copy the listener paused, one playing, one not
    /// over yet, a paused session or a member that does not announce leaves it as it is.
    #[test]
    fn a_copy_waiting_at_its_end_plays_out_once_this_app_announces() {
        let (at, total) = (Duration::from_secs(201), Duration::from_secs(200));
        assert!(plays_out(true, false, true, true, at, total));
        assert!(!plays_out(true, false, false, true, at, total));
        assert!(!plays_out(true, false, true, false, at, total));
        assert!(!plays_out(true, true, true, true, at, total));
        assert!(!plays_out(false, false, true, true, at, total));
        assert!(!plays_out(
            true,
            false,
            true,
            true,
            Duration::from_secs(199),
            total
        ));
        assert!(!plays_out(true, false, true, true, at, Duration::ZERO));
    }

    /// The session moves on from a held song only once it would have played out while playing,
    /// and only while it is still the song the session plays.
    #[test]
    fn a_held_song_is_moved_on_from_once_it_played_out() {
        let (a, b) = (song("a"), song("b"));
        assert!(moves_on(&a, Some(&a), true, true));
        assert!(!moves_on(&a, Some(&a), true, false));
        assert!(!moves_on(&a, Some(&a), false, true));
        assert!(!moves_on(&a, Some(&b), true, true));
        assert!(!moves_on(&a, None, true, true));
    }

    /// Leaving forgets a start of this app's, while bringing playback in step keeps it.
    #[test]
    fn a_song_started_here_is_remembered_until_it_plays() {
        let a = song("a");
        let mut baseline = PublishBaseline::default();
        baseline.published(mark("a", true, &[]), 0, 0, true, HashSet::new());
        baseline.launch.published(Some(1), true, Some(&a));
        // the answer came with a room that differed, so playback here was brought in step
        baseline.record(mark("a", true, &[]), 0, 0, HashSet::new());
        assert_eq!(baseline.launch.song(), Some(&a));
        baseline.clear();
        assert_eq!(baseline.launch, Launch::No);
    }

    /// The room as the server orders it, revision by revision, with the start this app made
    /// followed as `on_reply` follows it.
    struct Trial {
        mirror: Mirror,
        launch: Launch,
    }

    impl Trial {
        /// A room playing `z` on entry `e0`.
        fn new() -> Self {
            let mut mirror = Mirror::default();
            assert!(
                mirror
                    .replace(Self::state(1, "e0", "z", true, 0, 0))
                    .is_ok()
            );
            Self {
                mirror,
                launch: Launch::No,
            }
        }

        fn state(
            revision: u64,
            entry: &str,
            id: &str,
            playing: bool,
            position: u64,
            at: u64,
        ) -> State {
            State {
                revision,
                current: Some(entry.to_owned()),
                playing,
                position,
                at,
                queue: Some(Vec::new()),
                context: Some(Vec::new()),
                tracks: vec![WireEntry {
                    entry: entry.to_owned(),
                    by: None,
                    track: WireTrack {
                        id: id.to_owned(),
                        name: id.to_owned(),
                        duration: 200_000,
                        ..WireTrack::default()
                    },
                }],
            }
        }

        /// The room's next revision, by anyone, heard as an update.
        fn room(&mut self, entry: &str, id: &str, playing: bool, position: u64, at: u64) -> u64 {
            let revision = self.mirror.playhead().revision + 1;
            let state = Self::state(revision, entry, id, playing, position, at);
            assert!(self.mirror.update(state).is_ok());
            self.launch.hear(self.mirror.playhead());
            revision
        }

        /// The whole room read again after a gap, at `revision`.
        fn snapshot(&mut self, revision: u64, entry: &str, id: &str, position: u64) {
            let state = Self::state(revision, entry, id, false, position, 9_000);
            assert!(self.mirror.replace(state).is_ok());
            self.launch.hear(self.mirror.playhead());
        }

        /// The command that plays the held song for the others, if one goes out now.
        fn resume(&self, held: &TrackId) -> Option<Op> {
            resumed(&self.launch, held, &self.mirror.shared())
        }
    }

    fn played(entry: &str, position: u64) -> Option<Op> {
        Some(Op::Set {
            from: entry.into(),
            playing: true,
            position,
        })
    }

    /// A song this app started, for host and member alike, that failed before it played is
    /// played for the others from the spot the room's echo of the start showed, whether the
    /// echo or the answer comes first, and the clock runs from that echo. Once the room plays
    /// it, the start is over.
    #[test]
    fn a_failed_start_is_played_from_its_own_echo() {
        let a = song("a");
        for echo_first in [true, false] {
            let mut trial = Trial::new();
            trial.launch.published(Some(5), true, Some(&a));
            // failing before the room answered starts nothing yet
            assert_eq!(trial.resume(&a), None);
            let revision = trial.mirror.playhead().revision + 1;
            if !echo_first {
                trial.launch.answered(5, revision);
                assert_eq!(trial.resume(&a), None);
            }
            trial.room("e1", "a", false, 0, 1_000);
            if echo_first {
                assert_eq!(trial.resume(&a), None, "the echo is bound by its answer");
                trial.launch.answered(5, revision);
            }
            assert_eq!(trial.resume(&a), played("e1", 0));
            assert_eq!(trial.launch.paused_at("e1", &a, 0), Some((0, 1_000)));
            trial.room("e1", "a", true, 0, 2_000);
            assert_eq!(trial.launch, Launch::No);
        }
    }

    /// The case first seen: another member pauses or seeks at 42 seconds after the start went
    /// out and before the first look at the room. Heard before or after the answer, the pause
    /// stays a pause and nothing plays over it.
    #[test]
    fn a_pause_before_the_first_tick_is_never_played_over() {
        let a = song("a");
        for answer_first in [true, false] {
            let mut trial = Trial::new();
            trial.launch.published(Some(5), true, Some(&a));
            let echo = trial.mirror.playhead().revision + 1;
            if answer_first {
                trial.launch.answered(5, echo);
            }
            trial.room("e1", "a", false, 0, 1_000);
            trial.room("e1", "a", false, 42_000, 1_500);
            if !answer_first {
                trial.launch.answered(5, echo);
            }
            assert_eq!(trial.launch, Launch::No);
            assert_eq!(trial.resume(&a), None);
            assert_eq!(trial.launch.paused_at("e1", &a, 42_000), None);
        }
        // a pause made before the start reached the room is the old song's, and the start's own
        // echo still binds
        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        trial.room("e0", "z", false, 42_000, 500);
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.answered(5, echo);
        assert_eq!(trial.resume(&a), played("e1", 0));
    }

    /// A member that does not say songs ended, whose first look finds the room playing, never
    /// resumes a pause made after that on purpose.
    #[test]
    fn a_room_that_played_then_paused_stays_paused() {
        let a = song("a");
        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.answered(5, echo);
        trial.room("e1", "a", true, 0, 2_000);
        trial.room("e1", "a", false, 30_000, 32_000);
        assert_eq!(trial.launch, Launch::No);
        assert_eq!(trial.resume(&a), None);
    }

    /// Queue edits, from here or anyone, stamped anew at the same spot keep the start, as does a
    /// batch here that only edits the queue while the song loads.
    #[test]
    fn queue_edits_keep_a_start() {
        let a = song("a");
        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.published(None, true, Some(&a));
        trial.room("e1", "a", false, 0, 1_200);
        trial.launch.answered(5, echo);
        trial.launch.published(None, false, Some(&a));
        trial.room("e1", "a", false, 0, 4_000);
        assert_eq!(trial.resume(&a), played("e1", 0));
        assert_eq!(trial.launch.paused_at("e1", &a, 0), Some((0, 1_000)));
    }

    /// Another entry of the same song, started by anyone, is never played for a start made
    /// before it. A start made here anew binds its own entry instead.
    #[test]
    fn a_repeated_entry_is_never_played_for_an_older_start() {
        let a = song("a");
        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.answered(5, echo);
        trial.room("e2", "a", false, 0, 3_000);
        assert_eq!(trial.launch, Launch::No);
        assert_eq!(trial.resume(&a), None);

        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.answered(5, echo);
        trial.launch.published(Some(6), true, Some(&a));
        assert_eq!(trial.resume(&a), None, "the older start is replaced");
        let echo = trial.room("e3", "a", false, 0, 5_000);
        trial.launch.answered(6, echo);
        assert_eq!(trial.resume(&a), played("e3", 0));
    }

    /// A start ends when the listener here pauses or seeks it with no load going, when the room
    /// refuses it, when its link is lost, when its echo went by in a gap, or when the room hears
    /// too much without an answer. A seek while it still loads is a start from the new spot.
    #[test]
    fn a_start_ends_without_its_own_echo() {
        let a = song("a");
        let mut launch = Launch::No;
        launch.published(Some(5), true, Some(&a));
        launch.published(Some(6), false, Some(&a));
        assert_eq!(launch, Launch::No);

        launch.published(Some(5), true, Some(&a));
        launch.refused(Some(4));
        assert_eq!(launch.song(), Some(&a), "another command's refusal");
        launch.refused(Some(5));
        assert_eq!(launch, Launch::No);

        launch.published(Some(5), true, Some(&a));
        launch.refused(None);
        assert_eq!(launch, Launch::No);

        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        trial.launch.answered(5, 2);
        trial.snapshot(4, "e1", "a", 0);
        assert_eq!(trial.launch, Launch::No);
        assert_eq!(trial.resume(&a), None);

        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        for at in 0..=HEARD as u64 {
            trial.room("e0", "z", true, 0, at);
        }
        assert_eq!(trial.launch, Launch::No);

        let mut trial = Trial::new();
        trial.launch.published(Some(5), true, Some(&a));
        let echo = trial.room("e1", "a", false, 0, 1_000);
        trial.launch.answered(5, echo);
        trial.launch.published(Some(6), true, Some(&a));
        let echo = trial.room("e1", "a", false, 20_000, 2_000);
        trial.launch.answered(6, echo);
        assert_eq!(trial.resume(&a), played("e1", 20_000));
    }

    /// A room playing `a`, held here, after member `m2` queued `x` while the host's last
    /// published hand queue was `published`, each a (entry, song) pair queued by the host.
    fn held_room(published: &[(&str, &str)]) -> (Mirror, HashSet<String>) {
        let entry = |entry: &str, song: &str, by: &str| WireEntry {
            entry: entry.to_owned(),
            by: Some(by.to_owned()),
            track: WireTrack {
                id: song.to_owned(),
                name: song.to_owned(),
                duration: 200_000,
                ..WireTrack::default()
            },
        };
        let mut mirror = Mirror::default();
        let queue = |extra: Option<&str>| {
            published
                .iter()
                .map(|(entry, _)| (*entry).to_owned())
                .chain(extra.map(str::to_owned))
                .collect()
        };
        let tracks = |extra: bool| {
            std::iter::once(entry("e1", "a", "m1"))
                .chain(published.iter().map(|(e, s)| entry(e, s, "m1")))
                .chain(extra.then(|| entry("ex", "x", "m2")))
                .collect()
        };
        let state = |revision, extra| State {
            revision,
            current: Some("e1".into()),
            playing: true,
            position: 0,
            at: 0,
            queue: Some(queue(extra)),
            context: Some(Vec::new()),
            tracks: tracks(extra.is_some()),
        };
        assert!(mirror.replace(state(1, None)).is_ok());
        let known = mirror.queued_entries();
        assert!(mirror.update(state(2, Some("ex"))).is_ok());
        (mirror, known)
    }

    fn wired(id: &TrackId) -> Option<WireTrack> {
        id.provider().map(|id| WireTrack {
            id: id.to_owned(),
            ..WireTrack::default()
        })
    }

    /// A host held on `a` takes the session over with `b` after queueing `y` here, while member
    /// `m2` queued `x` in the room, which the queue here never took in while held: both stay.
    #[test]
    fn a_host_taking_over_keeps_a_song_queued_by_another_member_while_held() {
        let (mirror, known) = held_room(&[]);
        let room = mirror.standing(&known, "m1");
        let (queued, capped) = taken_over(&[], &[song("y")], false, &room);
        assert_eq!(queued, vec![song("y"), song("x")]);
        assert!(!capped);
        let changed = Changed {
            track: true,
            playback: true,
            queue: true,
            ..Changed::default()
        };
        let local = Local {
            current: Now::Song(song("b")),
            playing: true,
            queued,
            context: Vec::new(),
            capped,
        };
        let ops = mirror.plan(&local, changed, 0, wired);
        assert!(ops.iter().any(Op::moves));
        assert!(!ops.iter().any(|op| matches!(op, Op::Remove { .. })));
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::Enqueue { tracks, .. } if tracks.iter().any(|track| track.id == "y")
        )));
    }

    /// A song the host took out here while held still goes, and another member's song queued
    /// meanwhile stays, wherever it stood.
    #[test]
    fn a_takeover_removes_only_what_the_host_took_out_while_held() {
        let (mirror, known) = held_room(&[("ep", "p"), ("eq", "q")]);
        let room = mirror.standing(&known, "m1");
        let published = [song("p"), song("q")];
        let (queued, _) = taken_over(&published, &[song("q"), song("y")], false, &room);
        assert_eq!(queued, vec![song("q"), song("y"), song("x")]);
        let local = Local {
            current: Now::Song(song("b")),
            playing: true,
            queued,
            context: Vec::new(),
            capped: false,
        };
        let changed = Changed {
            track: true,
            queue: true,
            ..Changed::default()
        };
        let ops = mirror.plan(&local, changed, 0, wired);
        assert!(ops.contains(&Op::Remove {
            entries: vec!["ep".into()]
        }));
    }

    /// The hand queue a takeover shares never runs past what the room takes, and says it was
    /// cut, so the room's entries past it stay.
    #[test]
    fn a_takeover_queue_is_capped_at_what_the_room_takes() {
        let room: Vec<(TrackId, bool)> = (0..UPCOMING)
            .map(|at| (song(&format!("r{at}")), false))
            .collect();
        let (queued, capped) = taken_over(&[], &[song("y")], false, &room);
        assert_eq!(queued.len(), UPCOMING);
        assert!(capped);
    }

    /// A copy that played out here with more than `LATE` of the session's song to come ended
    /// early; one a little shorter, or a song of no known length, ended as usual.
    #[test]
    fn only_a_copy_well_short_of_the_session_ends_early() {
        let total = Duration::from_secs(240);
        assert!(ends_early(Duration::from_secs(220), total));
        assert!(!ends_early(Duration::from_secs(238), total));
        assert!(!ends_early(total, total));
        assert!(!ends_early(Duration::from_secs(10), Duration::ZERO));
    }

    /// A copy held after it ended early stays held while the room still plays the song past
    /// its end here, and lets go for another song, a pause or a seek back into the copy.
    #[test]
    fn a_copy_that_ended_early_stays_held_until_the_room_moves() {
        let (a, b) = (song("a"), song("b"));
        let (at, total) = (Duration::from_secs(225), Duration::from_secs(220));
        assert!(still_over(Some(&a), &a, true, at, total));
        assert!(!still_over(Some(&a), &b, true, at, total));
        assert!(!still_over(None, &a, true, at, total));
        assert!(!still_over(Some(&a), &a, false, at, total));
        assert!(!still_over(
            Some(&a),
            &a,
            true,
            Duration::from_secs(100),
            total
        ));
    }

    /// Only the queue moving on to the next song by itself counts: a song picked, or one queued
    /// while a command waited for its answer, is the listener's own change.
    #[test]
    fn only_moving_on_by_itself_counts_as_the_early_end() {
        let before = mark("a", true, &[("y", true), ("c", false)]);
        assert!(moved_on_by_itself(
            &before,
            &mark("y", true, &[("c", false)])
        ));
        // the collection's window took in one more song at its end
        assert!(moved_on_by_itself(
            &before,
            &mark("y", true, &[("c", false), ("d", false)])
        ));
        // a song queued while the end waited
        assert!(!moved_on_by_itself(
            &before,
            &mark("y", true, &[("x", true), ("c", false)])
        ));
        // another song picked
        assert!(!moved_on_by_itself(
            &before,
            &mark("z", true, &[("c", false)])
        ));
        // the next song paused while the end waited
        assert!(!moved_on_by_itself(
            &before,
            &mark("y", false, &[("c", false)])
        ));
        // a song queued behind the only song that followed, while the end waited
        assert!(!moved_on_by_itself(
            &mark("a", true, &[("y", true)]),
            &mark("y", true, &[("x", true)])
        ));
        assert!(moved_on_by_itself(
            &mark("a", true, &[("y", true)]),
            &mark("y", true, &[("c", false)])
        ));
        // nothing followed the song that ended
        assert!(!moved_on_by_itself(
            &mark("a", true, &[]),
            &mark("a", false, &[])
        ));
    }

    /// The next song failing while a song that ended early is held keeps the hold on that song
    /// but never counts it as one that cannot play here; the song that failed itself does.
    #[test]
    fn a_next_song_failing_while_held_never_silences_the_held_song() {
        let (a, b) = (song("a"), song("b"));
        // b, which the queue here moved on to, failed while a is held after it ended early
        assert_eq!(
            held_for(Some(&b), Some(&a), Some(&a), None),
            Some(a.clone())
        );
        assert!(!cannot_play(Some(&b), &a));
        // a failing itself is one that cannot play here
        assert!(cannot_play(Some(&a), &a));
        assert!(!cannot_play(None, &a));
    }
}
