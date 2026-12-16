//! Records the Musicat `/lyrics` stream for a sample of the matching dataset, then replays the
//! recording offline to forecast what a listener would see.
//!
//! ```sh
//! cargo run -p probe --example lyrics_replay -- record 50
//! cargo run -p probe --example lyrics_replay -- replay 50
//! cargo run -p probe --example lyrics_replay -- replay 50 --core-only
//! cargo run -p probe --example lyrics_replay -- replay 50 --candidate target/trial.jsonl
//! cargo run -p probe --example lyrics_replay -- replay 250 --deadline 1500 --verbose
//! ```
//!
//! The sample is the first 10, 50 or 250 tracks of the dataset ordered by a hash of their keys,
//! so a smaller sample is always part of a larger one and recording a larger one resumes the
//! smaller. `record` asks only the API that `identity::Config::configured` names
//! (`MUSICAT_API_URL` overrides it), sends no credentials and follows no redirect. Each event is
//! written as it arrives, so an interrupted run keeps what it saw and the next run redoes only
//! the unfinished track. `--retry` also redoes tracks that failed or timed out. As in Desktop, a
//! stream answers only with a reply from a core source or with sheets from an optional one, so a
//! stream in which every core source failed and the optional ones found nothing counts as
//! failed, and `--retry` redoes such a track that an older recorder kept as done. A recording
//! holds one API's answers, so another API needs its own `--db`. A `.lock` file beside it keeps
//! a second recorder, or a replay, off a recording that is being written.
//!
//! The recording lives in `target/lyrics-replay/replay.sqlite.v2` (or `--db`), which holds the
//! lyrics the server sent and must stay out of the repository. It holds optional sources that
//! older builds of this probe refuse, so it is kept apart from their `replay.sqlite`; pass that
//! file with `--db` for replay only. Use a fresh path to record trials. Replay skips unknown
//! sources and rejects unreadable or mislabelled replies from known sources. The report
//! includes only keys, titles, sources, timings and grades.
//!
//! `replay` ranks every arrival with `lyrics::rank_with_priority(query, hits, &[], true)`. A
//! sheet is shown at once when `lyrics::excellent` holds for one, otherwise the best one at the
//! player's deadline, or when the stream ends before it, or the first usable one after it. That
//! shown sheet is locked, and compared with the best of the whole stream. A finished stream
//! that shows nothing but confirms an instrumental counts as instrumental.
//! Native availability is the first eligible, structurally word-timed arrival before deduplication,
//! even if another sheet wins or playback has already locked. Only a word-timed lock counts
//! as native display. Neither the timing checks nor performance labels verify the audio.
//!
//! Both replays exclude only missing and interrupted recordings. Failed and timed out streams
//! keep their earlier arrivals but have no known finish time.
//! A candidate file estimates an extra source from separate measurements. It never
//! changes the recording or contacts the network.

#[path = "lyrics_replay/candidate.rs"]
mod candidate;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use lyrics::Grade;
use music::lyrics_wire::{Event, Request, SOURCES, answers};
use music::{Lyrics, LyricsHit, LyricsQuery};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;

const DATASET: &str = include_str!("../../logic/src/matching/tests/dataset.jsonl");
/// How long one track's stream may take before it is given up as timed out.
const TRACK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the player waits for an excellent sheet before it shows the best one it has.
const DEADLINE_MS: u64 = logic::lyrics::PATIENCE.as_millis() as u64;
const SCHEMA: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = NORMAL;
    CREATE TABLE IF NOT EXISTS tracks (
        key TEXT PRIMARY KEY,
        api TEXT NOT NULL,
        status TEXT NOT NULL,
        done_ms INTEGER,
        error TEXT
    );
    CREATE TABLE IF NOT EXISTS events (
        key TEXT NOT NULL,
        seq INTEGER NOT NULL,
        ms INTEGER NOT NULL,
        source TEXT NOT NULL,
        line TEXT NOT NULL,
        PRIMARY KEY (key, seq)
    );
";

/// One dataset recording, as the lyrics endpoint is asked about it.
struct Entry {
    key: String,
    query: LyricsQuery,
}

/// How a track's recording ended. `Partial` is one a run was interrupted in. `Unanswered` is
/// never stored: it is a finished stream whose replies kept for this replay answer nothing, as
/// when `--core-only` drops the only optional source that found a sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Partial,
    Done,
    Unanswered,
    Timeout,
    Failed,
}

/// What was recorded for one track, read back for replay.
#[derive(Clone)]
struct Recorded {
    status: Status,
    done_ms: Option<u64>,
    events: Vec<(u64, &'static str, Vec<LyricsHit>)>,
}

/// The timing shown on a sheet, independent of how closely it matches the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    None,
    Plain,
    Synced,
    Worded,
}

/// What the ranking of every hit so far says, after one arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Point {
    ms: u64,
    usable: bool,
    excellent: bool,
}

/// Why the player showed what it showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Excellent,
    Deadline,
    Done,
    Late,
}

/// The moment a sheet is shown, and the arrival whose ranking it comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lock {
    ms: u64,
    point: usize,
    reason: Reason,
}

/// Only retain the features of a ranked sheet needed for comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pick {
    source: &'static str,
    tier: Tier,
    grade: Grade,
    same_performance: bool,
    counter: bool,
    background: bool,
    writers: bool,
}

impl Pick {
    fn of(query: &LyricsQuery, hit: &LyricsHit) -> Self {
        let lines = match &hit.lyrics {
            Lyrics::Synced { lines } => lines.as_ref(),
            Lyrics::Plain { .. } => &[],
        };
        Self {
            source: hit.source,
            tier: Tier::of(query, Some(hit)),
            grade: lyrics::automatic_grade(query, hit),
            same_performance: lyrics::same_performance(query, hit),
            counter: lines.iter().any(|line| !line.voice.lead()),
            background: lines.iter().any(|line| !line.secondary.is_empty()),
            writers: !hit.writers.is_empty(),
        }
    }
}

/// One replayed track.
struct Forecast {
    key: String,
    title: String,
    first_ms: Option<u64>,
    /// First structural word timing and whether its performance labels agree.
    first_native: Option<(u64, bool)>,
    done_ms: Option<u64>,
    lock: Option<Lock>,
    /// The stream finished with nothing to show and a matching source calls it instrumental.
    instrumental: bool,
    locked: Option<Pick>,
    best: Option<Pick>,
    same: bool,
    sources: BTreeSet<&'static str>,
    gains: Vec<&'static str>,
}

/// The command line, read by hand.
struct Args {
    command: String,
    size: usize,
    db: PathBuf,
    retry: bool,
    deadline: u64,
    verbose: bool,
    core_only: bool,
    candidate: Option<PathBuf>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::read()?;
    let dataset = dataset()?;
    let entries = sample(&dataset, args.size);
    if let Some(parent) = args.db.parent() {
        std::fs::create_dir_all(parent).context("cannot create the recording folder")?;
    }
    let _claim = claim(&args.db, args.command == "record")?;
    let db = match args.command.as_str() {
        "replay" => {
            Connection::open_with_flags(&args.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .context("cannot open the existing recording for replay")?
        }
        _ => open(&args.db)?,
    };
    match args.command.as_str() {
        "record" => record(&db, &entries, args.retry).await,
        "replay" => replay(
            &db,
            &entries,
            args.deadline,
            args.verbose,
            args.core_only,
            args.candidate.as_deref(),
        ),
        other => bail!("unknown command {other:?}; use record or replay"),
    }
}

impl Args {
    fn read() -> Result<Self> {
        let mut raw = std::env::args().skip(1);
        let usage = "usage: lyrics_replay record|replay 10|50|250 [--db PATH] [--retry] \
                     [--deadline MS] [--verbose] [--core-only | --candidate PATH]";
        let command = raw.next().context(usage)?;
        let size = raw
            .next()
            .context(usage)?
            .parse()
            .context("the sample size is not a number")?;
        let mut args = Self {
            command,
            size,
            db: default_db(),
            retry: false,
            deadline: DEADLINE_MS,
            verbose: false,
            core_only: false,
            candidate: None,
        };
        while let Some(flag) = raw.next() {
            match flag.as_str() {
                "--db" => args.db = raw.next().context(usage)?.into(),
                "--retry" => args.retry = true,
                "--verbose" => args.verbose = true,
                "--core-only" if args.command == "replay" && args.candidate.is_none() => {
                    args.core_only = true
                }
                "--candidate"
                    if args.command == "replay" && !args.core_only && args.candidate.is_none() =>
                {
                    args.candidate = Some(raw.next().context(usage)?.into());
                }
                "--deadline" => {
                    args.deadline = raw.next().context(usage)?.parse().context(usage)?
                }
                _ => bail!("{usage}"),
            }
        }
        if !matches!(args.size, 10 | 50 | 250) {
            bail!("the sample size is 10, 50 or 250");
        }
        Ok(args)
    }
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Partial => "partial",
            Self::Done => "done",
            Self::Unanswered => "unanswered",
            Self::Timeout => "timeout",
            Self::Failed => "failed",
        }
    }

    fn read(name: &str) -> Self {
        match name {
            "done" => Self::Done,
            "timeout" => Self::Timeout,
            "failed" => Self::Failed,
            _ => Self::Partial,
        }
    }
}

impl Tier {
    fn of(query: &LyricsQuery, hit: Option<&LyricsHit>) -> Self {
        match hit {
            None => Self::None,
            Some(hit) if lyrics::native_timing(query, hit) => Self::Worded,
            Some(hit) if hit.lyrics.synced() => Self::Synced,
            Some(_) => Self::Plain,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Plain => "plain",
            Self::Synced => "synced",
            Self::Worded => "worded",
        }
    }
}

/// The ignored folder every run shares unless `--db` names another file.
fn default_db() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    // Builds before optional sources fail on their replies, so they never share this file.
    target.join("lyrics-replay").join("replay.sqlite.v2")
}

/// Locks the `.lock` file beside the recording, exclusively for `record` and shared for
/// `replay`, so neither runs against a recording another `record` is writing. The OS lets go
/// when the process ends, so a crashed run never blocks the next one.
fn claim(path: &Path, exclusive: bool) -> Result<File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(PathBuf::from(name))
        .context("cannot open the recording lock")?;
    let held = match exclusive {
        true => file.try_lock(),
        false => file.try_lock_shared(),
    };
    match held {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            bail!("another lyrics_replay run is using this recording; wait or pass another --db")
        }
        Err(TryLockError::Error(error)) => Err(error).context("cannot lock the recording"),
    }
}

/// Refuses a recording that holds another API's answers, since resuming would mix them.
fn same_api(db: &Connection, api: &str) -> Result<()> {
    let other: Option<String> = db
        .query_row(
            "SELECT api FROM tracks WHERE api <> ?1 LIMIT 1",
            [api],
            |row| row.get(0),
        )
        .optional()?;
    if other.is_some() {
        bail!("this recording holds another API's answers; pass a separate --db for each API");
    }
    Ok(())
}

/// Clears a track's earlier attempt and marks it partial in one transaction, so a crash never
/// leaves old events under a new attempt.
fn begin(db: &Connection, key: &str, api: &str) -> Result<()> {
    let attempt = db.unchecked_transaction()?;
    attempt.execute("DELETE FROM events WHERE key = ?1", [key])?;
    attempt.execute(
        "INSERT INTO tracks (key, api, status) VALUES (?1, ?2, 'partial')
         ON CONFLICT(key) DO UPDATE SET api = ?2, status = 'partial', done_ms = NULL, error = NULL",
        params![key, api],
    )?;
    attempt.commit()?;
    Ok(())
}

fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open(path).context("cannot open the recording")?;
    db.execute_batch(SCHEMA)
        .context("cannot set up the recording")?;
    Ok(db)
}

/// Every dataset recording with its source metadata as a lyrics query.
fn dataset() -> Result<Vec<Entry>> {
    DATASET
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let row: Value = serde_json::from_str(line).context("cannot read the dataset")?;
            let key = row["key"].as_str().context("a dataset row has no key")?;
            let source = &row["source"];
            let artist = source["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|artist| artist["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Ok(Entry {
                key: key.to_owned(),
                query: LyricsQuery {
                    title: source["title"].as_str().unwrap_or_default().to_owned(),
                    artist,
                    album: source["album"].as_str().map(str::to_owned),
                    duration: Duration::from_secs(source["duration"].as_u64().unwrap_or(0)),
                    track: None,
                },
            })
        })
        .collect()
}

/// The first `size` entries in the order of a hash of their keys, so samples nest.
fn sample(entries: &[Entry], size: usize) -> Vec<&Entry> {
    let mut ordered: Vec<&Entry> = entries.iter().collect();
    ordered.sort_by_key(|entry| (fnv(&entry.key), entry.key.clone()));
    ordered.truncate(size);
    ordered
}

async fn record(db: &Connection, entries: &[&Entry], retry: bool) -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let api = identity::Config::configured()?.api;
    same_api(db, &api)?;
    let url = format!("{api}/lyrics");
    let http = music::tls::preconfigure(reqwest::Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("cannot build the HTTP client")?;

    let total = entries.len();
    for (index, entry) in entries.iter().enumerate() {
        if recorded(db, &entry.key, retry)? {
            continue;
        }
        let (status, events, done_ms) = stream(db, &http, &url, &api, entry).await?;
        eprintln!(
            "{:>3}/{total} {:<12} {:<8} {events} events{}",
            index + 1,
            entry.key,
            status.name(),
            done_ms
                .map(|ms| format!(", done in {ms} ms"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// Whether `key` is recorded well enough to leave alone. An unfinished track is always redone,
/// and with `retry` so is one that failed, timed out, or that an older recorder kept as done
/// although no reply answered it.
fn recorded(db: &Connection, key: &str, retry: bool) -> Result<bool> {
    let status: Option<String> = db
        .query_row("SELECT status FROM tracks WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(match status.as_deref().map(Status::read) {
        Some(Status::Done) => {
            !retry
                || load(db, key, false)
                    .with_context(|| format!("cannot read the recording of {key}"))?
                    .is_some_and(|recorded| recorded.status == Status::Done)
        }
        Some(Status::Timeout | Status::Failed | Status::Unanswered) => !retry,
        Some(Status::Partial) | None => false,
    })
}

/// Records one track's stream, writing each successful event as it arrives.
async fn stream(
    db: &Connection,
    http: &reqwest::Client,
    url: &str,
    api: &str,
    entry: &Entry,
) -> Result<(Status, usize, Option<u64>)> {
    begin(db, &entry.key, api)?;
    let body = serde_json::to_vec(&Request::from(&entry.query))?;
    let started = Instant::now();
    let finish = |status: Status, done: Option<u64>, error: Option<String>| {
        db.execute(
            "UPDATE tracks SET status = ?2, done_ms = ?3, error = ?4 WHERE key = ?1",
            params![entry.key, status.name(), done.map(|ms| ms as i64), error],
        )
    };

    let outcome = tokio::time::timeout(TRACK_TIMEOUT, async {
        let mut response = http
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/x-ndjson")
            .body(body)
            .send()
            .await
            .map_err(|error| failure(&error))?;
        if !response.status().is_success() {
            return Err(format!("http {}", response.status().as_u16()));
        }
        let mut buffer = Vec::new();
        let mut seq = 0usize;
        let mut answered = false;
        loop {
            let chunk = response.chunk().await.map_err(|error| failure(&error))?;
            let eof = chunk.is_none();
            if let Some(chunk) = chunk {
                buffer.extend_from_slice(&chunk);
            }
            while let Some(at) = buffer.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = buffer.drain(..=at).collect();
                let ms = started.elapsed().as_millis() as u64;
                match take(&line).map_err(|error| format!("bad event: {error:#}"))? {
                    Taken::Skip => {}
                    Taken::Done => return ended(answered, seq, ms),
                    Taken::Reply(source, text, found) => {
                        answered |= answers(source, found);
                        db.execute(
                            "INSERT INTO events (key, seq, ms, source, line)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![entry.key, seq as i64, ms as i64, source, text],
                        )
                        .map_err(|error| format!("cannot store an event: {error}"))?;
                        seq += 1;
                    }
                }
            }
            if eof {
                return Err("the stream ended without done".to_owned());
            }
        }
    })
    .await;

    Ok(match outcome {
        Ok(Ok((events, done))) => {
            finish(Status::Done, done, None)?;
            (Status::Done, events, done)
        }
        Ok(Err(error)) => {
            finish(Status::Failed, None, Some(error))?;
            (Status::Failed, events_of(db, &entry.key)?, None)
        }
        Err(_) => {
            finish(Status::Timeout, None, None)?;
            (Status::Timeout, events_of(db, &entry.key)?, None)
        }
    })
}

/// What one NDJSON line of the stream means for the recording.
enum Taken {
    Skip,
    Done,
    /// A recognised source's reply, its line, and whether it carried sheets.
    Reply(&'static str, String, bool),
}

fn take(line: &[u8]) -> Result<Taken> {
    let text = std::str::from_utf8(line)?.trim();
    if text.is_empty() {
        return Ok(Taken::Skip);
    }
    let event: Event = serde_json::from_str(text)?;
    Ok(match event.into_reply() {
        Ok(Some((source, hits))) => Taken::Reply(source, text.to_owned(), !hits.is_empty()),
        Ok(None) => Taken::Done,
        Err(_) => Taken::Skip,
    })
}

/// The outcome of a `done` after `replies` recognised replies, `answered` when one of them
/// answers the lookup. Like Desktop, a stream in which every core source failed and no optional
/// source found sheets is a failure, while a core reply with no sheets is an answer.
fn ended(answered: bool, replies: usize, ms: u64) -> Result<(usize, Option<u64>), String> {
    match answered {
        false => Err("no core lyrics source answered".to_owned()),
        true => Ok((replies, Some(ms))),
    }
}

/// A request error by kind only, so no address or header reaches the recording.
fn failure(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_redirect() {
        "redirect"
    } else if error.is_body() || error.is_decode() {
        "body"
    } else {
        "request"
    };
    kind.to_owned()
}

fn events_of(db: &Connection, key: &str) -> Result<usize> {
    let count: i64 = db.query_row("SELECT COUNT(*) FROM events WHERE key = ?1", [key], |row| {
        row.get(0)
    })?;
    Ok(count as usize)
}

/// A track's recording, with `core_only` leaving out the optional sources. Replies from a
/// source this build does not know are skipped. A finished stream whose kept replies do not
/// answer the lookup reads as unanswered, with no finish time, since Desktop would have
/// reported it as failed.
fn load(db: &Connection, key: &str, core_only: bool) -> Result<Option<Recorded>> {
    let Some((status, done_ms)) = db
        .query_row(
            "SELECT status, done_ms FROM tracks WHERE key = ?1",
            [key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut statement =
        db.prepare("SELECT ms, source, line FROM events WHERE key = ?1 ORDER BY seq")?;
    let mut rows = statement.query([key])?;
    let mut seen = BTreeSet::new();
    let mut events = Vec::new();
    let mut answered = false;
    while let Some(row) = rows.next()? {
        // Skip new sources before decoding their potentially unfamiliar sheet format.
        let column = row.get::<_, String>(1)?;
        let Some(source) = music::lyrics_wire::source(&column) else {
            continue;
        };
        if core_only && !SOURCES.contains(&source) {
            continue;
        }
        let event: Event = serde_json::from_str(&row.get::<_, String>(2)?)
            .context("cannot read a recorded event")?;
        let (name, hits) = event
            .into_reply()?
            .context("a recorded event is not a reply")?;
        ensure!(
            source == name,
            "a recorded reply is filed under another source"
        );
        seen.insert(source);
        answered |= answers(source, !hits.is_empty());
        events.push((row.get::<_, i64>(0)? as u64, source, hits));
    }
    let mut status = Status::read(&status);
    let mut done_ms = done_ms.map(|ms| ms as u64);
    if status == Status::Done {
        if !answered {
            status = Status::Unanswered;
            done_ms = None;
        } else if core_only && seen.len() == SOURCES.len() {
            // With no missing core responses, completion needn't wait for an extra source.
            // A failed source has no timestamp, so otherwise keep the observed finish time.
            done_ms = events.last().map(|(ms, ..)| *ms);
        }
    }
    Ok(Some(Recorded {
        status,
        done_ms,
        events,
    }))
}

fn replay(
    db: &Connection,
    entries: &[&Entry],
    deadline: u64,
    verbose: bool,
    core_only: bool,
    candidate: Option<&Path>,
) -> Result<()> {
    // Old recordings could combine runs made against different APIs.
    let count: i64 = db.query_row("SELECT COUNT(DISTINCT api) FROM tracks", [], |row| {
        row.get(0)
    })?;
    if count > 1 {
        bail!("the recording mixes APIs; record again with a separate --db for each API");
    }
    let mut samples = candidate.map(candidate::read).transpose()?;
    if let Some(samples) = &samples {
        ensure!(
            samples.len() == entries.len() && entries.iter().all(|e| samples.contains_key(&e.key)),
            "the candidate keys must match the entire selected sample"
        );
    }
    let mut screen = candidate::Screen::default();
    let mut forecasts = Vec::new();
    let mut missing = 0;
    let mut statuses: BTreeMap<&'static str, usize> = BTreeMap::new();
    for entry in entries {
        let Some(mut recorded) = load(db, &entry.key, core_only)? else {
            missing += 1;
            continue;
        };
        *statuses.entry(recorded.status.name()).or_default() += 1;
        let baseline = if recorded.status != Status::Partial
            && let Some(sample) = samples.as_mut().and_then(|s| s.remove(&entry.key))
        {
            screen.add(entry, &mut recorded, sample, deadline, verbose)
        } else {
            None
        };
        let Some(forecast) = recorded.replay(entry, deadline) else {
            continue;
        };
        if let Some(before) = baseline {
            screen.compare(&before, &forecast);
        }
        if verbose {
            print_track(&forecast);
        }
        forecasts.push(forecast);
    }
    if core_only {
        println!("Core sources only, using the same recorded arrival times.");
    }
    if candidate.is_some() {
        screen.report();
    }
    report(&forecasts, entries.len(), missing, &statuses, deadline);
    Ok(())
}

impl Recorded {
    /// Exclude interrupted recordings in both arms. A failed lookup still counts, with
    /// any useful replies that arrived before the failure.
    fn replay(self, entry: &Entry, deadline: u64) -> Option<Forecast> {
        (self.status != Status::Partial).then(|| forecast(entry, self, deadline))
    }
}

/// Replays one track's arrivals as the player would see them.
fn forecast(entry: &Entry, recorded: Recorded, deadline: u64) -> Forecast {
    let query = &entry.query;
    let mut hits: Vec<LyricsHit> = Vec::new();
    let mut points = Vec::new();
    let mut shown: Vec<Option<LyricsHit>> = Vec::new();
    let mut first_native = None;
    let mut sources = BTreeSet::new();
    for (ms, source, arrived) in recorded.events {
        sources.insert(source);
        if first_native.is_none()
            && let Some(hit) = arrived
                .iter()
                .find(|hit| lyrics::eligible(query, hit) && lyrics::native_timing(query, hit))
        {
            first_native = Some((ms, lyrics::same_performance(query, hit)));
        }
        hits.extend(arrived);
        let ranked = lyrics::rank_with_priority(query, hits.clone(), &[], true);
        let excellent = ranked
            .first()
            .is_some_and(|hit| lyrics::excellent(query, hit));
        points.push(Point {
            ms,
            usable: !ranked.is_empty(),
            excellent,
        });
        shown.push(ranked.first().cloned());
    }

    let lock = lock(&points, recorded.done_ms, deadline);
    let locked = lock.and_then(|lock| shown[lock.point].clone());
    let ranked = lyrics::rank_with_priority(query, hits.clone(), &[], true);
    let best = ranked.first();
    // Desktop settles on instrumental only once the stream is done and nothing can be shown.
    let instrumental =
        recorded.status == Status::Done && ranked.is_empty() && lyrics::instrumental(query, &hits);
    let describe = |hit: &LyricsHit| Pick::of(query, hit);
    // Showing nothing is not a pick, so a track that failed or found nothing is never the same.
    let same = match (&locked, best) {
        (Some(locked), Some(best)) => locked.source == best.source && locked.lyrics == best.lyrics,
        _ => false,
    };
    let grade = |hit: &LyricsHit| lyrics::automatic_grade(query, hit);
    let full = best.map(grade);
    let gains = sources
        .iter()
        .copied()
        .filter(|source| {
            let without: Vec<LyricsHit> = hits
                .iter()
                .filter(|hit| hit.source != *source)
                .cloned()
                .collect();
            lyrics::rank_with_priority(query, without, &[], true)
                .first()
                .map(grade)
                < full
        })
        .collect();

    Forecast {
        key: entry.key.clone(),
        title: format!("{} — {}", query.title, query.artist),
        first_ms: points.first().map(|point| point.ms),
        first_native,
        done_ms: recorded.done_ms,
        lock,
        instrumental,
        locked: locked.as_ref().map(describe),
        best: best.map(describe),
        same,
        sources,
        gains,
    }
}

/// When the player shows a sheet: at once for an excellent one, else the best at the deadline,
/// or when the stream ends before it, or the first usable arrival after it. `done` is `None`
/// for a stream that never finished.
fn lock(points: &[Point], done: Option<u64>, deadline: u64) -> Option<Lock> {
    let mut last: Option<usize> = None;
    for (index, point) in points.iter().enumerate() {
        if point.ms > deadline
            && let Some(before) = last.filter(|&before| points[before].usable)
        {
            return Some(Lock {
                ms: deadline,
                point: before,
                reason: Reason::Deadline,
            });
        }
        if point.excellent {
            return Some(Lock {
                ms: point.ms,
                point: index,
                reason: Reason::Excellent,
            });
        }
        if point.ms > deadline && point.usable {
            return Some(Lock {
                ms: point.ms,
                point: index,
                reason: Reason::Late,
            });
        }
        last = Some(index);
    }
    let last = last.filter(|&last| points[last].usable)?;
    Some(match done {
        Some(done) if done < deadline => Lock {
            ms: done.max(points[last].ms),
            point: last,
            reason: Reason::Done,
        },
        _ => Lock {
            ms: deadline,
            point: last,
            reason: Reason::Deadline,
        },
    })
}

fn print_track(forecast: &Forecast) {
    let shown = |value: Option<Pick>| match value {
        Some(pick) => format!(
            "{}/{}{}",
            pick.source,
            pick.tier.name(),
            match pick.grade == Grade::Excellent {
                true => "*",
                false => "",
            }
        ),
        None => "-".to_owned(),
    };
    println!(
        "{:<12} {:>6} {:<9} locked {:<24} best {:<24} {}",
        forecast.key,
        forecast
            .lock
            .map(|lock| format!("{}ms", lock.ms))
            .unwrap_or_else(|| "-".to_owned()),
        match (forecast.lock, forecast.instrumental) {
            (Some(lock), _) => format!("{:?}", lock.reason).to_lowercase(),
            (None, true) => "instrum.".to_owned(),
            (None, false) => String::new(),
        },
        shown(forecast.locked),
        shown(forecast.best),
        clip(&forecast.title, 48),
    );
}

fn report(
    forecasts: &[Forecast],
    sampled: usize,
    missing: usize,
    statuses: &BTreeMap<&'static str, usize>,
    deadline: u64,
) {
    let replayed = forecasts.len();
    println!(
        "\nsample {sampled}, replayed {replayed}, unrecorded {missing}, deadline {deadline} ms"
    );
    println!(
        "recorded: {}",
        statuses
            .iter()
            .map(|(status, count)| format!("{status} {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if replayed == 0 {
        return;
    }
    let times = |pick: &dyn Fn(&Forecast) -> Option<u64>| {
        let mut values: Vec<u64> = forecasts.iter().filter_map(pick).collect();
        values.sort_unstable();
        values
    };
    println!("\ntimings (ms)          n    p50    p90    p95    max");
    for (name, values) in [
        ("first arrival", times(&|f: &Forecast| f.first_ms)),
        (
            "first displayed",
            times(&|f: &Forecast| f.lock.map(|lock| lock.ms)),
        ),
        (
            "native available",
            times(&|f| f.first_native.map(|(ms, _)| ms)),
        ),
        (
            "native displayed",
            times(&|f| (f.locked?.tier == Tier::Worded).then_some(f.lock?.ms)),
        ),
        (
            "fallback display",
            times(&|f| (f.locked?.grade != Grade::Excellent).then_some(f.lock?.ms)),
        ),
        ("done", times(&|f: &Forecast| f.done_ms)),
    ] {
        println!(
            "  {name:<17} {:>4} {:>6} {:>6} {:>6} {:>6}",
            values.len(),
            quantile(&values, 0.5),
            quantile(&values, 0.9),
            quantile(&values, 0.95),
            values.last().map(u64::to_string).unwrap_or_default(),
        );
    }

    let mut reasons: BTreeMap<Reason, usize> = BTreeMap::new();
    for lock in forecasts.iter().filter_map(|f| f.lock) {
        *reasons.entry(lock.reason).or_default() += 1;
    }
    println!(
        "\ndisplayed {} of {replayed} ({}): {}",
        reasons.values().sum::<usize>(),
        percent(reasons.values().sum(), replayed),
        reasons
            .iter()
            .map(|(reason, count)| format!("{} {count}", format!("{reason:?}").to_lowercase()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let instrumental = forecasts.iter().filter(|f| f.instrumental).count();
    println!(
        "instrumental {instrumental} of {replayed} ({}), shown once done with no lyrics",
        percent(instrumental, replayed)
    );

    println!("\nquality             locked   final");
    for tier in [Tier::Worded, Tier::Synced, Tier::Plain, Tier::None] {
        let locked = forecasts
            .iter()
            .filter(|f| !f.instrumental)
            .filter(|f| f.locked.map_or(Tier::None, |pick| pick.tier) == tier)
            .count();
        let best = forecasts
            .iter()
            .filter(|f| !f.instrumental)
            .filter(|f| f.best.map_or(Tier::None, |pick| pick.tier) == tier)
            .count();
        println!("  {:<16} {locked:>7} {best:>7}", tier.name());
    }
    let detail = |label: &str, has: fn(Pick) -> bool| {
        let locked = forecasts
            .iter()
            .filter(|f| f.locked.is_some_and(has))
            .count();
        let best = forecasts.iter().filter(|f| f.best.is_some_and(has)).count();
        println!("  {label:<16} {locked:>7} {best:>7}");
    };
    detail("excellent", |p| p.grade == Grade::Excellent);
    detail("performance", |p| p.same_performance);
    detail("counter voice", |p| p.counter);
    detail("background", |p| p.background);
    detail("writers", |p| p.writers);
    let native = forecasts.iter().filter_map(|f| f.first_native);
    println!(
        "matching performance labels on first native sheet: {} of {}",
        native.clone().filter(|(_, matched)| *matched).count(),
        native.count(),
    );
    let same = forecasts.iter().filter(|f| f.same).count();
    let displayed = forecasts.iter().filter(|f| f.locked.is_some()).count();
    let worse = forecasts
        .iter()
        .filter(|f| f.locked.map(|p| p.grade) < f.best.map(|p| p.grade))
        .count();
    println!(
        "locked is the final pick for {same} ({}, {displayed} displayed), a lower grade than \
         final for {worse} ({})",
        percent(same, replayed),
        percent(worse, replayed)
    );

    let mut table: BTreeMap<&'static str, [usize; 4]> = BTreeMap::new();
    for forecast in forecasts {
        for &source in &forecast.sources {
            table.entry(source).or_default()[0] += 1;
        }
        if let Some(pick) = forecast.locked {
            table.entry(pick.source).or_default()[1] += 1;
        }
        if let Some(pick) = forecast.best {
            table.entry(pick.source).or_default()[2] += 1;
        }
        for &source in &forecast.gains {
            table.entry(source).or_default()[3] += 1;
        }
    }
    println!("\nsource           answered  locked   final  unique gain");
    for (source, [answered, locked, best, gains]) in table {
        println!("  {source:<14} {answered:>8} {locked:>7} {best:>7} {gains:>12}");
    }
    println!("(unique gain: tracks whose final grade drops without that source)");
}

fn quantile(sorted: &[u64], part: f64) -> String {
    if sorted.is_empty() {
        return String::new();
    }
    let index = ((sorted.len() - 1) as f64 * part).round() as usize;
    sorted[index].to_string()
}

fn percent(part: usize, whole: usize) -> String {
    match whole {
        0 => "-".to_owned(),
        _ => format!("{:.0}%", part as f64 * 100.0 / whole as f64),
    }
}

fn clip(text: &str, width: usize) -> String {
    match text.chars().count() > width {
        true => format!("{}…", text.chars().take(width - 1).collect::<String>()),
        false => text.to_owned(),
    }
}

/// FNV-1a, stable across runs and platforms unlike the standard hasher.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(ms: u64, usable: bool, excellent: bool) -> Point {
        Point {
            ms,
            usable,
            excellent,
        }
    }

    #[test]
    fn samples_nest_and_cover_the_dataset() {
        let entries = dataset().unwrap();
        assert!(entries.len() >= 250);
        let small: Vec<_> = sample(&entries, 10).iter().map(|e| &e.key).collect();
        let large: Vec<_> = sample(&entries, 50).iter().map(|e| &e.key).collect();
        assert_eq!(small, large[..10]);
        assert_eq!(sample(&entries, 250).len(), 250);
    }

    #[test]
    fn excellent_arrival_is_shown_at_once() {
        let points = [point(200, true, false), point(400, true, true)];
        let lock = lock(&points, Some(900), DEADLINE_MS).unwrap();
        assert_eq!(
            (lock.ms, lock.point, lock.reason),
            (400, 1, Reason::Excellent)
        );
    }

    #[test]
    fn best_so_far_is_shown_at_the_deadline() {
        let points = [point(300, true, false), point(DEADLINE_MS + 1, true, true)];
        let lock = lock(&points, Some(DEADLINE_MS + 100), DEADLINE_MS).unwrap();
        assert_eq!(
            (lock.ms, lock.point, lock.reason),
            (DEADLINE_MS, 0, Reason::Deadline)
        );
    }

    #[test]
    fn an_early_done_shows_the_best_at_once() {
        let points = [point(300, true, false)];
        let lock = lock(&points, Some(450), DEADLINE_MS).unwrap();
        assert_eq!((lock.ms, lock.reason), (450, Reason::Done));
    }

    #[test]
    fn the_first_usable_arrival_after_the_deadline_is_shown() {
        let points = [point(200, false, false), point(1800, true, false)];
        let lock = lock(&points, Some(2000), DEADLINE_MS).unwrap();
        assert_eq!((lock.ms, lock.point, lock.reason), (1800, 1, Reason::Late));
    }

    #[test]
    fn nothing_usable_shows_nothing() {
        assert_eq!(
            lock(&[point(200, false, false)], Some(300), DEADLINE_MS),
            None
        );
        assert_eq!(lock(&[], Some(300), DEADLINE_MS), None);
    }

    #[test]
    fn an_unfinished_stream_waits_for_the_deadline() {
        let lock = lock(&[point(100, true, false)], None, DEADLINE_MS).unwrap();
        assert_eq!((lock.ms, lock.reason), (DEADLINE_MS, Reason::Deadline));
    }

    #[test]
    fn the_recording_survives_an_interrupted_track() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute(
            "INSERT INTO tracks (key, api, status) VALUES ('a', 'x', 'partial')",
            [],
        )
        .unwrap();
        event(&db, "a", 0, 12, "Kugou", &reply("Kugou", false));
        let recorded = load(&db, "a", false).unwrap().unwrap();
        assert_eq!(recorded.status, Status::Partial);
        assert!(matches!(recorded.events.as_slice(), [(12, "Kugou", hits)] if hits.is_empty()));
        assert!(load(&db, "b", false).unwrap().is_none());
    }

    fn recording() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db
    }

    /// A recorded reply line from `source`, with one synthetic sheet when `found`.
    fn reply(source: &'static str, found: bool) -> String {
        let hits = match found {
            true => vec![LyricsHit {
                source,
                lyrics: Lyrics::Plain {
                    text: "one".to_owned(),
                    romanized: None,
                },
                title: "Song".to_owned(),
                artist: "Band".to_owned(),
                ..LyricsHit::default()
            }],
            false => Vec::new(),
        };
        serde_json::to_string(&Event::reply(source, hits)).unwrap()
    }

    fn event(db: &Connection, key: &str, seq: i64, ms: i64, source: &str, line: &str) {
        db.execute(
            "INSERT INTO events (key, seq, ms, source, line) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key, seq, ms, source, line],
        )
        .unwrap();
    }

    fn done(db: &Connection, key: &str, ms: i64) {
        db.execute(
            "INSERT INTO tracks (key, api, status, done_ms) VALUES (?1, 'x', 'done', ?2)",
            params![key, ms],
        )
        .unwrap();
    }

    #[test]
    fn core_replay_releases_at_last_core_reply_only_when_all_answered() {
        let db = recording();
        db.execute(
            "INSERT INTO tracks (key, api, status, done_ms) VALUES ('k','x','done',1800)",
            [],
        )
        .unwrap();
        assert_eq!(
            load(&db, "k", false).unwrap().unwrap().status,
            Status::Unanswered
        );
        for (index, source) in SOURCES.iter().enumerate() {
            let index = index as i64;
            event(&db, "k", index, 100 + index, source, &reply(source, false));
        }
        event(&db, "k", 100, 1700, "QQ Music", &reply("QQ Music", true));
        let baseline = load(&db, "k", true).unwrap().unwrap();
        assert_eq!(baseline.events.len(), SOURCES.len());
        assert_eq!(baseline.done_ms, Some(99 + SOURCES.len() as u64));
        let all = load(&db, "k", false).unwrap().unwrap();
        assert_eq!(all.events.len(), SOURCES.len() + 1);
        assert_eq!(all.done_ms, Some(1800));
        db.execute("DELETE FROM events WHERE seq = 0", []).unwrap();
        assert_eq!(load(&db, "k", true).unwrap().unwrap().done_ms, Some(1800));
    }

    #[test]
    fn another_api_needs_its_own_recording() {
        let db = recording();
        same_api(&db, "https://a").unwrap();
        begin(&db, "k", "https://a").unwrap();
        same_api(&db, "https://a").unwrap();
        assert!(same_api(&db, "https://b").is_err());
        begin(&db, "another", "https://b").unwrap();
        assert!(replay(&db, &[], 1000, false, false, None).is_err());
    }

    #[test]
    fn a_new_attempt_clears_the_last_one() {
        let db = recording();
        db.execute(
            "INSERT INTO tracks (key, api, status, done_ms, error) VALUES ('k', 'x', 'failed', 5, 'e')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events (key, seq, ms, source, line) VALUES ('k', 0, 1, 's', '{}')",
            [],
        )
        .unwrap();
        begin(&db, "k", "x").unwrap();
        let recorded = load(&db, "k", false).unwrap().unwrap();
        assert_eq!(recorded.status, Status::Partial);
        assert_eq!(recorded.done_ms, None);
        assert!(recorded.events.is_empty());
    }

    #[test]
    fn a_recorder_keeps_others_off_the_recording() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("replay.sqlite");
        let recorder = claim(&path, true).unwrap();
        assert!(claim(&path, true).is_err());
        assert!(claim(&path, false).is_err());
        drop(recorder);
        let reader = claim(&path, false).unwrap();
        let _second = claim(&path, false).unwrap();
        assert!(claim(&path, true).is_err());
        drop(reader);
    }

    #[test]
    fn done_without_a_reply_is_a_failure() {
        assert!(ended(false, 0, 40).is_err());
        assert!(ended(false, 2, 40).is_err());
        assert_eq!(ended(true, 1, 40), Ok((1, Some(40))));
    }

    #[test]
    fn a_recorded_reply_says_whether_it_answers() {
        let taken = |line: String| match take(format!("{line}\n").as_bytes()).unwrap() {
            Taken::Reply(source, _, found) => Some(answers(source, found)),
            _ => None,
        };
        assert_eq!(taken(reply("QQ Music", false)), Some(false));
        assert_eq!(taken(reply("QQ Music", true)), Some(true));
        assert_eq!(taken(reply("NetEase", false)), Some(true));
        assert_eq!(taken(reply("Future", true)), None);
    }

    #[test]
    fn only_empty_optional_replies_are_a_failure_that_retry_redoes() {
        let db = recording();
        done(&db, "k", 900);
        event(&db, "k", 0, 300, "QQ Music", &reply("QQ Music", false));
        event(&db, "k", 1, 400, "Kuwo", &reply("Kuwo", false));
        let recorded = load(&db, "k", false).unwrap().unwrap();
        assert_eq!(
            (recorded.status, recorded.done_ms),
            (Status::Unanswered, None)
        );
        assert!(super::recorded(&db, "k", false).unwrap());
        assert!(!super::recorded(&db, "k", true).unwrap());
        done(&db, "fine", 900);
        event(&db, "fine", 0, 300, "Kugou", &reply("Kugou", false));
        assert!(super::recorded(&db, "fine", true).unwrap());
    }

    #[test]
    fn an_optional_sheet_survives_failed_core_sources_but_not_a_core_only_replay() {
        let db = recording();
        done(&db, "k", 900);
        event(&db, "k", 0, 300, "Kuwo", &reply("Kuwo", false));
        event(&db, "k", 1, 400, "QQ Music", &reply("QQ Music", true));
        let all = load(&db, "k", false).unwrap().unwrap();
        assert_eq!((all.status, all.done_ms), (Status::Done, Some(900)));
        assert_eq!(all.events.len(), 2);
        let core = load(&db, "k", true).unwrap().unwrap();
        assert_eq!((core.status, core.events.len()), (Status::Unanswered, 0));
        let entry = Entry {
            key: "k".to_owned(),
            query: LyricsQuery {
                title: "Song".to_owned(),
                artist: "Band".to_owned(),
                ..LyricsQuery::default()
            },
        };
        let shown = all.replay(&entry, DEADLINE_MS).unwrap();
        assert_eq!(shown.locked.map(|pick| pick.source), Some("QQ Music"));
        let missed = core.replay(&entry, DEADLINE_MS).unwrap();
        assert!(!missed.same);
        assert_eq!(
            (missed.lock, missed.best, missed.done_ms),
            (None, None, None)
        );
    }

    #[test]
    fn replay_skips_unknown_sources_but_refuses_corrupt_known_replies() {
        let db = recording();
        done(&db, "k", 900);
        event(&db, "k", 0, 200, "Future", &reply("Future", true));
        event(&db, "k", 1, 300, "Kugou", &reply("Kugou", false));
        let recorded = load(&db, "k", false).unwrap().unwrap();
        assert_eq!(recorded.status, Status::Done);
        assert!(matches!(recorded.events.as_slice(), [(300, "Kugou", hits)] if hits.is_empty()));

        done(&db, "moved", 900);
        event(&db, "moved", 0, 200, "NetEase", &reply("Kugou", false));
        assert!(load(&db, "moved", false).is_err());
        done(&db, "headless", 900);
        event(&db, "headless", 0, 200, "Kugou", "{}");
        assert!(load(&db, "headless", false).is_err());
        done(&db, "bad-sheet", 900);
        let broken = reply("Kugou", true).replace("\"one\"", "17");
        event(&db, "bad-sheet", 0, 200, "Kugou", &broken);
        assert!(load(&db, "bad-sheet", false).is_err());
    }

    /// A query with an eight-second word-timed sheet, clipped on longer tracks.
    fn native_example(seconds: u64) -> (Entry, LyricsHit) {
        let entry = Entry {
            key: "trial".into(),
            query: LyricsQuery {
                title: "Song".into(),
                artist: "Band".into(),
                duration: Duration::from_secs(seconds),
                ..Default::default()
            },
        };
        let lines = lyrics::lrc::parse(
            "[00:01]<00:01>one <00:01.30>two<00:02>\n\
             [00:03]<00:03>three <00:03.20>four<00:04>\n\
             [00:05]<00:05>five <00:05.60>six<00:06>\n\
             [00:07]<00:07>seven <00:07.45>eight<00:08>",
        );
        let native = LyricsHit {
            source: "Kugou",
            title: entry.query.title.clone(),
            artist: entry.query.artist.clone(),
            duration: Some(entry.query.duration),
            lyrics: Lyrics::Synced {
                lines: lines.into(),
            },
            ..Default::default()
        };
        (entry, native)
    }

    #[test]
    fn late_native_timing_does_not_rewrite_the_displayed_fallback() {
        let (entry, native) = native_example(10);
        let plain = LyricsHit {
            source: "LrcLib",
            lyrics: lyrics::plain("sample"),
            ..native.clone()
        };
        let recorded = Recorded {
            status: Status::Done,
            done_ms: Some(2000),
            events: vec![
                (100, plain.source, vec![plain]),
                (1500, native.source, vec![native]),
            ],
        };
        let result = forecast(&entry, recorded, 1300);
        assert_eq!(result.lock.unwrap().ms, 1300);
        assert_eq!(result.locked.unwrap().tier, Tier::Plain);
        assert_eq!(result.first_native, Some((1500, true)));
        assert_eq!(result.best.unwrap().tier, Tier::Worded);
    }

    #[test]
    fn a_clipped_native_arrival_counts_even_when_a_longer_duplicate_wins() {
        let (entry, clip) = native_example(30);
        let full = LyricsHit {
            lyrics: Lyrics::Synced { lines: lyrics::lrc::parse(
                "[00:01]<00:01>one <00:01.30>two<00:02>\n[00:09]three four\n[00:16]five six\n[00:25]seven eight",
            ).into() },
            ..clip.clone()
        };
        assert_eq!(
            lyrics::rank_with_priority(&entry.query, vec![full.clone(), clip.clone()], &[], true)
                .len(),
            1
        );
        let result = forecast(
            &entry,
            Recorded {
                status: Status::Done,
                done_ms: Some(300),
                events: vec![
                    (100, full.source, vec![full]),
                    (200, clip.source, vec![clip]),
                ],
            },
            1300,
        );
        assert_eq!(result.first_native, Some((200, true)));
        assert_eq!(result.locked.unwrap().tier, Tier::Synced);
        assert_eq!(result.best.unwrap().tier, Tier::Synced);
    }

    #[test]
    fn instrumental_is_settled_only_once_done() {
        let entry = Entry {
            key: "k".to_owned(),
            query: LyricsQuery {
                title: "Song".to_owned(),
                artist: "Band".to_owned(),
                album: None,
                duration: Duration::from_secs(200),
                track: None,
            },
        };
        let hit = LyricsHit {
            candidate: None,
            source: "LrcLib",
            trust: 0,
            lyrics: Lyrics::Plain {
                text: String::new(),
                romanized: None,
            },
            instrumental: true,
            title: "Song".to_owned(),
            artist: "Band".to_owned(),
            album: None,
            duration: Some(Duration::from_secs(200)),
            writers: Vec::new(),
        };
        let recorded = |status| Recorded {
            status,
            done_ms: Some(300),
            events: vec![(200, "LrcLib", vec![hit.clone()])],
        };
        let done = forecast(&entry, recorded(Status::Done), DEADLINE_MS);
        assert!(done.instrumental);
        assert_eq!(done.lock, None);
        let cut = forecast(&entry, recorded(Status::Timeout), DEADLINE_MS);
        assert!(!cut.instrumental);
    }
}
