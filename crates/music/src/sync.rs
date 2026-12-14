//! Cross-device listening history and playback state sync models and conflict errors.
//!
//! [`crate::features::HistorySync`] and [`crate::features::PlaybackSync`] are the provider-side
//! traits that move these values over the wire. Only catalog tracks a provider agrees to sync
//! travel through them; local files, radio stations, foreign tracks and playlist origins stay on
//! this device.

use std::fmt;
use std::time::Duration;

use anyhow::Result;
use jiff::Timestamp;
use jiff::fmt::temporal::DateTimeParser;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
    /// Queue rows another client wrote that this build cannot play, kept so a write that
    /// continues this checkpoint can put them back where they were.
    #[serde(default)]
    pub unread: Vec<Unread>,
}

/// A queue row of a checkpoint that this build cannot play, such as a song from a source it does
/// not sync. The provider reads and writes `row` and nothing else looks inside it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unread {
    /// How many playable rows of `past`, `current` and `upcoming`, taken in that order, come
    /// before this row. A gap up to the length of `past` places it among the past songs.
    pub gap: usize,
    /// The row as the provider read it.
    pub row: serde_json::Value,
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
    /// Rows of the continued checkpoint this build could not play, with gaps counted over this
    /// write's own `past`, `current` and `upcoming`. Empty unless the write still continues it.
    pub unread: Vec<Unread>,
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
    Ok(Uuid::new_v4().to_string())
}

/// Parses an RFC 3339 / ISO 8601 UTC (or offset) timestamp into non-negative Unix epoch
/// milliseconds.
pub fn parse_utc_millis(iso: &str) -> Option<i64> {
    DateTimeParser::new()
        .parse_timestamp(iso)
        .ok()
        .map(Timestamp::as_millisecond)
        .filter(|&ms| ms >= 0)
}

/// Formats non-negative Unix epoch milliseconds as an ISO 8601 UTC timestamp with millisecond
/// precision (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn format_utc_millis(ms: i64) -> Option<String> {
    if ms < 0 {
        return None;
    }
    Timestamp::from_millisecond(ms)
        .ok()
        .map(|ts| ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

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

    /// Millisecond UTC timestamps round-trip cleanly and reject partial, negative or out-of-range
    /// values.
    #[test]
    fn utc_millis_round_trips_and_rejects_invalid_timestamps() {
        assert_eq!(
            format_utc_millis(0).as_deref(),
            Some("1970-01-01T00:00:00.000Z")
        );
        assert_eq!(parse_utc_millis("1970-01-01T00:00:00.000Z"), Some(0));

        let sample = 1_797_119_101_045;
        let iso = format_utc_millis(sample).unwrap();
        assert_eq!(iso, "2026-12-12T23:45:01.045Z");
        assert_eq!(parse_utc_millis(&iso), Some(sample));
        assert_eq!(
            parse_utc_millis("2026-12-12T20:45:01.045-03:00"),
            Some(sample)
        );

        for bad in [
            "",
            "2026-12-12",
            "2026-12-12T23:45:01",
            "1969-12-31T23:59:59.999Z",
            "-0001-01-01T00:00:00Z",
            "not-a-timestamp",
        ] {
            assert_eq!(parse_utc_millis(bad), None, "{bad}");
        }
        assert_eq!(format_utc_millis(-1), None);
        assert_eq!(format_utc_millis(i64::MAX), None);
    }
}
