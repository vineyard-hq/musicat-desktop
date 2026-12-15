//! The messages traded with the listen together server (musicat-sessions), one JSON object per
//! WebSocket text frame. The server keeps the same types in its own repository, and both sides
//! test themselves against the shared examples in `contracts/listen-together.json`.

use std::sync::Arc;
use std::time::Duration;

use music::features::{listener_name, shared_picture};
use music::{Track, TrackId};
use serde::{Deserialize, Serialize};

/// The protocol this client speaks.
pub(crate) const VERSION: u32 = 2;
/// The longest song id passed on, in bytes.
const MAX_ID: usize = 128;
/// The longest title, credit or album name kept, in characters.
const MAX_TEXT: usize = 300;
/// How many songs one command may carry. More go out in several commands.
pub(crate) const MAX_TRACKS: usize = 24;
/// The longest a song may claim to be.
const MAX_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// What the client asks of the server.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Request {
    /// The first frame of every connection: the protocol and the ticket the Musicat API signed.
    Hello { version: u32, ticket: String },
    /// Opens a session on `provider` with this client as its host.
    Create {
        provider: String,
        features: Vec<String>,
    },
    /// Joins the session `code` names, as the listener decided to. A seat this account holds
    /// there from another device is taken over.
    Join {
        code: String,
        providers: Vec<String>,
        provider: Option<String>,
        features: Vec<String>,
    },
    /// Takes back the seat `member` after the connection dropped, proven with the token the
    /// seat's last `joined` carried. It never seats this app anew: a seat that is gone is
    /// refused as `gone`.
    Resume {
        code: String,
        member: String,
        token: Token,
        providers: Vec<String>,
        provider: Option<String>,
        features: Vec<String>,
    },
    /// One change to the room, answered by an `ack` or a `rejected` with the same `id`.
    Command { id: u64, op: Op },
    /// Asks for the whole room again, after a revision went missing.
    Resync,
    /// Leaves the session. A host leaving hands it to the next member.
    Leave,
    /// Ends the session for everyone. Only the host may.
    End,
    /// Removes a member from the session this client hosts.
    Kick { member: String },
    /// Asks for the server's clock. `t` is this client's own, in milliseconds.
    Ping { t: u64 },
}

/// One change to the room. A change to what plays names the entry it expects to be current in
/// `from`, so it is refused as stale when someone else moved the room on first.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Op {
    Start {
        track: WireTrack,
        context: Vec<WireTrack>,
        position: u64,
        playing: bool,
    },
    Advance {
        from: Option<String>,
        to: Option<String>,
        position: u64,
        playing: bool,
    },
    Set {
        from: String,
        playing: bool,
        position: u64,
    },
    /// Queues `tracks` right after the queued entry `after`, or with none named, at the end or
    /// with `next` at the front.
    Enqueue {
        tracks: Vec<WireTrack>,
        next: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    Remove {
        entries: Vec<String>,
    },
    Reorder {
        entries: Vec<String>,
    },
    /// Replaces the collection after the queue. `from` names the entry it was built for, so a
    /// refresh that raced another member's start is refused as stale rather than replacing the
    /// new song's collection.
    Context {
        tracks: Vec<WireTrack>,
        #[serde(skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
}

impl Op {
    /// Whether this change moves the room off the entry it plays, to another entry or a song
    /// started anew, rather than play, pause or seek it or edit what follows.
    pub fn moves(&self) -> bool {
        matches!(self, Self::Start { .. } | Self::Advance { .. })
    }
}

/// What the server tells the client.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Reply {
    /// The ticket verified and the server knows this connection as `account`.
    Welcome {
        #[allow(dead_code)]
        account: String,
    },
    /// This app holds the seat `you` now. `resume` is what a reconnect proves it with.
    Joined {
        code: String,
        provider: String,
        you: String,
        resume: Token,
        members: Vec<Member>,
        state: State,
    },
    Members {
        members: Vec<Member>,
    },
    /// The room after one command by member `by`.
    Update {
        by: String,
        state: State,
    },
    /// The whole room, as asked for after a gap.
    Snapshot {
        state: State,
    },
    Ack {
        id: u64,
        #[allow(dead_code)]
        revision: u64,
    },
    Rejected {
        id: u64,
        reason: Reason,
    },
    Pong {
        t: u64,
        now: u64,
    },
    /// The host ended the session.
    Ended,
    /// The host removed this client from the session.
    Kicked,
    /// This account took its seat over from another connection.
    Replaced,
    Error {
        reason: Reason,
        #[serde(default)]
        provider: Option<String>,
    },
}

/// Why the server turned a request down.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    Unauthorized,
    NotFound,
    Provider,
    Full,
    RateLimited,
    Busy,
    /// The account or address already started as many live sessions as one may.
    TooMany,
    Version,
    Unsupported,
    Forbidden,
    Stale,
    QueueFull,
    Invalid,
    /// The seat a resume asked for is not there any more: it was let go, removed by the host or
    /// taken over from another device.
    Gone,
    #[serde(other)]
    Unknown,
}

/// The secret a seat is taken back with after a dropped connection. The server makes a new one
/// each time the seat is taken, tells it to this app alone, and it is never written to a log.
#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(..)")
    }
}

/// A person in a session, as the server lists them. The name and picture come from the
/// Musicat account that person signed in with, and are checked again here as they are read.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(from = "WireMember")]
pub struct Member {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub image: Option<String>,
    pub host: bool,
    /// Whether their connection dropped and their seat waits for them to come back.
    #[serde(default)]
    pub away: bool,
}

/// A member as the server writes it, before its name and picture are checked.
#[derive(Deserialize)]
struct WireMember {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    image: Option<String>,
    host: bool,
    #[serde(default)]
    away: bool,
}

impl From<WireMember> for Member {
    fn from(member: WireMember) -> Self {
        Self {
            id: member.id,
            name: listener_name(&member.name).unwrap_or_default(),
            image: member.image.filter(|image| shared_picture(image)),
            host: member.host,
            away: member.away,
        }
    }
}

/// The room at one revision. In an update, `queue` and `context` are absent when unchanged and
/// `tracks` holds only new entries; in `joined` and `snapshot` both are always there, as
/// [`State::is_whole`] checks.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct State {
    pub revision: u64,
    pub current: Option<String>,
    pub playing: bool,
    pub position: u64,
    pub at: u64,
    #[serde(default)]
    pub queue: Option<Vec<String>>,
    #[serde(default)]
    pub context: Option<Vec<String>>,
    #[serde(default)]
    pub tracks: Vec<WireEntry>,
}

impl State {
    /// Whether this state lists the whole room, as `joined` and `snapshot` have to. One that
    /// leaves out the queue or the collection cannot stand for the room.
    pub fn is_whole(&self) -> bool {
        self.queue.is_some() && self.context.is_some()
    }
}

/// A place in the room: its stable id, who put it there, and the song.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireEntry {
    pub entry: String,
    #[serde(default)]
    pub by: Option<String>,
    pub track: WireTrack,
}

/// A song as the room shares it. `id` is the provider's own id, and `service` names the outside
/// catalogue it comes from when it is not the signed-in provider's.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct WireTrack {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artists: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,
    /// The length in milliseconds, or 0 when unknown.
    #[serde(default)]
    pub duration: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
}

impl WireTrack {
    /// What the room is told of `track`, or `None` when it means nothing to anyone else: a file
    /// on this disk or a radio address. The cover goes only when the provider's artwork is
    /// `public`, since a self-hosted server's carries the credentials that fetch it.
    pub fn of(track: &Track, public: bool) -> Option<Self> {
        let (id, service) = match track.id.as_ref()? {
            TrackId::Provider(id) => (id.clone(), None),
            TrackId::Outside(song) => (song.id.clone(), Some(song.service.clone())),
            TrackId::Local(_) | TrackId::Station(_) => return None,
        };
        if !valid_id(&id) {
            return None;
        }
        Some(Self {
            id,
            service,
            name: text(&track.name),
            artists: text(&track.artists),
            album: text(&track.album),
            duration: track.duration.min(MAX_DURATION).as_millis() as u64,
            isrc: track.meta.isrc.clone().filter(|isrc| valid_isrc(isrc)),
            cover: track
                .cover
                .as_deref()
                .filter(|cover| public && shared_picture(cover))
                .map(str::to_owned),
            explicit: track.explicit,
        })
    }

    /// The song as this app holds it, or `None` when another member sent something no provider
    /// here could play. Text is cut to size and a cover that is not a plain https address is
    /// dropped, whatever the server let through.
    pub fn track(&self) -> Option<Track> {
        if !valid_id(&self.id) {
            return None;
        }
        let id = match &self.service {
            Some(service) if valid_slug(service) => TrackId::outside(service, &self.id),
            Some(_) => return None,
            None => TrackId::Provider(self.id.clone()),
        };
        let mut track = Track {
            id: Some(id),
            name: text(&self.name),
            playable: true,
            artists: Arc::from(text(&self.artists)),
            album: Arc::from(text(&self.album)),
            cover: self
                .cover
                .as_deref()
                .filter(|cover| shared_picture(cover))
                .map(Arc::from),
            duration: Duration::from_millis(self.duration).min(MAX_DURATION),
            explicit: self.explicit,
            ..Track::default()
        };
        if let Some(isrc) = self.isrc.as_ref().filter(|isrc| valid_isrc(isrc)) {
            track.meta = music::TrackMeta {
                isrc: Some(isrc.clone()),
                ..music::TrackMeta::default()
            }
            .into();
        }
        Some(track)
    }
}

/// Whether `id` reads as a provider's own song id: short, with no spaces, slashes or anything a
/// path would hold.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 32
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_isrc(isrc: &str) -> bool {
    isrc.len() == 12 && isrc.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// `text` trimmed, without control characters and cut to `MAX_TEXT` characters.
fn text(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::Value;

    use music::features::SHARED_PICTURE;

    use super::*;

    fn contract() -> Value {
        serde_json::from_str(include_str!("../../../../contracts/listen-together.json")).unwrap()
    }

    /// Every reply the server writes reads here, so a change on either side that would break the
    /// other fails a test before it ships.
    #[test]
    fn every_server_reply_reads() {
        for reply in contract()["replies"].as_array().unwrap() {
            let read: Result<Reply, _> = serde_json::from_value(reply.clone());
            assert!(read.is_ok(), "{reply} does not read: {read:?}");
        }
    }

    /// The requests this app writes are the ones the server's copy of the contract reads.
    #[test]
    fn requests_are_written_as_the_server_reads_them() {
        let requests = contract()["requests"].clone();
        let find = |kind: &str, op: Option<&str>| {
            requests
                .as_array()
                .unwrap()
                .iter()
                .find(|request| {
                    request["type"] == kind && op.is_none_or(|op| request["op"]["op"] == op)
                })
                .cloned()
                .unwrap()
        };
        let written = |request: &Request| serde_json::to_value(request).unwrap();
        assert_eq!(
            written(&Request::Join {
                code: "123456".into(),
                providers: vec!["youtube".into()],
                provider: Some("youtube".into()),
                features: vec![],
            }),
            find("join", None)
        );
        let resume = find("resume", None);
        assert_eq!(
            written(&Request::Resume {
                code: "123456".into(),
                member: "m2".into(),
                token: Token(resume["token"].as_str().unwrap().into()),
                providers: vec!["youtube".into()],
                provider: Some("youtube".into()),
                features: vec![],
            }),
            resume
        );
        assert_eq!(
            written(&Request::Command {
                id: 3,
                op: Op::Set {
                    from: "e3".into(),
                    playing: false,
                    position: 42_000,
                },
            }),
            find("command", Some("set"))
        );
        assert_eq!(
            written(&Request::Command {
                id: 2,
                op: Op::Advance {
                    from: Some("e1".into()),
                    to: None,
                    position: 0,
                    playing: true,
                },
            }),
            find("command", Some("advance"))
        );
        assert_eq!(
            written(&Request::Command {
                id: 4,
                op: Op::Enqueue {
                    tracks: vec![WireTrack {
                        id: "zzzzzzzzzzz".into(),
                        service: Some("soundcloud".into()),
                        name: "Outside".into(),
                        ..WireTrack::default()
                    }],
                    next: true,
                    after: None,
                },
            }),
            find("command", Some("enqueue"))
        );
        let after = requests
            .as_array()
            .unwrap()
            .iter()
            .find(|request| request["op"]["after"].is_string())
            .cloned()
            .unwrap();
        assert_eq!(
            written(&Request::Command {
                id: 8,
                op: Op::Enqueue {
                    tracks: vec![WireTrack {
                        id: "abcdefghijk".into(),
                        name: "Between".into(),
                        duration: 1000,
                        ..WireTrack::default()
                    }],
                    next: false,
                    after: Some("e3".into()),
                },
            }),
            after
        );
        assert_eq!(
            written(&Request::Command {
                id: 7,
                op: Op::Context {
                    tracks: vec![],
                    from: None,
                },
            }),
            find("command", Some("context"))
        );
        for kind in ["resync", "leave", "end"] {
            let request = match kind {
                "resync" => Request::Resync,
                "leave" => Request::Leave,
                _ => Request::End,
            };
            assert_eq!(written(&request), find(kind, None));
        }
    }

    fn limit(name: &str) -> usize {
        contract()["limits"][name].as_u64().unwrap() as usize
    }

    /// The largest command this app writes, of the longest songs it shares, fits in the frame
    /// the server reads, and the limits it builds on are the ones the server holds.
    #[test]
    fn the_largest_command_fits_what_the_server_reads() {
        assert_eq!(MAX_TRACKS, limit("tracks_per_command"));
        assert_eq!(super::super::link::MAX_FRAME, limit("reply"));
        assert_eq!(super::super::UPCOMING, limit("queue"));
        assert!(super::super::WINDOW <= limit("context"));
        let long = "\u{1d11e}".repeat(5_000);
        let track = Track {
            id: Some(TrackId::outside("s".repeat(32), "i".repeat(MAX_ID))),
            name: long.clone(),
            artists: Arc::from(long.as_str()),
            album: Arc::from(long.as_str()),
            cover: Some(Arc::from(format!(
                "https://{}",
                "c".repeat(SHARED_PICTURE - 8)
            ))),
            duration: Duration::MAX,
            explicit: true,
            meta: music::TrackMeta {
                isrc: Some("GBARL9300135".into()),
                ..music::TrackMeta::default()
            }
            .into(),
            ..Track::default()
        };
        let longest = WireTrack::of(&track, true).unwrap();
        assert!(longest.cover.is_some() && longest.isrc.is_some());
        let command = Request::Command {
            id: u64::MAX,
            op: Op::Enqueue {
                tracks: vec![longest.clone(); MAX_TRACKS],
                next: true,
                after: Some(format!("e{}", u64::MAX)),
            },
        };
        let start = Request::Command {
            id: u64::MAX,
            op: Op::Start {
                track: longest.clone(),
                context: vec![longest; super::super::WINDOW],
                position: u64::MAX,
                playing: true,
            },
        };
        for request in [command, start] {
            let text = serde_json::to_string(&request).unwrap();
            assert!(text.len() <= limit("request"), "{} bytes", text.len());
        }
    }

    /// The room a server sends whole lists its queue and collection, even when empty, and one
    /// that leaves either out cannot stand for the room.
    #[test]
    fn a_whole_room_lists_every_list() {
        for reply in contract()["replies"].as_array().unwrap() {
            if let Ok(Reply::Joined { state, .. } | Reply::Snapshot { state }) =
                serde_json::from_value::<Reply>(reply.clone())
            {
                assert!(state.is_whole(), "{reply}");
            }
        }
        let partial: State = serde_json::from_value(serde_json::json!({
            "revision": 1, "current": null, "playing": false, "position": 0, "at": 0,
            "queue": [],
        }))
        .unwrap();
        assert!(!partial.is_whole());
    }

    /// A member's name and picture are checked as they are read, whatever the server sent.
    #[test]
    fn members_are_checked_as_they_are_read() {
        let member: Member = serde_json::from_value(serde_json::json!({
            "id": "m1",
            "name": "\u{2003}Al\u{7}ice\u{85}\n",
            "image": "https://example.com/a\u{a0}b.png",
            "host": true,
        }))
        .unwrap();
        assert_eq!(member.name, "Alice");
        assert_eq!(member.image, None);
    }

    /// A local file and a radio address never leave this app, and a private cover stays home.
    #[test]
    fn local_files_and_private_covers_are_not_shared() {
        let local = Track {
            id: Some(TrackId::Local(PathBuf::from("C:/Music/a.flac"))),
            ..Track::default()
        };
        assert!(WireTrack::of(&local, true).is_none());
        let station = Track {
            id: Some(TrackId::Station("http://radio.example".into())),
            ..Track::default()
        };
        assert!(WireTrack::of(&station, true).is_none());
        let song = Track {
            id: Some(TrackId::Provider("dQw4w9WgXcQ".into())),
            cover: Some(Arc::from("https://music.example/cover?token=secret")),
            ..Track::default()
        };
        assert_eq!(WireTrack::of(&song, false).unwrap().cover, None);
        assert!(WireTrack::of(&song, true).unwrap().cover.is_some());
    }

    /// What another member sends is checked again here: a path, an unsafe cover or oversized
    /// text never reaches the queue as sent.
    #[test]
    fn incoming_songs_are_checked_here_too() {
        let path = WireTrack {
            id: "C:\\Music\\a.flac".into(),
            ..WireTrack::default()
        };
        assert!(path.track().is_none());
        let song = WireTrack {
            id: "dQw4w9WgXcQ".into(),
            name: "x".repeat(5_000),
            cover: Some("https://user:pass@example.com/a.jpg".into()),
            duration: u64::MAX,
            ..WireTrack::default()
        };
        let track = song.track().unwrap();
        assert_eq!(track.name.chars().count(), MAX_TEXT);
        assert_eq!(track.cover, None);
        assert_eq!(track.duration, MAX_DURATION);
        let outside = WireTrack {
            id: "123".into(),
            service: Some("soundcloud".into()),
            ..WireTrack::default()
        };
        assert_eq!(
            outside.track().unwrap().id,
            Some(TrackId::outside("soundcloud", "123"))
        );
    }
}
