//! The import tables of `state.sqlite`: each job, and each entry with the recording exactly as
//! its source gave it. Every function blocks, so callers run them on a blocking thread.

use std::collections::HashMap;

use anyhow::{Context as _, Result};
use logic::matching::{Candidate, Doubt, Memory};
use music::import::{Completeness, ListKind, SourceKey, SourceKind, SourceRecording, SourceRef};
use music::{Track, TrackId};
use rusqlite::{OptionalExtension as _, params};
use storage::Database;

use super::review::Decision;
use super::{Entry, EntryOutcome, Failure, Job, Phase};

/// The phases a job is still under way in, as stored.
const UNDER_WAY: &str = "('retrieving', 'matching', 'saving')";
/// The phases of a job that made its playlist and ended, as stored.
const ENDED: &str = "('done', 'needs-attention', 'stopped')";
/// The outcomes of entries left for the listener, as stored.
const UNSETTLED: &str = "('\"ambiguous\"', '\"unresolved\"')";
/// How `import_decisions.verdict` stores a confirmed pick; a rejected one is `0`.
const CONFIRMED: i64 = 1;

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
                    revisit: false,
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

/// The job's entries in source order, each with the candidates kept for it.
pub(super) fn entries(database: &Database, job: &str) -> Result<Vec<Entry>> {
    let connection = database.open()?;
    let mut statement = connection.prepare(
        "SELECT position, original, outcome, pick, written, doubts, matcher FROM import_entries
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
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<u32>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut alternatives = alternatives(&connection, job)?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(position, original, outcome, pick, written, doubts, matcher)| {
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
                })
            },
        )
        .collect())
}

/// Saves what the matcher decided for `entry`, with the candidates kept for it, in one
/// transaction, so a decision is on disk whole or not at all.
pub(super) fn save_outcome(database: &Database, job: &str, entry: &Entry) -> Result<()> {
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
/// matcher candidate as JSON.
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
            CONFIRMED => match serde_json::from_str::<Candidate>(&track) {
                Ok(pick) => memory.confirm(key, pick),
                Err(error) => log::warn!("imports: a remembered pick cannot be read: {error}"),
            },
            _ => memory.reject(key, TrackId::from(id.as_str())),
        }
    }
    Ok(memory)
}

/// Sends the entries of `scope`'s finished imports that the listener still has to look at
/// back to the matcher when they were decided under a matcher older than `matcher`, and the
/// jobs they belong to back to matching. Only the jobs into `playlist` when one is named.
/// Answers the ids of the jobs reopened.
pub(super) fn reopen(
    database: &Database,
    scope: &str,
    matcher: u32,
    playlist: Option<&str>,
) -> Result<Vec<String>> {
    let mut connection = database.open()?;
    let transaction = connection.transaction()?;
    let stale =
        format!("outcome IN {UNSETTLED} AND written = 0 AND (matcher IS NULL OR matcher < ?2)");
    let jobs: Vec<String> = {
        let mut statement = transaction.prepare(&format!(
            "SELECT id FROM import_jobs WHERE scope = ?1 AND created = 1 AND phase IN {ENDED}
                 AND phase != 'stopped' AND (?3 IS NULL OR playlist_id = ?3)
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
            "UPDATE import_jobs SET phase = 'matching', halt = NULL, updated_at = ?2 WHERE id = ?1",
            params![job, super::now()],
        )?;
    }
    transaction.commit()?;
    Ok(jobs)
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

/// The latest import of `scope` into `playlist` that made it, with its source, as long as it is
/// over, or `None` while it runs or when there is none. Its entries are read with [`entries`].
pub(super) fn latest(
    database: &Database,
    scope: &str,
    playlist: &str,
) -> Result<Option<(String, SourceRef)>> {
    let connection = database.open()?;
    let latest = connection
        .query_row(
            "SELECT id, source, phase FROM import_jobs
             WHERE scope = ?1 AND playlist_id = ?2 AND created = 1
             ORDER BY started_at DESC, rowid DESC LIMIT 1",
            params![scope, playlist],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((id, source, phase)) = latest else {
        return Ok(None);
    };
    if !matches!(
        Phase::read(&phase),
        Some(Phase::Done | Phase::NeedsAttention | Phase::Stopped)
    ) {
        return Ok(None);
    }
    let source: SourceRef =
        serde_json::from_str(&source).context("cannot read an import source")?;
    Ok(Some((id, source)))
}

/// Saves what the listener chose for `entry` of `job` together with the decisions it teaches
/// the matcher, in one transaction, so the entry and what is remembered of it never disagree.
/// Each decision is kept under every key of the recording, replacing an earlier one for the same
/// song.
pub(super) fn resolve(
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
        let track = serde_json::to_string(&decision.candidate).context("cannot write a pick")?;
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
        let doubts = match entry.doubts.is_empty() {
            true => None,
            false => Some(serde_json::to_string(&entry.doubts).context("cannot write doubts")?),
        };
        transaction.execute(
            "INSERT INTO import_entries (job, position, original, outcome, pick, doubts, written,
                 matcher)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (job, position) DO UPDATE SET outcome = excluded.outcome,
                 pick = excluded.pick, doubts = excluded.doubts, written = excluded.written,
                 matcher = excluded.matcher",
            params![
                job,
                entry.position,
                original,
                outcome,
                pick,
                doubts,
                entry.written,
                entry.matcher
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
            revisit: false,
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

    #[test]
    fn a_decision_reads_back_whole_and_an_older_matchers_doubts_are_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, SCOPE, &job("a", Phase::Saving, true)).unwrap();
        replace_entries(
            &database,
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
        save_outcome(&database, "a", &doubted).unwrap();

        let read = entries(&database, "a").unwrap();
        assert_eq!(read[1].outcome, EntryOutcome::Ambiguous);
        assert_eq!(read[1].pick, doubted.pick);
        assert_eq!(read[1].doubts, doubted.doubts);
        assert_eq!(read[1].alternatives, doubted.alternatives);
        assert_eq!(read[1].matcher, Some(1));
        assert!(read[0].alternatives.is_empty());

        // a job still under way is left alone, and so is an entry of the current matcher
        assert_eq!(reopen(&database, SCOPE, 2, None).unwrap().len(), 0);
        save_job(&database, SCOPE, &job("a", Phase::NeedsAttention, true)).unwrap();
        assert_eq!(reopen(&database, SCOPE, 1, None).unwrap().len(), 0);
        assert_eq!(
            reopen(&database, SCOPE, 2, Some("elsewhere"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            reopen(&database, SCOPE, 2, Some("playlist-of-a")).unwrap(),
            ["a"]
        );
        let reopened = jobs(&database, SCOPE).unwrap();
        assert_eq!(reopened[0].phase, Phase::Matching);
        let read = entries(&database, "a").unwrap();
        assert_eq!(read[1].outcome, EntryOutcome::Pending);
        assert!(read[1].alternatives.is_empty() && read[1].doubts.is_empty());
        assert!(read[0].written);
    }

    #[test]
    fn a_review_choice_is_written_with_what_it_teaches_and_a_skip_is_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::at(dir.path().join("state.sqlite"));
        save_job(&database, SCOPE, &job("a", Phase::NeedsAttention, true)).unwrap();
        let mut source = SourceRecording::new(1, "Song");
        source.id = Some(music::import::RecordingId::new(SourceKind::Spotify, "s1"));
        let mut doubted = entry(1, "best", false);
        doubted.original = source.clone();
        doubted.outcome = EntryOutcome::Ambiguous;
        let mut skipped = entry(2, "other", false);
        skipped.outcome = EntryOutcome::Skipped;
        replace_entries(
            &database,
            "a",
            &[entry(0, "one", true), doubted.clone(), skipped],
        )
        .unwrap();
        assert_eq!(
            latest(&database, SCOPE, "playlist-of-a")
                .unwrap()
                .unwrap()
                .0,
            "a"
        );
        // an import still under way offers nothing to review
        let mut running = job("b", Phase::Matching, true);
        running.playlist = "playlist-of-a".to_owned();
        running.started_at = 2;
        save_job(&database, SCOPE, &running).unwrap();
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
            SCOPE,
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
        assert!(
            memory(&database, "musicat:someone-else")
                .unwrap()
                .confirmed(&source)
                .is_none()
        );
    }
}
