//! The matching benchmark: every dataset recording matched over answers recorded from the live
//! catalogs by `crates/probe/examples/match_bench.rs`, scored against hand-made labels.
//!
//! ```sh
//! cargo test -p logic --lib matching::tests::replay -- --nocapture --test-threads=1
//! BENCH=holdout cargo test -p logic --lib matching::tests::replay -- --nocapture
//! cargo test -p logic --lib matching::tests::replay::strategies -- --ignored --nocapture
//! BENCH_KEYS=hello_richie cargo test -p logic --lib matching::tests::replay::explain -- --ignored --nocapture
//! ```
//!
//! `BENCH_ANSWERS` replays another answers file, such as the untrimmed recording, and
//! `BENCH_TRACE` has `strategies` write every outcome to a file, so two runs can be compared.
//!
//! A fifth of the dataset, picked by a hash of the key of each recording's first entry, is held
//! out: the report shows the other four fifths unless `BENCH=holdout` or `BENCH=all` asks
//! otherwise, so tuning never looks at it. `README.md` beside the fixtures says how the labels
//! were made.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::StreamExt as _;
use futures::executor::block_on;
use music::import::SourceRecording;
use music::{Album, ItemId, SOUNDCLOUD, Track, TrackId};
use serde::Deserialize;

use crate::matching::recorded::{Entry, Recorded};
use crate::matching::{
    Candidate, Catalog, Endpoint, Import, Lookup, Matched, Memory, Outcome, Policy, Request,
    RequestKey, Verdict,
};

const DATASET: &str = include_str!("dataset.jsonl");
const LABELS: &str = include_str!("labels.jsonl");
const ANSWERS: &str = include_str!("answers.jsonl");
/// How many recordings are looked up at once, as the app does.
const IN_FLIGHT: usize = 4;

/// What a recording was matched to, as a person judged it from the recorded candidates.
#[derive(Debug, Deserialize)]
struct Label {
    key: String,
    /// The YouTube Music ids of the same recording: album copies, singles, official audio.
    #[serde(default)]
    acceptable: Vec<String>,
    /// Official videos with the same audio: right, but not the preferred pick.
    #[serde(default)]
    video: Vec<String>,
    /// SoundCloud ids of the same recording.
    #[serde(default)]
    soundcloud: Vec<String>,
    /// No recorded candidate is the recording, so the right outcome is a review or no match.
    #[serde(default)]
    absent: bool,
    #[serde(default)]
    unsure: bool,
}

/// One way of matching compared over the same answers: a policy, and what the catalog offers.
struct Strategy {
    name: &'static str,
    policy: Policy,
    /// Whether SoundCloud is searched.
    soundcloud: bool,
    /// Whether the catalog tells an official video from a fan upload.
    official: bool,
    /// Whether the sources' ISRCs reach the matcher.
    isrc: bool,
}

/// The recorded answers as a catalog. A request with no recorded answer fails, so it defers the
/// recording rather than reading as nothing found, and is counted.
struct Replay<'a> {
    answers: &'a HashMap<RequestKey, Recorded>,
    soundcloud: bool,
    official: bool,
    unrecorded: Mutex<Vec<Request>>,
}

/// How one recording came out.
#[derive(Clone, Debug)]
struct Scored {
    categories: Vec<String>,
    absent: bool,
    kind: Kind,
    requests: usize,
    /// The endpoint of the last request this recording made, or `None` when every answer came
    /// from the import's memo.
    reached: Option<Endpoint>,
    /// What the verdict names first: the confident pick or the best proposal, for comparing runs.
    named: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Right,
    /// A confident pick among the official videos a label accepts but does not prefer, counted
    /// apart from a right pick.
    RightVideo,
    /// A confident pick outside the acceptable set.
    Wrong,
    /// A proposal whose best candidate is acceptable.
    ReviewBest,
    /// A proposal with an acceptable candidate among its alternatives.
    ReviewOther,
    /// A proposal with nothing acceptable in it.
    ReviewNone,
    NoMatch,
    Deferred,
}

/// The totals of one group of recordings.
#[derive(Default)]
struct Tally {
    entries: usize,
    answerable: usize,
    right: usize,
    right_video: usize,
    wrong: usize,
    review_best: usize,
    review_other: usize,
    review_none: usize,
    no_match_absent: usize,
    no_match_missed: usize,
    deferred: usize,
    requests: Vec<usize>,
}

#[async_trait]
impl Catalog for Replay<'_> {
    fn has_soundcloud(&self) -> bool {
        self.soundcloud
    }

    async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::Songs(query.to_owned()))
    }

    async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::Videos(query.to_owned()))
    }

    async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup> {
        Ok(self.answer(Request::Albums(query.to_owned()))?.releases())
    }

    async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::AlbumTracks(album.clone()))
    }

    async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.candidates(Request::SoundCloud(query.to_owned()))
    }

    async fn tracks(&self, _ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
        Err(Lookup::Failed)
    }
}

impl Replay<'_> {
    fn answer(&self, request: Request) -> Result<&Recorded, Lookup> {
        match self.answers.get(&request.key()) {
            Some(recorded) => Ok(recorded),
            None => {
                self.unrecorded.lock().unwrap().push(request);
                Err(Lookup::Failed)
            }
        }
    }

    fn candidates(&self, request: Request) -> Result<Vec<Candidate>, Lookup> {
        Ok(self.answer(request)?.candidates(self.official))
    }
}

impl Strategy {
    fn new(name: &'static str, policy: Policy) -> Self {
        Self {
            name,
            policy,
            soundcloud: true,
            official: false,
            isrc: true,
        }
    }
}

impl Tally {
    fn add(&mut self, scored: &Scored) {
        self.entries += 1;
        self.answerable += usize::from(!scored.absent);
        self.requests.push(scored.requests);
        match scored.kind {
            Kind::Right => self.right += 1,
            Kind::RightVideo => self.right_video += 1,
            Kind::Wrong => self.wrong += 1,
            Kind::ReviewBest => self.review_best += 1,
            Kind::ReviewOther => self.review_other += 1,
            Kind::ReviewNone => self.review_none += 1,
            Kind::NoMatch if scored.absent => self.no_match_absent += 1,
            Kind::NoMatch => self.no_match_missed += 1,
            Kind::Deferred => self.deferred += 1,
        }
    }

    fn confident(&self) -> usize {
        self.right + self.right_video + self.wrong
    }

    fn review(&self) -> usize {
        self.review_best + self.review_other + self.review_none
    }

    fn mean(&self) -> f64 {
        self.requests.iter().sum::<usize>() as f64 / self.entries.max(1) as f64
    }

    fn p95(&self) -> usize {
        let mut sorted = self.requests.clone();
        sorted.sort_unstable();
        let at = (sorted.len() * 95).div_ceil(100).saturating_sub(1);
        sorted.get(at).copied().unwrap_or_default()
    }

    fn row(&self, name: &str) -> String {
        format!(
            "{name:<16}{:>5}{:>6}{:>6}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>6}{:>6}{:>6}{:>6.2}{:>5}",
            self.entries,
            self.wrong,
            self.right_video,
            percent(self.wrong, self.entries),
            percent(self.wrong, self.confident()),
            percent(self.right, self.answerable),
            percent(self.review(), self.entries),
            percent(self.review_best, self.review()),
            percent(self.review_other, self.review()),
            percent(self.no_match_absent + self.no_match_missed, self.entries),
            percent(
                self.no_match_absent,
                self.no_match_absent + self.no_match_missed
            ),
            self.no_match_absent,
            self.no_match_missed,
            self.deferred,
            self.mean(),
            self.p95(),
        )
    }
}

/// Which part of the dataset a report shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Tuning,
    Holdout,
    All,
}

impl Part {
    fn from_env() -> Self {
        match std::env::var("BENCH").as_deref() {
            Ok("holdout") => Self::Holdout,
            Ok("all") => Self::All,
            _ => Self::Tuning,
        }
    }

    /// Whether the part holds `entry`, one of `entries`.
    fn holds(self, entry: &Entry, entries: &[Entry]) -> bool {
        match self {
            Self::All => true,
            Self::Holdout => held_out(entry, entries),
            Self::Tuning => !held_out(entry, entries),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Tuning => "tuning set (holdout excluded)",
            Self::Holdout => "held-out fifth",
            Self::All => "whole dataset",
        }
    }
}

/// The ceilings on incorrect automatic matches over the whole dataset with the default policy,
/// per category and overall, as measured with `MATCHER` 8. A change that raises any of them
/// makes matching less safe.
const CEILINGS: &[(&str, usize)] = &[
    ("bad_metadata", 0),
    ("classical", 0),
    ("cover_trap", 0),
    ("diacritics", 0),
    ("duplicate", 0),
    ("explicit", 0),
    ("featured", 0),
    ("live", 0),
    ("non_latin", 0),
    ("obscure", 0),
    ("popular", 0),
    ("remix_remaster", 0),
    ("same_title", 0),
    ("unavailable", 0),
    ("version_trap", 0),
    ("overall", 0),
];

/// The fewest confident and right picks over the whole dataset with the default policy, per
/// category and overall, as measured with `MATCHER` 8. A change that lowers any of them slides
/// matching toward review or no match.
const FLOORS: &[(&str, usize)] = &[
    ("bad_metadata", 4),
    ("classical", 0),
    ("cover_trap", 26),
    ("diacritics", 19),
    ("duplicate", 14),
    ("explicit", 29),
    ("featured", 35),
    ("live", 22),
    ("non_latin", 20),
    ("obscure", 26),
    ("popular", 42),
    ("remix_remaster", 20),
    ("same_title", 42),
    ("unavailable", 2),
    ("version_trap", 5),
    ("overall", 229),
];

#[test]
fn replay() {
    let bench = Bench::load();
    let strategy = Strategy::new("default", Policy::default());
    let part = Part::from_env();
    let (scored, unrecorded) = bench.run(&strategy);
    println!("{}", bench.report(&scored, part, &unrecorded));
    // a request without an answer defers its recording, which would pass every ceiling unseen
    assert!(
        unrecorded.is_empty(),
        "{} requests have no recorded answer, such as {:?}",
        unrecorded.len(),
        unrecorded.first()
    );
    let all = bench.tallies(&scored, Part::All);
    assert_eq!(all["overall"].deferred, 0, "recordings were deferred");
    for &(group, floor) in FLOORS {
        let right = all.get(group).map_or(0, |tally| tally.right);
        assert!(
            right >= floor,
            "{group}: {right} confident and right picks, fewer than the {floor} measured"
        );
    }
    for group in all.keys() {
        assert!(
            FLOORS.iter().any(|(name, _)| name == group),
            "{group} has no floor"
        );
    }
    for group in all.keys() {
        assert!(
            CEILINGS.iter().any(|(name, _)| name == group),
            "{group} has no ceiling"
        );
    }
    for &(group, ceiling) in CEILINGS {
        let wrong = all.get(group).map_or(0, |tally| tally.wrong);
        assert!(
            wrong <= ceiling,
            "{group}: {wrong} incorrect automatic matches, more than the {ceiling} measured"
        );
    }
}

#[test]
#[ignore = "compares named strategies over the recorded answers; run by hand when tuning"]
fn strategies() {
    let bench = Bench::load();
    let part = Part::from_env();
    let mut out = format!(
        "strategy comparison, {}\n{:<26}{:>6}{:>6}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}\n",
        part.name(),
        "strategy",
        "wrong",
        "video",
        "wrong%",
        "auto%",
        "review",
        "unres",
        "defer",
        "req",
        "p95"
    );
    let mut trace = String::new();
    for strategy in strategies_compared() {
        let (scored, _) = bench.run(&strategy);
        for (entry, scored) in bench.entries.iter().zip(&scored) {
            let _ = writeln!(
                trace,
                "{}\t{}\t{:?}\t{:?}\t{}",
                strategy.name, entry.key, scored.kind, scored.named, scored.requests
            );
        }
        let tallies = bench.tallies(&scored, part);
        let all = &tallies["overall"];
        let _ = writeln!(
            out,
            "{:<26}{:>6}{:>6}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7.2}{:>7}",
            strategy.name,
            all.wrong,
            all.right_video,
            percent(all.wrong, all.entries),
            percent(all.right, all.answerable),
            percent(all.review(), all.entries),
            percent(all.no_match_absent + all.no_match_missed, all.entries),
            all.deferred,
            all.mean(),
            all.p95()
        );
    }
    println!("{out}");
    // `BENCH_TRACE` writes every entry's outcome under every strategy, to compare two runs.
    if let Ok(path) = std::env::var("BENCH_TRACE") {
        std::fs::write(path, trace).expect("cannot write BENCH_TRACE");
    }
}

#[test]
#[ignore = "prints how the entries named by BENCH_KEYS were matched; run by hand"]
fn explain() {
    let bench = Bench::load();
    let keys = std::env::var("BENCH_KEYS").unwrap_or_default();
    let keys: Vec<&str> = keys.split(',').collect();
    let catalog = Replay {
        answers: &bench.answers,
        soundcloud: true,
        official: false,
        unrecorded: Mutex::new(Vec::new()),
    };
    let import = Import::new(&catalog, Memory::default(), Policy::default());
    for (at, entry) in bench.entries.iter().enumerate() {
        let matched = block_on(import.recording(&entry.recording(at as u32)));
        if keys.contains(&entry.key.as_str()) {
            println!(
                "== {}\n{:?}\n{:#?}",
                entry.key, matched.requests, matched.verdict
            );
        }
    }
}

/// The strategies the benchmark compares, the default first. `untuned` is the policy before the
/// benchmark set the gap and turned the video tier off.
fn strategies_compared() -> Vec<Strategy> {
    let base = Policy::default;
    let secs = std::time::Duration::from_secs;
    let untuned = || Policy {
        gap: 3.0,
        videos: true,
        ..base()
    };
    vec![
        Strategy::new("default", base()),
        Strategy::new("untuned (gap 3, videos on)", untuned()),
        Strategy::new(
            "bands tighter (1/3/6 s)",
            Policy {
                tight: secs(1),
                close: secs(3),
                loose: secs(6),
                ..base()
            },
        ),
        Strategy::new(
            "bands looser (3/7/15 s)",
            Policy {
                tight: secs(3),
                close: secs(7),
                loose: secs(15),
                ..base()
            },
        ),
        Strategy::new("gap 5", Policy { gap: 5.0, ..base() }),
        Strategy::new("gap 3", Policy { gap: 3.0, ..base() }),
        Strategy::new("gap 1", Policy { gap: 1.0, ..base() }),
        Strategy::new(
            "videos on",
            Policy {
                videos: true,
                ..base()
            },
        ),
        Strategy {
            official: true,
            ..Strategy::new(
                "videos on, official told",
                Policy {
                    videos: true,
                    ..base()
                },
            )
        },
        Strategy {
            soundcloud: false,
            ..Strategy::new("soundcloud off", base())
        },
        Strategy {
            isrc: false,
            ..Strategy::new("isrc evidence off", base())
        },
        Strategy::new(
            "budget 10",
            Policy {
                budget: 10,
                budget_with_soundcloud: 12,
                ..base()
            },
        ),
    ]
}

/// The dataset, its labels and the recorded answers, read once.
struct Bench {
    entries: Vec<Entry>,
    labels: HashMap<String, Label>,
    answers: HashMap<RequestKey, Recorded>,
}

impl Bench {
    fn load() -> Self {
        let entries: Vec<Entry> = lines(DATASET);
        let labels: HashMap<String, Label> = lines::<Label>(LABELS)
            .into_iter()
            .map(|label| (label.key.clone(), label))
            .collect();
        for entry in &entries {
            assert!(
                labels.contains_key(&entry.key),
                "{} has no label",
                entry.key
            );
        }
        // `BENCH_ANSWERS` replays another answers file, such as the untrimmed recording, so a
        // trim can be shown to change no outcome.
        let other = std::env::var("BENCH_ANSWERS")
            .ok()
            .map(|path| std::fs::read_to_string(path).expect("cannot read BENCH_ANSWERS"));
        let answers = lines::<Recorded>(other.as_deref().unwrap_or(ANSWERS))
            .into_iter()
            .map(|recorded| (recorded.request().key(), recorded))
            .collect();
        Self {
            entries,
            labels,
            answers,
        }
    }

    /// Matches every entry in dataset order as one import.
    fn run(&self, strategy: &Strategy) -> (Vec<Scored>, Vec<Request>) {
        let catalog = Replay {
            answers: &self.answers,
            soundcloud: strategy.soundcloud,
            official: strategy.official,
            unrecorded: Mutex::new(Vec::new()),
        };
        let import = Import::new(&catalog, Memory::default(), strategy.policy.clone());
        let sources: Vec<SourceRecording> = self
            .entries
            .iter()
            .enumerate()
            .map(|(at, entry)| {
                let mut source: SourceRecording = entry.recording(at as u32);
                if !strategy.isrc {
                    source.isrc = None;
                }
                source
            })
            .collect();
        // matched the way the app matches, several looked up at once and decided in order
        let matched: Vec<(SourceRecording, Matched)> =
            block_on(import.matches(sources, IN_FLIGHT).collect());
        let scored = self
            .entries
            .iter()
            .zip(matched)
            .map(|(entry, (_, matched))| {
                let label = &self.labels[&entry.key];
                Scored {
                    categories: entry.categories.clone(),
                    absent: label.absent,
                    kind: kind(&matched.verdict, label),
                    requests: matched.requests.len(),
                    reached: matched.requests.last().map(Request::endpoint),
                    named: named(&matched.verdict),
                }
            })
            .collect();
        drop(import);
        (scored, catalog.unrecorded.into_inner().unwrap())
    }

    /// The tallies per category and `overall` of the entries `part` holds.
    fn tallies(&self, scored: &[Scored], part: Part) -> BTreeMap<String, Tally> {
        let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
        for (entry, scored) in self.entries.iter().zip(scored) {
            if !part.holds(entry, &self.entries) {
                continue;
            }
            tallies.entry("overall".to_owned()).or_default().add(scored);
            for category in &scored.categories {
                tallies.entry(category.clone()).or_default().add(scored);
            }
        }
        tallies
    }

    fn report(&self, scored: &[Scored], part: Part, unrecorded: &[Request]) -> String {
        let tallies = self.tallies(scored, part);
        let unsure = self
            .entries
            .iter()
            .filter(|entry| part.holds(entry, &self.entries) && self.labels[&entry.key].unsure)
            .count();
        let mut out = format!(
            "matching benchmark, default policy, {}: {} entries, {unsure} labels unsure, \
             {} answers recorded, {} requests unrecorded\n\n",
            part.name(),
            tallies["overall"].entries,
            self.answers.len(),
            unrecorded.len()
        );
        let _ = writeln!(
            out,
            "{:<16}{:>5}{:>6}{:>6}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>7}{:>6}{:>6}{:>6}{:>6}{:>5}",
            "category",
            "n",
            "wrong",
            "video",
            "w/all",
            "w/conf",
            "auto",
            "review",
            "r.best",
            "r.alt",
            "unres",
            "u.abs",
            "abs",
            "miss",
            "defer",
            "req",
            "p95"
        );
        let mut groups: Vec<&String> = tallies.keys().filter(|key| *key != "overall").collect();
        groups.sort();
        for group in groups {
            let _ = writeln!(out, "{}", tallies[group].row(group));
        }
        let _ = writeln!(out, "{}", tallies["overall"].row("overall"));
        let mut reached: BTreeMap<String, usize> = BTreeMap::new();
        for (entry, scored) in self.entries.iter().zip(scored) {
            if part.holds(entry, &self.entries) {
                let name = match scored.reached {
                    Some(endpoint) => format!("{endpoint:?}"),
                    None => "memo only".to_owned(),
                };
                *reached.entry(name).or_default() += 1;
            }
        }
        let _ = writeln!(out, "\nlast request per recording: {reached:?}");
        let _ = writeln!(
            out,
            "columns: wrong = confident outside the acceptable set; video = confident on an \
             official video the label accepts but does not prefer, counted neither right nor \
             wrong; w/all and w/conf divide wrong by all entries and by confident results; auto = \
             confident and preferred over entries \
             with an answer; review = ambiguous over all; r.best and r.alt = share of reviews \
             whose best, or only an alternative, is acceptable; unres = no match over all; u.abs \
             = share of no-matches that are labelled absent; abs and miss count them; defer = \
             recordings deferred by an unrecorded request; req and p95 = catalog requests per \
             recording"
        );
        let wrong: Vec<&str> = self
            .entries
            .iter()
            .zip(scored)
            .filter(|(entry, scored)| {
                part.holds(entry, &self.entries) && scored.kind == Kind::Wrong
            })
            .map(|(entry, _)| entry.key.as_str())
            .collect();
        let _ = writeln!(out, "incorrect automatic matches: {wrong:?}");
        out
    }
}

/// How a verdict scores against its label.
fn kind(verdict: &Verdict, label: &Label) -> Kind {
    let named = |candidate: &Candidate, videos: bool| {
        let Some(id) = &candidate.track.id else {
            return false;
        };
        match id.service() {
            Some(SOUNDCLOUD) => {
                !videos
                    && id
                        .inside()
                        .is_some_and(|own| label.soundcloud.iter().any(|ok| own == *ok.as_str()))
            }
            _ => match videos {
                true => label.video.iter().any(|ok| id == ok.as_str()),
                false => label.acceptable.iter().any(|ok| id == ok.as_str()),
            },
        }
    };
    let right = |candidate: &Candidate| named(candidate, false) || named(candidate, true);
    let outcome = match verdict {
        Verdict::Decided(outcome) => outcome,
        Verdict::Deferred(_) => return Kind::Deferred,
    };
    match &**outcome {
        Outcome::Confident { pick } if named(pick, false) => Kind::Right,
        Outcome::Confident { pick } if named(pick, true) => Kind::RightVideo,
        Outcome::Confident { .. } => Kind::Wrong,
        Outcome::Ambiguous { best, .. } if right(best) => Kind::ReviewBest,
        Outcome::Ambiguous { others, .. } if others.iter().any(right) => Kind::ReviewOther,
        Outcome::Ambiguous { .. } => Kind::ReviewNone,
        Outcome::NoMatch { .. } => Kind::NoMatch,
    }
}

/// The id a verdict names first, or `None` for no match or a deferral.
fn named(verdict: &Verdict) -> Option<String> {
    let Verdict::Decided(outcome) = verdict else {
        return None;
    };
    let candidate = match &**outcome {
        Outcome::Confident { pick } => pick,
        Outcome::Ambiguous { best, .. } => best,
        Outcome::NoMatch { .. } => return None,
    };
    candidate.track.id.as_ref().map(ToString::to_string)
}

/// Whether an entry belongs to the held-out fifth: a hash of the key of the first entry taken
/// from the same catalog track, so a repeat or a misspelled copy of a recording stays on the
/// side of its original.
fn held_out(entry: &Entry, entries: &[Entry]) -> bool {
    let base = entries
        .iter()
        .find(|first| first.deezer == entry.deezer)
        .map_or(entry.key.as_str(), |first| first.key.as_str());
    let hash = base.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    hash % 5 == 0
}

fn lines<T: serde::de::DeserializeOwned>(text: &str) -> Vec<T> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|why| panic!("{why}: {line}")))
        .collect()
}

fn percent(part: usize, whole: usize) -> String {
    match whole {
        0 => "-".to_owned(),
        _ => format!("{:.1}", 100.0 * part as f64 / whole as f64),
    }
}
