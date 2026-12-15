//! The import tables of `state.sqlite`: each job, and each entry with the recording exactly as
//! its source gave it. Every function blocks, so callers run them on a blocking thread.

use anyhow::{Context as _, Result};
use music::import::{Completeness, ListKind, SourceKind, SourceRecording, SourceRef};
use music::{Track, TrackId};
use rusqlite::{OptionalExtension as _, params};
use storage::Database;

use super::{Entry, EntryOutcome, Failure, Job, Phase};

/// The phases a job is still under way in, as stored.
const UNDER_WAY: &str = "('retrieving', 'matching', 'saving')";
/// The phases of a job that made its playlist and ended, as stored.
const ENDED: &str = "('done', 'needs-attention', 'stopped')";

/// The jobs of `scope` still under way, oldest first.
pub(super) fn jobs(database: &Database, scope: &str) -> Result<Vec<Job>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(&format!(
        "SELECT id, source, name, artwork, expected, completeness, part, playlist_id, created,
                phase, halt, started_at
         FROM import_jobs WHERE scope = ?1 AND phase IN {UNDER_WAY}
         ORDER BY started_at, rowid"
    ))?;
    let rows = statement
        .query_map([scope], |row| {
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
            )| {
                let source: SourceRef = serde_json::from_str(&source)
                    .inspect_err(|error| log::warn!("imports: a saved job cannot be read: {error}"))
                    .ok()?;
                Some(Job {
                    id,
                    source,
                    name,
                    artwork,
                    expected,
                    completeness: serde_json::from_str(&completeness)
                        .unwrap_or(Completeness::Unknown),
                    part,
                    playlist,
                    created,
                    phase: Phase::read(&phase)?,
                    failure: halt.as_deref().and_then(Failure::read),
                    started_at,
                    counts: Default::default(),
                })
            },
        )
        .collect())
}

/// Saves the job as it is now.
pub(super) fn save_job(database: &Database, scope: &str, job: &Job) -> Result<()> {
    let source = serde_json::to_string(&job.source).context("cannot write an import source")?;
    let completeness =
        serde_json::to_string(&job.completeness).context("cannot write an import's reach")?;
    database.open()?.execute(
        "INSERT INTO import_jobs (id, scope, source_kind, source_id, list_kind, source, name,
             artwork, expected, completeness, part, playlist_id, created, phase, halt, matcher,
             started_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, artwork = excluded.artwork,
             expected = excluded.expected, completeness = excluded.completeness,
             created = excluded.created, phase = excluded.phase, halt = excluded.halt,
             updated_at = excluded.updated_at",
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
        ],
    )?;
    Ok(())
}

/// Replaces the job's entries with `entries`, as a fresh read of its list does.
pub(super) fn replace_entries(database: &Database, job: &str, entries: &[Entry]) -> Result<()> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM import_entries WHERE job = ?1", [job])?;
    write_entries(&transaction, job, entries)?;
    transaction.commit()?;
    Ok(())
}

/// Saves what changed about `entries`, in one transaction.
pub(super) fn save_entries(database: &Database, job: &str, entries: &[Entry]) -> Result<()> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    write_entries(&transaction, job, entries)?;
    transaction.commit()?;
    Ok(())
}

/// The job's entries in source order.
pub(super) fn entries(database: &Database, job: &str) -> Result<Vec<Entry>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT position, original, outcome, pick, written FROM import_entries
         WHERE job = ?1 ORDER BY position",
    )?;
    let rows = statement
        .query_map([job], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(position, original, outcome, pick, written)| {
            let original: SourceRecording = serde_json::from_str(&original)
                .inspect_err(|error| log::warn!("imports: a saved entry cannot be read: {error}"))
                .ok()?;
            Some(Entry {
                position,
                original,
                outcome: serde_json::from_str(&outcome).unwrap_or(EntryOutcome::Pending),
                pick: pick.and_then(|pick| serde_json::from_str::<Track>(&pick).ok()),
                written,
            })
        })
        .collect())
}

/// The playlist and start of the latest import of the same list in `scope` that made a
/// playlist and ended.
pub(super) fn earlier(
    database: &Database,
    scope: &str,
    kind: SourceKind,
    id: &str,
) -> Result<Option<(String, i64)>> {
    let connection = database.open()?;
    Ok(connection
        .query_row(
            &format!(
                "SELECT playlist_id, started_at FROM import_jobs
                 WHERE scope = ?1 AND source_kind = ?2 AND source_id = ?3 AND created = 1
                     AND part = 1 AND phase IN {ENDED}
                 ORDER BY started_at DESC LIMIT 1"
            ),
            params![scope, kind.key(), id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The songs earlier jobs than `job` wrote into `playlist`, so an update leaves out what the
/// listener has since taken out.
pub(super) fn written_before(
    database: &Database,
    playlist: &str,
    job: &str,
) -> Result<Vec<TrackId>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT entries.pick FROM import_entries entries
         JOIN import_jobs jobs ON jobs.id = entries.job
         WHERE jobs.playlist_id = ?1 AND jobs.id != ?2 AND entries.written = 1",
    )?;
    let picks = statement
        .query_map(params![playlist, job], |row| {
            row.get::<_, Option<String>>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(picks
        .into_iter()
        .flatten()
        .filter_map(|pick| serde_json::from_str::<Track>(&pick).ok()?.id)
        .collect())
}

/// Removes every import of `scope`: its jobs, their entries and alternatives, and the decisions
/// remembered for it.
pub(super) fn forget(database: &Database, scope: &str) -> Result<()> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    for table in ["import_entries", "import_alternatives"] {
        transaction.execute(
            &format!(
                "DELETE FROM {table} WHERE job IN (SELECT id FROM import_jobs WHERE scope = ?1)"
            ),
            [scope],
        )?;
    }
    transaction.execute("DELETE FROM import_jobs WHERE scope = ?1", [scope])?;
    transaction.execute("DELETE FROM import_decisions WHERE scope = ?1", [scope])?;
    transaction.commit()?;
    Ok(())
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
        transaction.execute(
            "INSERT INTO import_entries (job, position, original, outcome, pick, written)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (job, position) DO UPDATE SET outcome = excluded.outcome,
                 pick = excluded.pick, written = excluded.written",
            params![job, entry.position, original, outcome, pick, entry.written],
        )?;
    }
    Ok(())
}

fn list_key(list: ListKind) -> &'static str {
    match list {
        ListKind::Playlist => "playlist",
        ListKind::Album => "album",
        ListKind::Track => "track",
        ListKind::Likes => "likes",
    }
}

#[cfg(test)]
mod tests {
    use music::import::{Completeness, ListKind, SourceKind, SourceRecording, SourceRef};
    use music::{Track, TrackId};
    use storage::Database;

    use super::*;
    use crate::imports::Counts;

    const SCOPE: &str = "musicat:listener";

    fn job(id: &str, phase: Phase, created: bool) -> Job {
        Job {
            id: id.to_owned(),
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
            phase,
            failure: None,
            started_at: 1,
            counts: Counts::default(),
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
        }
    }

    #[test]
    fn a_job_cut_off_while_saving_comes_back_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, SCOPE, &job("a", Phase::Saving, true)).unwrap();
        replace_entries(
            &database,
            "a",
            &[entry(0, "one", false), entry(1, "two", false)],
        )
        .unwrap();
        save_entries(&database, "a", &[entry(0, "one", true)]).unwrap();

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
    fn an_update_finds_the_earlier_import_and_what_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, SCOPE, &job("a", Phase::Done, true)).unwrap();
        replace_entries(
            &database,
            "a",
            &[entry(0, "one", true), entry(1, "two", false)],
        )
        .unwrap();
        // a job that never made its playlist offers nothing to update
        save_job(&database, SCOPE, &job("b", Phase::Failed, false)).unwrap();

        let (playlist, _) = earlier(&database, SCOPE, SourceKind::YouTubeMusic, "PLroad")
            .unwrap()
            .unwrap();
        assert_eq!(playlist, "playlist-of-a");
        assert!(jobs(&database, SCOPE).unwrap().is_empty());
        let before = written_before(&database, &playlist, "update").unwrap();
        assert_eq!(before, [TrackId::outside("youtube", "one")]);

        forget(&database, SCOPE).unwrap();
        assert!(
            earlier(&database, SCOPE, SourceKind::YouTubeMusic, "PLroad")
                .unwrap()
                .is_none()
        );
        assert!(entries(&database, "a").unwrap().is_empty());
    }
}
