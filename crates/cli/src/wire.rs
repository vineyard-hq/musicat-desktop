use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::commands::{Kind, Repeat, Request};

/// The protocol both ends speak. Bump it on any change an older Musicat would misread.
pub const VERSION: u32 = 4;
/// How long a non-streaming CLI client waits for a reply on sockets that support receive
/// timeouts.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
/// Headroom ahead of [`CLIENT_TIMEOUT`] so the running Musicat stops and reports a timeout before
/// a Unix client gives up and disconnects.
const SERVER_DEADLINE_MARGIN: Duration = Duration::from_secs(5);
/// Deadline for dispatch, search, queue preparation and the read before playlist removal.
/// A playlist edit already accepted by the library can finish after the CLI has returned.
pub const SERVER_TIMEOUT: Duration = CLIENT_TIMEOUT.saturating_sub(SERVER_DEADLINE_MARGIN);

/// One line on the socket: the protocol version and the request or reply it carries. The body
/// is decoded only once the version matches, so a newer request never half-parses into a wrong
/// command.
#[derive(Serialize, Deserialize)]
struct Envelope<T> {
    v: u32,
    body: T,
}

/// What the running Musicat answers to a request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reply {
    /// The command was carried out and has nothing to report.
    Done,
    /// The value a query asked for.
    Value(Value),
    /// The command was refused, and why.
    Failed(Failure),
}

/// The answer to a command that reads state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Value {
    Current(Option<Current>),
    Volume(u8),
    Muted(bool),
    Shuffle(bool),
    Repeat(Repeat),
    Providers(Vec<Provider>),
    /// The current provider's slug, `None` while none is chosen.
    Provider(Option<String>),
    /// What a search found, best first.
    Hits(Vec<Hit>),
    /// The listen-together session Musicat is in, `None` while it is in none.
    Session(Option<SessionInfo>),
    /// A read-only snapshot of the queue, as `musicat queue` prints it.
    Queue(QueueSnapshot),
    /// The lyrics of the current track as Musicat holds them, as `musicat lyrics` prints them.
    Lyrics(LyricsSnapshot),
    /// Whether the current track is a favorite, as `musicat like` prints it.
    Liked(bool),
    /// The listener's playlists, as `musicat playlist list` prints them.
    Playlists(Vec<PlaylistSummary>),
}

/// One playlist in `musicat playlist list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSummary {
    pub id: String,
    pub name: String,
    pub public: bool,
    pub owned: bool,
}

/// At most this many lines of lyrics are reported, from the start, so a very long text never
/// makes an unbounded reply. `current` and `next` are picked before the cut.
pub const LYRICS_LIMIT: usize = 500;

/// The lyrics of the current track as `musicat lyrics` prints them. This is a public contract,
/// so a field is only ever added, never renamed or removed, without bumping `VERSION`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LyricsSnapshot {
    pub state: LyricsStatus,
    /// The name of the source the lyrics come from, `None` while there are none.
    pub source: Option<String>,
    pub instrumental: bool,
    /// Whether every line carries the time it starts at.
    pub synced: bool,
    /// The line sung now, `None` for plain lyrics and before a synced line has started.
    pub current: Option<LyricsLine>,
    /// The line that follows `current`, `None` for plain lyrics and after the last line.
    pub next: Option<LyricsLine>,
    /// At most `LYRICS_LIMIT` lines, in order.
    pub lines: Vec<LyricsLine>,
    /// Whether the lyrics held more than `LYRICS_LIMIT` lines.
    #[serde(default)]
    pub truncated: bool,
}

/// How far the lyrics of the current track have got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricsStatus {
    /// Nothing is loaded, or the track has no id to look lyrics up by.
    Idle,
    /// Lyrics are turned off in the settings.
    Disabled,
    Loading,
    Ready,
    Instrumental,
    /// Every source answered and none had the lyrics.
    Missing,
    Failed,
}

/// One line of lyrics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsLine {
    /// Milliseconds into the track the line starts at, `None` for plain lyrics.
    pub start_ms: Option<u64>,
    /// Empty for a pause between verses.
    pub text: String,
    /// The line written in Latin letters, when its script has a romanization.
    pub romanized: Option<String>,
}

impl LyricsSnapshot {
    /// Lyrics that are not there, for `state` to say why.
    pub fn without(state: LyricsStatus) -> Self {
        Self {
            state,
            source: None,
            instrumental: state == LyricsStatus::Instrumental,
            synced: false,
            current: None,
            next: None,
            lines: Vec::new(),
            truncated: false,
        }
    }

    /// Keeps the first `LYRICS_LIMIT` of `lines`. `active` is the index of the line sung now in
    /// the whole of them, and only a synced text has `current` and `next`, the latter being the
    /// first line while none has started.
    pub fn bounded(
        mut self,
        synced: bool,
        mut lines: Vec<LyricsLine>,
        active: Option<usize>,
    ) -> Self {
        (self.current, self.next) = match synced {
            true => (
                active.and_then(|at| lines.get(at)).cloned(),
                lines.get(active.map_or(0, |at| at + 1)).cloned(),
            ),
            false => (None, None),
        };
        self.synced = synced;
        self.truncated = lines.len() > LYRICS_LIMIT;
        lines.truncate(LYRICS_LIMIT);
        self.lines = lines;
        self
    }
}

/// At most this many tracks are reported per section of a queue snapshot, so a very long
/// playlist never makes an unbounded reply. `previous` keeps its most recent tracks and
/// `upcoming` its next ones, both in play order; `truncated` says when either was cut.
pub const QUEUE_LIMIT: usize = 100;

/// The queue as `musicat queue` prints it: what played, what plays and what follows, in play
/// order. This is a public contract, so a field is only ever added, never renamed or
/// removed, without bumping `VERSION`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    pub previous: Vec<QueueEntry>,
    pub current: Option<QueueEntry>,
    pub upcoming: Vec<QueueEntry>,
    /// Whether `previous` or `upcoming` held more than `QUEUE_LIMIT` tracks.
    #[serde(default)]
    pub truncated: bool,
}

impl QueueSnapshot {
    /// Bounds a snapshot to `QUEUE_LIMIT` tracks per section, keeping the most recent
    /// previous tracks and the next upcoming ones, in play order.
    pub fn bounded(
        previous: Vec<QueueEntry>,
        current: Option<QueueEntry>,
        upcoming: Vec<QueueEntry>,
    ) -> Self {
        let truncated = previous.len() > QUEUE_LIMIT || upcoming.len() > QUEUE_LIMIT;
        let previous = match previous.len() > QUEUE_LIMIT {
            true => previous[previous.len() - QUEUE_LIMIT..].to_vec(),
            false => previous,
        };
        let upcoming = match upcoming.len() > QUEUE_LIMIT {
            true => upcoming[..QUEUE_LIMIT].to_vec(),
            false => upcoming,
        };
        Self {
            previous,
            current,
            upcoming,
            truncated,
        }
    }
}

/// One track in a queue snapshot, with why it is in the queue when that is known.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub track: Track,
    pub kind: QueueEntryKind,
    /// The occurrence id used to edit this row. Absent for a queue shown by another device.
    #[serde(default)]
    pub uid: Option<String>,
}

/// Why a track is in the queue, as far as the snapshot knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueEntryKind {
    /// Part of the album, playlist or other collection being played.
    #[default]
    Context,
    /// Added by hand, after the current track or at the end of the queue.
    Queued,
    /// A recommendation that follows the queue.
    Suggested,
}

/// A listen-together session as `musicat session` prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// The six digits friends join with.
    pub code: String,
    /// The slug of the provider the session plays from.
    pub provider: String,
    /// Whether this Musicat hosts the session.
    pub hosting: bool,
    /// Everyone in the session by name, the host first.
    pub members: Vec<String>,
}

/// A search hit as `musicat search` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub kind: Kind,
    /// The provider id, for commands that take an id such as `playlist add`.
    #[serde(default)]
    pub id: String,
    pub title: String,
    /// The artists, or a playlist's owner. Empty for an artist.
    pub by: String,
    /// In whole seconds, for a song.
    pub duration: Option<u64>,
    /// What `musicat add` and `musicat play-next` take, empty when no public link is cached.
    #[serde(default)]
    pub link: String,
}

/// A provider as `musicat providers` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    /// What `musicat provider` takes to switch to it.
    pub slug: String,
    /// Whether an account, or a guest session, is stored to switch to.
    pub stored: bool,
    pub current: bool,
}

/// What plays now, as `musicat current` prints it. This is a public contract, so a field is
/// only ever added, never renamed or removed, without bumping `VERSION`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Current {
    pub state: State,
    pub track: Track,
    /// Whole seconds into the track.
    pub position: u64,
    pub volume: u8,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The provider the track comes from, as `musicat providers` lists it, `local` for a file.
    /// `None` while no provider is chosen.
    #[serde(default)]
    pub provider: Option<String>,
    /// Whether the track is saved to the library.
    #[serde(default)]
    pub liked: bool,
    /// The collection the track was queued from, `None` when it was queued on its own.
    #[serde(default)]
    pub origin: Option<Origin>,
    /// How the track sounds here, `None` while another device plays it and while no player
    /// is up. A Musicat from before it was added leaves it out.
    #[serde(default)]
    pub audio: Option<Box<Audio>>,
}

/// The track's way from its source to the output device, as `musicat current` prints it. Whatever
/// is not known is `None`. It names a device of this computer, so it only ever goes to the
/// command line that asked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audio {
    /// `flac`, `alac`, `pcm`, `aac`, `vorbis`, `mp3` or `opus`.
    pub codec: Option<String>,
    /// The rate the track decodes to, in hertz.
    pub sample_rate: Option<u32>,
    /// Only a lossless codec has one.
    pub bit_depth: Option<u8>,
    /// The bit rate of a lossy codec, in kilobits a second.
    pub bitrate: Option<u32>,
    /// The device the sound plays on, by the name the app shows. `None` while no output would
    /// open.
    pub output_device: Option<String>,
}

/// A collection a track plays from, as `musicat current` prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub kind: OriginKind,
    /// The provider's id for it, empty for liked songs.
    pub id: String,
    /// What the app calls it, when it knows.
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OriginKind {
    Album,
    Playlist,
    /// An artist's top tracks.
    Artist,
    /// The radio of the track the id names.
    Radio,
    /// The radio of the album the id names.
    AlbumRadio,
    /// The radio of the playlist the id names.
    PlaylistRadio,
    /// The radio of the artist the id names.
    ArtistRadio,
    /// The liked songs of the library.
    Liked,
    /// The local library.
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Playing,
    Paused,
    Loading,
    Idle,
}

/// A track as the CLI shows it, kept apart from `music::Track` so its internals never leak
/// into the contract.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub cover: Option<String>,
    /// In whole seconds, which is as fine as most providers report it.
    pub duration: u64,
}

/// Why the running Musicat refused a request. Each is turned into a Fluent message on the
/// side that prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Failure {
    /// The request spoke another protocol version; this is the one the running Musicat speaks.
    Version(u32),
    /// The request was not a request at all.
    Malformed,
    /// The command is known but not carried out yet.
    Unsupported,
    /// No provider is signed in to read a link with.
    SignedOut,
    /// There is no current track to control.
    NoCurrentTrack,
    /// The current track has no provider id that can be favorited.
    MissingTrackId,
    /// A link belongs to another provider than the current one. Both are named.
    OtherProvider { link: String, current: String },
    /// No provider reads this link, or it points at nothing that can be queued.
    Unqueueable(String),
    /// A file to queue does not read as music.
    Unreadable(String),
    /// A link to queue could not be fetched from its provider.
    Unfetched(String),
    /// No provider goes by this slug.
    UnknownProvider(String),
    /// The provider, by name, has no account stored to switch to.
    NoAccount(String),
    /// The provider, by name, did not sign in after the switch.
    SignInFailed(String),
    /// The provider, by name, cannot carry the app, which runs only on a Musicat account.
    NotAdmitted(String),
    /// A conflicting operation is still in progress.
    Busy,
    /// The provider refused a favorite update.
    FavoriteUpdateFailed,
    /// A search to queue the best hit of found nothing.
    NothingFound(String),
    /// Another device has playback, and its queue is read-only here.
    SteeredReadOnly,
    /// The account changed while the command was waiting, so it was not applied.
    AccountChanged,
    /// The provider picks this playlist's tracks, so none can be added or removed by hand.
    ReadOnlyPlaylist,
    /// No upcoming row in the queue carries this id.
    UnknownQueueEntry(String),
    /// Pending playlist changes kept the app open instead of quitting.
    QuitCancelled,
    /// The deadline expired before the command could be applied.
    TimedOut,
}

/// Why a line could not be read off the socket.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The other end closed without a line. An older Musicat that never answers looks like this.
    Closed,
    /// Waiting for the reply exceeded the socket receive timeout.
    TimedOut,
    /// The line spoke this protocol version instead of ours.
    Version(u32),
    Malformed(serde_json::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot use the socket: {error}"),
            Self::Closed => write!(f, "the other end closed without answering"),
            Self::TimedOut => write!(f, "timed out waiting for the running Musicat to answer"),
            Self::Version(v) => write!(f, "the other end speaks protocol {v}, not {VERSION}"),
            Self::Malformed(error) => write!(f, "cannot decode the line: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Writes `body` as one line of JSON and flushes it, so the other end can read it whole.
pub fn send<T: Serialize>(writer: &mut impl Write, body: &T) -> Result<(), Error> {
    let mut line = serde_json::to_vec(&Envelope { v: VERSION, body }).map_err(Error::Malformed)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()?;
    Ok(())
}

/// Reads one line and decodes its body, refusing a line of another protocol version.
pub fn receive<T: DeserializeOwned>(reader: &mut impl BufRead) -> Result<T, Error> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(Error::Closed);
    }
    let envelope: Envelope<Box<RawValue>> =
        serde_json::from_str(&line).map_err(Error::Malformed)?;
    if envelope.v != VERSION {
        return Err(Error::Version(envelope.v));
    }
    serde_json::from_str(envelope.body.get()).map_err(Error::Malformed)
}

/// Sends `request` and waits for the reply, as the short-lived process does.
pub fn exchange<S: Read + Write>(stream: &mut S, request: &Request) -> Result<Reply, Error> {
    send(stream, request)?;
    receive(&mut BufReader::new(stream)).map_err(|error| match error {
        Error::Io(error) if error.kind() == ErrorKind::UnexpectedEof => Error::Closed,
        Error::Io(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            Error::TimedOut
        }
        error => error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: &str, kind: QueueEntryKind) -> QueueEntry {
        QueueEntry {
            track: Track {
                id: Some(title.to_owned()),
                title: title.to_owned(),
                artists: vec!["artist".to_owned()],
                album: "album".to_owned(),
                cover: None,
                duration: 60,
            },
            kind,
            uid: None,
        }
    }

    #[test]
    fn an_empty_queue_snapshot_round_trips() {
        let reply = Reply::Value(Value::Queue(QueueSnapshot::default()));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
        match read {
            Reply::Value(Value::Queue(queue)) => {
                assert!(queue.previous.is_empty());
                assert_eq!(queue.current, None);
                assert!(queue.upcoming.is_empty());
                assert!(!queue.truncated);
            }
            other => panic!("expected a queue snapshot, got {other:?}"),
        }
    }

    #[test]
    fn mute_requests_and_answers_keep_the_typed_shape() {
        let request = Request::Playback(crate::commands::PlaybackCommand::Mute(Some(
            crate::commands::Switch::Toggle,
        )));
        let mut line = Vec::new();
        send(&mut line, &request).unwrap();
        let read: Request = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, request);

        let reply = Reply::Value(Value::Muted(true));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
    }

    #[test]
    fn favorite_requests_and_answers_keep_the_typed_shape() {
        let request = Request::Like(Some(crate::commands::Switch::On));
        let mut line = Vec::new();
        send(&mut line, &request).unwrap();
        let read: Request = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, request);

        let reply = Reply::Value(Value::Liked(true));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
    }

    #[test]
    fn a_bounded_snapshot_keeps_order_and_the_ends_that_matter() {
        let previous: Vec<_> = (0..QUEUE_LIMIT + 5)
            .map(|at| entry(&at.to_string(), QueueEntryKind::Context))
            .collect();
        let upcoming: Vec<_> = (0..QUEUE_LIMIT + 5)
            .map(|at| entry(&at.to_string(), QueueEntryKind::Queued))
            .collect();
        let queue = QueueSnapshot::bounded(
            previous,
            Some(entry("now", QueueEntryKind::Context)),
            upcoming,
        );
        assert!(queue.truncated);
        assert_eq!(queue.previous.len(), QUEUE_LIMIT);
        assert_eq!(queue.previous.first().unwrap().track.title, "5");
        assert_eq!(queue.upcoming.len(), QUEUE_LIMIT);
        assert_eq!(queue.upcoming.last().unwrap().track.title, "99");
        assert_eq!(queue.current.unwrap().track.title, "now");
    }

    fn line(start_ms: Option<u64>, text: &str) -> LyricsLine {
        LyricsLine {
            start_ms,
            text: text.to_owned(),
            romanized: None,
        }
    }

    fn synced(count: u64) -> Vec<LyricsLine> {
        (0..count)
            .map(|at| line(Some(at * 1000), &at.to_string()))
            .collect()
    }

    fn snapshot(lines: Vec<LyricsLine>, active: Option<usize>) -> LyricsSnapshot {
        LyricsSnapshot::without(LyricsStatus::Ready).bounded(true, lines, active)
    }

    #[test]
    fn missing_lyrics_round_trip_empty() {
        let reply = Reply::Value(Value::Lyrics(LyricsSnapshot::without(
            LyricsStatus::Missing,
        )));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
        let Reply::Value(Value::Lyrics(lyrics)) = read else {
            panic!("expected lyrics, got {read:?}");
        };
        assert_eq!(lyrics.state, LyricsStatus::Missing);
        assert!(lyrics.lines.is_empty() && lyrics.current.is_none() && lyrics.next.is_none());
    }

    #[test]
    fn lyrics_serialize_by_name_with_times_and_romanization() {
        let mut lines = synced(1);
        lines[0].romanized = Some("konnichiwa".to_owned());
        let printed = serde_json::to_string(&snapshot(lines, Some(0))).unwrap();
        assert!(printed.contains("\"state\":\"ready\""), "{printed}");
        assert!(printed.contains("\"start_ms\":0"), "{printed}");
        assert!(
            printed.contains("\"romanized\":\"konnichiwa\""),
            "{printed}"
        );
        let state = serde_json::to_string(&LyricsStatus::Instrumental).unwrap();
        assert_eq!(state, "\"instrumental\"");
    }

    #[test]
    fn the_active_line_has_the_next_one_after_it() {
        let lyrics = snapshot(synced(3), Some(1));
        assert_eq!(lyrics.current.unwrap().text, "1");
        assert_eq!(lyrics.next.unwrap().text, "2");
    }

    #[test]
    fn before_the_first_line_only_the_next_one_is_known() {
        let lyrics = snapshot(synced(3), None);
        assert_eq!(lyrics.current, None);
        assert_eq!(lyrics.next.unwrap().text, "0");
    }

    #[test]
    fn after_the_last_line_nothing_follows() {
        let lyrics = snapshot(synced(3), Some(2));
        assert_eq!(lyrics.current.unwrap().text, "2");
        assert_eq!(lyrics.next, None);
    }

    #[test]
    fn plain_lyrics_have_no_current_or_next_line() {
        let lines = vec![line(None, "one"), line(None, "two")];
        let lyrics = LyricsSnapshot::without(LyricsStatus::Ready).bounded(false, lines, None);
        assert!(!lyrics.synced);
        assert_eq!((lyrics.current, lyrics.next), (None, None));
        assert_eq!(lyrics.lines.len(), 2);
    }

    #[test]
    fn bounding_plain_lines_clears_a_synced_current_and_next() {
        let lines = vec![line(None, "one")];
        let lyrics = snapshot(synced(3), Some(1)).bounded(false, lines, None);
        assert!(!lyrics.synced);
        assert_eq!((lyrics.current, lyrics.next), (None, None));
        assert_eq!(lyrics.lines.len(), 1);
    }

    #[test]
    fn long_lyrics_are_cut_after_the_active_line_is_picked() {
        let total = LYRICS_LIMIT as u64 + 5;
        let lyrics = snapshot(synced(total), Some(LYRICS_LIMIT + 2));
        assert!(lyrics.truncated);
        assert_eq!(lyrics.lines.len(), LYRICS_LIMIT);
        assert_eq!(
            lyrics.lines.last().unwrap().text,
            (LYRICS_LIMIT - 1).to_string()
        );
        assert_eq!(lyrics.current.unwrap().text, (LYRICS_LIMIT + 2).to_string());
        assert_eq!(lyrics.next.unwrap().text, (LYRICS_LIMIT + 3).to_string());
    }

    #[test]
    fn queue_kinds_serialize_by_name() {
        let queue = QueueSnapshot::bounded(
            Vec::new(),
            None,
            vec![
                entry("by-hand", QueueEntryKind::Queued),
                entry("similar", QueueEntryKind::Suggested),
            ],
        );
        let printed = serde_json::to_string(&queue).unwrap();
        assert!(printed.contains("\"kind\":\"queued\""), "{printed}");
        assert!(printed.contains("\"kind\":\"suggested\""), "{printed}");
    }

    /// Pins the exact lines an out-of-process client writes to the instance pipe itself (to check
    /// the server's pid on the same connection), and the replies it reads.
    #[test]
    fn the_windows_test_helper_lines_hold() {
        use crate::commands::{Level, PlaybackCommand, Switch};

        let line = |request: Request| {
            serde_json::to_string(&Envelope {
                v: VERSION,
                body: request,
            })
            .unwrap()
        };
        let playback = |command| line(Request::Playback(command));
        assert_eq!(VERSION, 4);
        assert_eq!(
            playback(PlaybackCommand::CurrentTrack),
            r#"{"v":4,"body":{"playback":"current-track"}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Previous),
            r#"{"v":4,"body":{"playback":"previous"}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Seek(50)),
            r#"{"v":4,"body":{"playback":{"seek":50}}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Volume(None)),
            r#"{"v":4,"body":{"playback":{"volume":null}}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Volume(Some(Level::To(33)))),
            r#"{"v":4,"body":{"playback":{"volume":{"to":33}}}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Volume(Some(Level::By(-5)))),
            r#"{"v":4,"body":{"playback":{"volume":{"by":-5}}}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Shuffle(Some(Switch::Toggle))),
            r#"{"v":4,"body":{"playback":{"shuffle":"toggle"}}}"#
        );
        assert_eq!(
            playback(PlaybackCommand::Repeat(Some(Repeat::One))),
            r#"{"v":4,"body":{"playback":{"repeat":"one"}}}"#
        );
        assert_eq!(line(Request::Quit), r#"{"v":4,"body":"quit"}"#);
        assert_eq!(serde_json::to_string(&Reply::Done).unwrap(), r#""done""#);
        assert_eq!(
            serde_json::to_string(&Reply::Value(Value::Volume(33))).unwrap(),
            r#"{"value":{"volume":33}}"#
        );
        // The line the helper writes before closing a connection it refuses: never a request, so
        // the server answers a version failure instead of taking the close for a launch handover.
        let abandon = receive::<Request>(&mut r#"{"v":0,"body":null}"#.as_bytes());
        assert!(matches!(abandon, Err(Error::Version(0))), "{abandon:?}");
    }

    #[test]
    fn quit_cancelled_failure_round_trips() {
        let reply = Reply::Failed(Failure::QuitCancelled);
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
    }

    #[test]
    fn previous_protocol_version_is_rejected_before_decoding_body() {
        let legacy = receive::<Request>(&mut r#"{"v":3,"body":"quit"}"#.as_bytes());
        assert!(matches!(legacy, Err(Error::Version(3))), "{legacy:?}");
    }

    #[test]
    fn search_hit_without_a_link_round_trips() {
        let reply = Reply::Value(Value::Hits(vec![Hit {
            kind: Kind::Song,
            id: "outside:soundcloud:42".to_owned(),
            title: "Live set".to_owned(),
            by: "Artist".to_owned(),
            duration: Some(180),
            link: String::new(),
        }]));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let text = std::str::from_utf8(&line).unwrap();
        assert!(text.contains("\"link\":\"\""), "{text}");
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);

        let omitted: Hit = serde_json::from_str(
            r#"{"kind":"song","id":"outside:soundcloud:42","title":"Live set","by":"Artist","duration":180}"#,
        )
        .unwrap();
        assert_eq!(omitted.link, "");
    }

    struct TimeoutStream {
        kind: ErrorKind,
    }

    impl Read for TimeoutStream {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.kind, "timed out"))
        }
    }

    impl Write for TimeoutStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn timeout_failure_and_socket_timeouts_report_cleanly() {
        let (server, client) = (SERVER_TIMEOUT, CLIENT_TIMEOUT);
        assert!(server > Duration::ZERO);
        assert!(server < client);

        let reply = Reply::Failed(Failure::TimedOut);
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let text = std::str::from_utf8(&line).unwrap();
        assert!(text.contains(r#""failed":"timed-out""#), "{text}");
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);

        for kind in [ErrorKind::TimedOut, ErrorKind::WouldBlock] {
            let mut stream = TimeoutStream { kind };
            let error = exchange(&mut stream, &Request::Lyrics).unwrap_err();
            assert!(matches!(error, Error::TimedOut), "{error:?}");
            assert!(error.to_string().contains("timed out"), "{error}");
        }
    }

    fn playing(audio: Option<Audio>) -> Current {
        Current {
            state: State::Playing,
            track: Track {
                id: Some("a".to_owned()),
                title: "One More Time".to_owned(),
                artists: vec!["Daft Punk".to_owned()],
                album: "Discovery".to_owned(),
                cover: None,
                duration: 320,
            },
            position: 75,
            volume: 80,
            shuffle: false,
            repeat: Repeat::Off,
            provider: Some("local".to_owned()),
            liked: true,
            origin: None,
            audio: audio.map(Box::new),
        }
    }

    /// The line a Musicat from before `audio` was added answers `current` with.
    const BEFORE_AUDIO: &str = concat!(
        r#"{"v":4,"body":{"value":{"current":{"state":"playing","track":{"id":"a","#,
        r#""title":"One More Time","artists":["Daft Punk"],"album":"Discovery","cover":null,"#,
        r#""duration":320},"position":75,"volume":80,"shuffle":false,"repeat":"off","#,
        r#""provider":"local","liked":true,"origin":null}}}}"#,
        "\n"
    );

    #[test]
    fn the_answer_of_a_player_from_before_audio_still_reads() {
        let read: Reply = receive(&mut BufReader::new(BEFORE_AUDIO.as_bytes())).unwrap();
        assert_eq!(read, Reply::Value(Value::Current(Some(playing(None)))));
    }

    /// `Current` as it was before `audio` was added, which is how an older command line reads
    /// the answer of a newer player.
    #[derive(Debug, PartialEq, Deserialize)]
    struct CurrentBeforeAudio {
        state: State,
        track: Track,
        position: u64,
        volume: u8,
        shuffle: bool,
        repeat: Repeat,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        liked: bool,
        #[serde(default)]
        origin: Option<Origin>,
    }

    #[test]
    fn a_command_line_from_before_audio_reads_an_answer_that_has_it() {
        let now = playing(Some(Audio {
            codec: Some("flac".to_owned()),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            bitrate: None,
            output_device: Some("USB DAC".to_owned()),
        }));
        let printed = serde_json::to_string(&now).unwrap();
        assert!(printed.contains("\"audio\":{"), "{printed}");
        let read: CurrentBeforeAudio = serde_json::from_str(&printed).unwrap();
        assert_eq!(
            read,
            CurrentBeforeAudio {
                state: now.state,
                track: now.track,
                position: now.position,
                volume: now.volume,
                shuffle: now.shuffle,
                repeat: now.repeat,
                provider: now.provider,
                liked: now.liked,
                origin: now.origin,
            }
        );
    }

    #[test]
    fn audio_round_trips_with_what_is_not_known_as_null() {
        let audio = Audio {
            codec: Some("opus".to_owned()),
            sample_rate: Some(48_000),
            bit_depth: None,
            bitrate: Some(160),
            output_device: None,
        };
        let printed = serde_json::to_string(&audio).unwrap();
        assert_eq!(
            printed,
            r#"{"codec":"opus","sample_rate":48000,"bit_depth":null,"bitrate":160,"output_device":null}"#
        );
        let reply = Reply::Value(Value::Current(Some(playing(Some(audio)))));
        let mut line = Vec::new();
        send(&mut line, &reply).unwrap();
        let read: Reply = receive(&mut BufReader::new(line.as_slice())).unwrap();
        assert_eq!(read, reply);
    }

    #[test]
    fn a_track_no_player_is_up_for_prints_a_null_audio() {
        let printed = serde_json::to_string(&playing(None)).unwrap();
        assert!(printed.ends_with("\"audio\":null}"), "{printed}");
    }
}
