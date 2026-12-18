//! Shared wire format between the player and the private lyrics worker.
//! The public Musicat API forwards one JSON object per line, ending with Done.

use std::time::Duration;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{Lyrics, LyricsHit, LyricsQuery, TrackKey};

mod approval;
mod report;
mod revision;

pub use approval::{Approval, ApprovalRequest};
pub use report::{Candidate, Issue, Report, ShownTiming};
pub use revision::{HANDLE, Revision, valid_handle};

/// Cache identity of the lookup itself. Each sheet keeps its original source for credits.
pub const ONLINE: &str = "Musicat Online";
/// Extra time for a conditional GET before the ordinary lookup's full budget.
pub const CHECK_TIME: Duration = Duration::from_secs(3);
/// The public relay caps the entire response, including newlines and the closing event.
pub const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
/// The request header, sent with the value `1`, that marks a lookup as background maintenance
/// a server may turn away in favour of foreground playback. Older servers ignore it.
pub const BACKGROUND_HEADER: &str = "lyrics-background";
/// Core replies required to count a streamed lookup as complete.
pub const SOURCES: &[&str] = &["Apple Music", "Kugou", "NetEase", "LrcLib", "YouTube Music"];

/// Names the client can display and cache even when the server runs an optional trial.
/// A worker without these catalogues can still complete every lookup.
pub const OPTIONAL_SOURCES: &[&str] = &["QQ Music", "Kuwo"];

/// The online source called `name`, core or optional, or `None` for one this build cannot credit.
pub fn source(name: &str) -> Option<&'static str> {
    SOURCES
        .iter()
        .chain(OPTIONAL_SOURCES)
        .copied()
        .find(|known| *known == name)
}

/// Whether a reply from `source` answers the lookup. A core source answers even with no sheets,
/// an optional one only with sheets, so a lookup in which every core source failed is a failure
/// rather than a track with no lyrics.
pub fn answers(source: &str, found: bool) -> bool {
    found || SOURCES.contains(&source)
}

/// The lookup body contains recording metadata only. The Musicat client handles
/// optional account authorization separately in the request headers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    title: String,
    artist: String,
    album: Option<String>,
    duration_ms: u64,
    youtube_id: Option<String>,
}

impl From<&LyricsQuery> for Request {
    fn from(query: &LyricsQuery) -> Self {
        Self {
            title: query.title.chars().take(512).collect(),
            artist: query.artist.chars().take(512).collect(),
            album: query
                .album
                .as_ref()
                .map(|album| album.chars().take(512).collect()),
            duration_ms: u64::try_from(query.duration.as_millis())
                .ok()
                .filter(|ms| *ms <= 86_400_000)
                .unwrap_or_default(),
            youtube_id: query
                .id_for("youtube")
                .filter(|id| valid_id(id))
                .map(str::to_owned),
        }
    }
}

impl Request {
    /// The SHA-256 digest that binds a revision to this exact bounded recording request. It is
    /// opaque: no field can be read back from it.
    pub fn fingerprint(&self) -> [u8; 32] {
        let bytes = serde_json::to_vec(&("lyrics-request-v1", self))
            .expect("lyrics requests contain only JSON metadata");
        ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .try_into()
            .expect("SHA-256 digests are 32 bytes")
    }

    /// Validate again inside the worker, even when called without the public API.
    pub fn into_query(self) -> Result<LyricsQuery> {
        ensure!(
            !self.title.trim().is_empty() && self.duration_ms <= 86_400_000,
            "invalid recording"
        );
        for text in [Some(&self.title), Some(&self.artist), self.album.as_ref()]
            .into_iter()
            .flatten()
        {
            ensure!(
                text.chars().count() <= 512 && !text.contains('\0'),
                "invalid metadata"
            );
        }
        if let Some(id) = &self.youtube_id {
            ensure!(valid_id(id), "invalid youtube id");
        }
        Ok(LyricsQuery {
            title: self.title,
            artist: self.artist,
            album: self.album,
            duration: Duration::from_millis(self.duration_ms),
            track: self.youtube_id.map(|id| TrackKey {
                provider: "youtube",
                kind: "youtube",
                id,
            }),
        })
    }
}

/// A conditional check cannot send recording metadata, even if the kept revision is damaged.
/// Only an explicit backfill of a completed download starts a discovery lookup.
pub enum BackgroundRequest {
    Check(Revision),
    Backfill,
}

/// What one background request established about a recording. The caller decides what to keep
/// and when the next play may use it.
pub enum Background {
    /// The held revision is still current after a matching 304, or this whole validated
    /// revision replaced it after a 200.
    Fresh(Revision),
    /// The server returned 404. The handle cannot validate a fresh row.
    Gone,
    /// One complete discovery lookup. `stale` says the server answered from a saved lookup that
    /// is due to be asked again, `revision` is the checkable revision of a fresh answer with a
    /// handle, and `replies` are the answering sources' unmatched sheets, which the caller
    /// still checks for coverage and filters for this recording.
    Discovery {
        stale: bool,
        revision: Option<Revision>,
        replies: Vec<(&'static str, Vec<LyricsHit>)>,
    },
}

impl std::fmt::Debug for Background {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Fresh(_) => "Fresh",
            Self::Gone => "Gone",
            Self::Discovery { .. } => "Discovery",
        })
    }
}

/// One completed source, possibly with no matches, or the end of a lookup.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Reply {
        source: String,
        hits: Vec<Sheet>,
    },
    /// The end of a lookup. `stale` says the answer came from a saved lookup that is due to be
    /// asked again. It is left out of the JSON when false, so a fresh end reads exactly as the
    /// old unit `{"type":"done"}` did, and an older client ignores it either way.
    Done {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stale: bool,
    },
}

/// The response groups sheets by source, so individual sheets cannot override attribution.
#[derive(Serialize, Deserialize)]
pub struct Sheet {
    trust: u32,
    lyrics: Lyrics,
    instrumental: bool,
    title: String,
    artist: String,
    album: Option<String>,
    duration: Option<Duration>,
    writers: Vec<String>,
}

impl Event {
    /// The end of a lookup answered just now.
    pub const DONE: Self = Self::Done { stale: false };

    pub fn reply(source: &'static str, hits: Vec<LyricsHit>) -> Self {
        Self::Reply {
            source: source.to_owned(),
            hits: hits
                .into_iter()
                .map(|hit| Sheet {
                    trust: hit.trust,
                    lyrics: hit.lyrics,
                    instrumental: hit.instrumental,
                    title: hit.title,
                    artist: hit.artist,
                    album: hit.album,
                    duration: hit.duration,
                    writers: hit.writers,
                })
                .collect(),
        }
    }

    /// Resolve names against the finite set of online sources, never a local or exclusive source.
    pub fn into_reply(self) -> Result<Option<(&'static str, Vec<LyricsHit>)>> {
        let Self::Reply { source, hits } = self else {
            return Ok(None);
        };
        let source =
            self::source(&source).ok_or_else(|| anyhow::anyhow!("unknown online lyrics source"))?;
        Ok(Some((
            source,
            hits.into_iter()
                .map(|hit| LyricsHit {
                    source,
                    trust: hit.trust,
                    lyrics: hit.lyrics,
                    instrumental: hit.instrumental,
                    title: hit.title,
                    artist: hit.artist,
                    album: hit.album,
                    duration: hit.duration,
                    writers: hit.writers,
                    candidate: None,
                })
                .collect(),
        )))
    }

    /// [`Event::into_reply`] for an event read from `line`, the exact reply line the server
    /// sent without its closing line feed, with each hit bound to its [`Candidate`] in the
    /// order the line lists them. Call it on receipt, before anything ranks or reshapes them.
    pub fn into_received(self, line: &[u8]) -> Result<Option<(&'static str, Vec<LyricsHit>)>> {
        let Some((source, mut hits)) = self.into_reply()? else {
            return Ok(None);
        };
        Candidate::bind(line, &mut hits);
        Ok(Some((source, hits)))
    }
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_replies_are_known_but_never_required() {
        for &source in OPTIONAL_SOURCES {
            assert!(!SOURCES.contains(&source));
            let reply = Event::reply(source, Vec::new())
                .into_reply()
                .unwrap()
                .unwrap();
            assert_eq!(reply.0, source);
        }
    }

    #[test]
    fn only_a_core_reply_or_an_optional_sheet_answers_a_lookup() {
        assert!(answers("Kugou", false));
        assert!(answers("QQ Music", true));
        assert!(!answers("QQ Music", false));
        assert!(!answers("Kuwo", false));
        assert_eq!(source("Kuwo"), Some("Kuwo"));
        assert_eq!(source("Local"), None);
    }

    #[test]
    fn file_ids_and_account_names_stay_on_device() {
        let query = LyricsQuery {
            title: "Synthetic".to_string(),
            track: Some(TrackKey {
                provider: "private-account",
                kind: "local",
                id: "file-path".to_string(),
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&Request::from(&query)).unwrap();
        assert!(!json.contains("private-account"));
        assert!(!json.contains("file-path"));
        assert!(
            serde_json::from_str::<Request>(&json)
                .unwrap()
                .into_query()
                .unwrap()
                .track
                .is_none()
        );
    }

    /// The event as the client before `stale` read it.
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Old {
        Done,
    }

    #[test]
    fn a_fresh_end_is_the_old_end_byte_for_byte() {
        assert_eq!(
            serde_json::to_string(&Event::DONE).unwrap(),
            r#"{"type":"done"}"#
        );
        assert!(matches!(
            serde_json::from_str(r#"{"type":"done"}"#).unwrap(),
            Event::Done { stale: false }
        ));
    }

    #[test]
    fn a_stale_end_is_read_by_new_clients_and_ignored_by_old_ones() {
        let json = serde_json::to_string(&Event::Done { stale: true }).unwrap();
        assert_eq!(json, r#"{"type":"done","stale":true}"#);
        assert!(matches!(
            serde_json::from_str(&json).unwrap(),
            Event::Done { stale: true }
        ));
        assert!(matches!(
            serde_json::from_str::<Old>(&json).unwrap(),
            Old::Done
        ));
        assert!(serde_json::from_str::<Event>(r#"{"type":"done","stale":"yes"}"#).is_err());
        assert!(Event::Done { stale: true }.into_reply().unwrap().is_none());
    }

    #[test]
    fn a_fingerprint_covers_every_bounded_field() {
        let base = LyricsQuery {
            title: "Synthetic".to_owned(),
            artist: "Singer".to_owned(),
            duration: Duration::from_secs(180),
            ..LyricsQuery::default()
        };
        let print = |query: &LyricsQuery| Request::from(query).fingerprint();
        let id = |id: &str| {
            Some(TrackKey {
                provider: "youtube",
                kind: "youtube",
                id: id.to_owned(),
            })
        };
        let variants = [
            LyricsQuery {
                artist: "Other".to_owned(),
                ..base.clone()
            },
            LyricsQuery {
                album: Some(String::new()),
                ..base.clone()
            },
            LyricsQuery {
                duration: Duration::from_millis(180_001),
                ..base.clone()
            },
            LyricsQuery {
                track: id("abc"),
                ..base.clone()
            },
        ];
        for variant in &variants {
            assert_ne!(print(variant), print(&base));
        }
        // a local file id never reaches the request, so it cannot change the digest
        let local = LyricsQuery {
            track: Some(TrackKey {
                provider: "local",
                kind: "local",
                id: "file-path".to_owned(),
            }),
            ..base.clone()
        };
        assert_eq!(print(&local), print(&base));
        let long = |extra: &str| LyricsQuery {
            title: "a".repeat(512) + extra,
            ..base.clone()
        };
        assert_eq!(print(&long("b")), print(&long("c")));
    }

    #[test]
    fn network_cannot_claim_local_attribution() {
        assert!(Event::reply("Local", vec![]).into_reply().is_err());
    }
}
