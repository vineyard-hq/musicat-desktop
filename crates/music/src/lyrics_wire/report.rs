//! The evidence a lyrics report carries: which exact server sheet was shown, from which exact
//! source reply line, against which audio. Nothing here reads lyrics, metadata or identities.

use std::fmt;
use std::time::Duration;

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize, Serializer};

/// Separates the digest of one served reply line from any other use of SHA-256.
const LINE_DOMAIN: &[u8] = b"musicat-lyrics-line-v1\0";
/// The longest playback position a report may name, a day in milliseconds.
const POSITION_LIMIT_MS: u64 = 86_400_000;
/// The furthest a personal timing offset may move lyrics, either way, in milliseconds.
const OFFSET_LIMIT_MS: i32 = 10_000;
/// The only report format this build sends.
const REPORT_VERSION: u8 = 1;

/// One server sheet exactly as it arrived: the digest of the source reply line that carried it
/// and its zero-based place among that line's hits. It is bound at receipt, before any ranking,
/// reshaping or romanisation, and never changes after. `Debug` shows neither part.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Stored", into = "Stored")]
pub struct Candidate {
    revision: [u8; 32],
    index: u16,
}

/// What a user found wrong with the lyrics shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    WrongSong,
    WrongWords,
    WrongTiming,
}

/// The timing available to the listener after ranking and local display preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShownTiming {
    Plain,
    Lines,
    Words,
}

/// One voluntary lyrics report, exactly the JSON object `POST /lyrics/reports` accepts. Only
/// [`Report::new`] makes one, so every field is in range. `Debug` shows only the issue.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    v: u8,
    #[serde(serialize_with = "hex_digest")]
    revision: [u8; 32],
    index: u16,
    #[serde(serialize_with = "hex_digest")]
    asset: [u8; 32],
    #[serde(serialize_with = "hex_digest")]
    audio: [u8; 32],
    #[serde(serialize_with = "issue_name")]
    issue: Issue,
    timing: ShownTiming,
    position_ms: u64,
    offset_ms: i32,
}

/// How a candidate is kept on disk: lowercase hex and the index, nothing else.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    revision: String,
    index: u16,
}

impl Candidate {
    /// The candidate at `index` among the hits of the reply line `line`, the exact bytes the
    /// server sent without the closing line feed. A carriage return before it stays part of the
    /// line. `None` when the index does not fit the wire's 16 bits.
    pub fn of_line(line: &[u8], index: usize) -> Option<Self> {
        Some(Self {
            revision: line_digest(line),
            index: u16::try_from(index).ok()?,
        })
    }

    /// Assign the line digest once, even for a reply with many short hits.
    pub(super) fn bind(line: &[u8], hits: &mut [crate::LyricsHit]) {
        if hits.is_empty() {
            return;
        }
        let revision = line_digest(line);
        for (index, hit) in (0..=u16::MAX).zip(hits) {
            hit.candidate = Some(Self { revision, index });
        }
    }

    /// The digest of the reply line that carried this sheet.
    pub fn revision(&self) -> [u8; 32] {
        self.revision
    }

    /// This sheet's zero-based place among its reply line's hits.
    pub fn index(&self) -> u16 {
        self.index
    }
}

impl fmt::Debug for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Candidate { .. }")
    }
}

impl TryFrom<Stored> for Candidate {
    type Error = &'static str;

    fn try_from(stored: Stored) -> Result<Self, Self::Error> {
        Ok(Self {
            revision: unhex(&stored.revision).ok_or("invalid lyrics candidate")?,
            index: stored.index,
        })
    }
}

impl From<Candidate> for Stored {
    fn from(candidate: Candidate) -> Self {
        Self {
            revision: hex(&candidate.revision),
            index: candidate.index,
        }
    }
}

impl Issue {
    /// The name the report endpoint knows this issue by.
    fn wire(self) -> &'static str {
        match self {
            Self::WrongSong => "wrong_song",
            Self::WrongWords => "wrong_words",
            Self::WrongTiming => "wrong_timing",
        }
    }
}

impl Report {
    /// A report that `candidate` was shown as `issue` while `asset`, the stable digest of the
    /// public recording, played from the encoded media whose digest is `audio`, at `position`
    /// with the listener's own `offset_ms`. `None` when the position passes a day, the offset
    /// passes ten seconds either way or either audio digest is all zeroes.
    pub fn new(
        candidate: Candidate,
        asset: [u8; 32],
        audio: [u8; 32],
        issue: Issue,
        timing: ShownTiming,
        position: Duration,
        offset_ms: i32,
    ) -> Option<Self> {
        let position_ms = u64::try_from(position.as_millis())
            .ok()
            .filter(|ms| *ms <= POSITION_LIMIT_MS)?;
        if !(-OFFSET_LIMIT_MS..=OFFSET_LIMIT_MS).contains(&offset_ms)
            || asset == [0; 32]
            || audio == [0; 32]
        {
            return None;
        }
        Some(Self {
            v: REPORT_VERSION,
            revision: candidate.revision,
            index: candidate.index,
            asset,
            audio,
            issue,
            timing,
            position_ms,
            offset_ms,
        })
    }

    /// What the report says was wrong.
    pub fn issue(&self) -> Issue {
        self.issue
    }
}

impl fmt::Debug for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Report")
            .field("issue", &self.issue)
            .finish_non_exhaustive()
    }
}

/// The SHA-256 of `line`, a served reply line without its line feed, under the line domain.
fn line_digest(line: &[u8]) -> [u8; 32] {
    let mut input = Context::new(&SHA256);
    input.update(LINE_DOMAIN);
    input.update(line);
    input
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digests are 32 bytes")
}

fn hex_digest<S: Serializer>(digest: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&hex(digest))
}

fn issue_name<S: Serializer>(issue: &Issue, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(issue.wire())
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 0xf)] as char);
    }
    text
}

/// The 32 bytes of exactly 64 lowercase hex digits.
pub(super) fn unhex(text: &str) -> Option<[u8; 32]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let bytes: &[u8; 64] = text.as_bytes().try_into().ok()?;
    let mut out = [0; 32];
    for (at, slot) in out.iter_mut().enumerate() {
        *slot = (digit(bytes[2 * at])? << 4) | digit(bytes[2 * at + 1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &[u8] = br#"{"type":"reply","source":"Kugou","hits":[]}"#;

    fn candidate() -> Candidate {
        Candidate::of_line(LINE, 1).unwrap()
    }

    /// Pins the domain, the exact bytes and the digest, so a change to any of them shows here.
    #[test]
    fn a_line_digest_is_fixed_by_its_domain_and_exact_bytes() {
        let digest = line_digest(LINE);
        assert_eq!(
            hex(&digest),
            "4e0ba9b259edc5e5592b9eda416542a6560d15aaa9a8f0d43aac755d34328c3b"
        );
        // a carriage return is part of the line, a different byte is a different line
        let mut crlf = LINE.to_vec();
        crlf.push(b'\r');
        assert_eq!(
            hex(&line_digest(&crlf)),
            "f0503e6c756782427c804c5fd50f576dcfe5d7aeafa5d3e42558aeafde70de29"
        );
        assert_ne!(line_digest(&LINE[1..]), digest);
        assert_eq!(Candidate::of_line(LINE, 65_535).unwrap().index(), 65_535);
        assert!(Candidate::of_line(LINE, 65_536).is_none());
    }

    #[test]
    fn a_candidate_round_trips_strictly_and_hides_itself() {
        let json = serde_json::to_string(&candidate()).unwrap();
        assert_eq!(
            json,
            format!(r#"{{"revision":"{}","index":1}}"#, hex(&line_digest(LINE)))
        );
        assert_eq!(
            serde_json::from_str::<Candidate>(&json).unwrap(),
            candidate()
        );
        let upper = json.to_uppercase().replace("REVISION", "revision");
        for bad in [
            upper.replace("INDEX", "index"),
            json.replace("\"index\":1", "\"index\":65536"),
            json.replace("\"index\":1", "\"index\":-1"),
            json.replace("\"index\":1", "\"index\":1,\"extra\":0"),
            r#"{"revision":"00","index":1}"#.to_owned(),
            r#"{"index":1}"#.to_owned(),
        ] {
            assert!(serde_json::from_str::<Candidate>(&bad).is_err(), "{bad}");
        }
        let shown = format!("{:?}", candidate());
        assert!(!shown.contains(&hex(&line_digest(LINE))[..8]) && !shown.contains('1'));
    }

    #[test]
    fn a_report_is_exactly_the_documented_object() {
        let report = Report::new(
            candidate(),
            [0xab; 32],
            [0x01; 32],
            Issue::WrongTiming,
            ShownTiming::Words,
            Duration::from_micros(61_234_999),
            -250,
        )
        .unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"v":1,"revision":"{}","index":1,"asset":"{}","audio":"{}","issue":"wrong_timing","timing":"words","position_ms":61234,"offset_ms":-250}}"#,
                hex(&line_digest(LINE)),
                "ab".repeat(32),
                "01".repeat(32),
            )
        );
        let shown = format!("{report:?}");
        assert!(shown.contains("WrongTiming") && !shown.contains("ab") && !shown.contains("61"));
        for (issue, name) in [
            (Issue::WrongSong, "wrong_song"),
            (Issue::WrongWords, "wrong_words"),
        ] {
            let other = Report::new(
                candidate(),
                [1; 32],
                [2; 32],
                issue,
                ShownTiming::Plain,
                Duration::ZERO,
                0,
            );
            assert!(
                serde_json::to_string(&other.unwrap())
                    .unwrap()
                    .contains(&format!("\"issue\":\"{name}\""))
            );
        }
    }

    #[test]
    fn a_report_refuses_every_value_out_of_range() {
        let make = |position: Duration, offset: i32, asset: [u8; 32], audio: [u8; 32]| {
            Report::new(
                candidate(),
                asset,
                audio,
                Issue::WrongWords,
                ShownTiming::Lines,
                position,
                offset,
            )
        };
        let day = Duration::from_millis(POSITION_LIMIT_MS);
        assert!(make(day, 10_000, [1; 32], [1; 32]).is_some());
        assert!(make(day, -10_000, [1; 32], [1; 32]).is_some());
        assert!(make(day + Duration::from_millis(1), 0, [1; 32], [1; 32]).is_none());
        assert!(make(Duration::MAX, 0, [1; 32], [1; 32]).is_none());
        assert!(make(Duration::ZERO, 10_001, [1; 32], [1; 32]).is_none());
        assert!(make(Duration::ZERO, -10_001, [1; 32], [1; 32]).is_none());
        assert!(make(Duration::ZERO, i32::MIN, [1; 32], [1; 32]).is_none());
        assert!(make(Duration::ZERO, 0, [0; 32], [1; 32]).is_none());
        assert!(make(Duration::ZERO, 0, [1; 32], [0; 32]).is_none());
    }
}
