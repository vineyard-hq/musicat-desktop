//! The lyrics the services answered with, kept in the cache database one track at a time, so
//! only the sheets something asks for are ever read into memory.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use music::lyrics_wire::Revision;
use music::{Lyrics as Sheet, LyricsHit};
use serde::{Deserialize, Serialize};

mod packed;

const VERSION: u32 = 7;
const PASSING: bool = cfg!(debug_assertions);
const CAPACITY: usize = 500;

/// Everything the services said about one track. A service in `answered` replied, even if it had
/// nothing, so a lookup asks it again only while nothing usable is stored. One that failed is
/// left out and gets asked next time. A stale delivery has its own retry clock, so saving it
/// never advances the last complete, fresh online check. The worker's validated representation
/// travels in the same row as the sheets, so the two are written and dropped together, and
/// `changed` says when that representation last differed from the one held before it.
#[derive(Serialize, Deserialize)]
struct Kept {
    stored: u64,
    #[serde(default)]
    checked: u64,
    #[serde(default)]
    stale: Option<Stale>,
    #[serde(default)]
    answered: Vec<String>,
    #[serde(default)]
    hits: Vec<Held>,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    changed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "packed")]
    revision: Option<Revision>,
}

#[derive(Serialize, Deserialize)]
struct Held {
    source: String,
    #[serde(default)]
    trust: u32,
    lyrics: Sheet,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration: Option<Duration>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    writers: Vec<String>,
}

/// When the worker last replayed an overdue answer, in epoch seconds. Repeated stale
/// responses back off even across app restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stale {
    pub(crate) recording: music::lyrics_wire::Request,
    pub(crate) at: u64,
    pub(crate) repeated: bool,
}

/// One track's answer read back from the database with its online check and retry clocks.
pub(crate) struct Stored {
    pub(crate) hits: Vec<LyricsHit>,
    pub(crate) answered: Vec<&'static str>,
    pub(crate) checked: u64,
    pub(crate) stale: Option<Stale>,
    /// The worker's representation, only once its body, tag and handle check out again.
    pub(crate) revision: Option<Revision>,
    pub(crate) changed: u64,
}

/// The clocks and revision a sheet is saved with, none of which saving changes by itself.
pub(crate) struct Online {
    pub(crate) checked: u64,
    pub(crate) stale: Option<Stale>,
    pub(crate) revision: Option<Revision>,
    pub(crate) changed: u64,
}

/// One track's answer on its way to the database.
pub(crate) struct Unsaved {
    key: String,
    kept: Kept,
}

/// The stored sheets. Every method blocks on sqlite and json, so a caller runs it off the main
/// thread. Debug builds neither read nor write them, so a lookup always reaches the services.
#[derive(Clone)]
pub(crate) struct Sheets {
    cache: storage::Cache,
}

impl Sheets {
    pub(crate) fn new(cache: storage::Cache) -> Self {
        Self { cache }
    }

    /// The answer stored for `key`, limited to the sources in `known`. `None` when nothing is
    /// stored.
    pub(crate) fn get(&self, key: &str, known: &[&'static str]) -> Option<Stored> {
        if PASSING {
            return None;
        }
        let value = self
            .cache
            .lyrics(key, VERSION)
            .inspect_err(|error| log::warn!("lyrics: cannot read the cached sheet: {error:#}"))
            .ok()??;
        read(&value, known)
    }

    /// Saving a sheet does not by itself change either of its online clocks.
    pub(crate) fn unsaved(
        key: String,
        hits: &[LyricsHit],
        answered: &[&'static str],
        online: Online,
    ) -> Unsaved {
        Unsaved {
            key,
            kept: Kept {
                stored: now(),
                checked: online.checked,
                stale: online.stale,
                answered: answered.iter().map(|name| (*name).to_owned()).collect(),
                hits: hits.iter().map(Held::of).collect(),
                changed: online.changed,
                revision: online.revision,
            },
        }
    }

    /// Writes `unsaved` and drops the oldest sheets past the capacity.
    pub(crate) fn save(&self, unsaved: Vec<Unsaved>) {
        if PASSING || unsaved.is_empty() {
            return;
        }
        if let Err(error) = self.keep(unsaved.into_iter().map(|entry| (entry.key, entry.kept))) {
            log::warn!("lyrics: cannot save the cached sheets: {error:#}");
        }
    }

    /// Deletes the token file of a lyrics source Musicat no longer asks, in every build. Release
    /// builds also delete the old `lyrics.json` and every sheet stored by an older format, since
    /// sheets from before version 6 can hold lyrics from that source.
    pub(crate) fn migrate(&self) {
        remove(&dropped_token_path());
        if PASSING {
            return;
        }
        remove(&legacy_path());
        if let Err(error) = self.cache.drop_lyrics_except(VERSION) {
            log::warn!("lyrics: cannot drop outdated cached sheets: {error:#}");
        }
    }

    fn keep(&self, entries: impl IntoIterator<Item = (String, Kept)>) -> anyhow::Result<()> {
        let rows = entries.into_iter().filter_map(|(key, kept)| {
            let value = serde_json::to_string(&kept)
                .inspect_err(|error| log::warn!("lyrics: cannot serialize a sheet: {error}"))
                .ok()?;
            Some((key, i64::try_from(kept.stored).unwrap_or(i64::MAX), value))
        });
        self.cache.keep_lyrics(VERSION, rows, CAPACITY)
    }
}

impl Held {
    fn of(hit: &LyricsHit) -> Self {
        Self {
            source: hit.source.to_owned(),
            trust: hit.trust,
            lyrics: hit.lyrics.clone(),
            instrumental: hit.instrumental,
            title: hit.title.clone(),
            artist: hit.artist.clone(),
            album: hit.album.clone(),
            duration: hit.duration,
            writers: hit.writers.clone(),
        }
    }

    fn hit(self, known: &[&'static str]) -> Option<LyricsHit> {
        let source = known.iter().copied().find(|name| *name == self.source)?;
        Some(LyricsHit {
            source,
            trust: self.trust,
            lyrics: self.lyrics,
            instrumental: self.instrumental,
            title: self.title,
            artist: self.artist,
            album: self.album,
            duration: self.duration,
            writers: self.writers,
        })
    }
}

/// One stored answer read from its json, limited to the sources in `known`.
fn read(value: &str, known: &[&'static str]) -> Option<Stored> {
    let kept: Kept = serde_json::from_str(value)
        .inspect_err(|error| log::warn!("lyrics: cannot read the cached sheet: {error}"))
        .ok()?;
    let answered = kept
        .answered
        .iter()
        .filter_map(|source| known.iter().copied().find(|name| name == source))
        .collect();
    let hits = kept
        .hits
        .into_iter()
        .filter_map(|held| held.hit(known))
        .collect();
    // Deserializing proves nothing about the body, so the whole revision is checked again here,
    // off the main thread, before anything may send its tag.
    let revision = kept.revision.filter(|revision| {
        let valid = revision.valid();
        if !valid {
            log::warn!("lyrics: dropped a cached lyrics revision that failed its check");
        }
        valid
    });
    Some(Stored {
        hits,
        answered,
        checked: kept.checked,
        stale: kept.stale,
        changed: kept.changed,
        revision,
    })
}

fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

fn legacy_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(instance::Instance::current().folder())
        .join("lyrics.json")
}

/// The user token a removed lyrics source kept next to the cache.
fn dropped_token_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder())
        .join("musixmatch.json")
}

/// Deletes `path`, logging anything but its absence.
fn remove(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => log::info!("lyrics: removed {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => log::warn!("lyrics: cannot remove {}: {error}", path.display()),
    }
}

/// Seconds since the epoch by the wall clock, which can step back, so a caller comparing two
/// readings treats a later one as possibly earlier.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use music::lyrics_wire::{Event, Request, Revision, SOURCES};
    use music::{LyricsHit, LyricsQuery};

    use super::{Online, Sheets, Stale, read};

    const HANDLE: &str = "0123456789abcdef0123456789abcdef";

    fn sheet() -> LyricsHit {
        LyricsHit {
            source: "Kugou",
            lyrics: lyrics::plain("line"),
            title: "title".to_owned(),
            artist: "artist".to_owned(),
            writers: vec!["Writer".to_owned()],
            ..Default::default()
        }
    }

    /// A complete body from every core source, with `hit` in its own source's reply.
    pub(super) fn revision(hit: &LyricsHit) -> Revision {
        let mut body = String::new();
        for source in SOURCES {
            let hits = match *source == hit.source {
                true => vec![hit.clone()],
                false => Vec::new(),
            };
            body += &(serde_json::to_string(&Event::reply(source, hits)).unwrap() + "\n");
        }
        body += "{\"type\":\"done\"}\n";
        let recording = Request::from(&LyricsQuery::default()).fingerprint();
        Revision::new(recording, HANDLE, body.as_bytes()).unwrap()
    }

    fn saved(revision: Option<Revision>) -> String {
        let unsaved = Sheets::unsaved(
            "key".to_owned(),
            &[sheet()],
            &["Musicat Online", "Kugou"],
            Online {
                checked: 7,
                stale: None,
                revision,
                changed: 5,
            },
        );
        serde_json::to_string(&unsaved.kept).unwrap()
    }

    #[test]
    fn a_sheet_stored_before_online_checks_were_kept_reads_as_never_checked() {
        let value = r#"{"stored":42,"answered":["Musicat Online"],"hits":[]}"#;
        let stored = read(value, &["Musicat Online"]).unwrap();
        assert_eq!(stored.checked, 0);
        assert_eq!(stored.stale, None);
        assert_eq!(stored.answered, ["Musicat Online"]);
        assert_eq!(stored.changed, 0);
        assert!(stored.revision.is_none());
    }

    #[test]
    fn a_revision_is_kept_in_the_same_row_as_its_sheets() {
        let revision = revision(&sheet());
        let value = saved(Some(revision.clone()));
        let stored = read(&value, &["Musicat Online", "Kugou"]).unwrap();
        assert_eq!(stored.revision, Some(revision));
        assert_eq!((stored.checked, stored.changed), (7, 5));
        assert_eq!(stored.hits, [sheet()]);
        // a row without one writes nothing for it, as older builds expect
        assert!(!saved(None).contains("revision"));
    }

    #[test]
    fn a_damaged_revision_is_dropped_without_losing_the_sheets() {
        let value = saved(Some(revision(&sheet())));
        let mut row: serde_json::Value = serde_json::from_str(&value).unwrap();
        let truncated = row["revision"].as_str().unwrap()[..16].to_string();
        for shape in [
            serde_json::json!(truncated),
            serde_json::json!("text"),
            serde_json::json!(42),
            serde_json::json!({"recording": "zz"}),
            serde_json::Value::Null,
        ] {
            row["revision"] = shape;
            let stored = read(&row.to_string(), &["Musicat Online", "Kugou"]).unwrap();
            assert!(stored.revision.is_none());
            assert_eq!(stored.hits, [sheet()]);
        }
    }

    #[test]
    fn the_online_check_is_kept_apart_from_the_store_time() {
        let stale = Some(Stale {
            recording: music::lyrics_wire::Request::from(&music::LyricsQuery::default()),
            at: 45,
            repeated: true,
        });
        let online = Online {
            checked: 7,
            stale: stale.clone(),
            revision: None,
            changed: 0,
        };
        let unsaved = Sheets::unsaved("key".to_owned(), &[], &["Musicat Online"], online);
        assert_eq!(unsaved.kept.checked, 7);
        assert!(unsaved.kept.stored > 7);
        let value = serde_json::to_string(&unsaved.kept).unwrap();
        let stored = read(&value, &["Musicat Online"]).unwrap();
        assert_eq!(stored.checked, 7);
        assert_eq!(stored.stale, stale);
    }
}
