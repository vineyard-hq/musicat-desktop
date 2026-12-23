//! A provider's remote-control surface: what the app reports to the service as playing, what
//! the service's other apps ask of it, and the account's other devices. Nothing here names a
//! provider, so `state` and `views` use the same channel while each provider owns its worker.

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The receiver queues each upcoming song individually after starting the first.
pub const CAST_UPCOMING_LIMIT: usize = 50;

/// The collection a track plays from, as far as the remote end needs to know it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Collection {
    Album(String),
    Playlist(String),
    /// The listener's saved tracks.
    Saved,
    /// The radio of a track, which goes on with similar songs once the track ends.
    Radio(String),
    /// The radio of a whole album, playlist or artist.
    CollectionRadio(crate::RadioSeed, String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

/// How a queue shuffles. Smart shuffle is a kind of shuffle, so switching shuffle off ends it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shuffle {
    #[default]
    Off,
    On,
    /// Shuffled, with songs the collection lacks mixed in as recommendations.
    Smart,
}

impl Shuffle {
    /// Whether the queue plays out of order at all.
    pub fn shuffles(self) -> bool {
        self != Self::Off
    }
}

/// Plain shuffle or none, for a control that knows no smart shuffle.
impl From<bool> for Shuffle {
    fn from(on: bool) -> Self {
        match on {
            true => Self::On,
            false => Self::Off,
        }
    }
}

/// A particular occurrence of a provider track in the queue, stable as it moves through playback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedTrack {
    /// The provider's own id. The queue report leaves files and stations out, so no other id
    /// reaches a provider here.
    pub id: String,
    pub uid: String,
    pub queued: bool,
    /// Whether the provider or the app picked the track itself, to follow what the listener
    /// chose once that runs out.
    pub suggested: bool,
    pub added_by: Option<String>,
    /// Whether the provider mixed this track in as a recommendation, as smart shuffle does.
    pub recommended: bool,
}

impl QueuedTrack {
    pub fn new(id: String, queued: bool) -> Self {
        Self {
            id,
            queued,
            suggested: false,
            uid: String::new(),
            added_by: None,
            recommended: false,
        }
    }
}

/// What the app is playing, including the recent and upcoming queue windows. Track IDs belong
/// to the provider; history is chronological and each occurrence keeps its own provenance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub track: Option<QueuedTrack>,
    /// Recent tracks in chronological order, with the most recent last.
    pub previous: Vec<QueuedTrack>,
    pub upcoming: Vec<QueuedTrack>,
    pub context: Option<Collection>,
    /// Where `track` sits in `context`, counted from 0, when that is known.
    pub index: Option<usize>,
    pub playing: bool,
    pub position: Duration,
    pub duration: Duration,
    /// From 0 to 1.
    pub volume: f32,
    pub shuffle: Option<Shuffle>,
    pub repeat: Option<Repeat>,
    /// The wall-clock time at which `position` was measured, absent for play commands.
    pub stamp: Option<SystemTime>,
}

impl Snapshot {
    /// Whether two snapshots refer to the same current occurrence and queue.
    pub fn same_queue(&self, other: &Self) -> bool {
        self.track == other.track
            && self.previous == other.previous
            && self.upcoming == other.upcoming
    }

    pub fn tracks(&self) -> impl Iterator<Item = &QueuedTrack> {
        self.track
            .iter()
            .chain(&self.upcoming)
            .chain(&self.previous)
    }

    /// Ignores a steadily advancing clock and identifies changes that need publishing.
    pub fn change(&self, before: &Self) -> Option<&'static str> {
        Some(match () {
            () if self.track != before.track => "track",
            () if self.previous != before.previous || self.upcoming != before.upcoming => "queue",
            () if self.context != before.context || self.index != before.index => "context",
            () if self.playing != before.playing => "play state",
            () if self.duration != before.duration => "duration",
            () if self.shuffle != before.shuffle => "shuffle",
            () if self.repeat != before.repeat => "repeat",
            () if self.position.abs_diff(before.live_position()) > Duration::from_secs(2) => {
                "position"
            }
            () if self.volume != before.volume => "volume",
            _ => return None,
        })
    }

    /// Extrapolates the published clock without mutating or periodically republishing the snapshot.
    pub fn live_position(&self) -> Duration {
        let moved = match self.playing {
            true => self
                .stamp
                .and_then(|stamp| stamp.elapsed().ok())
                .unwrap_or_default(),
            false => Duration::ZERO,
        };
        match self.duration.is_zero() {
            true => self.position + moved,
            false => (self.position + moved).min(self.duration),
        }
    }
}

/// A play request or exact transfer, both using the same playback snapshot as device reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Start {
    pub state: std::sync::Arc<Snapshot>,
    /// Uses the supplied history and upcoming order instead of reconstructing the collection.
    pub preserve_queue: bool,
    /// Starts playback here; a queue edit only replaces the play order.
    pub restart: bool,
}

/// A request that crosses the wire in either direction: asked of this app by a remote end, or
/// asked of another device through `Request::Control`.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Next,
    Previous,
    /// Plays a local queue occurrence identified by its stable UID.
    SelectQueue(String),
    Seek(Duration),
    /// From 0 to 1.
    Volume(f32),
    Shuffle(Shuffle),
    Repeat(Repeat),
    /// Adds a track to the end of the hand-made queue, with the id of whoever queued it when
    /// the provider says who that is. Sent to another device, `added_by` is left out. The id is
    /// the provider's own, since a file or a station never goes to another device.
    Enqueue {
        id: String,
        added_by: Option<String>,
    },
    /// Adds tracks to the end of the hand-made queue in arrival order, preserving repeated ids.
    /// Providers whose remote protocol accepts one track at a time send them sequentially.
    EnqueueBatch {
        ids: Vec<String>,
        added_by: Option<String>,
    },
    /// Plays a collection or a track list, from this app's side only.
    Start(Start),
    /// Replaces what plays after the current track without restarting playback. History is not
    /// part of an edit.
    SetQueue {
        upcoming: Vec<QueuedTrack>,
    },
    /// Another device took playback over, so this app has to let go of it.
    Released,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceKind {
    Computer,
    Phone,
    Tablet,
    Speaker,
    Tv,
    Console,
    Car,
    #[default]
    Other,
}

/// One of the account's devices.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    /// From 0 to 1.
    pub volume: f32,
}

/// Playback happening on a device other than this app.
#[derive(Clone, Debug, PartialEq)]
pub struct Elsewhere {
    pub device: Device,
    pub state: std::sync::Arc<Snapshot>,
}

/// Available devices and the playback Musicat is observing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Roster {
    pub devices: Vec<Device>,
    pub elsewhere: Option<Elsewhere>,
}

/// What a device in pairing mode asks of the account that signs it in: its own OAuth client,
/// and the PKCE challenge and DPoP key thumbprint the code it receives has to be bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pairing {
    pub client_id: String,
    pub challenge: String,
    pub jkt: String,
}

pub enum Event {
    Command(Command),
    Roster(Roster),
    /// Saved collections or the account's playlist list changed in another client.
    LibraryChanged,
    /// Playlists were added, removed, or reordered in the account library.
    PlaylistListChanged,
    /// A playlist's contents or attributes changed in another client.
    PlaylistChanged {
        id: String,
        revision: Option<Vec<u8>>,
    },
    /// One of the account's apps liked a track, or took the like back. `track` is a provider
    /// track id.
    Liked {
        track: String,
        liked: bool,
    },
    /// Handing playback to the device with this id failed.
    TransferFailed(String),
}

/// Whether the app joins the device network.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Publish,
}

/// Requests sent to the provider's worker; replies arrive through `Event`.
pub enum Request {
    Mode(Mode),
    /// Publishing claims playback, so only listener-initiated playback should be reported.
    Publish(Option<std::sync::Arc<Snapshot>>),
    Transfer(String),
    Control(String, Command),
    /// Advances within the remote queue to a specific occurrence.
    Jump {
        device: String,
        track: QueuedTrack,
        forward: bool,
    },
}

/// A provider-independent channel to the device worker. Dropping the last handle ends it.
pub struct Connect {
    device: String,
    queue_jump: bool,
    requests: UnboundedSender<Request>,
    events: Mutex<Option<UnboundedReceiver<Event>>>,
}

impl Connect {
    /// Creates the app handle and the worker's request receiver and event sender.
    pub fn new(device: String) -> (Self, UnboundedReceiver<Request>, UnboundedSender<Event>) {
        let (requests, incoming) = unbounded_channel();
        let (outgoing, events) = unbounded_channel();
        (
            Self {
                device,
                queue_jump: false,
                requests,
                events: Mutex::new(Some(events)),
            },
            incoming,
            outgoing,
        )
    }

    pub fn send(&self, request: Request) {
        self.requests.send(request).ok();
    }

    /// Taken once by the state entity that owns the device list.
    pub fn events(&self) -> Option<UnboundedReceiver<Event>> {
        self.events.lock().ok()?.take()
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn with_queue_jump(mut self) -> Self {
        self.queue_jump = true;
        self
    }

    pub fn queue_jump(&self) -> bool {
        self.queue_jump
    }
}
