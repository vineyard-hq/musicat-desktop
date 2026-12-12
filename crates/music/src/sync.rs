//! Cross-device listening history and playback state sync models and conflict errors.
//!
//! [`crate::features::HistorySync`] and [`crate::features::PlaybackSync`] are the provider-side
//! traits that move these values over the wire. Only catalog tracks a provider agrees to sync
//! travel through them; local files, radio stations, foreign tracks and playlist origins stay on
//! this device.

use std::fmt;
use std::time::Duration;

use anyhow::{Result, anyhow};
use jiff::Timestamp;
use jiff::fmt::temporal::DateTimeParser;
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::Track;

/// The most history entries a single [`crate::features::HistorySync::history`] response holds.
pub const HISTORY_LIMIT: usize = 5_000;
/// The most history entries a single [`crate::features::HistorySync::push_history`] call sends.
pub const HISTORY_BATCH_LIMIT: usize = 100;
/// The most past tracks a [`PlaybackWrite`] or [`PlaybackSnapshot`] holds.
pub const PLAYBACK_PAST_LIMIT: usize = 20;
/// The most upcoming tracks a [`PlaybackWrite`] or [`PlaybackSnapshot`] holds.
pub const PLAYBACK_UPCOMING_LIMIT: usize = 200;

/// The server's listening history moved to a newer generation before a write landed.
/// Re-read history with [`crate::features::HistorySync::history`] before writing again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleHistory;

impl StaleHistory {
    /// Whether `error` is, or was caused by, a stale history generation conflict.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl fmt::Display for StaleHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("listening history changed on another device")
    }
}

impl std::error::Error for StaleHistory {}

/// The server's playback state moved to a newer revision, or belongs to another device, before a
/// write landed. Re-read playback with [`crate::features::PlaybackSync::playback`] before writing
/// again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StalePlayback;

impl StalePlayback {
    /// Whether `error` is, or was caused by, a stale playback revision or device conflict.
    pub fn of(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Self>().is_some()
    }
}

impl fmt::Display for StalePlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("playback state changed on another device")
    }
}

impl std::error::Error for StalePlayback {}

/// One listening history entry exchanged across devices.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Stable client-chosen UUID identifying this play across retries and deletes.
    pub id: String,
    /// When the play occurred, as Unix epoch milliseconds in UTC.
    pub played_at_ms: i64,
    /// The catalog song that played. On read, `track.added_at` is set from `played_at_ms` in
    /// whole seconds; on write, only the song's catalog id and metadata travel.
    pub track: Track,
}

/// The account's synced listening history as returned by [`crate::features::HistorySync::history`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistorySnapshot {
    /// Positive server generation token that moves on when history is deleted or cleared.
    pub generation: u64,
    /// Entries newest first, up to [`HISTORY_LIMIT`].
    pub items: Vec<HistoryEntry>,
}

/// The account's synced playback state as returned by [`crate::features::PlaybackSync::playback`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    /// UUID of the device that last wrote playback state.
    pub device_id: String,
    /// Positive monotonically increasing revision number.
    pub revision: u64,
    /// When the state was last written, as Unix epoch milliseconds in UTC.
    pub updated_at_ms: i64,
    /// The track currently active in the queue.
    pub current: Track,
    /// Tracks played before `current`, oldest first (up to [`PLAYBACK_PAST_LIMIT`]).
    pub past: Vec<Track>,
    /// Tracks queued after `current`, next-to-play first (up to [`PLAYBACK_UPCOMING_LIMIT`]).
    pub upcoming: Vec<Track>,
    /// Playback position within `current`.
    pub position: Duration,
}

/// Full playback state sent to [`crate::features::PlaybackSync::put_playback`].
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackWrite {
    /// UUID of this device.
    pub device_id: String,
    /// Last known server revision (`0` when no remote playback state exists yet).
    pub base_revision: u64,
    /// The track currently active in the queue.
    pub current: Track,
    /// Tracks played before `current`, oldest first (at most [`PLAYBACK_PAST_LIMIT`]).
    pub past: Vec<Track>,
    /// Tracks queued after `current`, next-to-play first (at most [`PLAYBACK_UPCOMING_LIMIT`]).
    pub upcoming: Vec<Track>,
    /// Playback position within `current`.
    pub position: Duration,
}

/// Position-only playback update sent to [`crate::features::PlaybackSync::patch_playback`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackPosition {
    /// UUID of this device; the server rejects the update with [`StalePlayback`] if another
    /// device owns the current playback state.
    pub device_id: String,
    /// Last known server revision.
    pub base_revision: u64,
    /// Updated playback position within the current track.
    pub position: Duration,
}

/// Generates a random RFC 4122 version 4 UUID string, for stable device and history entry ids.
pub fn new_uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("cannot draw a random uuid"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

/// Parses an RFC 3339 / ISO 8601 UTC (or offset) timestamp into Unix epoch milliseconds.
pub fn parse_utc_millis(iso: &str) -> Option<i64> {
    DateTimeParser::new()
        .parse_timestamp(iso)
        .ok()
        .map(Timestamp::as_millisecond)
}

/// Formats Unix epoch milliseconds as an ISO 8601 UTC timestamp with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn format_utc_millis(ms: i64) -> Option<String> {
    Timestamp::from_millisecond(ms)
        .ok()
        .map(|ts| ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stale conflict errors are found even when wrapped in outer string context, and never
    /// match each other or unrelated errors.
    #[test]
    fn stale_errors_are_found_through_anyhow_context() {
        let history = anyhow!("409")
            .context(StaleHistory)
            .context("cannot push listening history");
        assert!(StaleHistory::of(&history));
        assert!(!StalePlayback::of(&history));

        let playback = anyhow!("409")
            .context(StalePlayback)
            .context("cannot save playback state");
        assert!(StalePlayback::of(&playback));
        assert!(!StaleHistory::of(&playback));

        let other = anyhow!("network down");
        assert!(!StaleHistory::of(&other));
        assert!(!StalePlayback::of(&other));
    }

    /// Millisecond UTC timestamps round-trip cleanly and reject date-only or offsetless strings.
    #[test]
    fn utc_millis_round_trips_and_rejects_partial_dates() {
        assert_eq!(format_utc_millis(0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(parse_utc_millis("1970-01-01T00:00:00.000Z"), Some(0));

        let sample = 1_797_119_101_045;
        let iso = format_utc_millis(sample).unwrap();
        assert_eq!(iso, "2026-12-12T23:45:01.045Z");
        assert_eq!(parse_utc_millis(&iso), Some(sample));
        assert_eq!(parse_utc_millis("2026-12-12T20:45:01.045-03:00"), Some(sample));

        for bad in ["", "2026-12-12", "2026-12-12T23:45:01", "not-a-timestamp"] {
            assert_eq!(parse_utc_millis(bad), None, "{bad}");
        }
        assert_eq!(format_utc_millis(i64::MAX), None);
    }

    /// Generated ids are lowercase canonical RFC 4122 v4 UUIDs.
    #[test]
    fn new_uuid_is_rfc_4122_v4() {
        let a = new_uuid().unwrap();
        let b = new_uuid().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        let bytes = a.as_bytes();
        for pos in [8, 13, 18, 23] {
            assert_eq!(bytes[pos], b'-');
        }
        assert_eq!(bytes[14], b'4');
        assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
        for (index, byte) in bytes.iter().enumerate() {
            if ![8, 13, 18, 23].contains(&index) {
                assert!(
                    matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
                    "unexpected byte at {index}: {byte}"
                );
            }
        }
    }
}
