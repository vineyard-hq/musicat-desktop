//! Experimental Kuwo source for the private lyrics trial. Kuwo's search and its `lrcx` sheets are
//! undocumented endpoints that need no account. A sheet carries native per-word timing, which
//! is decoded as Kuwo stores it and never interpolated.

use std::io::Read as _;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use music::{
    Lyrics, LyricsHit, LyricsLine, LyricsProvider, LyricsQuery, LyricsWord, Voice, escape,
};
use serde::Deserialize;

use crate::candidates::{Found, Songs};

const SOURCE: &str = "Kuwo";
const SEARCH: &str = "https://search.kuwo.cn/r.s";
const SHEET: &str = "https://mlyric.kuwo.cn/mobi.s";
/// How many search results to read. The studio recording sometimes ranks past the tenth.
const RESULTS: &str = "30";
const SONGS: usize = 3;
/// A search page of [`RESULTS`] songs, which runs to about 450 KB for a popular artist.
const SEARCH_BYTES: usize = 1024 * 1024;
/// One compressed sheet as sent, a few KB in practice.
const SHEET_BYTES: usize = 256 * 1024;
/// One sheet once inflated, so a small compressed answer cannot expand without bound.
const INFLATED_BYTES: usize = 1024 * 1024;
/// The repeating XOR mask over a word-timed sheet.
const MASK: &[u8] = b"yeelion";
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop)"
);

/// Kuwo search and word-timed sheets over HTTPS. The caller's client must not follow redirects,
/// so an answer never arrives from a host other than the two named here.
pub struct Kuwo {
    http: reqwest::Client,
}

impl Kuwo {
    /// Sends every request through `http`, which the app shares between its lyrics sources.
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    async fn songs(&self, wanted: &str) -> Result<Vec<Song>> {
        let response = self
            .http
            .get(SEARCH)
            .query(&[
                ("all", wanted),
                ("client", "kt"),
                ("pn", "0"),
                ("rn", RESULTS),
                ("ft", "music"),
                ("rformat", "json"),
                ("encoding", "utf8"),
                ("vipver", "1"),
                ("newver", "1"),
                ("vermerge", "1"),
                ("mobi", "1"),
                ("issubtitle", "1"),
                ("show_copyright_off", "1"),
                ("cluster", "0"),
                ("strategy", "2012"),
            ])
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach kuwo search")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("kuwo search answered with status {status}");
        }
        let answer: SearchAnswer =
            serde_json::from_slice(&crate::read_limited(response, SEARCH_BYTES).await?)
                .context("cannot read the kuwo search response")?;
        Ok(answer.abslist.into_iter().filter_map(Song::read).collect())
    }

    /// The song's sheet as text, or `None` when Kuwo has none for it.
    async fn sheet(&self, song: &Song) -> Result<Option<String>> {
        let response = self
            .http
            .get(SHEET)
            .query(&[
                ("f", "web"),
                ("type", "lyric"),
                ("lrcx", "1"),
                ("encode", "utf8"),
                ("rid", song.id.to_string().as_str()),
            ])
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the kuwo lyric download")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the kuwo lyric download answered with status {status}");
        }
        decode(&crate::read_limited(response, SHEET_BYTES).await?)
    }
}

#[derive(Deserialize)]
struct SearchAnswer {
    #[serde(default)]
    abslist: Vec<Listed>,
}

/// One search result as Kuwo spells it, every field a string.
#[derive(Deserialize)]
struct Listed {
    #[serde(default, rename = "MUSICRID")]
    rid: String,
    #[serde(default, rename = "SONGNAME")]
    name: String,
    #[serde(default, rename = "ARTIST")]
    artist: String,
    #[serde(default, rename = "ALBUM")]
    album: String,
    #[serde(default, rename = "DURATION")]
    duration: String,
}

#[derive(Clone, Debug)]
struct Song {
    id: u64,
    name: String,
    artist: String,
    album: Option<String>,
    length: Option<Duration>,
}

impl Song {
    /// Reads a search result, dropping one without a numeric `MUSIC_` id.
    fn read(listed: Listed) -> Option<Self> {
        let id = listed.rid.strip_prefix("MUSIC_")?.parse().ok()?;
        let album = escape::unescape(listed.album.trim()).into_owned();
        Some(Self {
            id,
            name: escape::unescape(listed.name.trim()).into_owned(),
            artist: escape::unescape(listed.artist.trim()).into_owned(),
            album: (!album.is_empty()).then_some(album),
            length: listed
                .duration
                .trim()
                .parse()
                .ok()
                .filter(|seconds| *seconds > 0)
                .map(Duration::from_secs),
        })
    }

    /// Whether this is the queried recording, judged on title, artist, album and length alike.
    fn is(&self, query: &LyricsQuery) -> bool {
        lyrics::same_recording(
            query,
            &self.name,
            &self.artist,
            self.album.as_deref(),
            self.length,
        )
    }

    /// How many whole seconds this song's length lies from `duration`, the shortlist's order.
    fn gap(&self, duration: Duration) -> u64 {
        self.length.map_or(u64::MAX, |length| {
            length.as_secs().abs_diff(duration.as_secs())
        })
    }

    fn artists(&self) -> Vec<String> {
        self.artist
            .split('&')
            .map(str::trim)
            .filter(|artist| !artist.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// How a sheet scales its word tags, read from its `[kuwo:…]` tag, an octal number whose two
/// decimal digits divide the start and the length of every word.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Scale {
    start: i64,
    length: i64,
}

#[cfg(test)]
impl Default for Scale {
    fn default() -> Self {
        Self {
            start: 1,
            length: 1,
        }
    }
}

impl Scale {
    fn read(value: &str) -> Option<Self> {
        let value = i64::from(u8::from_str_radix(value.trim(), 8).ok()?);
        let scale = Self {
            start: value / 10,
            length: value % 10,
        };
        (scale.start > 0 && scale.length > 0).then_some(scale)
    }

    /// A word's start within its line and its length in milliseconds, from one `<a,b>` tag.
    fn word(self, a: i64, b: i64) -> (u64, u64) {
        let start = (a + b).unsigned_abs() / (2 * self.start).unsigned_abs();
        let length = (a - b).unsigned_abs() / (2 * self.length).unsigned_abs();
        (start, length)
    }
}

/// One encoded timing pair and the text following it.
type TaggedWord<'a> = ((i64, i64), &'a str);

/// One stamped line of a sheet, before translations are told from the sung lines.
struct Row<'a> {
    start: Duration,
    lead: &'a str,
    /// Each word's raw tag and the text that follows it.
    words: Vec<TaggedWord<'a>>,
}

impl Row<'_> {
    /// Whether any tag carries real timing. Kuwo marks a translation by tagging it `<0,0>`.
    fn timed(&self) -> bool {
        self.words
            .iter()
            .any(|(tag, text)| *tag != (0, 0) && !text.is_empty())
    }

    fn line(&self, scale: Option<Scale>) -> Option<LyricsLine> {
        let text: String = std::iter::once(self.lead)
            .chain(self.words.iter().map(|(_, text)| *text))
            .collect();
        let text = text.trim().to_owned();
        if text.is_empty() {
            return None;
        }
        let words: Option<Vec<LyricsWord>> = scale
            .filter(|_| self.timed() && self.lead.trim().is_empty())
            .map(|scale| {
                self.words
                    .iter()
                    .filter(|(_, text)| !text.is_empty())
                    .map(|&((a, b), text)| {
                        let (at, length) = scale.word(a, b);
                        let start = self.start.saturating_add(Duration::from_millis(at));
                        LyricsWord {
                            start,
                            end: start.saturating_add(Duration::from_millis(length)),
                            text: text.to_owned(),
                        }
                    })
                    .collect()
            });
        Some(LyricsLine {
            start: self.start,
            end: words
                .as_ref()
                .and_then(|words| words.iter().map(|word| word.end).max()),
            words,
            text,
            romanized: None,
            secondary: Vec::new(),
            voice: Voice::Lead,
        })
    }
}

#[async_trait]
impl LyricsProvider for Kuwo {
    fn name(&self) -> &'static str {
        SOURCE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let songs = self
            .songs(&format!("{} {}", query.title, query.artist))
            .await?;
        let songs = shortlist(
            songs.into_iter().filter(|song| song.is(query)).collect(),
            query.duration,
        );

        let mut asked = Songs::default();
        for song in songs {
            let kuwo = Self {
                http: self.http.clone(),
            };
            asked.spawn(song.gap(query.duration), async move {
                match kuwo.sheet(&song).await {
                    Ok(Some(text)) => Found::Hits(hit(&song, &text).into_iter().collect()),
                    Ok(None) => Found::Hits(Vec::new()),
                    Err(_) => {
                        log::warn!("lyrics: kuwo did not hand over a sheet");
                        Found::Failed
                    }
                }
            });
        }
        asked.gather(query, SOURCE).await
    }
}

fn shortlist(songs: Vec<Song>, duration: Duration) -> Vec<Song> {
    let mut songs = songs;
    songs.sort_by_key(|song| song.gap(duration));
    songs.truncate(SONGS);
    songs
}

/// Unwraps a sheet answer: a `TP=…` header, a blank line and a zlib stream. A word-timed sheet
/// (`lrcx=1`) is base64 under a repeating XOR mask, a line-timed one plain text. `TP=none`
/// means Kuwo has no sheet for the song.
fn decode(body: &[u8]) -> Result<Option<String>> {
    let (head, packed) = match body.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(at) => (&body[..at], &body[at + 4..]),
        None => (body, &[][..]),
    };
    let head = std::str::from_utf8(head).context("cannot read the kuwo sheet header")?;
    let mut fields = head.lines().map(str::trim);
    match fields.next() {
        Some("TP=content") => {}
        Some("TP=none") => return Ok(None),
        _ => anyhow::bail!("kuwo answered with an unknown sheet header"),
    }
    let worded = fields.any(|field| field == "lrcx=1");
    let inflated = inflate(packed)?;
    let bytes: Vec<u8> = match worded {
        true => STANDARD
            .decode(&inflated)
            .context("cannot decode the kuwo sheet")?
            .iter()
            .zip(MASK.iter().cycle())
            .map(|(byte, mask)| byte ^ mask)
            .collect(),
        false => inflated,
    };
    String::from_utf8(bytes)
        .map(Some)
        .context("the kuwo sheet is not utf-8")
}

fn inflate(packed: &[u8]) -> Result<Vec<u8>> {
    let mut inflated = Vec::new();
    flate2::read::ZlibDecoder::new(packed)
        .take(INFLATED_BYTES as u64 + 1)
        .read_to_end(&mut inflated)
        .context("cannot inflate the kuwo sheet")?;
    anyhow::ensure!(inflated.len() <= INFLATED_BYTES, "oversized kuwo sheet");
    Ok(inflated)
}

/// The hit a sheet makes for a song already admitted as the asked recording. The sheet's own
/// heading is checked against the song's name, since Kuwo spells it the way the sheet does.
fn hit(song: &Song, text: &str) -> Option<LyricsHit> {
    let mut lines = parse(text);
    let (writers, quiet) = crate::credits::read(&mut lines, &song.name, &song.artists())?;
    lyrics::lrc::normalize(&mut lines);
    if lines.is_empty() && !quiet {
        return None;
    }
    Some(LyricsHit {
        source: SOURCE,
        trust: 0,
        lyrics: match quiet {
            true => lyrics::plain(""),
            false => Lyrics::Synced {
                lines: lines.into(),
            },
        },
        instrumental: quiet,
        title: song.name.clone(),
        artist: song.artist.clone(),
        album: song.album.clone(),
        duration: song.length,
        writers,
        candidate: None,
    })
}

/// The sung lines of a sheet. Kuwo stamps a translation, or a blank placeholder for one, with
/// the same time as the sung line beside it and tags it `<0,0>`, so among lines sharing a stamp
/// only the timed ones are kept, or the last when none is timed.
fn parse(text: &str) -> Vec<LyricsLine> {
    let mut scale = None;
    let mut offset = 0i64;
    let mut rows: Vec<Row> = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
        let Some((tag, body)) = line.strip_prefix('[').and_then(|rest| rest.split_once(']')) else {
            continue;
        };
        if let Some(at) = lyrics::lrc::stamp_of(tag) {
            let (lead, words) = tagged(body);
            rows.push(Row {
                start: at,
                lead,
                words,
            });
        } else if let Some(value) = tag.strip_prefix("kuwo:") {
            scale = Scale::read(value);
        } else if let Some(value) = tag.strip_prefix("offset:") {
            offset = value.trim().parse().unwrap_or(0);
        }
    }

    let mut lines = Vec::new();
    for run in rows.chunk_by(|a, b| a.start == b.start) {
        let sung: Vec<&Row> = match run.iter().any(Row::timed) {
            true => run.iter().filter(|row| row.timed()).collect(),
            false => run.last().into_iter().collect(),
        };
        lines.extend(sung.into_iter().filter_map(|row| row.line(scale)));
    }
    if offset != 0 {
        shift(&mut lines, offset);
    }
    lines
}

/// Splits a line body into the text before its first word tag and each `<a,b>` tag with the
/// text that follows it. A `<` that opens no tag stays in the text.
fn tagged(body: &str) -> (&str, Vec<TaggedWord<'_>>) {
    let mut tags: Vec<(usize, usize, (i64, i64))> = Vec::new();
    let mut from = 0;
    while let Some(open) = body[from..].find('<').map(|at| from + at) {
        let parsed = body.as_bytes()[open + 1..]
            .iter()
            .take(48)
            .position(|b| *b == b'>')
            .and_then(|shut| {
                let (a, b) = body[open + 1..open + 1 + shut].split_once(',')?;
                Some((
                    open + shut + 2,
                    (
                        i64::from(a.trim().parse::<i32>().ok()?),
                        i64::from(b.trim().parse::<i32>().ok()?),
                    ),
                ))
            });
        match parsed {
            Some((after, pair)) => {
                tags.push((open, after, pair));
                from = after;
            }
            None => from = open + 1,
        }
    }
    let lead = &body[..tags.first().map_or(body.len(), |tag| tag.0)];
    let words = tags
        .iter()
        .enumerate()
        .map(|(index, &(_, after, pair))| {
            let until = tags.get(index + 1).map_or(body.len(), |next| next.0);
            (pair, &body[after..until])
        })
        .collect();
    (lead, words)
}

/// Applies an LRC `[offset:ms]`, where a positive offset shows every line sooner.
fn shift(lines: &mut [LyricsLine], offset: i64) {
    let by = Duration::from_millis(offset.unsigned_abs());
    let moved = |at: Duration| match offset > 0 {
        true => at.saturating_sub(by),
        false => at.saturating_add(by),
    };
    for line in lines {
        line.start = moved(line.start);
        line.end = line.end.map(moved);
        for word in line.words.iter_mut().flatten() {
            word.start = moved(word.start);
            word.end = moved(word.end);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// The `<a,b>` tag Kuwo writes for a word at `start` ms into its line lasting `length` ms.
    fn tag(scale: Scale, start: i64, length: i64) -> String {
        let a = scale.start * start + scale.length * length;
        let b = scale.start * start - scale.length * length;
        format!("<{a},{b}>")
    }

    fn answer(head: &str, text: &[u8]) -> Vec<u8> {
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(text).unwrap();
        let mut body = format!("{head}\r\n\r\n").into_bytes();
        body.extend(zlib.finish().unwrap());
        body
    }

    fn masked(text: &str) -> Vec<u8> {
        let xored: Vec<u8> = text
            .bytes()
            .zip(MASK.iter().cycle())
            .map(|(byte, mask)| byte ^ mask)
            .collect();
        STANDARD.encode(xored).into_bytes()
    }

    fn millis(at: Duration) -> u128 {
        at.as_millis()
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Night Drive".to_owned(),
            artist: "Test Band".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        }
    }

    fn song(id: u64, name: &str, album: Option<&str>, seconds: u64) -> Song {
        Song {
            id,
            name: name.to_owned(),
            artist: "Test Band".to_owned(),
            album: album.map(str::to_owned),
            length: Some(Duration::from_secs(seconds)),
        }
    }

    #[test]
    fn a_worded_sheet_is_unmasked_and_a_missing_one_is_none() {
        let text = "[ti:Night Drive]\n[00:01.000]<0,0>la";
        let body = answer("TP=content\r\nlrcx=1", &masked(text));
        assert_eq!(decode(&body).unwrap().as_deref(), Some(text));

        let plain = answer("TP=content\r\nlrcx=0", text.as_bytes());
        assert_eq!(decode(&plain).unwrap().as_deref(), Some(text));

        assert_eq!(decode(b"TP=none\n").unwrap(), None);
        assert!(decode(b"<html>").is_err());
    }

    #[test]
    fn a_sheet_that_is_not_utf8_or_inflates_too_far_fails() {
        let latin = answer("TP=content\r\nlrcx=0", &[0x5b, 0xff, 0xfe, 0x5d]);
        assert!(decode(&latin).is_err());

        let bomb = answer("TP=content\r\nlrcx=0", &vec![b' '; INFLATED_BYTES + 1]);
        assert!(bomb.len() < SHEET_BYTES);
        assert!(decode(&bomb).is_err());
    }

    #[test]
    fn word_timing_is_scaled_exactly_from_the_sheet_tag() {
        let scale = Scale::read("071").unwrap();
        assert_eq!(
            scale,
            Scale {
                start: 5,
                length: 7
            }
        );
        let text = format!(
            "[kuwo:071]\n[00:10.500]{}Night {}drive",
            tag(scale, 0, 410),
            tag(scale, 410, 1_230)
        );
        let lines = parse(&text);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Night drive");
        let words = lines[0].words.as_ref().unwrap();
        let spans: Vec<(u128, u128)> = words
            .iter()
            .map(|word| (millis(word.start), millis(word.end)))
            .collect();
        assert_eq!(spans, vec![(10_500, 10_910), (10_910, 12_140)]);
        assert_eq!(millis(lines[0].end.unwrap()), 12_140);
        assert_eq!(words[0].text, "Night ");
    }

    #[test]
    fn a_missing_or_zero_scale_never_invents_word_timing() {
        assert_eq!(Scale::read("000"), None);
        assert_eq!(Scale::read("9"), None);
        let lines = parse("[00:01.000]<300,-100>la");
        assert_eq!(lines[0].text, "la");
        assert!(lines[0].words.is_none());
    }

    #[test]
    fn padding_keeps_the_sung_end_and_unstamped_text_is_never_lost() {
        let lines = parse(
            "\u{feff}[kuwo:071]\n[00:01.00]<700,-700>one<0,0>\n[00:03.00]first <700,-700>two",
        );
        assert_eq!(lines[0].words.as_ref().unwrap().len(), 1);
        assert_eq!(millis(lines[0].end.unwrap()), 1100);
        assert_eq!(lines[1].text, "first two");
        assert!(lines[1].words.is_none());
    }

    #[test]
    fn translations_and_blank_placeholders_are_dropped() {
        let scale = Scale::default();
        let sung = |text: &str| format!("{}{text}", tag(scale, 0, 500));
        let text = format!(
            "[kuwo:013]\n[00:01.000]<0,0><0,0>\n[00:01.000]{}\n[00:03.000]<0,0>翻译\n[00:03.000]{}\n\
             [00:05.000]<0,0>翻译\n[00:05.000]",
            sung("one"),
            sung("two"),
        );
        let lines = parse(&text);
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["one", "two"]);
        assert!(lines.iter().all(LyricsLine::worded));
    }

    #[test]
    fn a_line_sheet_keeps_the_last_of_a_shared_stamp_and_no_word_timing() {
        let lines = parse("[00:01.00]translation\n[00:01.00]sung\n[00:02.00]<0,0>alone");
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["sung", "alone"]);
        assert!(
            lines
                .iter()
                .all(|line| line.words.is_none() && line.end.is_none())
        );
    }

    #[test]
    fn an_offset_moves_every_stamp_and_a_stray_bracket_stays_text() {
        let lines = parse("[kuwo:013]\n[offset:500]\n[00:02.000]<0,-200>a <b <200,0>c");
        assert_eq!(lines[0].text, "a <b c");
        assert_eq!(millis(lines[0].start), 1_500);
        let words = lines[0].words.as_ref().unwrap();
        assert_eq!(
            (millis(words[1].start), millis(words[1].end)),
            (1_600, 1_700)
        );
    }

    #[test]
    fn search_results_need_a_numeric_id_and_decode_entities() {
        let listed = |rid: &str| Listed {
            rid: rid.to_owned(),
            name: "Rock &amp; Roll".to_owned(),
            artist: "Test Band".to_owned(),
            album: String::new(),
            duration: "0".to_owned(),
        };
        let read = Song::read(listed("MUSIC_42")).unwrap();
        assert_eq!((read.id, read.name.as_str()), (42, "Rock & Roll"));
        assert_eq!((read.album, read.length), (None, None));
        assert!(Song::read(listed("42")).is_none());
        assert!(Song::read(listed("MUSIC_x")).is_none());
    }

    #[test]
    fn only_the_released_recording_takes_a_shortlist_place() {
        let query = query();
        let songs = vec![
            song(1, "Night Drive (Live)", None, 200),
            song(2, "Night Drive", Some("Live at SoFi Stadium"), 200),
            song(3, "Other Song", None, 200),
            song(4, "Night Drive", None, 320),
            song(5, "Night Drive", Some("Night Drive"), 203),
            song(6, "Night Drive", None, 199),
        ];
        let picked = shortlist(
            songs.into_iter().filter(|song| song.is(&query)).collect(),
            query.duration,
        );
        let ids: Vec<u64> = picked.iter().map(|song| song.id).collect();
        assert_eq!(ids, vec![6, 5]);
    }

    #[test]
    fn only_a_bare_marker_on_a_matching_empty_sheet_means_instrumental() {
        let song = song(7, "Night Drive", None, 200);
        let marker = "[00:01.00]Instrumental：";
        assert!(hit(&song, marker).unwrap().instrumental);
        assert!(hit(&song, "[00:01.00]Instrumental：Writer").is_none());
        assert!(
            hit(
                &song,
                &format!("[00:00.00]Other Track - Test Band\n{marker}")
            )
            .is_none()
        );
        assert!(
            !hit(&song, &format!("{marker}\n[00:02.00]first line"))
                .unwrap()
                .instrumental
        );
    }

    #[test]
    fn opening_credits_survive_header_cleanup() {
        let text = "[00:01.00]作词：Writer One/Writer Two\n[00:05.00]first line";
        let found = hit(&song(7, "Night Drive", None, 200), text).unwrap();
        assert_eq!(found.writers, ["Writer One", "Writer Two"]);

        let combined = "[00:01.00]作词/作曲：Writer One\n[00:03.00]作曲：Writer One/Writer Two\n[00:05.00]first line";
        let found = hit(&song(7, "Night Drive", None, 200), combined).unwrap();
        assert_eq!(found.writers, ["Writer One", "Writer Two"]);
        let Lyrics::Synced { lines } = &found.lyrics else {
            panic!("a timed sheet stays synced");
        };
        assert_eq!(lines[0].text, "first line");
    }

    #[test]
    fn the_heading_is_read_against_the_admitted_spelling() {
        let mut asked = query();
        asked.title = "夜空中最亮的星".to_owned();
        let spaced = song(7, "夜空中 最亮的星", None, 200);
        assert!(spaced.is(&asked));
        let text = "[00:00.00]夜空中 最亮的星 - Test Band\n[00:05.00]first line";
        let found = hit(&spaced, text).unwrap();
        let Lyrics::Synced { lines } = &found.lyrics else {
            panic!("a timed sheet stays synced");
        };
        assert_eq!(lines[0].text, "first line");
    }

    #[test]
    fn a_sheet_becomes_a_hit_with_trust_zero_and_the_song_details() {
        let scale = Scale::default();
        let text = format!(
            "[kuwo:013]\n[00:00.000]{}Night Drive - Test Band\n[00:05.000]{}first {}line\n[00:08.000]{}second",
            tag(scale, 0, 100),
            tag(scale, 0, 300),
            tag(scale, 300, 300),
            tag(scale, 0, 400),
        );
        let found = hit(&song(7, "Night Drive", Some("Roads"), 200), &text).unwrap();
        assert_eq!((found.source, found.trust), (SOURCE, 0));
        assert_eq!(found.album.as_deref(), Some("Roads"));
        let Lyrics::Synced { lines } = &found.lyrics else {
            panic!("a timed sheet stays synced");
        };
        assert_eq!(lines[0].text, "first line");
        assert!(lines.iter().all(LyricsLine::worded));
    }
}
