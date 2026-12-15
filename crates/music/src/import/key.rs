//! The key a decision about an imported recording is remembered under, so the next import of
//! the same recording reuses it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{Explicit, Isrc, SourceKind};
use crate::text;

/// How many seconds of length one text key covers, so two copies of a recording whose lengths
/// differ by a second or two usually share a key.
const BUCKET: u64 = 5;

/// What identifies a source recording for remembering: the source's own id, its ISRC, or failing
/// both its folded title, main artist, rounded length and explicit flag. Stored only as the text
/// [`SourceKey::write`] gives and read back with [`SourceKey::read`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKey {
    Id {
        kind: SourceKind,
        id: String,
    },
    Isrc(Isrc),
    Text {
        /// The whole title as a comparison key, version included.
        title: String,
        /// The main artist as a comparison key.
        primary: String,
        /// The length rounded to the nearest five seconds, when the source gave one.
        seconds: Option<u64>,
        /// Whether the source called the recording explicit, when it said, so a clean and an
        /// explicit copy of one song keep apart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explicit: Option<bool>,
    },
}

impl SourceKey {
    /// The text key of a recording. `None` when the title or the artist folds to nothing.
    pub fn text(
        title: &str,
        primary: &str,
        duration: Option<Duration>,
        explicit: Explicit,
    ) -> Option<Self> {
        let title = text::key(title);
        let primary = text::key(primary);
        (!title.is_empty() && !primary.is_empty()).then(|| Self::Text {
            title,
            primary,
            seconds: duration
                .map(|length| length.as_secs().saturating_add(BUCKET / 2) / BUCKET * BUCKET),
            explicit: match explicit {
                Explicit::Yes => Some(true),
                Explicit::No => Some(false),
                Explicit::Unknown => None,
            },
        })
    }

    /// The key as stored text. The same key always writes the same text.
    pub fn write(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The key stored text written by [`SourceKey::write`] names.
    pub fn read(stored: &str) -> Option<Self> {
        serde_json::from_str(stored).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_reads_back_from_what_it_writes() {
        let keys = [
            SourceKey::Id {
                kind: SourceKind::Spotify,
                id: "3nqQXoyQOWXiESFLlDF1hG".to_owned(),
            },
            SourceKey::Isrc(Isrc::new("GBUM72205415").unwrap()),
            SourceKey::text(
                "Tití Me Preguntó",
                "Bad Bunny",
                Some(Duration::from_secs(244)),
                Explicit::Yes,
            )
            .unwrap(),
            SourceKey::text("Song: \"Quoted\"", "A, B", None, Explicit::Unknown).unwrap(),
        ];
        for key in keys {
            assert_eq!(SourceKey::read(&key.write()), Some(key));
        }
        assert_eq!(SourceKey::read("garbage"), None);
    }

    #[test]
    fn spellings_and_small_length_differences_share_a_text_key() {
        let one = SourceKey::text(
            "Tití Me Preguntó",
            "Bad Bunny",
            Some(Duration::from_secs(243)),
            Explicit::Unknown,
        );
        let other = SourceKey::text(
            "TITI ME PREGUNTO",
            "bad bunny",
            Some(Duration::from_secs(244)),
            Explicit::Unknown,
        );
        assert_eq!(one, other);
        assert!(SourceKey::text("!!!", "Bad Bunny", None, Explicit::Unknown).is_none());
    }

    #[test]
    fn the_longest_length_rounds_without_overflowing() {
        let key = SourceKey::text(
            "Song",
            "Band",
            Some(Duration::from_secs(u64::MAX)),
            Explicit::Unknown,
        );
        let Some(SourceKey::Text { seconds, .. }) = key else {
            panic!("{key:?}");
        };
        assert_eq!(seconds, Some(u64::MAX / BUCKET * BUCKET));
    }

    #[test]
    fn a_clean_and_an_explicit_copy_keep_apart_when_the_flag_is_known() {
        let length = Some(Duration::from_secs(290));
        let key = |explicit| SourceKey::text("Without Me", "Eminem", length, explicit);
        assert_ne!(key(Explicit::Yes), key(Explicit::No));
        assert_ne!(key(Explicit::No), key(Explicit::Unknown));
    }
}
