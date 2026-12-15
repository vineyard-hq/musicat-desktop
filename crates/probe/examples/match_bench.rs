//! Records what the live catalogs answer every search of the import matcher's ladder, for the
//! offline matching benchmark in `logic`, and measures a live import.
//!
//! `MODE=record` (the default) asks every tier's search for every dataset entry, whatever the
//! budget and however early the ladder would stop, then the track lists of the first album hits
//! of every album search in the file, and appends each answer to the answers file as metadata
//! only. An answer already there is not asked again, so an interrupted run resumes. `MODE=measure` runs the real ladder with the
//! default policy against the live catalogs, in a shuffled order, and prints the requests each
//! recording took and the wall time after 50 and after 250 recordings. `MODE=albums` asks every
//! album track list already in the answers file again, appending each new answer to
//! `<ANSWERS>.albums` so an interrupted run resumes, then replaces the answers file with them in
//! their places and removes the progress file. One run at a time writes an answers file. `MODE=trim` reads the
//! answers file named by `RAW` and writes the committed fixtures to `ANSWERS`, keeping every
//! answer but leaving out the candidates whose title no entry asking for them could accept, as
//! judged with a far looser title test than the matcher's, and the fields nothing reads.
//!
//! Both read the YouTube Music catalog as a guest and SoundCloud as a guest, with no account,
//! at most `RATE` requests a second (4 by default), and back off when throttled.
//!
//! An album's track list is read the way the production provider reads it: the album page,
//! then every video row swapped for the catalog song it matches (`swap_playable`, one row at a
//! time so the pace holds), keeping that song's id and length. A row still a video after the
//! swap is recorded with the kind `video`, and every row keeps whether it can be played. Only
//! the video rows some entry asking for the album could accept by title are swapped, judged with
//! the trim's loose title test: the trim leaves every other row out of the fixtures anyway.
//!
//! ```sh
//! cargo run -p probe --example match_bench
//! MODE=measure SEED=7 cargo run -p probe --example match_bench
//! MODE=trim RAW=answers.raw.jsonl cargo run -p probe --example match_bench
//! ```
//!
//! `MODE=file FILE=<csv>` reads a playlist file with the import's own reader and matches its rows
//! live as an import does, the second look through Deezer and MusicBrainz included, printing
//! every candidate with its evidence and the verdict. `ROWS` (data rows from 1, comma-separated)
//! picks rows, `QUIET=1` prints only each row's verdict, and `MAX` caps the YouTube Music and
//! SoundCloud requests: the run stops before it would send more.
//!
//! Other switches: `DATA` (the benchmark folder, `crates/logic/src/matching/tests`), `ANSWERS`
//! (the answers file, `answers.jsonl` in `DATA`), `ONLY` (one entry key), `LIMIT` (the first n
//! entries), `ALBUM_HITS` (album track lists per album search, 3), `SOUNDCLOUD=0` to leave it out.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use logic::matching::recorded::{ALBUM_VIDEO, Entry, Recorded, Release, Song};
use logic::matching::{
    Candidate, Catalog, Endpoint, Import, Lookup, Memory, Outcome, Policy, Request, RequestKey,
    TitleMatch, Verdict, every_search, observe,
};
use music::features::GuestCatalog;
use music::import::SourceRecording;
use music::{Album, ItemId, Track, TrackId};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use ytmusic::nav::Nav as _;
use ytmusic::{Client, YtMusic, parse};

/// How long to wait after each refusal in a row before giving up on the run.
const BACKOFF: [u64; 4] = [15, 30, 60, 120];
/// The path to `musicVideoType` inside a raw YouTube Music `watchEndpoint`.
const VIDEO_TYPE: &[&str] = &[
    "watchEndpointMusicSupportedConfigs",
    "watchEndpointMusicConfig",
    "musicVideoType",
];

/// The live catalogs, asked one request at a time at a polite pace.
struct Live {
    youtube: Arc<YtMusic>,
    /// For an album's id, the entries that would open its track list, read as sources, so only
    /// rows one of them could accept are swapped. Empty asks every row to be swapped.
    askers: std::sync::Mutex<HashMap<String, Vec<SourceRecording>>>,
    soundcloud: Option<Arc<dyn GuestCatalog>>,
    next: Mutex<Instant>,
    gap: Duration,
    youtube_sent: AtomicU32,
    soundcloud_sent: AtomicU32,
    /// The recordings being matched, whose titles decide which album rows are swapped when no
    /// entry of the dataset asks for the album.
    current: std::sync::Mutex<Vec<SourceRecording>>,
    /// The most requests the run may send, when capped.
    cap: Option<u32>,
}

/// The live catalogs as the matcher sees them, counting what it asks.
struct Measured<'a> {
    live: &'a Live,
    asked: AtomicU32,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let data = std::env::var("DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../logic/src/matching/tests")
        });
    let answers = std::env::var("ANSWERS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| data.join("answers.jsonl"));
    let rate: f64 = number("RATE").unwrap_or(4.0);
    let mut entries = dataset(&data.join("dataset.jsonl"))?;
    if let Ok(only) = std::env::var("ONLY") {
        entries.retain(|entry| entry.key == only);
    }
    if let Some(limit) = number::<usize>("LIMIT") {
        entries.truncate(limit);
    }
    let live = Live {
        youtube: Arc::new(YtMusic::anonymous()),
        askers: std::sync::Mutex::new(HashMap::new()),
        soundcloud: (std::env::var("SOUNDCLOUD").as_deref() != Ok("0")).then(soundcloud::guest),
        next: Mutex::new(Instant::now()),
        gap: Duration::from_secs_f64(1.0 / rate),
        youtube_sent: AtomicU32::new(0),
        soundcloud_sent: AtomicU32::new(0),
        current: std::sync::Mutex::new(Vec::new()),
        cap: number("MAX"),
    };
    if std::env::var("MODE").as_deref() == Ok("trim") {
        let raw = std::env::var("RAW").context("MODE=trim needs RAW, the answers to trim")?;
        return trim(&entries, &PathBuf::from(raw), &answers);
    }
    let started = Instant::now();
    match std::env::var("MODE").as_deref() {
        Ok("measure") => measure(&live, entries).await?,
        Ok("file") => file(&live).await?,
        Ok("albums") => {
            *live.askers.lock().unwrap() = album_askers(&entries, &answers)?;
            albums(&live, &answers).await?
        }
        _ => record(&live, &entries, &answers).await?,
    }
    eprintln!(
        "sent {} YouTube Music and {} SoundCloud requests in {:.0?}",
        live.youtube_sent.load(Ordering::Relaxed),
        live.soundcloud_sent.load(Ordering::Relaxed),
        started.elapsed()
    );
    Ok(())
}

/// Asks every search of every entry not yet in `answers`, and appends each answer. The album
/// track lists come after every search, so each is read for every entry whose album search opens
/// it, and so a run stopped between a search and its track lists asks for the missing lists when
/// it resumes.
async fn record(live: &Live, entries: &[Entry], answers: &PathBuf) -> Result<()> {
    let mut done: HashSet<RequestKey> = HashSet::new();
    if let Ok(text) = fs::read_to_string(answers) {
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let recorded: Recorded = serde_json::from_str(line).context("cannot read an answer")?;
            done.insert(recorded.request().key());
        }
    }
    eprintln!("{} answers already recorded", done.len());
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(answers)
        .context("cannot open the answers file")?;
    for (at, entry) in entries.iter().enumerate() {
        let source = entry.recording(at as u32);
        let mut fresh = 0;
        for request in every_search(&source) {
            if request.endpoint() == Endpoint::SoundCloud && live.soundcloud.is_none() {
                continue;
            }
            if done.contains(&request.key()) {
                continue;
            }
            let recorded = live.ask(&request).await?;
            keep(&mut file, &recorded)?;
            done.insert(request.key());
            fresh += 1;
        }
        eprintln!(
            "{:>3}/{} {:<24} {fresh} new answers",
            at + 1,
            entries.len(),
            entry.key
        );
    }
    let askers = album_askers(entries, answers)?;
    let ids: BTreeSet<String> = askers.keys().cloned().collect();
    *live.askers.lock().unwrap() = askers;
    let mut fresh = 0;
    for id in ids {
        let request = Request::AlbumTracks(ItemId::provider(&id));
        if done.contains(&request.key()) {
            continue;
        }
        let recorded = live.ask(&request).await?;
        keep(&mut file, &recorded)?;
        done.insert(request.key());
        fresh += 1;
    }
    eprintln!("{fresh} new album track lists");
    Ok(())
}

/// Asks every album track list in `answers` again and rewrites the file with the new answers in
/// their places. The new answers are kept in `<ANSWERS>.albums` until the rewrite is done, so an
/// interrupted run resumes, and the file is removed after it, so the next run asks again. The
/// answers file is replaced whole, never left half written, and a link to it is followed, so
/// the file it names is the one replaced.
async fn albums(live: &Live, answers: &PathBuf) -> Result<()> {
    let answers = &fs::canonicalize(answers).context("cannot find the answers")?;
    let text = fs::read_to_string(answers).context("cannot read the answers")?;
    // both are named by adding to the whole file name, so neither is ever the answers file
    let beside = |suffix: &str| {
        let mut name = answers.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    let progress = beside(".albums");
    let mut fresh_by_key: HashMap<RequestKey, String> = HashMap::new();
    if let Ok(done) = fs::read_to_string(&progress) {
        for line in done.lines().filter(|line| !line.trim().is_empty()) {
            let recorded: Recorded = serde_json::from_str(line)?;
            fresh_by_key.insert(recorded.request().key(), line.to_owned());
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&progress)
        .context("cannot open the album progress file")?;
    let mut lines = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let recorded: Recorded = serde_json::from_str(line).context("cannot read an answer")?;
        if recorded.endpoint != Endpoint::AlbumTracks {
            lines.push(line.to_owned());
            continue;
        }
        if let Some(done) = fresh_by_key.get(&recorded.request().key()) {
            lines.push(done.clone());
            continue;
        }
        let fresh = live.ask(&recorded.request()).await?;
        keep(&mut file, &fresh)?;
        lines.push(serde_json::to_string(&fresh)?);
        eprintln!(
            "{:<20} {} rows, {} still videos",
            recorded.query,
            fresh.songs.len(),
            fresh
                .songs
                .iter()
                .filter(|song| song.kind.as_deref() == Some(ALBUM_VIDEO))
                .count()
        );
    }
    drop(file);
    let written = beside(".new");
    fs::write(&written, lines.join("\n") + "\n").context("cannot write the answers")?;
    fs::rename(&written, answers).context("cannot replace the answers")?;
    fs::remove_file(&progress).context("cannot remove the album progress file")
}

/// For every album id in `answers`, the entries whose album search would open its track list.
fn album_askers(
    entries: &[Entry],
    answers: &PathBuf,
) -> Result<HashMap<String, Vec<SourceRecording>>> {
    let album_hits: usize = number("ALBUM_HITS").unwrap_or(3);
    let text = fs::read_to_string(answers).context("cannot read the answers")?;
    let mut searches: HashMap<RequestKey, Vec<String>> = HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let recorded: Recorded = serde_json::from_str(line)?;
        if recorded.endpoint == Endpoint::Albums {
            let ids = recorded
                .albums
                .iter()
                .take(album_hits)
                .map(|album| album.id.clone());
            searches.insert(recorded.request().key(), ids.collect());
        }
    }
    let mut askers: HashMap<String, Vec<SourceRecording>> = HashMap::new();
    for (at, entry) in entries.iter().enumerate() {
        let source = entry.recording(at as u32);
        for request in every_search(&source) {
            for id in searches.get(&request.key()).into_iter().flatten() {
                askers.entry(id.clone()).or_default().push(source.clone());
            }
        }
    }
    Ok(askers)
}

/// Runs the ladder live over `entries` in a shuffled order, as one import.
async fn measure(live: &Live, mut entries: Vec<Entry>) -> Result<()> {
    fastrand::seed(number("SEED").unwrap_or(7));
    fastrand::shuffle(&mut entries);
    let catalog = Measured {
        live,
        asked: AtomicU32::new(0),
    };
    let import = Import::new(&catalog, Memory::default(), Policy::default());
    let started = Instant::now();
    let mut counts = Vec::new();
    let mut outcomes = [0usize; 4];
    for (at, entry) in entries.iter().enumerate() {
        let matched = import.recording(&entry.recording(at as u32)).await;
        counts.push(matched.requests.len());
        outcomes[match &matched.verdict {
            Verdict::Decided(outcome) => match **outcome {
                Outcome::Confident { .. } => 0,
                Outcome::Ambiguous { .. } => 1,
                Outcome::NoMatch { .. } => 2,
            },
            Verdict::Deferred(_) => 3,
        }] += 1;
        let done = at + 1;
        if done == 50 || done == 250 || done == entries.len() {
            let spent: usize = counts.iter().sum();
            let mut sorted = counts.clone();
            sorted.sort_unstable();
            let p95 = sorted[(sorted.len() * 95).div_ceil(100).saturating_sub(1)];
            println!(
                "after {done} recordings: {:.1?} wall, {spent} requests, {:.2} a recording, p95 {p95}, \
                 confident/ambiguous/no match/deferred {outcomes:?}",
                started.elapsed(),
                spent as f64 / done as f64,
            );
        }
    }
    Ok(())
}

/// Writes `raw` to `out` without the candidates no entry asking for them could accept. A
/// candidate stays when, for any entry whose ladder would make its request, its title is more
/// than different under a policy far looser than any the benchmark compares.
fn trim(entries: &[Entry], raw: &PathBuf, out: &PathBuf) -> Result<()> {
    let text = fs::read_to_string(raw).with_context(|| format!("cannot read {raw:?}"))?;
    let answers: Vec<Recorded> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .context("cannot read an answer")?;
    let by_key: HashMap<RequestKey, usize> = answers
        .iter()
        .enumerate()
        .map(|(at, recorded)| (recorded.request().key(), at))
        .collect();
    let loose = loose();
    let mut askers: Vec<Vec<usize>> = vec![Vec::new(); answers.len()];
    for (at, entry) in entries.iter().enumerate() {
        for request in every_search(&entry.recording(at as u32)) {
            let Some(&found) = by_key.get(&request.key()) else {
                continue;
            };
            askers[found].push(at);
            for album in &answers[found].albums {
                let tracks = Request::AlbumTracks(ItemId::provider(&album.id)).key();
                if let Some(&listed) = by_key.get(&tracks) {
                    askers[listed].push(at);
                }
            }
        }
    }
    let (mut before, mut after) = (0, 0);
    let mut file = fs::File::create(out).context("cannot create the trimmed answers")?;
    for (recorded, askers) in answers.iter().zip(&askers) {
        let mut kept = recorded.clone();
        kept.songs.retain(|song| {
            let candidate = song.candidate(recorded.endpoint, true);
            askers.iter().any(|&at| {
                let source = entries[at].recording(at as u32);
                observe(&source, &candidate, &loose).title != TitleMatch::Different
            })
        });
        for song in &mut kept.songs {
            // a song listing without a kind is read as a song already
            if recorded.endpoint != Endpoint::Videos
                && song.kind.as_deref() == Some("MUSIC_VIDEO_TYPE_ATV")
            {
                song.kind = None;
            }
        }
        before += recorded.songs.len();
        after += kept.songs.len();
        keep(&mut file, &kept)?;
    }
    eprintln!(
        "kept {after} of {before} candidates in {} answers",
        answers.len()
    );
    Ok(())
}

/// A title test far looser than any policy the benchmark compares, for keeping candidates.
fn loose() -> Policy {
    Policy {
        near: 0.4,
        near_shortest: 3,
        ..Policy::default()
    }
}

impl Live {
    /// Asks one request, waiting its turn and backing off while the catalog refuses.
    async fn ask(&self, request: &Request) -> Result<Recorded> {
        let mut refused = 0;
        loop {
            self.wait().await;
            let sent = self.youtube_sent.load(Ordering::Relaxed)
                + self.soundcloud_sent.load(Ordering::Relaxed);
            if self.cap.is_some_and(|cap| sent >= cap) {
                bail!("the cap of {sent} requests is reached");
            }
            match self.send(request).await {
                Ok(recorded) => return Ok(recorded),
                Err(why) => {
                    let text = format!("{why:#}");
                    let throttled = text.contains("429") || text.contains("Too Many");
                    let Some(&pause) = BACKOFF.get(refused) else {
                        bail!("giving up on {request:?} after {refused} refusals: {text}");
                    };
                    refused += 1;
                    let pause = match throttled {
                        true => pause,
                        false => 2,
                    };
                    eprintln!("    {request:?} failed ({text}); waiting {pause} s");
                    tokio::time::sleep(Duration::from_secs(pause)).await;
                }
            }
        }
    }

    async fn wait(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }

    async fn send(&self, request: &Request) -> Result<Recorded> {
        let endpoint = request.endpoint();
        let query = request.query();
        let mut recorded = Recorded {
            endpoint,
            query: query.clone(),
            songs: Vec::new(),
            albums: Vec::new(),
        };
        match request {
            Request::Songs(_) | Request::Videos(_) => {
                let params = match endpoint {
                    Endpoint::Songs => ytmusic::search::SONGS,
                    _ => ytmusic::search::VIDEOS,
                };
                self.youtube_sent.fetch_add(1, Ordering::Relaxed);
                let response = self
                    .youtube
                    .execute_with(
                        "search",
                        Client::Music,
                        json!({ "query": query, "params": params }),
                        false,
                    )
                    .await?;
                recorded.songs = listed(&response);
            }
            Request::Albums(_) => {
                self.youtube_sent.fetch_add(1, Ordering::Relaxed);
                let albums = self.youtube.search_albums_with(&query, false).await?;
                recorded.albums = albums
                    .into_iter()
                    .map(|album| Release {
                        id: album.browse_id,
                        title: album.title,
                        artists: album
                            .artists
                            .into_iter()
                            .map(|artist| artist.name)
                            .collect(),
                        year: album.year,
                    })
                    .collect();
            }
            Request::AlbumTracks(_) => {
                self.youtube_sent.fetch_add(1, Ordering::Relaxed);
                let detail = self.youtube.album(&query).await?;
                let name = detail.album.title.clone();
                let askers = self
                    .askers
                    .lock()
                    .unwrap()
                    .get(&query)
                    .cloned()
                    .or_else(|| {
                        let current = self.current.lock().unwrap().clone();
                        (!current.is_empty()).then_some(current)
                    });
                let everything = self.askers.lock().unwrap().is_empty() && askers.is_none();
                let loose = loose();
                for track in detail.tracks {
                    // the production read path: each video swapped for the song it matches,
                    // here only when an entry asking could accept the row's title
                    let wanted = everything
                        || askers.as_ref().is_some_and(|askers| {
                            song(track.clone(), None).is_some_and(|row| {
                                let candidate = row.candidate(Endpoint::AlbumTracks, true);
                                askers.iter().any(|source| {
                                    observe(source, &candidate, &loose).title
                                        != TitleMatch::Different
                                })
                            })
                        });
                    let track = match track.is_video() && wanted {
                        true => {
                            self.wait().await;
                            self.youtube_sent.fetch_add(1, Ordering::Relaxed);
                            let mut swapped = self.youtube.swap_playable(vec![track]).await;
                            let Some(track) = swapped.pop() else {
                                continue;
                            };
                            track
                        }
                        false => track,
                    };
                    let kind = track.is_video().then(|| ALBUM_VIDEO.to_owned());
                    let Some(mut song) = song(track, kind) else {
                        continue;
                    };
                    if song.album.is_empty() {
                        song.album = name.clone();
                    }
                    recorded.songs.push(song);
                }
            }
            Request::SoundCloud(_) => {
                let Some(guest) = &self.soundcloud else {
                    bail!("SoundCloud is switched off");
                };
                self.soundcloud_sent.fetch_add(1, Ordering::Relaxed);
                recorded.songs = guest
                    .search_tracks(&query)
                    .await?
                    .into_iter()
                    .filter_map(uploaded)
                    .collect();
            }
            Request::Tracks(_) => bail!("the benchmark never checks remembered picks"),
        }
        Ok(recorded)
    }
}

#[async_trait]
impl Catalog for Measured<'_> {
    fn has_soundcloud(&self) -> bool {
        self.live.soundcloud.is_some()
    }

    async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::Songs(query.to_owned())).await
    }

    async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::Videos(query.to_owned())).await
    }

    async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup> {
        Ok(self
            .answer(Request::Albums(query.to_owned()))
            .await?
            .releases())
    }

    async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::AlbumTracks(album.clone())).await
    }

    async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::SoundCloud(query.to_owned())).await
    }

    async fn tracks(&self, _ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
        Err(Lookup::Failed)
    }
}

impl Measured<'_> {
    async fn answer(&self, request: Request) -> Result<Recorded, Lookup> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.live.ask(&request).await.map_err(|why| {
            eprintln!("    {why:#}");
            Lookup::Failed
        })
    }

    /// The answer as the production catalog reads it today, every video a fan upload.
    async fn candidates(&self, request: Request) -> Result<Vec<Candidate>, Lookup> {
        Ok(self.answer(request).await?.candidates(false))
    }
}

/// Matches the rows of the file `FILE` live, one at a time in their order as an import's
/// decisions are, with a second look through the enrichment catalogs for a row the list alone
/// left undecided, and prints what each request found and what was decided.
async fn file(live: &Live) -> Result<()> {
    let path = std::env::var("FILE").context("MODE=file needs FILE, the playlist file")?;
    let bytes = fs::read(&path).with_context(|| format!("cannot read {path}"))?;
    let sheet = logic::import::csv::read(&bytes).map_err(|why| anyhow::anyhow!("{why}"))?;
    let rows: Option<Vec<usize>> = std::env::var("ROWS").ok().map(|rows| {
        rows.split(',')
            .filter_map(|row| row.trim().parse().ok())
            .collect()
    });
    let quiet = std::env::var("QUIET").as_deref() == Ok("1");
    let client = reqwest::Client::builder()
        .build()
        .context("cannot build a client")?;
    let enrichers = import_sources::all(client).enrichers;
    let catalog = Shown {
        measured: Measured {
            live,
            asked: AtomicU32::new(0),
        },
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let policy = Policy::default();
    let import = Import::new(&catalog, Memory::default(), policy.clone());
    let mut enriched_calls = 0;
    println!(
        "{} rows read, {} unreadable",
        sheet.entries.len(),
        sheet.unreadable.len()
    );
    for source in &sheet.entries {
        let row = source.position as usize + 1;
        if rows.as_ref().is_some_and(|rows| !rows.contains(&row)) {
            continue;
        }
        *live.current.lock().unwrap() = vec![source.clone()];
        catalog.seen.lock().unwrap().clear();
        let artists: Vec<&str> = source
            .artists
            .iter()
            .map(|credit| credit.name.as_str())
            .collect();
        let matched = import.recording(source).await;
        let mut verdict = matched.verdict.clone();
        let mut looked = false;
        if let Verdict::Decided(outcome) = &matched.verdict
            && outcome.wants_evidence()
            && !enrichers.is_empty()
        {
            looked = true;
            let stop = std::sync::atomic::AtomicBool::new(false);
            let mut known = music::import::enrich::Enriched::new(source);
            let mut learned = false;
            for enricher in &enrichers {
                enriched_calls += 1;
                match enricher.enrich(source, outcome.wants_names(), &stop).await {
                    Ok(enrichment) => {
                        if !quiet {
                            println!("    {} said {enrichment:?}", enricher.catalog().key());
                        }
                        known.fold(&enrichment);
                        learned = true;
                    }
                    Err(why) => {
                        if !quiet {
                            println!("    {} said nothing: {why}", enricher.catalog().key());
                        }
                    }
                }
            }
            if learned {
                let again = import.again(source, &known).await;
                let sure = matches!(&again.verdict, Verdict::Decided(outcome) if matches!(**outcome, Outcome::Confident { .. }));
                let nothing = matches!(&verdict, Verdict::Decided(outcome) if matches!(**outcome, Outcome::NoMatch { .. }));
                if sure || nothing {
                    verdict = again.verdict;
                }
            }
        }
        let (kind, pick) = match &verdict {
            Verdict::Decided(outcome) => match &**outcome {
                Outcome::Confident { pick } => ("CONFIDENT", Some(pick)),
                Outcome::Ambiguous { best, .. } => ("review", Some(best)),
                Outcome::NoMatch { .. } => ("no match", None),
            },
            Verdict::Deferred(_) => ("deferred", None),
        };
        println!(
            "row {row:>3} {:?} by {:?} [{}] -> {kind}{}: {}",
            source.title,
            artists.join(", "),
            source.album.as_deref().unwrap_or(""),
            match looked {
                true => " after a second look",
                false => "",
            },
            pick.map_or(String::new(), |pick| format!(
                "{:?} by {:?} [{}] {:?} {:?}",
                pick.track.name,
                pick.track.artists.to_string(),
                pick.track.album,
                pick.track.id.as_ref().and_then(TrackId::provider),
                pick.upload
            ))
        );
        if let Verdict::Decided(outcome) = &verdict
            && let Outcome::Ambiguous { doubts, .. } = &**outcome
        {
            println!("    doubts {doubts:?}");
        }
        if quiet {
            continue;
        }
        let seen = catalog.seen.lock().unwrap().clone();
        for (request, candidates) in seen {
            println!("  {request:?}");
            for candidate in candidates {
                let evidence = observe(source, &candidate, &policy);
                println!(
                    "    {:?} by {:?} ({} artist refs) [{}] {}s {:?}: title {:?} primary {:?} \
                     account {} featured {:?} length {:?} album {:?} versions {:?} imitation {} \
                     upload {:?}",
                    candidate.track.name,
                    candidate.track.artists.to_string(),
                    candidate.track.artist_refs.len(),
                    candidate.track.album,
                    candidate.track.duration.as_secs(),
                    candidate.track.id.as_ref().and_then(TrackId::provider),
                    evidence.title,
                    evidence.primary,
                    evidence.account,
                    evidence.featured,
                    evidence.length,
                    evidence.album,
                    evidence.versions,
                    evidence.imitation,
                    evidence.upload,
                );
            }
        }
    }
    eprintln!("enrichment catalogs asked {enriched_calls} times");
    Ok(())
}

/// The live catalog as [`Measured`] reads it, keeping what each request found for printing.
struct Shown<'a> {
    measured: Measured<'a>,
    seen: std::sync::Mutex<Vec<(Request, Vec<Candidate>)>>,
}

impl Shown<'_> {
    async fn shown(&self, request: Request) -> Result<Vec<Candidate>, Lookup> {
        let found = self.measured.candidates(request.clone()).await?;
        self.seen.lock().unwrap().push((request, found.clone()));
        Ok(found)
    }
}

#[async_trait]
impl Catalog for Shown<'_> {
    fn has_soundcloud(&self) -> bool {
        self.measured.has_soundcloud()
    }

    async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.shown(Request::Songs(query.to_owned())).await
    }

    async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.shown(Request::Videos(query.to_owned())).await
    }

    async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup> {
        self.measured.albums(query).await
    }

    async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
        self.shown(Request::AlbumTracks(album.clone())).await
    }

    async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.shown(Request::SoundCloud(query.to_owned())).await
    }

    async fn tracks(&self, _ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
        Err(Lookup::Failed)
    }
}

/// Every song or video row of a raw YouTube Music search response, with its `musicVideoType`.
fn listed(response: &Value) -> Vec<Song> {
    parse::find_renderers(response, "musicShelfRenderer")
        .into_iter()
        .flat_map(|shelf| shelf.items(&["contents"]))
        .filter_map(|item| {
            let track = parse::list_item_track(item)?;
            let kind = video_type(item, track.video_id.as_deref()?);
            song(track, kind)
        })
        .collect()
}

/// A YouTube Music row as metadata, with an album listed among the artists moved back to the
/// album, as the provider reads it.
fn song(track: ytmusic::Track, kind: Option<String>) -> Option<Song> {
    let (albums, artists): (Vec<_>, Vec<_>) = track.artists.into_iter().partition(|artist| {
        artist
            .id
            .as_deref()
            .is_some_and(|id| id.starts_with("MPRE"))
    });
    let album = track
        .album
        .map(|album| album.name)
        .or_else(|| albums.into_iter().next().map(|album| album.name))
        .unwrap_or_default();
    Some(Song {
        id: track.video_id?,
        title: track.title,
        artists: artists.into_iter().map(|artist| artist.name).collect(),
        album,
        ms: track.duration.unwrap_or_default().as_millis() as u64,
        explicit: track.explicit,
        kind,
        isrc: None,
        unplayable: !track.available,
    })
}

/// A SoundCloud upload as metadata, with its public ISRC when it has one.
fn uploaded(track: Track) -> Option<Song> {
    let id = track.id.as_ref()?;
    let own = id.inside().unwrap_or_else(|| id.clone());
    let names: Vec<String> = match track.artist_refs.is_empty() {
        true => vec![track.artists.to_string()],
        false => track
            .artist_refs
            .iter()
            .map(|artist| artist.name.clone())
            .collect(),
    };
    Some(Song {
        id: own.provider()?.to_owned(),
        title: track.name.clone(),
        artists: names,
        album: track.album.to_string(),
        ms: track.duration.as_millis() as u64,
        explicit: track.explicit,
        kind: None,
        isrc: track.meta.isrc.clone(),
        unplayable: !track.playable,
    })
}

/// The `musicVideoType` a raw row gives for `video_id`, from its title, its play button or the
/// row itself.
fn video_type(item: &Value, video_id: &str) -> Option<String> {
    let row = item
        .at(&["musicResponsiveListItemRenderer"])
        .unwrap_or(item);
    let title = row.items(&["flexColumns"]).first().and_then(|column| {
        column.at(&[
            "musicResponsiveListItemFlexColumnRenderer",
            "text",
            "runs",
            "0",
            "navigationEndpoint",
            "watchEndpoint",
        ])
    });
    let button = row.at(&[
        "overlay",
        "musicItemThumbnailOverlayRenderer",
        "content",
        "musicPlayButtonRenderer",
        "playNavigationEndpoint",
        "watchEndpoint",
    ]);
    let own = row.at(&["navigationEndpoint", "watchEndpoint"]);
    [title, button, own]
        .into_iter()
        .flatten()
        .filter(|endpoint| {
            endpoint
                .str_at(&["videoId"])
                .is_none_or(|id| id == video_id)
        })
        .find_map(|endpoint| endpoint.str_at(VIDEO_TYPE))
        .map(str::to_owned)
}

fn keep(file: &mut fs::File, recorded: &Recorded) -> Result<()> {
    let line = serde_json::to_string(recorded)?;
    writeln!(file, "{line}").context("cannot write an answer")
}

fn dataset(path: &PathBuf) -> Result<Vec<Entry>> {
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {path:?}"))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).context("cannot read a dataset entry"))
        .collect()
}

fn number<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok()?.parse().ok()
}
