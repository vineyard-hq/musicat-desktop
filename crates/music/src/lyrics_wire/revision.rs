//! One complete lookup as a reusable representation: the canonical NDJSON body a worker serves
//! for a conditional GET, the opaque handle that selects it and the strong ETag that names it.

use std::fmt;
use std::sync::Arc;

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use super::{Event, OPTIONAL_SOURCES, RESPONSE_LIMIT, Request, SOURCES};
use crate::LyricsHit;

/// The request and response header that carries an opaque lyrics handle.
pub const HANDLE: &str = "lyrics-handle";

/// The fresh closing line every canonical body ends with, exactly as the worker writes it.
const DONE_LINE: &str = "{\"type\":\"done\"}\n";
/// Separates the tag of this representation version from any other use of SHA-256.
const TAG_DOMAIN: &[u8] = b"musicat-lyrics-etag-v1\0";
/// Lowercase hex digits in a handle.
const HANDLE_LEN: usize = 32;
/// A complete, fresh online lookup for one recording: every core reply and any optional ones,
/// each the exact line the worker sent, in fixed source order and closed by the fresh `Done`.
/// Clones share the body. Its `Debug` never shows the body, handle, tag or recording, and a
/// copy read back from disk is only trusted after [`Revision::valid`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision(Arc<Inner>);

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inner {
    recording: [u8; 32],
    handle: String,
    etag: String,
    body: Box<str>,
}

impl Revision {
    /// The revision of `raw`, a whole fresh lookup for the recording whose
    /// [`Request::fingerprint`] is `recording`, served under `handle`. The replies may come in
    /// any source order and are put in canonical order without being decoded and written again.
    /// `None` unless the handle is well formed, the body fits the relay limit, every line is a
    /// well-formed reply from a known source, every core source replied exactly once and the
    /// body ends with the fresh closing line and nothing after it.
    pub fn new(recording: [u8; 32], handle: &str, raw: &[u8]) -> Option<Self> {
        if !valid_handle(handle) || raw.len() > RESPONSE_LIMIT {
            return None;
        }
        let text = std::str::from_utf8(raw).ok()?;
        let mut lines = replies(text)?;
        lines.sort_unstable_by_key(|(rank, _)| *rank);
        if !complete(&lines) {
            return None;
        }
        let mut body = String::with_capacity(text.len());
        for (_, line) in &lines {
            body.push_str(line);
        }
        body.push_str(DONE_LINE);
        let etag = tag(&recording, &body);
        Some(Self(Arc::new(Inner {
            recording,
            handle: handle.to_owned(),
            etag,
            body: body.into_boxed_str(),
        })))
    }

    /// The opaque handle the worker issued for this body: 32 lowercase hex digits.
    pub fn handle(&self) -> &str {
        &self.0.handle
    }

    /// The strong ETag of this body for this recording, quoted, with 64 lowercase hex digits
    /// inside. It does not depend on the handle.
    pub fn etag(&self) -> &str {
        &self.0.etag
    }

    /// The canonical NDJSON body, ending with the fresh closing line.
    pub fn body(&self) -> &str {
        &self.0.body
    }

    /// Whether this revision was made for the recording `request` asks about. Cheap: it hashes
    /// only the request.
    pub fn matches(&self, request: &Request) -> bool {
        self.0.recording == request.fingerprint()
    }

    /// Whether every part still holds: the handle's syntax, a canonical complete body within the
    /// limit and the tag computed from the recording and that body. It reads every sheet, so
    /// call it off the UI thread, once for a copy read back from disk.
    pub fn valid(&self) -> bool {
        let inner = &*self.0;
        valid_handle(&inner.handle)
            && inner.body.len() <= RESPONSE_LIMIT
            && inner.etag == tag(&inner.recording, &inner.body)
            && replies(&inner.body).is_some_and(|lines| {
                lines.windows(2).all(|pair| pair[0].0 < pair[1].0) && complete(&lines)
            })
    }

    /// Whether `other` holds the same body for the same recording, whatever its handle.
    pub fn same_content(&self, other: &Self) -> bool {
        self.0.recording == other.0.recording && self.0.etag == other.0.etag
    }

    /// Every sheet in the body, unranked and unmatched, in canonical source order, or `None` if
    /// a line no longer reads. Callers keep only the hits that match their query. It decodes
    /// every sheet, so call it off the UI thread.
    pub fn hits(&self) -> Option<Vec<LyricsHit>> {
        let replies = self.0.body.strip_suffix(DONE_LINE)?;
        let mut hits = Vec::new();
        for line in replies.split_terminator('\n') {
            let event: Event = serde_json::from_str(line).ok()?;
            hits.extend(event.into_reply().ok()??.1);
        }
        Some(hits)
    }
}

impl fmt::Debug for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Revision")
            .field("bytes", &self.0.body.len())
            .finish_non_exhaustive()
    }
}

/// Whether `handle` is an opaque lyrics handle: exactly 32 lowercase hex digits.
pub fn valid_handle(handle: &str) -> bool {
    handle.len() == HANDLE_LEN && lower_hex(handle)
}

fn lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The reply lines of `text`, each with its newline and its source's place in the fixed
/// order, in the order given, or `None` unless `text` is reply lines from known sources closed
/// by exactly one fresh closing line.
fn replies(text: &str) -> Option<Vec<(usize, &str)>> {
    let replies = text.strip_suffix(DONE_LINE)?;
    let mut lines = Vec::new();
    for line in replies.split_inclusive('\n') {
        if lines.len() >= SOURCES.len() + OPTIONAL_SOURCES.len() {
            return None;
        }
        let json = line.strip_suffix('\n')?;
        if !(json.starts_with('{') && json.ends_with('}')) {
            return None;
        }
        let Event::Reply { source, .. } = serde_json::from_str(json).ok()? else {
            return None;
        };
        lines.push((order(&source)?, line));
    }
    Some(lines)
}

/// Whether `lines`, sorted by source, hold each source at most once and every core source.
fn complete(lines: &[(usize, &str)]) -> bool {
    lines.windows(2).all(|pair| pair[0].0 != pair[1].0)
        && (0..SOURCES.len()).all(|rank| lines.iter().any(|(at, _)| *at == rank))
}

/// The place of `source` in the fixed canonical order: core sources, then optional ones.
fn order(source: &str) -> Option<usize> {
    SOURCES
        .iter()
        .chain(OPTIONAL_SOURCES)
        .position(|known| *known == source)
}

/// The quoted strong tag of `body` for `recording`.
fn tag(recording: &[u8; 32], body: &str) -> String {
    let mut input = Context::new(&SHA256);
    input.update(TAG_DOMAIN);
    input.update(recording);
    input.update(body.as_bytes());
    format!("\"{}\"", hex(input.finish().as_ref()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 0xf)] as char);
    }
    text
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{Lyrics, LyricsLine, LyricsQuery};

    const HANDLE_A: &str = "0123456789abcdef0123456789abcdef";
    const HANDLE_B: &str = "fedcba9876543210fedcba9876543210";

    fn request(title: &str) -> Request {
        Request::from(&LyricsQuery {
            title: title.to_owned(),
            artist: "Synthetic".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        })
    }

    fn line(event: &Event) -> String {
        serde_json::to_string(event).unwrap() + "\n"
    }

    fn sheet(source: &'static str, words: &str, start_ms: u64) -> LyricsHit {
        LyricsHit {
            source,
            trust: 2,
            lyrics: Lyrics::Synced {
                lines: vec![LyricsLine {
                    start: Duration::from_millis(start_ms),
                    text: words.to_owned(),
                    ..LyricsLine::default()
                }]
                .into(),
            },
            title: "Song".to_owned(),
            artist: "Synthetic".to_owned(),
            writers: vec!["Writer".to_owned()],
            ..LyricsHit::default()
        }
    }

    /// Every core reply, in fixed order, Kugou with one timed sheet.
    fn cores(start_ms: u64) -> Vec<String> {
        SOURCES
            .iter()
            .map(|&source| match source {
                "Kugou" => line(&Event::reply(source, vec![sheet(source, "la", start_ms)])),
                _ => line(&Event::reply(source, Vec::new())),
            })
            .collect()
    }

    fn body(lines: &[String]) -> Vec<u8> {
        (lines.concat() + DONE_LINE).into_bytes()
    }

    fn fingerprint() -> [u8; 32] {
        request("Song").fingerprint()
    }

    fn made(lines: &[String]) -> Revision {
        Revision::new(fingerprint(), HANDLE_A, &body(lines)).unwrap()
    }

    #[test]
    fn any_source_order_gives_the_same_canonical_body_and_tag() {
        let mut lines = cores(1_000);
        lines.push(line(&Event::reply("Kuwo", Vec::new())));
        let canonical = made(&lines);
        assert_eq!(canonical.body().as_bytes(), body(&lines));
        lines.reverse();
        let shuffled = made(&lines);
        assert_eq!(shuffled, canonical);
        assert!(shuffled.valid());
        assert!(shuffled.etag().starts_with('"') && shuffled.etag().len() == 66);
    }

    #[test]
    fn the_tag_follows_the_recording_and_content_but_not_the_handle() {
        let one = made(&cores(1_000));
        let other_handle = Revision::new(fingerprint(), HANDLE_B, &body(&cores(1_000))).unwrap();
        assert_eq!(one.etag(), other_handle.etag());
        assert!(one.same_content(&other_handle));
        assert_ne!(one, other_handle);

        let retimed = made(&cores(1_010));
        assert_ne!(one.etag(), retimed.etag());
        assert!(!one.same_content(&retimed));

        let other_recording = Revision::new(
            request("Other").fingerprint(),
            HANDLE_A,
            &body(&cores(1_000)),
        )
        .unwrap();
        assert_ne!(one.etag(), other_recording.etag());
        assert!(!one.same_content(&other_recording));
    }

    #[test]
    fn credits_and_trials_change_the_tag() {
        let base = made(&cores(1_000));
        let mut credited = cores(1_000);
        let mut hit = sheet("Kugou", "la", 1_000);
        hit.writers.push("Second writer".to_owned());
        credited[1] = line(&Event::reply("Kugou", vec![hit]));
        assert_ne!(base.etag(), made(&credited).etag());
        let mut trial = cores(1_000);
        trial.push(line(&Event::reply("QQ Music", Vec::new())));
        assert_ne!(base.etag(), made(&trial).etag());
    }

    #[test]
    fn a_revision_matches_only_its_recording() {
        let revision = made(&cores(1_000));
        assert!(revision.matches(&request("Song")));
        assert!(!revision.matches(&request("Other")));
        assert_ne!(
            request("Song").fingerprint(),
            request("Song ").fingerprint()
        );
    }

    #[test]
    fn partial_stale_malformed_or_trailing_bodies_are_refused() {
        let good = cores(1_000);
        let refused = |raw: Vec<u8>| Revision::new(fingerprint(), HANDLE_A, &raw).is_none();
        // a missing core source
        assert!(refused(body(&good[1..])));
        // a duplicate source
        assert!(refused(body(
            &[good.clone(), vec![good[0].clone()]].concat()
        )));
        // an unknown or local source
        let mut unknown = good.clone();
        unknown.push(line(&Event::reply("Local", Vec::new())));
        assert!(refused(body(&unknown)));
        // no closing line, a stale one, or one written differently
        assert!(refused(good.concat().into_bytes()));
        assert!(refused(
            (good.concat() + &line(&Event::Done { stale: true })).into_bytes()
        ));
        assert!(refused(
            (good.concat() + "{\"type\":\"done\",\"stale\":false}\n").into_bytes()
        ));
        assert!(refused(
            (good.concat() + "{\"type\":\"done\"}").into_bytes()
        ));
        // anything after the end, or a second end inside
        let mut trailing = body(&good);
        trailing.extend_from_slice(b"\n");
        assert!(refused(trailing));
        assert!(refused(body(
            &[good.clone(), vec![DONE_LINE.to_owned()]].concat()
        )));
        // blank, padded, cut or broken lines
        assert!(refused(body(
            &[good.clone(), vec!["\n".to_owned()]].concat()
        )));
        let mut padded = good.clone();
        padded[0] = format!(" {}", padded[0]);
        assert!(refused(body(&padded)));
        let mut crlf = good.clone();
        crlf[0] = crlf[0].replace('\n', "\r\n");
        assert!(refused(body(&crlf)));
        let mut cut = good.clone();
        let half = cut[1].len() / 2;
        cut[1].truncate(half);
        cut[1].push('\n');
        assert!(refused(body(&cut)));
        // not UTF-8, a bad handle
        let mut binary = body(&good);
        binary.insert(0, 0xff);
        assert!(refused(binary));
        for handle in ["", "0123456789ABCDEF0123456789ABCDEF", &HANDLE_A[1..], "x"] {
            assert!(Revision::new(fingerprint(), handle, &body(&good)).is_none());
        }
        assert!(Revision::new(fingerprint(), HANDLE_A, &body(&good)).is_some());
    }

    #[test]
    fn a_body_past_the_relay_limit_is_refused() {
        let mut lines = cores(1_000);
        let room = RESPONSE_LIMIT - body(&lines).len();
        let filler = |size| {
            let mut hit = sheet("Kuwo", "", 0);
            hit.lyrics = Lyrics::Plain {
                text: String::new(),
                romanized: None,
            };
            let empty = line(&Event::reply("Kuwo", vec![hit.clone()])).len();
            hit.lyrics = Lyrics::Plain {
                text: "a".repeat(size - empty),
                romanized: None,
            };
            line(&Event::reply("Kuwo", vec![hit]))
        };
        lines.push(filler(room));
        assert_eq!(body(&lines).len(), RESPONSE_LIMIT);
        assert!(made(&lines).valid());
        *lines.last_mut().unwrap() = filler(room + 1);
        assert!(Revision::new(fingerprint(), HANDLE_A, &body(&lines)).is_none());
    }

    #[test]
    fn hits_hold_every_sheet_with_timing_and_credits() {
        let mut lines = cores(1_234);
        lines.push(line(&Event::reply(
            "QQ Music",
            vec![sheet("QQ Music", "qq", 5)],
        )));
        let hits = made(&lines).hits().unwrap();
        assert_eq!(
            hits,
            [sheet("Kugou", "la", 1_234), sheet("QQ Music", "qq", 5)]
        );
    }

    #[test]
    fn a_stored_revision_round_trips_and_tampering_is_caught() {
        let revision = made(&cores(1_000));
        let json = serde_json::to_string(&revision).unwrap();
        let read: Revision = serde_json::from_str(&json).unwrap();
        assert_eq!(read, revision);
        assert!(read.valid());

        let stored: serde_json::Value = serde_json::from_str(&json).unwrap();
        let invalid = |field: &str, value: serde_json::Value| {
            let mut row = stored.clone();
            row[field] = value;
            assert!(!serde_json::from_value::<Revision>(row).unwrap().valid());
        };
        invalid("body", made(&cores(1_001)).body().into());
        invalid(
            "recording",
            serde_json::json!(request("Other").fingerprint()),
        );
        invalid("etag", "bad".into());
        invalid("handle", "ABC".into());

        let mut reversed = cores(1_000);
        reversed.reverse();
        let reordered = String::from_utf8(body(&reversed)).unwrap();
        let forged = Revision(Arc::new(Inner {
            recording: fingerprint(),
            handle: HANDLE_A.to_owned(),
            etag: tag(&fingerprint(), &reordered),
            body: reordered.into_boxed_str(),
        }));
        assert!(!forged.valid());
    }

    #[test]
    fn debug_shows_no_body_handle_tag_or_recording() {
        let revision = made(&cores(1_000));
        let shown = format!("{revision:?}");
        assert!(!shown.contains(HANDLE_A));
        assert!(!shown.contains(&revision.etag()[1..10]));
        assert!(!shown.contains("Synthetic") && !shown.contains("la"));
        assert!(!shown.contains(&hex(&fingerprint())[..10]));
    }
}
