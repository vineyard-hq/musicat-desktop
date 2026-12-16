//! A personal delay belongs to the song. Native line and word times never change.
use std::time::Duration;

use base64::Engine as _;
use gpui::Context;
use music::TrackId;
use sha2::{Digest as _, Sha256};

use super::Lyrics;

const LIMIT_MS: i32 = 10_000;

#[derive(Default)]
pub(super) struct Timing {
    key: Option<String>,
    ms: i32,
}

impl Lyrics {
    /// Positive adjustments show the words later. A plain sheet has no adjustable clock.
    pub fn offset_ms(&self) -> i32 {
        if self.can_adjust() { self.timing.ms } else { 0 }
    }

    pub fn can_adjust(&self) -> bool {
        self.timing.key.is_some() && self.current().is_some_and(|hit| hit.lyrics.synced())
    }

    pub fn set_offset_ms(&mut self, ms: i32, cx: &mut Context<Self>) {
        let ms = ms.clamp(-LIMIT_MS, LIMIT_MS);
        if !self.can_adjust() || ms == self.timing.ms {
            return;
        }
        if let Some(key) = &self.timing.key {
            self.settings
                .update(cx, |settings, cx| settings.set_lyric_offset(key, ms, cx));
            self.timing.ms = ms;
            cx.notify();
        }
    }

    /// The native sheet clock. Before a delayed sheet starts, even a cue at zero is unlit.
    pub fn sheet_time(&self, audio: Duration) -> Option<Duration> {
        shift(audio, -self.offset_ms())
    }

    /// Map a cue back to the audio clock, clipping cues before the start of the song.
    pub fn audio_time(&self, cue: Duration) -> Duration {
        shift(cue, self.offset_ms()).unwrap_or_default()
    }

    pub(super) fn restore_timing(&mut self, cx: &mut Context<Self>) {
        let key = self.following.as_ref().and_then(|id| {
            let scope = if id.is_local() {
                None
            } else {
                self.session.read(cx).lyric_scope(cx)
            };
            key_for(
                id,
                scope.as_ref().map(|(list, guest)| (list.as_ref(), *guest)),
            )
        });
        let ms = key
            .as_ref()
            .map_or(0, |key| self.settings.read(cx).lyric_offset(key));
        self.timing = Timing {
            key,
            ms: ms.clamp(-LIMIT_MS, LIMIT_MS),
        };
        cx.notify();
    }
}

/// Use the same account scope offline and online. Files belong to the
/// local profile. No raw path, account name or catalog id is written to the offset map.
fn key_for(id: &TrackId, list: Option<(&str, bool)>) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(b"musicat-lyrics-offset-v1\0");
    match id.membership_key().as_ref() {
        TrackId::Station(_) => return None,
        TrackId::Local(path) => {
            hash.update(b"file\0");
            hash.update(path.as_os_str().as_encoded_bytes());
        }
        TrackId::Outside(song) => {
            hash.update(serde_json::to_vec(&("outside", list?, &song.service, &song.id)).ok()?)
        }
        TrackId::Provider(song) => {
            hash.update(serde_json::to_vec(&("provider", list?, song)).ok()?)
        }
    }
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize()))
}

fn shift(at: Duration, ms: i32) -> Option<Duration> {
    let span = Duration::from_millis(u64::from(ms.unsigned_abs()));
    match ms.is_negative() {
        true => at.checked_sub(span),
        false => Some(at.saturating_add(span)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_keeps_its_own_timing_across_plays_and_accounts() {
        let id = TrackId::Provider("one".into());
        let key = key_for(&id, Some(("catalog/account", false))).unwrap();
        assert_eq!(
            Some(key.clone()),
            key_for(&id, Some(("catalog/account", false)))
        );
        assert_ne!(
            Some(key.clone()),
            key_for(&id, Some(("catalog/other", false)))
        );
        assert_ne!(
            Some(key.clone()),
            key_for(
                &TrackId::Provider("two".into()),
                Some(("catalog/account", false))
            )
        );
        assert_eq!(key_for(&id, None), None);
        assert_ne!(
            key_for(&id, Some(("youtube", true))),
            key_for(&id, Some(("youtube", false)))
        );
        let outside = TrackId::outside("example", "one");
        assert_ne!(
            key_for(&outside, Some(("a", false))),
            key_for(&outside, Some(("b", false)))
        );
        assert_eq!(key_for(&outside, None), None);
        let local = TrackId::Local("private/path".into());
        let file = key_for(&local, None).unwrap();
        assert_ne!(key, file);
        assert!(!file.contains("private"));
        assert_eq!(
            Some(file),
            key_for(&local, Some(("catalog/account", false)))
        );
        assert_eq!(key_for(&TrackId::Station("station".into()), None), None);
    }

    #[test]
    fn positive_delay_has_a_real_lead_in_and_adjustments_do_not_accumulate() {
        assert_eq!(shift(Duration::from_millis(99), -100), None);
        assert_eq!(
            shift(Duration::from_millis(100), -100),
            Some(Duration::ZERO)
        );
        assert_eq!(shift(Duration::ZERO, 100), Some(Duration::from_millis(100)));
        // A click inside the clipped lead-in lands at audio zero. The active row
        // there is already the second line, so the view cannot pin the first.
        let early = Duration::from_secs(1);
        let start = shift(early, -3000).unwrap_or_default();
        assert_eq!(start, Duration::ZERO);
        assert_ne!(shift(start, 3000), Some(early));
        let cue = Duration::from_nanos(11_123_456_789);
        for ms in (-LIMIT_MS..=LIMIT_MS).step_by(100).chain([0, -200, 300, 0]) {
            let audio = shift(cue, ms).unwrap();
            assert_eq!(shift(audio, -ms), Some(cue));
        }
        assert_eq!(shift(Duration::MAX, 100), Some(Duration::MAX));
    }
}
