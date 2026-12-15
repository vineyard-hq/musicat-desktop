//! Compare one separately measured catalogue with recorded arrivals, offline.
//! Never print the candidate's contents, even on a parse error.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use music::{Lyrics, LyricsHit};
use serde::Deserialize;

use super::{Entry, Forecast, Pick, Recorded, SOURCES, forecast, quantile};

const SOURCE: &str = "Candidate";

/// The longest row read, newline included, so one bad row cannot exhaust memory.
const MAX_ROW: usize = 1 << 20;
/// The most rows read, which is the largest dataset sample.
const MAX_ENTRIES: usize = 250;

/// Optional lookups stop after three seconds or when the core sources finish.
const LIMIT_MS: u64 = 3000;
/// The worker divides a quarter of the 4 MiB stream between optional catalogues.
/// Include the extra catalogue in that division.
const REPLY_LIMIT: usize = 1024 * 1024 / (music::lyrics_wire::OPTIONAL_SOURCES.len() + 1);

/// Only a change in grade counts as an upgrade. A new source may have the same sheet.
#[derive(Default)]
struct Changes {
    better: usize,
    worse: usize,
}

impl Changes {
    fn compare(&mut self, before: Option<Pick>, after: Option<Pick>) {
        let (a, b) = (before.map(|p| p.grade), after.map(|p| p.grade));
        self.better += usize::from(b > a);
        self.worse += usize::from(b < a);
    }
}

/// Paired differences against the unchanged recording. Only a usable, timely hit can
/// change either pick, so those are the only tracks that need ranking twice.
#[derive(Default)]
pub(super) struct Screen {
    outcomes: BTreeMap<&'static str, usize>,
    times: Vec<u64>,
    locked: Changes,
    final_pick: Changes,
    earlier: usize,
    later: usize,
}

impl Screen {
    /// Insert a usable hit in arrival order and return the original picks for comparison.
    pub(super) fn add(
        &mut self,
        entry: &Entry,
        recorded: &mut Recorded,
        sample: Sample,
        deadline: u64,
        verbose: bool,
    ) -> Option<Forecast> {
        let mut count = |outcome| *self.outcomes.entry(outcome).or_default() += 1;
        let (ms, hit) = match sample {
            Sample::Failed => {
                count("failed");
                return None;
            }
            Sample::Miss { ms } => {
                self.times.push(ms);
                count("miss");
                return None;
            }
            Sample::Hit { ms, hit } => (ms, *hit),
        };
        self.times.push(ms);
        let q = &entry.query;
        if !lyrics::same_recording(
            q,
            &hit.title,
            &hit.artist,
            hit.album.as_deref(),
            hit.duration,
        ) {
            count("recording rejected");
            return None;
        }
        let instrumental = match &hit.lyrics {
            Lyrics::Synced { lines } => lyrics::sheet::instrumental(lines),
            Lyrics::Plain { text, .. } => lyrics::lrc::only_instrumental(text),
        };
        if instrumental || !lyrics::eligible(q, &hit) {
            count("ineligible");
            return None;
        }
        // When a core reply is missing, the recorded finish is the best estimate.
        // On a failed stream the last observed reply is the last known opportunity.
        let core: BTreeMap<_, _> = recorded
            .events
            .iter()
            .filter(|(_, source, _)| SOURCES.contains(source))
            .map(|(ms, source, _)| (*source, *ms))
            .collect();
        let cutoff = match core.len() == SOURCES.len() {
            true => core.values().copied().max(),
            false => recorded
                .done_ms
                .or_else(|| recorded.events.last().map(|event| event.0)),
        };
        if ms >= LIMIT_MS || cutoff.is_none_or(|end| ms > end) {
            count("outside window");
            return None;
        }
        let reply = music::lyrics_wire::Event::reply(SOURCE, vec![hit.clone()]);
        if !serde_json::to_vec(&reply).is_ok_and(|bytes| bytes.len() < REPLY_LIMIT) {
            count("oversized");
            return None;
        }
        count("included");
        if verbose {
            let pick = Pick::of(q, &hit);
            println!(
                "candidate {} {ms}ms {:?} counter={} background={} writers={}",
                entry.key,
                pick.grade,
                pick.counter,
                pick.background,
                hit.writers.len()
            );
        }
        let before = forecast(entry, recorded.clone(), deadline);
        let position = recorded.events.partition_point(|event| event.0 <= ms);
        recorded.events.insert(position, (ms, SOURCE, vec![hit]));
        Some(before)
    }

    pub(super) fn compare(&mut self, before: &Forecast, after: &Forecast) {
        self.locked.compare(before.locked, after.locked);
        self.final_pick.compare(before.best, after.best);
        if let (Some(a), Some(b)) = (before.lock, after.lock) {
            self.earlier += usize::from(a.ms > b.ms);
            self.later += usize::from(a.ms < b.ms);
        }
    }

    pub(super) fn report(&mut self) {
        self.times.sort_unstable();
        println!(
            "\nEstimated with a separately measured candidate. Recorded stream times are fixed."
        );
        for (label, count) in &self.outcomes {
            println!("  {label:<22} {count}");
        }
        if !self.times.is_empty() {
            println!(
                "  replies including misses (ms)  p50 {}  p90 {}",
                quantile(&self.times, 0.5),
                quantile(&self.times, 0.9)
            );
        }
        for (label, changes) in [("locked", &self.locked), ("final", &self.final_pick)] {
            println!(
                "  {label} grade vs baseline  better {}  worse {}",
                changes.better, changes.worse
            );
        }
        println!(
            "  displayed in both arms  earlier {}  later {}",
            self.earlier, self.later
        );
    }
}

/// What the candidate answered for one dataset entry, with how long it took where it finished.
pub(super) enum Sample {
    Failed,
    Miss { ms: u64 },
    Hit { ms: u64, hit: Box<LyricsHit> },
}

/// Reads every row of the candidate file at `path`, keyed by dataset key. Blank lines are
/// skipped. A malformed, oversized or duplicated row, or more than 250 rows, fails the read.
pub(super) fn read(path: &Path) -> Result<BTreeMap<String, Sample>> {
    let file = std::fs::File::open(path).context("cannot open the candidate file")?;
    let mut reader = BufReader::new(file);
    let mut samples = BTreeMap::new();
    let mut row = Vec::new();
    for number in 1usize.. {
        row.clear();
        let read = (&mut reader)
            .take(MAX_ROW as u64 + 1)
            .read_until(b'\n', &mut row)
            .context("cannot read the candidate file")?;
        if read == 0 {
            break;
        }
        ensure!(row.len() <= MAX_ROW, "candidate row {number} is too long");
        if row.trim_ascii().is_empty() {
            continue;
        }
        ensure!(
            samples.len() < MAX_ENTRIES,
            "the candidate file holds more than {MAX_ENTRIES} rows"
        );
        let Ok((key, sample)) = parse(&row) else {
            bail!("candidate row {number} is malformed");
        };
        ensure!(
            !samples.contains_key(&key),
            "candidate row {number} repeats an earlier key"
        );
        samples.insert(key, sample);
    }
    Ok(samples)
}

/// Measurements live outside the wire protocol. In particular a file cannot
/// assign itself a source, a trust score or a recording identifier.
#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "lowercase", deny_unknown_fields)]
enum Row {
    Failed {
        key: String,
    },
    Miss {
        key: String,
        ms: u64,
    },
    Hit {
        key: String,
        ms: u64,
        title: String,
        artist: String,
        album: Option<String>,
        duration_ms: Option<u64>,
        format: String,
        lyrics: String,
    },
}

/// A missing recording duration stays unknown, even when the TTML gives the
/// duration of the lyrics. The caller suppresses parser errors containing text.
fn parse(row: &[u8]) -> Result<(String, Sample)> {
    let (key, sample) = match serde_json::from_slice(row)? {
        Row::Failed { key } => (key, Sample::Failed),
        Row::Miss { key, ms } => (key, Sample::Miss { ms }),
        Row::Hit {
            key,
            ms,
            title,
            artist,
            album,
            duration_ms,
            format,
            lyrics,
        } => {
            ensure!(!title.trim().is_empty() && !artist.trim().is_empty());
            ensure!(album.as_ref().is_none_or(|album| !album.trim().is_empty()));
            ensure!(duration_ms != Some(0));
            let sheet = match format.as_str() {
                "ttml" => lyrics::ttml::parse_with_composer(&lyrics)?,
                "lrc" => {
                    let lrc = lyrics.trim_start_matches('\u{feff}');
                    // Each leading timestamp copies the line and its word timings.
                    // Charge the whole line for every possible stamp before parsing.
                    let mut remaining = MAX_ROW;
                    for line in lrc.lines() {
                        let bytes = line.len().saturating_mul(line.matches('[').count());
                        remaining = remaining.checked_sub(bytes).context("oversized LRC")?;
                    }
                    let lines = lyrics::lrc::parse(lrc);
                    ensure!(!lines.is_empty());
                    Lyrics::Synced {
                        lines: lines.into(),
                    }
                    .into()
                }
                _ => bail!("unsupported candidate format"),
            };
            let hit = Box::new(LyricsHit {
                source: SOURCE,
                title,
                artist,
                album,
                lyrics: sheet.lyrics,
                writers: sheet.writers,
                duration: duration_ms.map(Duration::from_millis),
                ..LyricsHit::default()
            });
            (key, Sample::Hit { ms, hit })
        }
    };
    ensure!(!key.trim().is_empty());
    Ok((key, sample))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::{DEADLINE_MS, Status};

    const LRC: &str = "[00:01.00]first line\\n[00:02.00]second line";
    const TTML: &str = r#"<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"1.000\" end=\"2.000\">first line</p></div></body></tt>"#;

    fn file(rows: &[String]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for row in rows {
            writeln!(file, "{row}").unwrap();
        }
        file
    }

    fn hit_row(key: &str, format: &str, sheet: &str, extra: &str) -> String {
        format!(
            r#"{{"key":"{key}","outcome":"hit","ms":40,"title":"Song","artist":"Band","format":"{format}","lyrics":"{sheet}"{extra}}}"#
        )
    }

    #[test]
    fn reads_every_outcome_and_leaves_an_unstated_duration_unknown() {
        let rows = [
            r#"{"key":"a","outcome":"failed"}"#.to_owned(),
            r#"{"key":"b","outcome":"miss","ms":12}"#.to_owned(),
            hit_row("c", "lrc", &format!("\u{feff}[offset:250]\\n{LRC}"), ""),
            hit_row("d", "ttml", TTML, r#","album":null,"duration_ms":null"#),
            hit_row("e", "lrc", LRC, r#","album":"Record","duration_ms":180000"#),
        ];
        let samples = read(file(&rows).path()).unwrap();
        assert!(matches!(samples["a"], Sample::Failed));
        assert!(matches!(samples["b"], Sample::Miss { ms: 12 }));
        for (key, start) in [("c", 750), ("d", 1000)] {
            let Sample::Hit { ms: 40, hit } = &samples[key] else {
                panic!("{key} is a hit");
            };
            assert_eq!(hit.source, SOURCE);
            assert_eq!(hit.trust, 0);
            assert_eq!(hit.duration, None);
            assert_eq!(hit.album, None);
            let Lyrics::Synced { lines } = &hit.lyrics else {
                panic!("expected a timed sheet");
            };
            assert_eq!(lines[0].start.as_millis(), start);
        }
        let Sample::Hit { hit, .. } = &samples["e"] else {
            panic!("e is a hit");
        };
        assert_eq!(hit.duration, Some(Duration::from_secs(180)));
        assert_eq!(hit.album.as_deref(), Some("Record"));
    }

    fn entry() -> Entry {
        Entry {
            key: "trial".into(),
            query: music::LyricsQuery {
                title: "Song".into(),
                artist: "Band".into(),
                ..Default::default()
            },
        }
    }

    #[test]
    fn empty_sheets_and_instrumental_notices_are_not_lyric_gains() {
        let mut baseline = Recorded {
            status: Status::Done,
            done_ms: Some(100),
            events: vec![],
        };
        let mut screen = Screen::default();
        for (format, text) in [
            ("lrc", "[00:01.00]Instrumental"),
            ("ttml", "<tt><body/></tt>"),
        ] {
            let row = hit_row("trial", format, text, "");
            let (_, sample) = parse(row.as_bytes()).unwrap();
            screen.add(&entry(), &mut baseline, sample, DEADLINE_MS, false);
        }
        assert!(baseline.events.is_empty());
        assert_eq!(screen.outcomes["ineligible"], 2);
    }

    #[test]
    fn a_late_candidate_improves_only_the_final_pick_and_cannot_extend_the_window() {
        let entry = entry();
        let plain = LyricsHit {
            source: "YouTube Music",
            title: "Song".into(),
            artist: "Band".into(),
            lyrics: lyrics::plain("one"),
            ..Default::default()
        };
        let mut baseline = Recorded {
            status: Status::Done,
            done_ms: Some(4000),
            events: vec![(100, plain.source, vec![plain])],
        };
        let row = hit_row("trial", "lrc", LRC, "");
        let Sample::Hit { hit, .. } = parse(row.as_bytes()).unwrap().1 else {
            unreachable!()
        };
        let sample = |ms| Sample::Hit {
            ms,
            hit: hit.clone(),
        };
        let mut screen = Screen::default();
        assert!(
            screen
                .add(&entry, &mut baseline, sample(3001), DEADLINE_MS, false)
                .is_none()
        );
        for &source in SOURCES.iter().filter(|&&s| s != "YouTube Music") {
            baseline.events.push((1800, source, vec![]));
        }
        assert!(
            screen
                .add(&entry, &mut baseline, sample(1900), DEADLINE_MS, false)
                .is_none()
        );
        let before = screen
            .add(&entry, &mut baseline, sample(1500), DEADLINE_MS, false)
            .unwrap();
        let after = forecast(&entry, baseline, DEADLINE_MS);
        screen.compare(&before, &after);
        assert_eq!(before.locked, after.locked);
        assert_eq!(after.lock.unwrap().ms, DEADLINE_MS);
        assert_eq!(after.best.unwrap().source, SOURCE);
        assert_eq!((screen.locked.better, screen.final_pick.better), (0, 1));
    }

    #[test]
    fn a_malformed_row_fails_the_file() {
        let row = r#"{"key":"a","outcome":"failed"}"#.to_owned();
        assert!(read(file(&[row.clone(), row]).path()).is_err());
        let bad = [
            r#"{"key":"a","outcome":"miss","ms":-1}"#.to_owned(),
            hit_row("a", "srt", LRC, ""),
            hit_row("a", "lrc", "no stamps here", ""),
            hit_row(
                "a",
                "lrc",
                r"[offset:-9223372036854775808]\n[00:01]Example",
                "",
            ),
            hit_row(
                "a",
                "lrc",
                r"[offset:9223372036854775807]\n[offset:1]\n[00:01]Example",
                "",
            ),
            hit_row("a", "ttml", "<tt", ""),
            hit_row(
                "a",
                "ttml",
                "<tt><body><p><span><p>Example</p></span></p></body></tt>",
                "",
            ),
            hit_row("a", "lrc", LRC, r#","duration_ms":0"#),
            hit_row("a", "lrc", LRC, r#","trust":5"#),
        ];
        for row in bad {
            assert!(
                read(file(std::slice::from_ref(&row)).path()).is_err(),
                "{row}"
            );
        }
    }

    #[test]
    fn an_oversized_row_or_file_fails() {
        let repeated = format!("{}{}", "[00:01.00]".repeat(80), "x".repeat(16 * 1024));
        assert!(read(file(&[hit_row("a", "lrc", &repeated, "")]).path()).is_err());
        let chorus = hit_row("a", "lrc", "[00:01.00][00:05.00]Example", "");
        let Sample::Hit { hit, .. } = parse(chorus.as_bytes()).unwrap().1 else {
            unreachable!()
        };
        assert!(matches!(hit.lyrics, Lyrics::Synced { lines } if lines.len() == 2));

        let long = format!(r#"{{"key":"{}","outcome":"failed"}}"#, "k".repeat(MAX_ROW));
        assert!(read(file(&[long]).path()).is_err());
        let many: Vec<String> = (0..=MAX_ENTRIES)
            .map(|key| format!(r#"{{"key":"{key}","outcome":"failed"}}"#))
            .collect();
        assert!(read(file(&many).path()).is_err());
        assert_eq!(
            read(file(&many[..MAX_ENTRIES]).path()).unwrap().len(),
            MAX_ENTRIES
        );
    }
}
