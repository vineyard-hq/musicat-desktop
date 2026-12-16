//! The lyrics the services answered with, kept in the cache database one track at a time, so
//! only the sheets something asks for are ever read into memory.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use music::lyrics_wire::{Candidate, Request, Revision};
use music::{Lyrics as Sheet, LyricsHit, TrackId};
use serde::{Deserialize, Serialize};

mod packed;

const VERSION: u32 = 7;
const PASSING: bool = cfg!(debug_assertions) && !cfg!(test);
const CAPACITY: usize = 500;
/// The most json one background scan target may take, so the scan reads a bounded row: three
/// fields of at most 512 characters each, the track id and the scope, all escaped.
const TARGET_LIMIT: usize = 32 * 1024;
/// The most characters a target's scope may hold.
const SCOPE_LIMIT: usize = 256;
/// The most text a downloaded track's lasting copy of its lyrics may take.
const OFFLINE_LIMIT: usize = 16 * 1024 * 1024;
/// What the json of a row ends with when its revision was too large to pack.
const UNPACKED_REVISION: &str = ",\"revision\":null}";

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
    /// Unconfirmed playback fallbacks stay separate from the recording's answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fallback: Vec<Held>,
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
    /// The exact server reply this sheet arrived in. Rows saved before it was kept have none,
    /// and a damaged one costs only itself, never the sheet.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "candidate"
    )]
    candidate: Option<Candidate>,
}

/// A sheet kept for a downloaded track, bound to the exact request it answers. `version` comes
/// first so a reader can tell a copy from another format apart from a damaged one.
#[derive(Serialize, Deserialize)]
struct Lasting {
    version: u32,
    recording: Request,
    sheet: Kept,
    #[serde(default)]
    backfill: Backfill,
}

/// Only a completed download may recover an expired handle in the background. Keep the
/// attempt time with that download, even for an interrupted or unsuccessful discovery.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Backfill {
    pub(crate) attempted: u64,
    pub(crate) completed: u64,
    pub(crate) recover: bool,
}

/// Only the format of a lasting copy, read before the rest.
#[derive(Deserialize)]
struct Format {
    version: u32,
}

/// What a background check of a cached sheet asks for: the track it belongs to, the session
/// scope it was looked up in and the exact bounded request its revision answers. It is kept
/// beside the sheet only while that sheet holds a revision of this request.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) id: TrackId,
    pub(crate) scope: String,
    pub(crate) recording: Request,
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
    pub(crate) backfill: Backfill,
    pub(crate) hits: Vec<LyricsHit>,
    pub(crate) fallback: Vec<LyricsHit>,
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
    target: Option<Target>,
    refresh: bool,
    backfill: Backfill,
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
    pub(crate) fn get(
        &self,
        key: &str,
        known: &[&'static str],
        target: Option<Target>,
    ) -> Option<Stored> {
        if PASSING {
            return None;
        }
        let (value, missing) = self
            .cache
            .lyrics_entry(key, VERSION)
            .inspect_err(|error| log::warn!("lyrics: cannot read the cached sheet: {error:#}"))
            .ok()??;
        let stored = read(&value, known)?;
        if missing
            && let Some(target) = target
            && target.eligible()
            && stored
                .revision
                .as_ref()
                .is_some_and(|r| r.matches(&target.recording))
            && let Some(text) = target.encode()
            && self
                .cache
                .enroll_lyrics(key, VERSION, &value, &text)
                .is_err()
        {
            log::warn!("lyrics: cannot enroll the cached sheet");
        }
        Some(stored)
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
                fallback: Vec::new(),
                changed: online.changed,
                revision: online.revision,
            },
            target: None,
            refresh: false,
            backfill: Backfill::default(),
        }
    }

    /// The first sheet past `after` in key order that a background check may visit, with what
    /// it should ask, or `None` past the last one so the caller starts over from `""`. Rows whose
    /// target is too large or unreadable are passed over. It reads no sheet, and debug builds,
    /// which keep none, answer `None`.
    pub(crate) fn next(&self, after: &str) -> Option<(String, Target)> {
        if PASSING {
            return None;
        }
        self.scan(after)
    }

    /// The lasting copy in `value` of a downloaded track's sheet, limited to the sources in
    /// `known`, or `None` unless it is a sound copy of this format for exactly `recording`. A
    /// revision that fails its check is dropped and the sheets kept, as in the cache. Every
    /// build reads it, since it is the only copy.
    pub(crate) fn offline(
        value: &str,
        recording: &Request,
        known: &[&'static str],
    ) -> Option<Stored> {
        if value.len() > OFFLINE_LIMIT {
            log::warn!("lyrics: dropped a downloaded sheet past its size limit");
            return None;
        }
        let format = serde_json::from_str::<Format>(value)
            .inspect_err(|_| log::warn!("lyrics: cannot read a downloaded sheet"))
            .ok()?;
        if format.version != VERSION {
            log::info!(
                "lyrics: passed over a downloaded sheet of format {} rather than {VERSION}",
                format.version
            );
            return None;
        }
        let mut lasting: Lasting = serde_json::from_str(value)
            .inspect_err(|_| log::warn!("lyrics: cannot read a downloaded sheet"))
            .ok()?;
        if let Some(revision) = &lasting.sheet.revision
            && !revision.matches(&lasting.recording)
        {
            log::warn!("lyrics: dropped a downloaded sheet whose revision is of another recording");
            return None;
        }
        if lasting.recording != *recording {
            // Catalogs round a duration differently across listings. The sheet still fits,
            // but no validator or check for a different request can establish freshness.
            let previous = lasting.recording.into_query().ok()?;
            let requested = recording.clone().into_query().ok()?;
            if !previous.asks_same(&requested)
                && (previous.track != requested.track
                    || !lyrics::same_recording(
                        &requested,
                        &previous.title,
                        &previous.artist,
                        previous.album.as_deref(),
                        (!previous.duration.is_zero()).then_some(previous.duration),
                    )
                    || !lasting.sheet.hits.iter().any(|hit| {
                        lyrics::released(
                            &requested,
                            &hit.title,
                            &hit.artist,
                            hit.album.as_deref(),
                            hit.duration,
                        )
                    }))
            {
                return None;
            }
            lasting.backfill.recover = false;
            lasting.sheet.revision = None;
            lasting.sheet.stale = None;
            lasting.sheet.checked = 0;
            lasting.sheet.changed = 0;
            lasting
                .sheet
                .answered
                .retain(|source| source != music::lyrics_wire::ONLINE);
        }
        lasting.sheet.fallback.clear();
        let mut answer = stored(lasting.sheet, known);
        answer.backfill = lasting.backfill;
        Some(answer)
    }

    /// Writes `unsaved` in one transaction and drops the oldest sheets past the capacity. A
    /// refresh among them only replaces a sheet that is still stored and was not saved again
    /// since the refresh was made.
    pub(crate) fn save(&self, unsaved: Vec<Unsaved>) {
        if PASSING || unsaved.is_empty() {
            return;
        }
        if let Err(error) = self.keep(unsaved) {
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

    /// Writes `unsaved` in every build, answering how many rows changed.
    fn keep(&self, unsaved: Vec<Unsaved>) -> anyhow::Result<usize> {
        let (refreshes, writes): (Vec<_>, Vec<_>) =
            unsaved.into_iter().partition(|entry| entry.refresh);
        let rows = |entries: Vec<Unsaved>| {
            entries
                .into_iter()
                .filter_map(Unsaved::row)
                .collect::<Vec<_>>()
        };
        self.cache
            .write_lyrics(VERSION, rows(writes), rows(refreshes), CAPACITY)
    }

    /// [`Sheets::next`] in every build.
    fn scan(&self, after: &str) -> Option<(String, Target)> {
        let mut after = after.to_owned();
        loop {
            let (key, text) = self
                .cache
                .next_lyrics_target(VERSION, &after, TARGET_LIMIT)
                .inspect_err(|error| log::warn!("lyrics: cannot scan the cached sheets: {error:#}"))
                .ok()??;
            match serde_json::from_str::<Target>(&text) {
                Ok(target) if target.eligible() => return Some((key, target)),
                Ok(_) => log::warn!("lyrics: passed over a cached sheet with an ineligible target"),
                Err(_) => log::warn!("lyrics: passed over an unreadable sheet target"),
            }
            after = key;
        }
    }
}

impl Unsaved {
    /// Lets the background check visit this sheet with `target`. It is kept only for a track
    /// that is neither a local file nor a station, with a bounded scope, and only while the sheet
    /// carries a revision of exactly `target.recording`.
    pub(crate) fn target(mut self, target: Target) -> Self {
        let matching = self
            .kept
            .revision
            .as_ref()
            .is_some_and(|revision| revision.matches(&target.recording));
        self.target = (target.eligible() && matching).then_some(target);
        self
    }

    /// Makes this a background refresh: it replaces the stored sheet only if that sheet is still
    /// there and was saved before this one was made, and it keeps the stored time, so a refresh
    /// never brings back a trimmed or cleared sheet or keeps one from being trimmed. The caller
    /// still runs refreshes one at a time and stops them for any lookup.
    pub(crate) fn refresh(mut self) -> Self {
        self.refresh = true;
        self
    }

    /// These hits can still play from cache, but never belong to a download.
    pub(crate) fn fallback(mut self, hits: &[LyricsHit]) -> Self {
        self.kept.fallback = hits.iter().map(Held::of).collect();
        self
    }

    pub(crate) fn backfill(mut self, backfill: Backfill) -> Self {
        self.backfill = backfill;
        self
    }

    /// The lasting copy of this sheet for a downloaded track, bound to exactly `recording`,
    /// which [`Sheets::offline`] reads back. `None` when its revision answers another recording
    /// or the copy would pass the size limit. Every build writes it.
    pub(crate) fn offline(mut self, recording: Request) -> Option<String> {
        self.kept.fallback.clear();
        if let Some(revision) = &self.kept.revision
            && !revision.matches(&recording)
        {
            log::warn!(
                "lyrics: did not keep a downloaded sheet whose revision is of another recording"
            );
            return None;
        }
        let lasting = Lasting {
            version: VERSION,
            recording,
            sheet: self.kept,
            backfill: self.backfill,
        };
        let value = serde_json::to_string(&lasting)
            .inspect_err(|error| log::warn!("lyrics: cannot serialize a downloaded sheet: {error}"))
            .ok()?;
        if value.len() > OFFLINE_LIMIT {
            log::warn!("lyrics: did not keep a downloaded sheet past its size limit");
            return None;
        }
        Some(value)
    }

    /// The `(key, stamp, json, target)` this sheet is written as. A target is dropped when its
    /// revision was too large to keep beside the sheet.
    fn row(self) -> Option<(String, i64, String, Option<String>)> {
        let value = serde_json::to_string(&self.kept)
            .inspect_err(|error| log::warn!("lyrics: cannot serialize a sheet: {error}"))
            .ok()?;
        let target = self
            .target
            .filter(|_| !value.ends_with(UNPACKED_REVISION))
            .and_then(|target| target.encode());
        let stamp = i64::try_from(self.kept.stored).unwrap_or(i64::MAX);
        Some((self.key, stamp, value, target))
    }
}

impl Target {
    fn encode(&self) -> Option<String> {
        serde_json::to_string(self)
            .ok()
            .filter(|text| text.len() <= TARGET_LIMIT)
    }

    /// Whether a background check may ask about this track: never a local file or a station.
    fn eligible(&self) -> bool {
        !self.id.is_local()
            && !self.id.is_station()
            && !self.scope.is_empty()
            && self.scope.chars().count() <= SCOPE_LIMIT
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
            candidate: hit.candidate,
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
            // Only a source the server can answer for ever had a server reply.
            candidate: self
                .candidate
                .filter(|_| music::lyrics_wire::source(source).is_some()),
        })
    }
}

/// One stored answer read from its json, limited to the sources in `known`.
fn read(value: &str, known: &[&'static str]) -> Option<Stored> {
    let kept: Kept = serde_json::from_str(value)
        .inspect_err(|_| log::warn!("lyrics: cannot read the cached sheet"))
        .ok()?;
    Some(stored(kept, known))
}

/// What `kept` holds from the sources in `known`, with its revision checked again.
fn stored(kept: Kept, known: &[&'static str]) -> Stored {
    let answered = kept
        .answered
        .iter()
        .filter_map(|source| known.iter().copied().find(|name| name == source))
        .collect();
    let mut hits: Vec<_> = kept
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
    // An older cache or download may still contain the exact source reply. Only a
    // unique match of the entire original hit can recover its index. A validator can
    // also belong to a weaker publication than the sheet we decided to keep.
    if hits.iter().any(|hit| hit.candidate.is_none())
        && let Some(served) = revision.as_ref().and_then(Revision::hits)
        && hits.len().saturating_mul(served.len()) <= 4096
    {
        for held in hits.iter_mut().filter(|hit| hit.candidate.is_none()) {
            let mut matches = served.iter().filter(|hit| *hit == held);
            if let Some(hit) = matches.next()
                && matches.next().is_none()
            {
                held.candidate = hit.candidate;
            }
        }
    }
    Stored {
        backfill: Backfill::default(),
        hits,
        fallback: kept
            .fallback
            .into_iter()
            .filter_map(|held| held.hit(known))
            .collect(),
        answered,
        checked: kept.checked,
        stale: kept.stale,
        changed: kept.changed,
        revision,
    }
}

/// A kept candidate, or none when the stored value is missing, null or malformed.
fn candidate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Candidate>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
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

    use super::{OFFLINE_LIMIT, Online, Sheets, Stale, Target, Unsaved, VERSION, now, read};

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

    const KNOWN: &[&str] = &["Musicat Online", "Kugou"];

    fn store(name: &str) -> Sheets {
        let path = std::env::temp_dir().join(format!(
            "musicat-sheets-test-{name}-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        Sheets::new(storage::Cache::at(path))
    }

    fn request() -> Request {
        Request::from(&LyricsQuery::default())
    }

    fn other_request() -> Request {
        Request::from(&LyricsQuery {
            title: "another".to_owned(),
            ..Default::default()
        })
    }

    fn target(id: music::TrackId) -> Target {
        Target {
            id,
            scope: "scope".to_owned(),
            recording: request(),
        }
    }

    fn unsaved(key: &str, hits: &[LyricsHit], revision: Option<Revision>) -> Unsaved {
        Sheets::unsaved(
            key.to_owned(),
            hits,
            KNOWN,
            Online {
                checked: 7,
                stale: None,
                revision,
                changed: 5,
            },
        )
    }

    fn provider(id: &str) -> music::TrackId {
        music::TrackId::Provider(id.to_owned())
    }

    fn hits(sheets: &Sheets, key: &str) -> Vec<LyricsHit> {
        let value = sheets.cache.lyrics(key, VERSION).unwrap().unwrap();
        read(&value, KNOWN).unwrap().hits
    }

    /// Only a sheet holding a revision of exactly its target's request, for a track that is
    /// neither a file nor a station, is offered to the scan, in key order, past rows whose
    /// target cannot be read, and the scan ends so its caller can start over.
    #[test]
    fn the_scan_offers_only_sheets_with_a_matching_revision() {
        let sheets = store("scan");
        let revision = revision(&sheet());
        let local = music::TrackId::Local(std::path::PathBuf::from("song.flac"));
        let station = music::TrackId::Station("radio".to_owned());
        let mismatched = Target {
            recording: other_request(),
            ..target(provider("m"))
        };
        sheets
            .keep(vec![
                unsaved("d", &[sheet()], Some(revision.clone())).target(target(provider("d"))),
                unsaved("b", &[sheet()], Some(revision.clone())).target(target(provider("b"))),
                unsaved("c", &[sheet()], None).target(target(provider("c"))),
                unsaved("e", &[sheet()], Some(revision.clone())).target(mismatched),
                unsaved("f", &[sheet()], Some(revision.clone())).target(target(local)),
                unsaved("g", &[sheet()], Some(revision.clone())).target(target(station)),
                unsaved("h", &[sheet()], Some(revision.clone())).target(Target {
                    scope: String::new(),
                    ..target(provider("h"))
                }),
                unsaved("i", &[sheet()], Some(revision.clone())),
            ])
            .unwrap();
        sheets
            .cache
            .write_lyrics(
                VERSION,
                [("a".into(), 1, "{}".into(), Some("{".into()))],
                [],
                10,
            )
            .unwrap();
        sheets
            .cache
            .write_lyrics(
                VERSION,
                [("bb".into(), 1, "{}".into(), Some(r#"{"id":"x"}"#.into()))],
                [],
                10,
            )
            .unwrap();
        let mut seen = Vec::new();
        let mut after = String::new();
        while let Some((key, found)) = sheets.scan(&after) {
            assert_eq!(found.recording, request());
            assert_eq!(found.id, provider(&key));
            seen.push(key.clone());
            after = key;
        }
        assert_eq!(seen, ["b", "d"]);
        assert!(sheets.scan("").is_some(), "wraps to the start");
        // a later plain save of the same sheet takes it out of the scan
        let mut late = unsaved("b", &[sheet()], Some(revision));
        late.kept.stored = now() + 10;
        sheets.keep(vec![late]).unwrap();
        assert_eq!(sheets.scan("").map(|(key, _)| key).as_deref(), Some("d"));
    }

    /// A refresh replaces a sheet still stored before it was made, but never the one a lookup
    /// saved since, and never brings back a sheet that went.
    #[test]
    fn a_refresh_never_overwrites_a_later_save_or_restores_a_sheet() {
        let sheets = store("refresh");
        let then = now() - 100;
        let mut old = unsaved("k", &[sheet()], None);
        old.kept.stored = then;
        sheets.keep(vec![old]).unwrap();
        let newer = LyricsHit {
            lyrics: lyrics::plain("new"),
            ..sheet()
        };
        let revision = revision(&newer);
        let refreshed = unsaved("k", std::slice::from_ref(&newer), Some(revision.clone()))
            .target(target(provider("k")))
            .refresh();
        assert_eq!(sheets.keep(vec![refreshed]).unwrap(), 1);
        assert_eq!(hits(&sheets, "k"), std::slice::from_ref(&newer));
        assert!(sheets.scan("").is_some());
        let stored: i64 = sheets
            .cache
            .open()
            .unwrap()
            .query_row("SELECT stored FROM lyrics WHERE key = 'k'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored as u64, then, "a refresh keeps the stored time");

        // a lookup saves while a refresh is under way
        let late = unsaved("k", std::slice::from_ref(&newer), Some(revision.clone())).refresh();
        let foreground = unsaved("k", &[sheet()], None);
        sheets.keep(vec![foreground]).unwrap();
        assert_eq!(sheets.keep(vec![late]).unwrap(), 0);
        assert_eq!(hits(&sheets, "k"), [sheet()]);

        // a refresh of a sheet nobody stored writes nothing
        let gone = unsaved("gone", &[newer], Some(revision)).refresh();
        assert_eq!(sheets.keep(vec![gone]).unwrap(), 0);
        assert!(sheets.cache.lyrics("gone", VERSION).unwrap().is_none());
    }

    /// A downloaded track's copy keeps every hit, clock and its revision, and reads back only
    /// for exactly the request it was kept for, in any build.
    #[test]
    fn a_downloaded_sheet_reads_back_only_for_its_own_request() {
        let revision = revision(&sheet());
        let stale = Stale {
            recording: request(),
            at: 45,
            repeated: true,
        };
        let mut kept = unsaved("k", &[sheet()], Some(revision.clone()));
        kept.kept.stale = Some(stale.clone());
        let value = kept.offline(request()).unwrap();
        let stored = Sheets::offline(&value, &request(), KNOWN).unwrap();
        assert_eq!(stored.hits, [sheet()]);
        assert_eq!(stored.answered, KNOWN);
        assert_eq!((stored.checked, stored.changed), (7, 5));
        assert_eq!(stored.stale, Some(stale));
        assert_eq!(stored.revision, Some(revision.clone()));
        // only the sources still known
        assert!(
            Sheets::offline(&value, &request(), &["Musicat Online"])
                .unwrap()
                .hits
                .is_empty()
        );

        assert!(Sheets::offline(&value, &other_request(), KNOWN).is_none());
        let mut row: serde_json::Value = serde_json::from_str(&value).unwrap();
        row["version"] = serde_json::json!(VERSION + 1);
        assert!(Sheets::offline(&row.to_string(), &request(), KNOWN).is_none());
        assert!(Sheets::offline(&value[..value.len() / 2], &request(), KNOWN).is_none());
        assert!(Sheets::offline("[]", &request(), KNOWN).is_none());
        let huge = value.clone() + &" ".repeat(OFFLINE_LIMIT + 1 - value.len());
        assert!(Sheets::offline(&huge, &request(), KNOWN).is_none());

        // a damaged revision costs only itself
        let mut row: serde_json::Value = serde_json::from_str(&value).unwrap();
        row["sheet"]["revision"] = serde_json::json!("damaged");
        let stored = Sheets::offline(&row.to_string(), &request(), KNOWN).unwrap();
        assert!(stored.revision.is_none());
        assert_eq!(stored.hits, [sheet()]);

        // a revision of another recording is never kept or read back
        assert!(
            unsaved("k", &[sheet()], Some(revision))
                .offline(other_request())
                .is_none()
        );
        let mut row: serde_json::Value = serde_json::from_str(&value).unwrap();
        row["recording"] = serde_json::to_value(other_request()).unwrap();
        assert!(Sheets::offline(&row.to_string(), &other_request(), KNOWN).is_none());

        // a copy without a revision is fine
        let plain = unsaved("k", &[sheet()], None).offline(request()).unwrap();
        assert_eq!(
            Sheets::offline(&plain, &request(), KNOWN).unwrap().hits,
            [sheet()]
        );
    }

    /// Promoting a downloaded copy into the cache leaves the good sheet already there alone
    /// when the copy is damaged.
    #[test]
    fn a_damaged_download_never_replaces_a_good_sheet() {
        let sheets = store("promote");
        let revision = revision(&sheet());
        let value = unsaved("k", &[sheet()], Some(revision))
            .offline(request())
            .unwrap();
        let good = Sheets::offline(&value, &request(), KNOWN).unwrap();
        let promoted = Sheets::unsaved(
            "k".to_owned(),
            &good.hits,
            &good.answered,
            Online {
                checked: good.checked,
                stale: good.stale,
                revision: good.revision,
                changed: good.changed,
            },
        );
        sheets.keep(vec![promoted]).unwrap();
        for damaged in [&value[..value.len() - 3], "{\"version\":7}", ""] {
            assert!(Sheets::offline(damaged, &request(), KNOWN).is_none());
        }
        let stored = read(&sheets.cache.lyrics("k", VERSION).unwrap().unwrap(), KNOWN).unwrap();
        assert_eq!(stored.hits, [sheet()]);
        assert!(stored.revision.is_some());
    }

    #[test]
    fn a_rounded_duration_keeps_the_sheet_but_not_a_check_for_a_different_request() {
        let at = |seconds| {
            Request::from(&LyricsQuery {
                title: "Song".into(),
                duration: std::time::Duration::from_secs(seconds),
                ..Default::default()
            })
        };
        let value = unsaved("key", &[sheet()], None).offline(at(180)).unwrap();
        let kept = Sheets::offline(&value, &at(181), KNOWN).unwrap();
        assert_eq!(kept.hits, [sheet()]);
        assert!(!kept.answered.contains(&music::lyrics_wire::ONLINE));
        assert!(Sheets::offline(&value, &at(185), KNOWN).is_none());
    }

    /// A candidate survives storage. Legacy copies can recover it from an exact reply.
    #[test]
    fn a_candidate_is_kept_with_its_sheet_and_older_rows_still_read() {
        let revision = revision(&sheet());
        let bound = revision.hits().unwrap().remove(0);
        let candidate = bound.candidate.expect("a served sheet is bound");
        let candidate_of = |hits: &[LyricsHit]| hits[0].candidate;

        let value = saved(Some(revision.clone()));
        assert!(
            !value.contains("candidate"),
            "an unbound sheet writes nothing"
        );
        let row = serde_json::to_string(
            &unsaved("k", std::slice::from_ref(&bound), Some(revision.clone())).kept,
        )
        .unwrap();
        let cached = read(&row, KNOWN).unwrap();
        assert_eq!(cached.hits, [sheet()]);
        assert_eq!(candidate_of(&cached.hits), Some(candidate));

        let download = unsaved("k", std::slice::from_ref(&bound), Some(revision))
            .offline(request())
            .unwrap();
        let offline = Sheets::offline(&download, &request(), KNOWN).unwrap();
        assert_eq!(candidate_of(&offline.hits), Some(candidate));

        // Bind legacy rows and downloads only to the exact sheet.
        let mut older: serde_json::Value = serde_json::from_str(&row).unwrap();
        older["hits"][0]
            .as_object_mut()
            .unwrap()
            .remove("candidate");
        let older = read(&older.to_string(), KNOWN).unwrap();
        assert_eq!(older.hits, [sheet()]);
        assert_eq!(candidate_of(&older.hits), Some(candidate));
        let mut different = sheet();
        different.writers.clear();
        let value = saved(Some(self::revision(&different)));
        assert_eq!(candidate_of(&read(&value, KNOWN).unwrap().hits), None);
        assert_eq!(candidate_of(&read(&saved(None), KNOWN).unwrap().hits), None);
        let mut copy: serde_json::Value = serde_json::from_str(&download).unwrap();
        copy["sheet"]["hits"][0]
            .as_object_mut()
            .unwrap()
            .remove("candidate");
        let copy = Sheets::offline(&copy.to_string(), &request(), KNOWN).unwrap();
        assert_eq!(candidate_of(&copy.hits), Some(candidate));

        // a damaged candidate is dropped, never the sheet
        for shape in [
            serde_json::Value::Null,
            serde_json::json!("text"),
            serde_json::json!({"revision": "zz", "index": 0}),
            serde_json::json!({"revision": "ab".repeat(32), "index": 70_000}),
            serde_json::json!({"revision": "AB".repeat(32), "index": 0}),
            serde_json::json!({"revision": "ab".repeat(32), "index": 0, "extra": 1}),
        ] {
            let mut damaged: serde_json::Value = serde_json::from_str(&row).unwrap();
            damaged["hits"][0]["candidate"] = shape;
            let stored = read(&damaged.to_string(), KNOWN).unwrap();
            assert_eq!(stored.hits, [sheet()]);
            assert_eq!(candidate_of(&stored.hits), Some(candidate));
        }

        // a source no server answers for never had a server reply
        let local = LyricsHit {
            source: "Local",
            ..bound
        };
        let row =
            serde_json::to_string(&unsaved("k", std::slice::from_ref(&local), None).kept).unwrap();
        let stored = read(&row, &["Local"]).unwrap();
        assert_eq!(candidate_of(&stored.hits), None);
    }
}
