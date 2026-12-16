//! The import tables of `state.sqlite`: each job, and each entry with the recording exactly as
//! its source gave it. Every function blocks, so callers run them on a blocking thread.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError, RwLock};

use anyhow::{Context as _, Result, bail};
use logic::matching::{Candidate, Doubt, Memory};
use music::import::{
    Completeness, Isrc, ListKind, SourceKey, SourceKind, SourceRecording, SourceRef,
};
use music::{Track, TrackId};
use rusqlite::{OptionalExtension as _, params};
use storage::Database;

use super::review::Decision;
use super::update::Kept;
use super::{Counts, Entry, EntryOutcome, Failure, Job, Phase};

/// The phases a job is still under way in, as stored.
const UNDER_WAY: &str = "('retrieving', 'matching', 'saving')";
/// The phases of a job that made its playlist and ended, as stored.
const ENDED: &str = "('done', 'needs-attention', 'stopped')";
/// The phases of a job that is over, however it ended, as stored.
const ENDED_OR_FAILED: &str = "('done', 'needs-attention', 'stopped', 'failed')";
/// Which jobs [`latest`] chooses among for `scope` (`?1`) and `playlist` (`?2`): those that made
/// it, but for one that failed or was stopped before it saved any entries.
const LATEST: &str = "scope = ?1 AND playlist_id = ?2 AND created = 1
    AND NOT (phase IN ('failed', 'stopped') AND NOT EXISTS
        (SELECT 1 FROM import_entries entries WHERE entries.job = jobs.id))";
/// The outcomes of entries left for the listener, as stored.
const UNSETTLED: &str = "('\"ambiguous\"', '\"unresolved\"')";
/// How `import_decisions.verdict` stores a confirmed pick; a rejected one is `0`.
const CONFIRMED: i64 = 1;
/// The field of a remembered decision's JSON that holds the ISRC of the recording it was made
/// for.
const DECIDED_FOR: &str = "decided_for_isrc";

/// Held for reading by every write of an import and for writing by [`forget`], so a save still on
/// its way when an account is removed finishes before its rows go, or is refused.
static WRITES: RwLock<()> = RwLock::new(());
/// The write generation each account was let in under, by account. [`forget`] takes an account
/// out, so every save made under its old generation is refused, even once it signs in again.
static ADMITTED: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
/// The last write generation handed out.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// How many removals of each account's imports were asked for and have not run yet, by account.
/// A save, and the read of the jobs an account left, waits until none is left for its account.
static PURGING: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
/// Woken whenever a removal in [`PURGING`] runs or is dropped.
static PURGED: Condvar = Condvar::new();

/// An account whose imports may be saved, as it was let in by [`admit`]. A save made with it is
/// refused once the account's imports were removed, also after the account signs in again. It
/// reads as the account's scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Admitted {
    scope: String,
    generation: u64,
}

/// What an earlier import of a list left to update: when it started and the playlists made for
/// each part by it and the imports it updated, by part, latest first within a part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Earlier {
    pub at: i64,
    pub playlists: Vec<(u32, String)>,
}

/// The latest import into a playlist that is over, as [`latest`] finds it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Latest {
    pub id: String,
    pub source: SourceRef,
    pub phase: Phase,
    /// Whether the listener dismissed the notice that the import was stopped.
    pub dismissed: bool,
}

/// A removal of every import of one account, asked for by [`forget`] and run with
/// [`Purge::run`] on a blocking thread. Until it has run or is dropped, saves of the account and
/// the read of its jobs wait for it.
pub(super) struct Purge {
    database: Database,
    scope: String,
}

/// The jobs of `scope` still under way, oldest first, once a removal of them asked for has run.
pub(super) fn jobs(database: &Database, scope: &str) -> Result<Vec<Job>> {
    settled(scope);
    read_jobs(
        &database.open()?,
        &format!("scope = ?1 AND phase IN {UNDER_WAY} ORDER BY started_at, rowid"),
        [scope],
    )
}

/// The jobs `filter`, the rest of a `WHERE` clause over `import_jobs` that `params` fill, picks
/// out. A job whose source cannot be read is left out. Each comes back counting the entries it
/// keeps and those written, so a job carried on or read back at launch shows how far it got
/// from its first frame rather than reading as a list still being read until its run counts
/// them again. The rest of its counts wait for the run.
fn read_jobs(
    connection: &rusqlite::Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Job>> {
    let mut statement = connection.prepare(&format!(
        "SELECT id, source, name, artwork, expected, completeness, part, playlist_id, created,
                phase, halt, started_at, COALESCE(batch, id), refresh, revisit, stop_asked,
                create_sent,
                (SELECT COUNT(*) FROM import_entries kept WHERE kept.job = import_jobs.id),
                (SELECT COUNT(*) FROM import_entries kept
                 WHERE kept.job = import_jobs.id AND kept.written = 1)
         FROM import_jobs WHERE {filter}"
    ))?;
    let rows = statement
        .query_map(params, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<u32>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, u32>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, i64>(11)?,
                (
                    row.get::<_, String>(12)?,
                    row.get::<_, bool>(13)?,
                    row.get::<_, bool>(14)?,
                    row.get::<_, bool>(15)?,
                    row.get::<_, bool>(16)?,
                ),
                (row.get::<_, u32>(17)?, row.get::<_, u32>(18)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(
                id,
                source,
                name,
                artwork,
                expected,
                completeness,
                part,
                playlist,
                created,
                phase,
                halt,
                started_at,
                (batch, refresh, revisit, stop_asked, create_sent),
                (entries, written),
            )| {
                let source: SourceRef = serde_json::from_str(&source)
                    .inspect_err(|error| log::warn!("imports: a saved job cannot be read: {error}"))
                    .ok()?;
                Some(Job {
                    id,
                    batch,
                    refresh,
                    source,
                    name,
                    artwork,
                    expected,
                    completeness: serde_json::from_str(&completeness)
                        .unwrap_or(Completeness::Unknown),
                    part,
                    playlist,
                    created,
                    create_sent,
                    phase: Phase::read(&phase)?,
                    failure: halt.as_deref().and_then(Failure::read),
                    started_at,
                    counts: Counts {
                        entries,
                        written,
                        ..Counts::default()
                    },
                    revisit,
                    stop_asked,
                })
            },
        )
        .collect())
}

/// Saves the job as it is now. A job that ended because the listener deleted its playlist stays
/// so: a save its run began before the deletion was confirmed, still on its way, never brings
/// it back to a phase that is under way.
pub(super) fn save_job(database: &Database, scope: &Admitted, job: &Job) -> Result<()> {
    guarded(scope, || write_job(&database.open()?, scope, job))
}

fn write_job(connection: &rusqlite::Connection, scope: &str, job: &Job) -> Result<()> {
    let source = serde_json::to_string(&job.source).context("cannot write an import source")?;
    let completeness =
        serde_json::to_string(&job.completeness).context("cannot write an import's reach")?;
    connection.execute(
        "INSERT INTO import_jobs (id, scope, source_kind, source_id, list_kind, source, name,
             artwork, expected, completeness, part, playlist_id, created, phase, halt, matcher,
             started_at, updated_at, batch, refresh, revisit, stop_asked, create_sent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17,
             ?18, ?19, ?20, ?21, ?22)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, artwork = excluded.artwork,
             expected = excluded.expected, completeness = excluded.completeness,
             created = excluded.created, phase = excluded.phase, halt = excluded.halt,
             updated_at = excluded.updated_at, revisit = excluded.revisit,
             stop_asked = MAX(stop_asked, excluded.stop_asked),
             create_sent = MAX(create_sent, excluded.create_sent)
         WHERE NOT (import_jobs.phase = 'failed' AND import_jobs.halt IS 'gone')",
        params![
            job.id,
            scope,
            job.source.kind.key(),
            job.source.id,
            list_key(job.source.list),
            source,
            job.name,
            job.artwork,
            job.expected,
            completeness,
            job.part,
            job.playlist,
            job.created,
            job.phase.key(),
            job.failure.map(Failure::key),
            job.started_at,
            super::now(),
            job.batch,
            job.refresh,
            job.revisit,
            job.stop_asked,
            job.create_sent,
        ],
    )?;
    Ok(())
}

/// Keeps that the listener pressed Stop on the job `id`, which no later save of the job takes
/// back, so the job is settled as stopped when it is read back rather than carried on.
pub(super) fn ask_stop(database: &Database, scope: &Admitted, id: &str) -> Result<()> {
    guarded(scope, || {
        database.open()?.execute(
            "UPDATE import_jobs SET stop_asked = 1 WHERE id = ?1 AND scope = ?2",
            params![id, &**scope],
        )?;
        Ok(())
    })
}

/// Saves each job of one import with the entries a read of its list gave it, replacing any it
/// had, in one transaction: every part of a list read once is on disk whole or not at all. A
/// part after the first that has ended meanwhile, as one the listener stopped, is left as it is.
/// Answers the ids of the jobs it saved.
pub(super) fn save_parts(
    database: &Database,
    scope: &Admitted,
    parts: &[(Job, Vec<Entry>)],
) -> Result<Vec<String>> {
    guarded(scope, || {
        let mut connection = database.open()?;
        let transaction = connection.transaction()?;
        let mut saved = Vec::with_capacity(parts.len());
        for (index, (job, entries)) in parts.iter().enumerate() {
            let ended = transaction
                .query_row(
                    &format!(
                        "SELECT 1 FROM import_jobs WHERE id = ?1
                         AND phase IN {ENDED_OR_FAILED}"
                    ),
                    [&job.id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if index > 0 && ended {
                continue;
            }
            transaction.execute("DELETE FROM import_entries WHERE job = ?1", [&job.id])?;
            transaction.execute("DELETE FROM import_alternatives WHERE job = ?1", [&job.id])?;
            write_entries(&transaction, &job.id, entries)?;
            write_job(&transaction, scope, job)?;
            saved.push(job.id.clone());
        }
        transaction.commit()?;
        Ok(saved)
    })
}

/// Saves what changed about `entries` of `job`, in one transaction.
pub(super) fn save_entries(
    database: &Database,
    scope: &Admitted,
    job: &str,
    entries: &[Entry],
) -> Result<()> {
    guarded(scope, || {
        let mut connection = database.open()?;
        let transaction = connection.transaction()?;
        write_entries(&transaction, job, entries)?;
        transaction.commit()?;
        Ok(())
    })
}

/// The job's entries in source order, each with the candidates kept for it.
pub(super) fn entries(database: &Database, job: &str) -> Result<Vec<Entry>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT position, original, outcome, pick, written, doubts, matcher, looked
         FROM import_entries WHERE job = ?1 ORDER BY position",
    )?;
    let rows = statement
        .query_map([job], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, Option<String>>(5)?,
                (row.get::<_, Option<u32>>(6)?, row.get::<_, Option<u32>>(7)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut alternatives = alternatives(&connection, job)?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(position, original, outcome, pick, written, doubts, (matcher, looked))| {
                let original: SourceRecording = serde_json::from_str(&original)
                    .inspect_err(|error| {
                        log::warn!("imports: a saved entry cannot be read: {error}")
                    })
                    .ok()?;
                Some(Entry {
                    position,
                    original,
                    outcome: serde_json::from_str(&outcome).unwrap_or(EntryOutcome::Pending),
                    pick: pick.and_then(|pick| serde_json::from_str::<Track>(&pick).ok()),
                    written,
                    doubts: doubts
                        .and_then(|doubts| serde_json::from_str::<Vec<Doubt>>(&doubts).ok())
                        .unwrap_or_default(),
                    alternatives: alternatives.remove(&position).unwrap_or_default(),
                    matcher,
                    looked,
                })
            },
        )
        .collect())
}

/// Saves what the matcher decided for `entry`, with the candidates kept for it, in one
/// transaction, so a decision is on disk whole or not at all.
pub(super) fn save_outcome(
    database: &Database,
    scope: &Admitted,
    job: &str,
    entry: &Entry,
) -> Result<()> {
    guarded(scope, || write_outcome(database, job, entry))
}

fn write_outcome(database: &Database, job: &str, entry: &Entry) -> Result<()> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    write_entries(&transaction, job, std::slice::from_ref(entry))?;
    transaction.execute(
        "DELETE FROM import_alternatives WHERE job = ?1 AND position = ?2",
        params![job, entry.position],
    )?;
    for (rank, candidate) in entry.alternatives.iter().enumerate() {
        let track = serde_json::to_string(candidate).context("cannot write a candidate")?;
        transaction.execute(
            "INSERT INTO import_alternatives (job, position, rank, track) VALUES (?1, ?2, ?3, ?4)",
            params![job, entry.position, rank as u32, track],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// What the listener decided for recordings of `scope`'s imports before: the picks they
/// confirmed and the songs they rejected, by the recording's key. Each row's `track` is a
/// matcher candidate as JSON, with the ISRC of the recording it was decided for beside the
/// candidate's own fields when that recording had one; a row written before that reads as a
/// decision for a recording whose ISRC is not known.
pub(super) fn memory(database: &Database, scope: &str) -> Result<Memory> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT source_key, track_id, verdict, track FROM import_decisions
         WHERE scope = ?1 ORDER BY decided_at",
    )?;
    let rows = statement
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut memory = Memory::default();
    for (key, id, verdict, track) in rows {
        let Some(key) = SourceKey::read(&key) else {
            log::warn!("imports: a remembered decision has a key that cannot be read");
            continue;
        };
        match verdict {
            CONFIRMED => match decided(&track) {
                Ok((pick, isrc)) => memory.confirm_for(key, pick, isrc),
                Err(error) => log::warn!("imports: a remembered pick cannot be read: {error}"),
            },
            _ => memory.reject(key, TrackId::from(id.as_str())),
        }
    }
    Ok(memory)
}

/// The keys of every recording of `scope`'s imports whose second look ran to its end under
/// `matcher`, so an update or a later import of the same recording does not look again.
pub(super) fn looked(database: &Database, scope: &str, matcher: u32) -> Result<HashSet<SourceKey>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT import_entries.original FROM import_entries
         JOIN import_jobs ON import_jobs.id = import_entries.job
         WHERE import_jobs.scope = ?1 AND import_entries.looked = ?2",
    )?;
    let originals = statement
        .query_map(params![scope, matcher], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(originals
        .iter()
        .filter_map(|original| serde_json::from_str::<SourceRecording>(original).ok())
        .flat_map(|original| reached_keys(&original))
        .collect())
}

/// The keys a look at `original` stands for in a later run: a recording with an id only its id,
/// so a recording without one sharing its ISRC or its title still gets a look of its own, as it
/// would in the same run; one without an id every key it has.
pub(super) fn reached_keys(original: &SourceRecording) -> Vec<SourceKey> {
    let keys = original.keys();
    match original.id {
        Some(_) => keys
            .into_iter()
            .filter(|key| matches!(key, SourceKey::Id { .. }))
            .collect(),
        None => keys,
    }
}

/// Sends the entries of `scope`'s finished import into `playlist` that the listener still has
/// to look at back to the matcher when they were decided under a matcher older than `matcher`,
/// and the jobs they belong to back to matching, marked as a second look that ends without a
/// toast of its own. Answers the ids of the jobs reopened.
pub(super) fn reopen(
    database: &Database,
    scope: &Admitted,
    matcher: u32,
    playlist: &str,
) -> Result<Vec<String>> {
    guarded(scope, || reopen_in(database, scope, matcher, playlist))
}

fn reopen_in(
    database: &Database,
    scope: &str,
    matcher: u32,
    playlist: &str,
) -> Result<Vec<String>> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    let stale =
        format!("outcome IN {UNSETTLED} AND written = 0 AND (matcher IS NULL OR matcher < ?2)");
    let jobs: Vec<String> = {
        let mut statement = transaction.prepare(&format!(
            "SELECT id FROM import_jobs WHERE scope = ?1 AND created = 1 AND phase IN {ENDED}
                 AND phase != 'stopped' AND playlist_id = ?3
                 AND EXISTS (SELECT 1 FROM import_entries WHERE job = import_jobs.id AND {stale})"
        ))?;
        statement
            .query_map(params![scope, matcher, playlist], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    for job in &jobs {
        transaction.execute(
            &format!(
                "DELETE FROM import_alternatives WHERE job = ?1 AND position IN
                     (SELECT position FROM import_entries WHERE job = ?1 AND {stale})"
            ),
            params![job, matcher],
        )?;
        transaction.execute(
            &format!(
                "UPDATE import_entries SET outcome = '\"pending\"', pick = NULL, doubts = NULL,
                     matcher = NULL WHERE job = ?1 AND {stale}"
            ),
            params![job, matcher],
        )?;
        transaction.execute(
            "UPDATE import_jobs SET phase = 'matching', halt = NULL, revisit = 1, stop_asked = 0,
                 updated_at = ?2
             WHERE id = ?1",
            params![job, super::now()],
        )?;
    }
    transaction.commit()?;
    Ok(jobs)
}

/// The latest import of the same list in `scope` whose first part made a playlist and ended,
/// failed ones included, since a playlist a failed import made holds what it put in, with the
/// playlists every import into that first playlist made for each part, so a part an update did
/// not reach keeps its playlist for the next one.
pub(super) fn earlier(
    database: &Database,
    scope: &str,
    kind: SourceKind,
    id: &str,
) -> Result<Option<Earlier>> {
    let connection = database.open()?;
    let latest: Option<(String, i64)> = connection
        .query_row(
            &format!(
                "SELECT playlist_id, started_at FROM import_jobs
                 WHERE scope = ?1 AND source_kind = ?2 AND source_id = ?3 AND created = 1
                     AND part = 1 AND phase IN {ENDED_OR_FAILED}
                 ORDER BY started_at DESC, rowid DESC LIMIT 1"
            ),
            params![scope, kind.key(), id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((first, at)) = latest else {
        return Ok(None);
    };
    Ok(Some(Earlier {
        at,
        playlists: lineage(&connection, scope, &first, None)?,
    }))
}

/// The first playlist of the latest import of the same list in `scope` that is still under way,
/// made yet or not, so the dialog offers it rather than a second import of the list. A second
/// look at an import that ended does not count.
pub(super) fn under_way(
    database: &Database,
    scope: &str,
    kind: SourceKind,
    id: &str,
) -> Result<Option<String>> {
    let connection = database.open()?;
    Ok(connection
        .query_row(
            &format!(
                "SELECT first.playlist_id FROM import_jobs job
                 JOIN import_jobs first ON first.scope = job.scope
                     AND COALESCE(first.batch, first.id) = COALESCE(job.batch, job.id)
                     AND first.part = 1
                 WHERE job.scope = ?1 AND job.source_kind = ?2 AND job.source_id = ?3
                     AND job.phase NOT IN {ENDED_OR_FAILED} AND job.revisit = 0
                 ORDER BY job.started_at DESC, job.rowid DESC LIMIT 1"
            ),
            params![scope, kind.key(), id],
            |row| row.get(0),
        )
        .optional()?)
}

/// The playlists, by part and latest first within a part, of the imports an update brings up to
/// date: every import other than the update's own `batch` into the first playlist of the latest
/// one that filled `playlist` as its part `part`, a part still under way included.
pub(super) fn earlier_parts(
    database: &Database,
    scope: &str,
    playlist: &str,
    part: u32,
    batch: &str,
) -> Result<Vec<(u32, String)>> {
    let connection = database.open()?;
    let first: Option<String> = connection
        .query_row(
            "SELECT first.playlist_id FROM import_jobs job
             JOIN import_jobs first ON first.scope = job.scope
                 AND COALESCE(first.batch, first.id) = COALESCE(job.batch, job.id)
             WHERE job.scope = ?1 AND job.playlist_id = ?2 AND job.part = ?3
                 AND job.created = 1 AND COALESCE(job.batch, job.id) != ?4
                 AND first.part = 1 AND first.created = 1
             ORDER BY job.started_at DESC, job.rowid DESC LIMIT 1",
            params![scope, playlist, part, batch],
            |row| row.get(0),
        )
        .optional()?;
    match first {
        Some(first) => lineage(&connection, scope, &first, Some(batch)),
        None => Ok(Vec::new()),
    }
}

/// The parts of the import `batch` that are kept, under way or over.
pub(super) fn parts_in(database: &Database, scope: &str, batch: &str) -> Result<Vec<u32>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT part FROM import_jobs WHERE scope = ?1 AND COALESCE(batch, id) = ?2 ORDER BY part",
    )?;
    let parts = statement
        .query_map(params![scope, batch], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(parts)
}

/// The songs jobs other than `job` put into `playlist`, or decided to put in, each with the row it
/// came from, so an update leaves out what the listener has since taken out and never matches a
/// row an earlier import decided again.
pub(super) fn kept_before(database: &Database, playlist: &str, job: &str) -> Result<Vec<Kept>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT entries.original, entries.pick, entries.written, entries.outcome
         FROM import_entries entries
         JOIN import_jobs jobs ON jobs.id = entries.job
         WHERE jobs.playlist_id = ?1 AND jobs.id != ?2 AND entries.pick IS NOT NULL",
    )?;
    let rows = statement
        .query_map(params![playlist, job], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(original, pick, written, outcome)| {
            let outcome = serde_json::from_str::<EntryOutcome>(&outcome).ok()?;
            // only a song that went in, or was to go in, says anything of the row
            let going = matches!(outcome, EntryOutcome::Confident | EntryOutcome::Earlier);
            if !written && !going {
                return None;
            }
            let pick = serde_json::from_str::<Track>(&pick).ok()?;
            pick.id.as_ref()?;
            Some(Kept {
                original: serde_json::from_str(&original).ok()?,
                pick,
                written,
            })
        })
        .collect())
}

/// The latest import of `scope` into `playlist` that made it, with its source and how it ended,
/// as long as it is over, or `None` while it runs or when there is none. An update that failed
/// or was stopped before it saved any entries is passed over, so the import before it keeps its
/// songs to review. Its entries are read with [`entries`].
pub(super) fn latest(database: &Database, scope: &str, playlist: &str) -> Result<Option<Latest>> {
    let connection = database.open()?;
    let latest = connection
        .query_row(
            &format!(
                "SELECT id, source, phase, stop_dismissed FROM import_jobs jobs
                 WHERE {LATEST} ORDER BY started_at DESC, rowid DESC LIMIT 1"
            ),
            params![scope, playlist],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((id, source, phase, dismissed)) = latest else {
        return Ok(None);
    };
    let Some(phase @ (Phase::Done | Phase::NeedsAttention | Phase::Stopped)) = Phase::read(&phase)
    else {
        return Ok(None);
    };
    let source: SourceRef =
        serde_json::from_str(&source).context("cannot read an import source")?;
    Ok(Some(Latest {
        id,
        source,
        phase,
        dismissed,
    }))
}

/// Carries on the import of `scope` into `playlist` the listener stopped, when it is the latest
/// one into it, as [`latest`] finds it: the job goes back to matching from where it stopped,
/// with its Stop cleared and its notice no longer dismissed, so a later Stop shows it again. Its
/// entries are left as they are: what went in stays written, what was decided keeps its
/// decision, and the rows never reached stay pending for the run. Answers the job carried on,
/// read back in the same transaction, so it is carried on only when it can also be run: a job
/// that cannot be read back stays stopped.
pub(super) fn resume(database: &Database, scope: &Admitted, playlist: &str) -> Result<Option<Job>> {
    guarded(scope, || resume_in(database, scope, playlist))
}

fn resume_in(database: &Database, scope: &str, playlist: &str) -> Result<Option<Job>> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    let latest: Option<(String, String)> = transaction
        .query_row(
            &format!(
                "SELECT id, phase FROM import_jobs jobs
                 WHERE {LATEST} ORDER BY started_at DESC, rowid DESC LIMIT 1"
            ),
            params![scope, playlist],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((job, _)) = latest.filter(|(_, phase)| phase == Phase::Stopped.key()) else {
        return Ok(None);
    };
    transaction.execute(
        "UPDATE import_jobs SET phase = 'matching', halt = NULL, revisit = 0, stop_asked = 0,
             stop_dismissed = 0, updated_at = ?2
         WHERE id = ?1",
        params![job, super::now()],
    )?;
    // dropping the transaction unread rolls the job back to stopped
    let Some(carried) = read_jobs(&transaction, "id = ?1", [&job])?.pop() else {
        bail!("cannot read back the import being carried on");
    };
    transaction.commit()?;
    Ok(Some(carried))
}

/// Keeps that the listener dismissed the notice of `scope`'s stopped import `job`, so the
/// playlist's page no longer shows it, also after a restart. A job carried on since is left
/// alone.
pub(super) fn dismiss_stop(database: &Database, scope: &Admitted, job: &str) -> Result<()> {
    guarded(scope, || {
        database.open()?.execute(
            "UPDATE import_jobs SET stop_dismissed = 1
             WHERE id = ?1 AND scope = ?2 AND phase = 'stopped'",
            params![job, &**scope],
        )?;
        Ok(())
    })
}

/// Saves what the listener chose for `entry` of `job` together with the decisions it teaches
/// the matcher, in one transaction, so the entry and what is remembered of it never disagree.
/// Each decision is kept under every key of the recording, replacing an earlier one for the same
/// song.
pub(super) fn resolve(
    database: &Database,
    scope: &Admitted,
    job: &str,
    entry: &Entry,
    decisions: &[Decision],
) -> Result<()> {
    guarded(scope, || resolve_in(database, scope, job, entry, decisions))
}

fn resolve_in(
    database: &Database,
    scope: &str,
    job: &str,
    entry: &Entry,
    decisions: &[Decision],
) -> Result<()> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    write_entries(&transaction, job, std::slice::from_ref(entry))?;
    let keys = entry.original.keys();
    for decision in decisions {
        let Some(id) = decision.candidate.track.id.as_ref() else {
            continue;
        };
        let track = decision_json(&decision.candidate, entry.original.isrc.as_ref())?;
        let verdict = match decision.confirmed {
            true => CONFIRMED,
            false => 0,
        };
        for key in &keys {
            transaction.execute(
                "INSERT INTO import_decisions (scope, source_key, track_id, verdict, track,
                     decided_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (scope, source_key, track_id) DO UPDATE SET
                     verdict = excluded.verdict, track = excluded.track,
                     decided_at = excluded.decided_at",
                params![
                    scope,
                    key.write(),
                    id.to_string(),
                    verdict,
                    track,
                    super::now()
                ],
            )?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// The recordings the listener skipped in imports into `playlist` other than `job`, so an
/// update of the same list leaves them out again.
pub(super) fn skipped_before(
    database: &Database,
    playlist: &str,
    job: &str,
) -> Result<Vec<SourceRecording>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT entries.original FROM import_entries entries
         JOIN import_jobs jobs ON jobs.id = entries.job
         WHERE jobs.playlist_id = ?1 AND jobs.id != ?2 AND entries.outcome = '\"skipped\"'",
    )?;
    let originals = statement
        .query_map(params![playlist, job], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(originals
        .iter()
        .filter_map(|original| serde_json::from_str(original).ok())
        .collect())
}

/// Asks for every import of `scope` to be removed: its jobs, their entries and alternatives, and
/// the decisions remembered for it. A save made under the account's admission so far is refused
/// from now on, and one after it only under a new admission from [`admit`], which waits to write
/// until the returned removal has run.
pub(super) fn forget(database: Database, scope: String) -> Purge {
    if let Some(admitted) = ADMITTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        admitted.remove(&scope);
    }
    *PURGING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .entry(scope.clone())
        .or_default() += 1;
    Purge { database, scope }
}

/// Lets the account `scope` keep imports as it signs in: under the generation it was let in under
/// before, or a new one once its imports were removed. Never waits on the database.
pub(super) fn admit(scope: &str) -> Admitted {
    let mut admitted = ADMITTED.lock().unwrap_or_else(PoisonError::into_inner);
    let generation = *admitted
        .get_or_insert_with(HashMap::new)
        .entry(scope.to_owned())
        .or_insert_with(|| GENERATION.fetch_add(1, Ordering::Relaxed) + 1);
    Admitted {
        scope: scope.to_owned(),
        generation,
    }
}

/// Runs `write` while `scope` is still let in under the generation it holds, keeping its imports
/// from being removed while it runs. Waits first for a removal of the account's imports that was
/// asked for and has not run yet.
fn guarded<T>(scope: &Admitted, write: impl FnOnce() -> Result<T>) -> Result<T> {
    settled(&scope.scope);
    let _writes = WRITES.read().unwrap_or_else(PoisonError::into_inner);
    let current = ADMITTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|admitted| admitted.get(&scope.scope).copied());
    if current != Some(scope.generation) {
        bail!("cannot save an import of an account whose imports were removed");
    }
    write()
}

impl Purge {
    /// Removes the account's imports, after every save already under way for it has finished.
    pub(super) fn run(self) -> Result<()> {
        let _writes = WRITES.write().unwrap_or_else(PoisonError::into_inner);
        let mut connection = self.database.open()?;
        let transaction = connection.transaction()?;
        for table in ["import_entries", "import_alternatives"] {
            transaction.execute(
                &format!(
                    "DELETE FROM {table} WHERE job IN (SELECT id FROM import_jobs WHERE scope = ?1)"
                ),
                [&self.scope],
            )?;
        }
        transaction.execute("DELETE FROM import_jobs WHERE scope = ?1", [&self.scope])?;
        transaction.execute(
            "DELETE FROM import_decisions WHERE scope = ?1",
            [&self.scope],
        )?;
        transaction.commit()?;
        Ok(())
    }
}

impl Drop for Purge {
    fn drop(&mut self) {
        let mut purging = PURGING.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(purging) = purging.as_mut()
            && let Some(count) = purging.get_mut(&self.scope)
        {
            *count -= 1;
            if *count == 0 {
                purging.remove(&self.scope);
            }
        }
        PURGED.notify_all();
    }
}

impl Deref for Admitted {
    type Target = str;

    fn deref(&self) -> &str {
        &self.scope
    }
}

/// The playlists made for each part by every import whose first part filled `first`, other
/// than the import `except`: by part, latest first within a part, each once. A part a shorter
/// read left out keeps the playlist an earlier import made for it, and a caller takes the
/// latest one of a part that still exists.
fn lineage(
    connection: &rusqlite::Connection,
    scope: &str,
    first: &str,
    except: Option<&str>,
) -> Result<Vec<(u32, String)>> {
    let mut statement = connection.prepare(
        "SELECT part, playlist_id FROM import_jobs
         WHERE scope = ?1 AND created = 1
             AND (?3 IS NULL OR COALESCE(batch, id) != ?3)
             AND COALESCE(batch, id) IN (SELECT COALESCE(batch, id) FROM import_jobs
                 WHERE scope = ?1 AND part = 1 AND created = 1 AND playlist_id = ?2)
         ORDER BY part, started_at DESC, rowid DESC",
    )?;
    let found: Vec<(u32, String)> = statement
        .query_map(params![scope, first, except], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut playlists: Vec<(u32, String)> = Vec::with_capacity(found.len());
    for playlist in found {
        if !playlists.contains(&playlist) {
            playlists.push(playlist);
        }
    }
    Ok(playlists)
}

fn write_entries(transaction: &rusqlite::Transaction, job: &str, entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let original =
            serde_json::to_string(&entry.original).context("cannot write an imported entry")?;
        let outcome = serde_json::to_string(&entry.outcome).context("cannot write an outcome")?;
        let pick = entry
            .pick
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("cannot write an imported song")?;
        let doubts = match entry.doubts.is_empty() {
            true => None,
            false => Some(serde_json::to_string(&entry.doubts).context("cannot write doubts")?),
        };
        transaction.execute(
            "INSERT INTO import_entries (job, position, original, outcome, pick, doubts, written,
                 matcher, looked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (job, position) DO UPDATE SET original = excluded.original,
                 outcome = excluded.outcome, pick = excluded.pick, doubts = excluded.doubts,
                 written = excluded.written, matcher = excluded.matcher, looked = excluded.looked",
            params![
                job,
                entry.position,
                original,
                outcome,
                pick,
                doubts,
                entry.written,
                entry.matcher,
                entry.looked
            ],
        )?;
    }
    Ok(())
}

/// The candidates kept for each entry of `job`, best first, by position.
fn alternatives(
    connection: &rusqlite::Connection,
    job: &str,
) -> Result<HashMap<u32, Vec<Candidate>>> {
    let mut statement = connection.prepare(
        "SELECT position, track FROM import_alternatives WHERE job = ?1 ORDER BY position, rank",
    )?;
    let rows = statement
        .query_map([job], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut kept: HashMap<u32, Vec<Candidate>> = HashMap::new();
    for (position, track) in rows {
        match serde_json::from_str::<Candidate>(&track) {
            Ok(candidate) => kept.entry(position).or_default().push(candidate),
            Err(error) => log::warn!("imports: a kept candidate cannot be read: {error}"),
        }
    }
    Ok(kept)
}

fn list_key(list: ListKind) -> &'static str {
    match list {
        ListKind::Playlist => "playlist",
        ListKind::Album => "album",
        ListKind::Track => "track",
        ListKind::Likes => "likes",
    }
}

/// Waits until no removal of `scope`'s imports is waiting to run.
fn settled(scope: &str) {
    let purging = PURGING.lock().unwrap_or_else(PoisonError::into_inner);
    let _purging = PURGED
        .wait_while(purging, |purging| {
            purging
                .as_ref()
                .is_some_and(|purging| purging.contains_key(scope))
        })
        .unwrap_or_else(PoisonError::into_inner);
}

/// A remembered decision's `track` column: the candidate as JSON with the ISRC of the
/// recording it was decided for beside its fields, so no column is added for it.
fn decision_json(candidate: &Candidate, isrc: Option<&Isrc>) -> Result<String> {
    let mut value = serde_json::to_value(candidate).context("cannot write a pick")?;
    if let (Some(isrc), Some(fields)) = (isrc, value.as_object_mut()) {
        fields.insert(DECIDED_FOR.to_owned(), serde_json::to_value(isrc)?);
    }
    Ok(value.to_string())
}

/// Reads a remembered decision's `track` column back into its candidate and the ISRC of the
/// recording it was decided for, `None` when that was not known or not kept.
fn decided(track: &str) -> serde_json::Result<(Candidate, Option<Isrc>)> {
    let mut value: serde_json::Value = serde_json::from_str(track)?;
    let isrc = value
        .as_object_mut()
        .and_then(|fields| fields.remove(DECIDED_FOR))
        .and_then(|isrc| serde_json::from_value::<Isrc>(isrc).ok());
    Ok((serde_json::from_value(value)?, isrc))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use logic::matching::Upload;
    use music::import::{Completeness, ListKind, SourceKind, SourceRecording, SourceRef};
    use music::{Track, TrackId};
    use storage::Database;

    use super::*;
    use crate::imports::Counts;

    const SCOPE: &str = "musicat:listener";
    /// An account whose imports a test removes, kept apart since removal holds for the process.
    const LEAVING: &str = "musicat:leaving";

    fn job(id: &str, phase: Phase, created: bool) -> Job {
        Job {
            id: id.to_owned(),
            batch: id.to_owned(),
            refresh: false,
            source: SourceRef {
                kind: SourceKind::YouTubeMusic,
                list: ListKind::Playlist,
                id: "PLroad".to_owned(),
                region: None,
            },
            name: "Road trip".to_owned(),
            artwork: None,
            expected: Some(3),
            completeness: Completeness::Whole,
            part: 1,
            playlist: format!("playlist-of-{id}"),
            created,
            create_sent: created,
            phase,
            failure: None,
            started_at: 1,
            counts: Counts::default(),
            revisit: false,
            stop_asked: false,
        }
    }

    fn entry(position: u32, video: &str, written: bool) -> Entry {
        Entry {
            position,
            original: SourceRecording::new(position, video),
            outcome: EntryOutcome::Confident,
            pick: Some(Track {
                id: Some(TrackId::outside("youtube", video)),
                name: video.to_owned(),
                ..Track::default()
            }),
            written,
            doubts: Vec::new(),
            alternatives: Vec::new(),
            matcher: None,
            looked: None,
        }
    }

    #[test]
    fn a_job_cut_off_while_saving_comes_back_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, &admit(SCOPE), &job("a", Phase::Saving, true)).unwrap();
        save_entries(
            &database,
            &admit(SCOPE),
            "a",
            &[entry(0, "one", false), entry(1, "two", false)],
        )
        .unwrap();
        save_entries(&database, &admit(SCOPE), "a", &[entry(0, "one", true)]).unwrap();

        let resumed = jobs(&database, SCOPE).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].phase, Phase::Saving);
        assert!(resumed[0].created);
        let written: Vec<bool> = entries(&database, "a")
            .unwrap()
            .iter()
            .map(|entry| entry.written)
            .collect();
        assert_eq!(written, [true, false]);
        assert!(jobs(&database, "musicat:someone-else").unwrap().is_empty());
    }

    #[test]
    fn an_import_under_way_or_failed_after_making_its_playlist_is_not_made_twice() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let scope = admit("account:twice");
        let find = || {
            (
                under_way(&database, &scope, SourceKind::YouTubeMusic, "PLroad").unwrap(),
                earlier(&database, &scope, SourceKind::YouTubeMusic, "PLroad")
                    .unwrap()
                    .map(|earlier| earlier.playlists),
            )
        };
        assert_eq!(find(), (None, None));
        // an import still reading the list, its playlist not made yet, is the one to open
        save_job(&database, &scope, &job("a", Phase::Retrieving, false)).unwrap();
        assert_eq!(find(), (Some("playlist-of-a".to_owned()), None));
        // stopped before it made anything, it is neither
        save_job(&database, &scope, &job("a", Phase::Stopped, false)).unwrap();
        assert_eq!(find(), (None, None));
        // the first playlist of an import is the one to open while a later part is under way
        let mut first = job("c", Phase::Done, true);
        first.batch = "batch".to_owned();
        let mut second = job("c2", Phase::Matching, true);
        second.batch = "batch".to_owned();
        second.part = 2;
        save_job(&database, &scope, &first).unwrap();
        save_job(&database, &scope, &second).unwrap();
        assert_eq!(find().0, Some("playlist-of-c".to_owned()));
        // once it failed with its playlist made, that playlist is the one to update
        second.phase = Phase::Failed;
        save_job(&database, &scope, &second).unwrap();
        first.phase = Phase::Failed;
        first.failure = Some(Failure::Changed);
        save_job(&database, &scope, &first).unwrap();
        assert_eq!(
            find(),
            (
                None,
                Some(vec![
                    (1, "playlist-of-c".to_owned()),
                    (2, "playlist-of-c2".to_owned())
                ])
            )
        );
        // a second look at an ended import is not an import under way
        let mut revisit = job("b", Phase::Matching, true);
        revisit.revisit = true;
        revisit.started_at = 2;
        save_job(&database, &scope, &revisit).unwrap();
        assert_eq!(find().0, None);
    }

    #[test]
    fn an_update_finds_the_earlier_import_and_what_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, &admit(LEAVING), &job("a", Phase::Done, true)).unwrap();
        save_entries(
            &database,
            &admit(LEAVING),
            "a",
            &[entry(0, "one", true), entry(1, "two", false)],
        )
        .unwrap();
        // a job that never made its playlist offers nothing to update
        save_job(&database, &admit(LEAVING), &job("b", Phase::Failed, false)).unwrap();

        let found = earlier(&database, LEAVING, SourceKind::YouTubeMusic, "PLroad")
            .unwrap()
            .unwrap();
        assert_eq!(found.playlists, [(1, "playlist-of-a".to_owned())]);
        let playlist = found.playlists[0].1.clone();
        assert!(jobs(&database, LEAVING).unwrap().is_empty());
        let before = kept_before(&database, &playlist, "update").unwrap();
        let picks: Vec<_> = before
            .iter()
            .map(|kept| (kept.pick.id.clone(), kept.written))
            .collect();
        // the song decided but not written still names its row
        assert_eq!(
            picks,
            [
                (Some(TrackId::outside("youtube", "one")), true),
                (Some(TrackId::outside("youtube", "two")), false)
            ]
        );

        let before = admit(LEAVING);
        forget(database.clone(), LEAVING.to_owned()).run().unwrap();
        // a save still on its way when the account was removed leaves nothing behind
        assert!(save_job(&database, &before, &job("late", Phase::Matching, false)).is_err());
        assert!(save_entries(&database, &before, "a", &[entry(0, "one", true)]).is_err());
        assert!(jobs(&database, LEAVING).unwrap().is_empty());
        assert!(
            earlier(&database, LEAVING, SourceKind::YouTubeMusic, "PLroad")
                .unwrap()
                .is_none()
        );
        assert!(entries(&database, "a").unwrap().is_empty());
        // the same account signing in again keeps imports again under a new admission, while a
        // save queued under the old one stays refused and cannot bring a removed job back
        let again = admit(LEAVING);
        assert_ne!(again, before);
        assert_eq!(admit(LEAVING), again);
        save_job(&database, &again, &job("again", Phase::Matching, false)).unwrap();
        assert!(save_job(&database, &before, &job("a", Phase::Done, true)).is_err());
        let left: Vec<String> = jobs(&database, LEAVING)
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(left, ["again"]);
    }

    #[test]
    fn signing_back_in_before_the_removal_runs_keeps_the_new_admission() {
        const REJOINING: &str = "youtube-music:rejoining";
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let before = admit(REJOINING);
        save_job(&database, &before, &job("old", Phase::Matching, false)).unwrap();
        let purge = forget(database.clone(), REJOINING.to_owned());
        // the account signs in again before its removal has run
        let again = admit(REJOINING);
        assert_ne!(again, before);
        let saving = std::thread::spawn({
            let database = database.clone();
            let again = again.clone();
            move || save_job(&database, &again, &job("new", Phase::Matching, false))
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        // the save waits for the removal, so the removal neither takes it away nor refuses it
        assert!(!saving.is_finished());
        purge.run().unwrap();
        saving.join().unwrap().unwrap();
        save_job(&database, &again, &job("later", Phase::Matching, false)).unwrap();
        assert!(save_job(&database, &before, &job("old", Phase::Done, true)).is_err());
        let left: Vec<String> = jobs(&database, REJOINING)
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(left, ["new", "later"]);
    }

    #[test]
    fn an_update_of_a_split_list_finds_the_playlist_of_every_part() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let part = |id: &str, batch: &str, part: u32, playlist: &str, at: i64| {
            let mut job = job(id, Phase::Done, true);
            job.batch = batch.to_owned();
            job.part = part;
            job.playlist = playlist.to_owned();
            job.started_at = at;
            job
        };
        // the first import made three playlists, the third of which failed before it made one
        let mut third = part("a3", "first", 3, "minted-3", 3);
        third.phase = Phase::Failed;
        third.created = false;
        save_parts(
            &database,
            &admit(SCOPE),
            &[
                (part("a1", "first", 1, "one", 1), vec![entry(0, "x", true)]),
                (
                    part("a2", "first", 2, "two", 2),
                    vec![entry(5000, "y", true)],
                ),
                (third, Vec::new()),
            ],
        )
        .unwrap();
        let found = earlier(&database, SCOPE, SourceKind::YouTubeMusic, "PLroad")
            .unwrap()
            .unwrap();
        let both = [(1, "one".to_owned()), (2, "two".to_owned())];
        assert_eq!(found.playlists, both);
        assert_eq!(parts_in(&database, SCOPE, "first").unwrap(), [1, 2, 3]);

        // an update fills the same playlists, and the update after it finds them again
        let mut update = part("b1", "second", 1, "one", 10);
        update.refresh = true;
        update.phase = Phase::Retrieving;
        save_job(&database, &admit(SCOPE), &update).unwrap();
        assert_eq!(
            earlier_parts(&database, SCOPE, "one", 1, "second").unwrap(),
            both
        );
        save_parts(
            &database,
            &admit(SCOPE),
            &[
                (part("b1", "second", 1, "one", 10), Vec::new()),
                (part("b2", "second", 2, "two", 11), Vec::new()),
            ],
        )
        .unwrap();
        let again = earlier(&database, SCOPE, SourceKind::YouTubeMusic, "PLroad")
            .unwrap()
            .unwrap();
        assert_eq!(again.at, 10);
        assert_eq!(again.playlists, both);
        assert_eq!(
            earlier_parts(&database, SCOPE, "one", 1, "third").unwrap(),
            both
        );

        // the list shrinks to one part: the update after it still finds the second playlist,
        // and a part made by an import still under way counts too
        let mut running = part("c3", "shrunk", 3, "three", 22);
        running.phase = Phase::Saving;
        save_parts(
            &database,
            &admit(SCOPE),
            &[
                (part("c1", "shrunk", 1, "one", 20), Vec::new()),
                (running, Vec::new()),
            ],
        )
        .unwrap();
        let every = [
            (1, "one".to_owned()),
            (2, "two".to_owned()),
            (3, "three".to_owned()),
        ];
        let regrown = earlier(&database, SCOPE, SourceKind::YouTubeMusic, "PLroad")
            .unwrap()
            .unwrap();
        assert_eq!(regrown.at, 20);
        assert_eq!(regrown.playlists, every);
        // the regrown list's update fills them again, from whichever part reads the list
        assert_eq!(
            earlier_parts(&database, SCOPE, "one", 1, "regrown").unwrap(),
            every
        );
        assert_eq!(
            earlier_parts(&database, SCOPE, "two", 2, "regrown").unwrap(),
            every
        );
        // both playlists of a part are offered newest first, so a part whose newest playlist is
        // gone falls back to the one an older import made
        save_parts(
            &database,
            &admit(SCOPE),
            &[(part("d2", "other", 2, "two-again", 30), Vec::new())],
        )
        .unwrap();
        let mut first_of_other = part("d1", "other", 1, "one", 29);
        first_of_other.phase = Phase::Done;
        save_job(&database, &admit(SCOPE), &first_of_other).unwrap();
        let latest_first = earlier_parts(&database, SCOPE, "one", 1, "regrown").unwrap();
        assert_eq!(
            latest_first,
            [
                (1, "one".to_owned()),
                (2, "two-again".to_owned()),
                (2, "two".to_owned()),
                (3, "three".to_owned()),
            ]
        );
    }

    #[test]
    fn a_stop_kept_as_it_is_pressed_outlasts_the_runs_own_saves_until_a_second_look() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, &admit(SCOPE), &job("s", Phase::Saving, true)).unwrap();
        ask_stop(&database, &admit(SCOPE), "s").unwrap();
        // the run, let go of by a sign-out, saves the job as it last held it
        save_job(&database, &admit(SCOPE), &job("s", Phase::Saving, true)).unwrap();
        let loaded = jobs(&database, SCOPE).unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(
            loaded[0].stop_asked,
            "signing back in must settle the job as stopped"
        );
        let mut ended = job("s", Phase::Done, true);
        ended.stop_asked = true;
        save_job(&database, &admit(SCOPE), &ended).unwrap();
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
        // a second look the listener's page opens later is not stopped by the old Stop
        let mut doubt = entry(0, "one", false);
        doubt.outcome = EntryOutcome::Ambiguous;
        save_entries(&database, &admit(SCOPE), "s", &[doubt]).unwrap();
        assert_eq!(
            reopen(&database, &admit(SCOPE), 1, "playlist-of-s").unwrap(),
            ["s"]
        );
        let reopened = jobs(&database, SCOPE).unwrap();
        assert_eq!(reopened.len(), 1);
        assert!(!reopened[0].stop_asked);
    }

    #[test]
    fn a_stopped_import_stays_stopped_until_continued_and_then_picks_up_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let scope = admit(SCOPE);
        save_job(&database, &scope, &job("s", Phase::Matching, true)).unwrap();
        let mut doubted = entry(1, "two", false);
        doubted.outcome = EntryOutcome::Ambiguous;
        let pending = |position: u32, video: &str| {
            let mut pending = entry(position, video, false);
            pending.outcome = EntryOutcome::Pending;
            pending.pick = None;
            pending
        };
        save_entries(
            &database,
            &scope,
            "s",
            &[
                entry(0, "one", true),
                doubted,
                pending(2, "three"),
                pending(3, "four"),
            ],
        )
        .unwrap();
        ask_stop(&database, &scope, "s").unwrap();
        let mut stopped = job("s", Phase::Stopped, true);
        stopped.stop_asked = true;
        save_job(&database, &scope, &stopped).unwrap();

        // a restart does not carry it on, nor does Try again or a second look
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
        assert!(
            reopen(&database, &scope, u32::MAX, "playlist-of-s")
                .unwrap()
                .is_empty()
        );
        let latest_of = |database: &Database| latest(database, SCOPE, "playlist-of-s").unwrap();
        let found = latest_of(&database).unwrap();
        assert_eq!((found.phase, found.dismissed), (Phase::Stopped, false));
        // another account cannot carry it on
        assert!(
            resume(&database, &admit("musicat:someone-else"), "playlist-of-s")
                .unwrap()
                .is_none()
        );

        // Continue import sends it back under way from where it stopped
        let resumed = resume(&database, &scope, "playlist-of-s").unwrap().unwrap();
        assert_eq!(resumed.id, "s");
        // it does not read its list again, so its line says songs are being added, 1 of 4, from
        // the start rather than that the list is being read
        let progress = resumed.progress(false, false);
        assert_eq!((progress.written, progress.total), (1, 4));
        let carried = jobs(&database, SCOPE).unwrap();
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].phase, Phase::Matching);
        assert!(!carried[0].stop_asked && !carried[0].revisit);
        assert!(
            latest_of(&database).is_none(),
            "an import under way offers nothing"
        );
        let outcomes = |database: &Database| -> Vec<(EntryOutcome, bool)> {
            entries(database, "s")
                .unwrap()
                .iter()
                .map(|entry| (entry.outcome, entry.written))
                .collect()
        };
        // the song that went in stays in, the decision stays, the rest is left to the run
        assert_eq!(
            outcomes(&database),
            [
                (EntryOutcome::Confident, true),
                (EntryOutcome::Ambiguous, false),
                (EntryOutcome::Pending, false),
                (EntryOutcome::Pending, false),
            ]
        );
        // carried on once only
        assert!(
            resume(&database, &scope, "playlist-of-s")
                .unwrap()
                .is_none()
        );

        // Stop during the carried on run ends it as stopped again, with what it added since
        let mut third = entry(2, "three", true);
        third.outcome = EntryOutcome::Confident;
        save_entries(&database, &scope, "s", &[third]).unwrap();
        ask_stop(&database, &scope, "s").unwrap();
        save_job(&database, &scope, &stopped).unwrap();
        let found = latest_of(&database).unwrap();
        assert_eq!((found.phase, found.dismissed), (Phase::Stopped, false));
        assert_eq!(
            outcomes(&database),
            [
                (EntryOutcome::Confident, true),
                (EntryOutcome::Ambiguous, false),
                (EntryOutcome::Confident, true),
                (EntryOutcome::Pending, false),
            ]
        );
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
    }

    #[test]
    fn only_the_latest_import_into_a_playlist_is_carried_on() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let scope = admit(SCOPE);
        save_job(&database, &scope, &job("a", Phase::Stopped, true)).unwrap();
        save_entries(&database, &scope, "a", &[entry(0, "one", true)]).unwrap();
        let mut update = job("b", Phase::Done, true);
        update.playlist = "playlist-of-a".to_owned();
        update.refresh = true;
        update.started_at = 2;
        save_job(&database, &scope, &update).unwrap();
        save_entries(&database, &scope, "b", &[entry(0, "one", true)]).unwrap();
        // an update made since brought the playlist up to date, so the stopped import is over
        assert!(
            resume(&database, &scope, "playlist-of-a")
                .unwrap()
                .is_none()
        );
        // a stopped update that saved nothing of its own leaves the import before it in place
        let mut empty = job("c", Phase::Stopped, true);
        empty.playlist = "playlist-of-a".to_owned();
        empty.started_at = 3;
        save_job(&database, &scope, &empty).unwrap();
        assert!(
            resume(&database, &scope, "playlist-of-a")
                .unwrap()
                .is_none()
        );
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
    }

    #[test]
    fn an_import_that_cannot_be_read_back_is_not_carried_on_and_stays_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let scope = admit(SCOPE);
        save_job(&database, &scope, &job("s", Phase::Stopped, true)).unwrap();
        save_entries(&database, &scope, "s", &[entry(0, "one", true)]).unwrap();
        save_entries(
            &database,
            &scope,
            "s",
            &[{
                let mut pending = entry(1, "two", false);
                pending.outcome = EntryOutcome::Pending;
                pending
            }],
        )
        .unwrap();
        // its source no longer reads, so the run could not be started from it
        database
            .open()
            .unwrap()
            .execute(
                "UPDATE import_jobs SET source = 'unreadable' WHERE id = 's'",
                [],
            )
            .unwrap();
        assert!(resume(&database, &scope, "playlist-of-s").is_err());
        // nothing was committed: it is still stopped, not under way with no run to show for it
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
        let phase: String = database
            .open()
            .unwrap()
            .query_row("SELECT phase FROM import_jobs WHERE id = 's'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(phase, "stopped");
    }

    #[test]
    fn a_dismissed_stop_notice_is_remembered_until_the_import_is_stopped_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let database = Database::at(path.clone());
        let scope = admit(SCOPE);
        let stopped = job("s", Phase::Stopped, true);
        save_job(&database, &scope, &stopped).unwrap();
        save_entries(&database, &scope, "s", &[entry(0, "one", true)]).unwrap();
        let dismissed = |database: &Database| {
            latest(database, SCOPE, "playlist-of-s")
                .unwrap()
                .map(|latest| latest.dismissed)
        };
        assert_eq!(dismissed(&database), Some(false));
        dismiss_stop(&database, &scope, "s").unwrap();
        // a later save of the job, as a run's own, keeps it dismissed, also after a restart
        save_job(&database, &scope, &stopped).unwrap();
        assert_eq!(dismissed(&Database::at(path.clone())), Some(true));
        // continuing brings the notice back for the next Stop
        assert!(
            resume(&database, &scope, "playlist-of-s")
                .unwrap()
                .is_some()
        );
        // a dismiss that lands once the import is under way again changes nothing
        dismiss_stop(&database, &scope, "s").unwrap();
        save_job(&database, &scope, &stopped).unwrap();
        assert_eq!(dismissed(&Database::at(path)), Some(false));
    }

    #[test]
    fn a_create_that_may_have_gone_out_is_never_forgotten_by_a_later_save() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let waiting = job("c", Phase::Matching, false);
        save_job(&database, &admit(SCOPE), &waiting).unwrap();
        assert!(!jobs(&database, SCOPE).unwrap()[0].create_sent);
        let mut sent = waiting.clone();
        sent.create_sent = true;
        save_job(&database, &admit(SCOPE), &sent).unwrap();
        // a save of the job as it was before the create, landing late
        save_job(&database, &admit(SCOPE), &waiting).unwrap();
        assert!(jobs(&database, SCOPE).unwrap()[0].create_sent);
    }

    #[test]
    fn a_run_save_that_lands_after_its_playlist_was_deleted_leaves_the_import_ended() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, &admit(SCOPE), &job("g", Phase::Matching, true)).unwrap();
        let mut gone = job("g", Phase::Failed, true);
        gone.failure = Some(Failure::Gone);
        save_job(&database, &admit(SCOPE), &gone).unwrap();
        // the run's own save, begun before the deletion was confirmed, commits last
        save_job(&database, &admit(SCOPE), &job("g", Phase::Saving, true)).unwrap();
        assert!(
            jobs(&database, SCOPE).unwrap().is_empty(),
            "a job whose playlist is gone must not run again"
        );
        // any other ending is saved over as before
        save_job(&database, &admit(SCOPE), &job("f", Phase::Failed, true)).unwrap();
        save_job(&database, &admit(SCOPE), &job("f", Phase::Saving, true)).unwrap();
        assert_eq!(jobs(&database, SCOPE).unwrap().len(), 1);
    }

    #[test]
    fn a_part_stopped_before_a_read_saves_its_siblings_stays_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let part = |id: &str, part: u32, phase| {
            let mut job = job(id, phase, false);
            job.batch = "split".to_owned();
            job.part = part;
            job
        };
        save_parts(
            &database,
            &admit(SCOPE),
            &[
                (part("p1", 1, Phase::Retrieving), Vec::new()),
                (part("p2", 2, Phase::Retrieving), Vec::new()),
            ],
        )
        .unwrap();
        // the listener stops the second part while the first reads the list
        save_job(&database, &admit(SCOPE), &part("p2", 2, Phase::Stopped)).unwrap();
        let saved = save_parts(
            &database,
            &admit(SCOPE),
            &[
                (part("p1", 1, Phase::Matching), vec![entry(0, "one", false)]),
                (
                    part("p2", 2, Phase::Matching),
                    vec![entry(5000, "two", false)],
                ),
                (
                    part("p3", 3, Phase::Matching),
                    vec![entry(10000, "three", false)],
                ),
            ],
        )
        .unwrap();
        assert_eq!(saved, ["p1", "p3"]);
        let under_way: Vec<String> = jobs(&database, SCOPE)
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(under_way, ["p1", "p3"]);
        assert!(entries(&database, "p2").unwrap().is_empty());
    }

    #[test]
    fn a_decision_reads_back_whole_and_an_older_matchers_doubts_are_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, &admit(SCOPE), &job("a", Phase::Saving, true)).unwrap();
        save_entries(
            &database,
            &admit(SCOPE),
            "a",
            &[entry(0, "one", true), entry(1, "two", false)],
        )
        .unwrap();
        let candidate = |id: &str, upload| {
            Candidate::new(
                Track {
                    id: Some(TrackId::Provider(id.to_owned())),
                    name: id.to_owned(),
                    playable: true,
                    ..Track::default()
                },
                upload,
            )
        };
        let mut doubted = entry(1, "two", false);
        doubted.outcome = EntryOutcome::Ambiguous;
        doubted.pick = Some(candidate("best", Upload::OfficialVideo).track);
        doubted.doubts = vec![
            Doubt::VideoOnly,
            Doubt::Length {
                source: Duration::from_secs(200),
                found: Duration::from_secs(215),
            },
        ];
        doubted.alternatives = vec![
            candidate("best", Upload::OfficialVideo),
            candidate("other", Upload::Song),
        ];
        doubted.matcher = Some(1);
        doubted.looked = Some(1);
        doubted.original.id = Some(music::import::RecordingId::new(SourceKind::Spotify, "two"));
        save_outcome(&database, &admit(SCOPE), "a", &doubted).unwrap();

        let read = entries(&database, "a").unwrap();
        assert_eq!(read[1].outcome, EntryOutcome::Ambiguous);
        assert_eq!(read[1].pick, doubted.pick);
        assert_eq!(read[1].doubts, doubted.doubts);
        assert_eq!(read[1].alternatives, doubted.alternatives);
        assert_eq!(read[1].matcher, Some(1));
        assert_eq!(read[1].looked, Some(1));
        assert!(read[0].alternatives.is_empty());
        // the recording a second look reached is known by its keys under that matcher alone
        let reached = looked(&database, SCOPE, 1).unwrap();
        assert!(
            doubted
                .original
                .keys()
                .iter()
                .all(|key| reached.contains(key))
        );
        assert!(!reached.is_empty());
        assert!(looked(&database, SCOPE, 2).unwrap().is_empty());
        assert!(looked(&database, "someone else", 1).unwrap().is_empty());

        // a job still under way is left alone, and so is an entry of the current matcher
        assert!(
            reopen(&database, &admit(SCOPE), 2, "playlist-of-a")
                .unwrap()
                .is_empty()
        );
        save_job(
            &database,
            &admit(SCOPE),
            &job("a", Phase::NeedsAttention, true),
        )
        .unwrap();
        assert!(
            reopen(&database, &admit(SCOPE), 1, "playlist-of-a")
                .unwrap()
                .is_empty()
        );
        assert!(
            reopen(&database, &admit(SCOPE), 2, "elsewhere")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopen(&database, &admit(SCOPE), 2, "playlist-of-a").unwrap(),
            ["a"]
        );
        let reopened = jobs(&database, SCOPE).unwrap();
        assert_eq!(reopened[0].phase, Phase::Matching);
        // a second look ends quietly, even after a restart
        assert!(reopened[0].revisit);
        let read = entries(&database, "a").unwrap();
        assert_eq!(read[1].outcome, EntryOutcome::Pending);
        assert!(read[1].alternatives.is_empty() && read[1].doubts.is_empty());
        // Try again forgets the decision, not that the second look ran
        assert_eq!(read[1].looked, Some(1));
        assert!(read[0].written);
    }

    #[test]
    fn a_review_choice_is_written_with_what_it_teaches_and_a_skip_is_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(
            &database,
            &admit(SCOPE),
            &job("a", Phase::NeedsAttention, true),
        )
        .unwrap();
        let mut source = SourceRecording::new(1, "Song");
        source.id = Some(music::import::RecordingId::new(SourceKind::Spotify, "s1"));
        let mut doubted = entry(1, "best", false);
        doubted.original = source.clone();
        doubted.outcome = EntryOutcome::Ambiguous;
        let mut skipped = entry(2, "other", false);
        skipped.outcome = EntryOutcome::Skipped;
        save_entries(
            &database,
            &admit(SCOPE),
            "a",
            &[entry(0, "one", true), doubted.clone(), skipped],
        )
        .unwrap();
        assert_eq!(
            latest(&database, SCOPE, "playlist-of-a")
                .unwrap()
                .unwrap()
                .id,
            "a"
        );
        // an import still under way offers nothing to review
        let mut running = job("b", Phase::Matching, true);
        running.playlist = "playlist-of-a".to_owned();
        running.started_at = 2;
        save_job(&database, &admit(SCOPE), &running).unwrap();
        assert!(latest(&database, SCOPE, "playlist-of-a").unwrap().is_none());

        let candidate = |id: &str| {
            Candidate::song(Track {
                id: Some(TrackId::Provider(id.to_owned())),
                ..Track::default()
            })
        };
        let (best, chosen) = (candidate("best"), candidate("chosen"));
        let mut resolved = doubted;
        resolved.outcome = EntryOutcome::Confident;
        resolved.pick = Some(chosen.track.clone());
        resolved.written = true;
        resolve(
            &database,
            &admit(SCOPE),
            "a",
            &resolved,
            &super::super::review::decisions(Some(&best), &chosen),
        )
        .unwrap();
        let read = entries(&database, "a").unwrap();
        assert!(read[1].written);
        assert_eq!(read[1].outcome, EntryOutcome::Confident);
        let remembered = memory(&database, SCOPE).unwrap();
        assert_eq!(remembered.confirmed(&source), Some(&chosen));
        assert!(remembered.rejects(&source, &TrackId::Provider("best".to_owned())));

        let again = skipped_before(&database, "playlist-of-a", "update").unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].position, 2);
        assert!(
            skipped_before(&database, "playlist-of-a", "a")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_update_that_failed_before_saving_entries_leaves_the_earlier_review() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let scope = admit(SCOPE);
        save_job(&database, &scope, &job("a", Phase::NeedsAttention, true)).unwrap();
        let mut doubted = entry(0, "one", false);
        doubted.outcome = EntryOutcome::Ambiguous;
        save_entries(&database, &scope, "a", &[doubted]).unwrap();
        let updating = |id: &str, at, phase| {
            let mut job = job(id, phase, true);
            job.playlist = "playlist-of-a".to_owned();
            job.refresh = true;
            job.started_at = at;
            job
        };
        let update = |id: &str, at| updating(id, at, Phase::Failed);
        // the update failed reading the list, before any entry of its own was saved
        save_job(&database, &scope, &update("b", 2)).unwrap();
        let found = |database: &Database| {
            latest(database, SCOPE, "playlist-of-a")
                .unwrap()
                .map(|latest| latest.id)
        };
        assert_eq!(found(&database).as_deref(), Some("a"));
        // nor does one stopped before it read anything
        save_job(&database, &scope, &updating("s", 3, Phase::Stopped)).unwrap();
        assert_eq!(found(&database).as_deref(), Some("a"));
        // one that saved its own entries before failing replaced the queue, and offers none
        save_job(&database, &scope, &update("c", 4)).unwrap();
        save_entries(&database, &scope, "c", &[entry(0, "one", true)]).unwrap();
        assert_eq!(found(&database), None);
    }

    #[test]
    fn a_remembered_decision_keeps_the_isrc_it_was_made_for() {
        let pick = Candidate::song(Track {
            id: Some(TrackId::Provider("mine".to_owned())),
            ..Track::default()
        });
        let isrc = Isrc::new("USAAA0000001");
        let (read, kept) = decided(&decision_json(&pick, isrc.as_ref()).unwrap()).unwrap();
        assert_eq!((read, kept), (pick.clone(), isrc));
        let (read, kept) = decided(&decision_json(&pick, None).unwrap()).unwrap();
        assert_eq!((read, kept), (pick.clone(), None));
        let (read, kept) = decided(&serde_json::to_string(&pick).unwrap()).unwrap();
        assert_eq!((read, kept), (pick, None));
    }

    #[test]
    fn remembered_picks_and_rejections_reach_the_matcher() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        let mut source = SourceRecording::new(0, "Song");
        source.id = Some(music::import::RecordingId::new(SourceKind::Spotify, "s1"));
        let key = source.keys()[0].write();
        let pick = Candidate::song(Track {
            id: Some(TrackId::Provider("mine".to_owned())),
            ..Track::default()
        });
        let connection = database.open().unwrap();
        for (id, verdict, track) in [
            ("mine", CONFIRMED, serde_json::to_string(&pick).unwrap()),
            ("wrong", 0, "{}".to_owned()),
        ] {
            connection
                .execute(
                    "INSERT INTO import_decisions (scope, source_key, track_id, verdict, track,
                         decided_at) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                    params![SCOPE, key, id, verdict, track],
                )
                .unwrap();
        }
        let remembered = memory(&database, SCOPE).unwrap();
        assert_eq!(remembered.confirmed(&source), Some(&pick));
        assert!(remembered.rejects(&source, &TrackId::Provider("wrong".to_owned())));
        // a row written before decisions kept their ISRC serves a row with any
        let mut coded = source.clone();
        coded.isrc = Isrc::new("USAAA0000002");
        assert_eq!(remembered.confirmed(&coded), Some(&pick));
        assert!(
            memory(&database, "musicat:someone-else")
                .unwrap()
                .confirmed(&source)
                .is_none()
        );
    }
}
