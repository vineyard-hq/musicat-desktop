use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use lyrics::lrc;
use music::{Lyrics, LyricsHit, LyricsLine, LyricsProvider, LyricsQuery, LyricsWord, Voice};
use serde::Deserialize;

use crate::candidates::{Found, Songs};

const SOURCE: &str = "NetEase";
const SEARCH: &str = "https://music.163.com/api/search/get";
const LYRIC: &str = "https://music.163.com/api/song/lyric/v1";
const CANDIDATES: usize = 3;
/// How many songs one search lists. Mismatches are dropped before the shortlist, so a wider page
/// finds the track behind a row of covers and remixes.
const LISTED: &str = "10";
/// How far short of the line-timed sheet a word-timed one may end and still be preferred.
const COVERAGE: f64 = 0.85;
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop)"
);

pub struct NetEase {
    http: reqwest::Client,
}

impl NetEase {
    /// Sends every request through `http`, which the app shares between its lyrics sources.
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    async fn lyric(&self, id: u64) -> Result<Sheet> {
        let response = self
            .http
            .get(LYRIC)
            .query(&[("id", id.to_string().as_str()), ("cp", "false")])
            .query(&[
                ("lv", "0"),
                ("tv", "0"),
                ("rv", "0"),
                ("kv", "0"),
                ("yv", "0"),
                ("ytv", "0"),
                ("yrv", "0"),
            ])
            .header("User-Agent", AGENT)
            .header("Referer", "https://music.163.com")
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach netease")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("netease answered with status {status}");
        }
        response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot read the netease lyric response")
    }
}

#[derive(Deserialize)]
struct SearchAnswer {
    result: Option<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    songs: Vec<Song>,
}

#[derive(Deserialize)]
struct Song {
    id: u64,
    name: String,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    artists: Vec<Named>,
    album: Option<Named>,
}

impl Song {
    /// Whether this is the queried track, judged as the lookup judges the hit built from it,
    /// album included.
    fn is(&self, query: &LyricsQuery) -> bool {
        let album = self.album.as_ref().and_then(|album| album.name.as_deref());
        lyrics::released(query, &self.name, &self.artist(), album, self.length())
    }

    fn artist(&self) -> String {
        self.artists
            .iter()
            .filter_map(|artist| artist.name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn length(&self) -> Option<Duration> {
        (self.duration > 0).then(|| Duration::from_millis(self.duration))
    }

    /// How many whole seconds this song's length lies from `duration`, the shortlist's order.
    fn gap(&self, duration: Duration) -> u64 {
        Duration::from_millis(self.duration)
            .as_secs()
            .abs_diff(duration.as_secs())
    }
}

#[derive(Deserialize)]
struct Named {
    name: Option<String>,
}

#[derive(Deserialize)]
struct Sheet {
    lrc: Option<Verse>,
    yrc: Option<Verse>,
    #[serde(default, rename = "pureMusic")]
    pure_music: bool,
}

#[derive(Deserialize)]
struct Verse {
    lyric: Option<String>,
}

#[async_trait]
impl LyricsProvider for NetEase {
    fn name(&self) -> &'static str {
        SOURCE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let wanted = format!("{} {}", query.title, query.artist);
        let response = self
            .http
            .get(SEARCH)
            .query(&[("s", wanted.as_str()), ("type", "1"), ("limit", LISTED)])
            .header("User-Agent", AGENT)
            .header("Referer", "https://music.163.com")
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach netease")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("netease answered with status {status}");
        }
        let answer: SearchAnswer = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot read the netease search response")?;
        let songs = answer.result.map(|result| result.songs).unwrap_or_default();
        // a song the lookup would drop for not being the track is never asked for its sheet,
        // and it never takes a shortlist place from one that is
        let songs = songs.into_iter().filter(|song| song.is(query)).collect();

        let mut asked = Songs::default();
        for song in shortlist(songs, query.duration) {
            let netease = Self {
                http: self.http.clone(),
            };
            asked.spawn(song.gap(query.duration), async move {
                match netease.lyric(song.id).await {
                    Ok(sheet) => Found::Hits(hit(&song, &sheet).into_iter().collect()),
                    Err(_) => {
                        log::warn!("lyrics: netease did not hand over a sheet");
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
    songs.truncate(CANDIDATES);
    songs
}

fn hit(song: &Song, sheet: &Sheet) -> Option<LyricsHit> {
    let lyric = |verse: &Option<Verse>| {
        verse
            .as_ref()
            .and_then(|verse| verse.lyric.clone())
            .filter(|text| !text.trim().is_empty())
    };
    let artists: Vec<String> = song
        .artists
        .iter()
        .filter_map(|artist| artist.name.clone())
        .collect();
    // each sheet is checked for heading another song before the two are weighed, so a wrong
    // line-timed sheet never displaces a word-timed one that is right, and the credits of a
    // sheet that heads another song are dropped with it. A right sheet that held a bare
    // `Instrumental：` mark among the header lines it lost is marked quiet.
    let vetted = |lines: Option<Vec<LyricsLine>>| match lines {
        Some(mut lines) => {
            let marked = lines.iter().any(|line| bare_quiet(&line.text));
            let right = lyrics::sheet::headed(&mut lines, &song.name, &artists);
            (
                right.then_some(lines).filter(|lines| !lines.is_empty()),
                right,
                right && marked,
            )
        }
        None => (None, true, false),
    };
    let (worded, worded_right, worded_marked) = vetted(
        lyric(&sheet.yrc)
            .map(|yrc| parse_yrc(&yrc))
            .filter(|lines| !lines.is_empty()),
    );
    let (timed, timed_right, timed_marked) = vetted(
        lyric(&sheet.lrc)
            .map(|text| lrc::parse(&text))
            .filter(|lines| !lines.is_empty()),
    );
    let lines = fuller(worded, timed);
    let quiet = sheet.pure_music
        || match lines.as_deref() {
            Some(lines) => lyrics::sheet::instrumental(lines),
            None => worded_marked || timed_marked,
        };
    let lyrics = match (lines, quiet) {
        (_, true) => lyrics::plain(""),
        (Some(lines), false) => Lyrics::Synced {
            lines: lines.into(),
        },
        (None, false) => return None,
    };

    Some(LyricsHit {
        source: SOURCE,
        trust: 0,
        lyrics,
        instrumental: quiet,
        title: song.name.clone(),
        artist: song.artist(),
        album: song.album.as_ref().and_then(|album| album.name.clone()),
        duration: song.length(),
        writers: [(&sheet.yrc, worded_right), (&sheet.lrc, timed_right)]
            .into_iter()
            .filter(|(_, right)| *right)
            .filter_map(|(verse, _)| lyric(verse))
            .flat_map(|text| writers(&text))
            .fold(Vec::new(), |mut writers, name| {
                if !writers.contains(&name) {
                    writers.push(name);
                }
                writers
            }),
    })
}

/// The word-timed sheet unless it stops well short of the line-timed one, as a yrc cut off
/// after the first chorus does, since a whole song beats word timing over part of it. Each sheet
/// is measured by the stamps it sings to: a word's end, or a line-timed line's start, since the
/// end a line-timed line is closed with can be padding such as a blank closing stamp.
fn fuller(
    worded: Option<Vec<LyricsLine>>,
    timed: Option<Vec<LyricsLine>>,
) -> Option<Vec<LyricsLine>> {
    let end = |lines: &[LyricsLine]| {
        lines
            .iter()
            .filter(|line| !line.text.trim().is_empty())
            .map(LyricsLine::last_vocal_stamp)
            .max()
            .unwrap_or_default()
            .as_secs_f64()
    };
    match (worded, timed) {
        (Some(worded), Some(timed)) => match end(&worded) >= end(&timed) * COVERAGE {
            true => Some(worded),
            false => Some(timed),
        },
        (worded, timed) => worded.or(timed),
    }
}

/// Whether a line is nothing but an instrumental mark closed by a fullwidth colon, which the
/// header check takes for a credit label and strips before the sheet can be read as quiet.
fn bare_quiet(text: &str) -> bool {
    text.trim()
        .strip_suffix('\u{ff1a}')
        .map(str::trim)
        .is_some_and(|label| label.eq_ignore_ascii_case("instrumental") || label == "纯音乐")
}

#[derive(Deserialize)]
struct Credit {
    #[serde(default)]
    c: Vec<Piece>,
}

#[derive(Deserialize)]
struct Piece {
    tx: Option<String>,
}

fn writers(text: &str) -> Vec<String> {
    let mut writers = Vec::new();
    for line in text.lines().filter(|line| line.starts_with('{')) {
        let Ok(credit) = serde_json::from_str::<Credit>(line) else {
            continue;
        };
        let credit: String = credit.c.into_iter().filter_map(|piece| piece.tx).collect();
        let Some((label, names)) = credit.split_once(':').or_else(|| credit.split_once('：'))
        else {
            continue;
        };
        if !label.contains("作词") && !label.contains("作曲") {
            continue;
        }
        for name in names.split('/') {
            let name = name.trim().to_owned();
            if !name.is_empty() && !writers.contains(&name) {
                writers.push(name);
            }
        }
    }
    writers
}

fn parse_yrc(yrc: &str) -> Vec<LyricsLine> {
    let mut lines: Vec<LyricsLine> = yrc.lines().filter_map(read_yrc).collect();
    lrc::normalize(&mut lines);
    lines
}

fn read_yrc(line: &str) -> Option<LyricsLine> {
    let (header, rest) = line.strip_prefix('[')?.split_once(']')?;
    let (start, span) = pair_of(header)?;

    let mut words = Vec::new();
    let mut text = String::new();
    let mut rest = rest;
    while let Some(open) = rest.find('(') {
        let tail = &rest[open + 1..];
        let Some(shut) = tail.find(')') else { break };
        match stamp_of(&tail[..shut]) {
            Some((at, length)) => {
                grow(&mut words, &mut text, &rest[..open]);
                rest = &tail[shut + 1..];
                let spoken = rest.find('(').map(|next| &rest[..next]).unwrap_or(rest);
                words.push(LyricsWord {
                    start: at,
                    end: at + length,
                    text: spoken.to_owned(),
                });
                text.push_str(spoken);
                rest = &rest[spoken.len()..];
            }
            None => {
                grow(&mut words, &mut text, &rest[..open + shut + 2]);
                rest = &tail[shut + 1..];
            }
        }
    }
    grow(&mut words, &mut text, rest);

    let text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    Some(LyricsLine {
        start,
        end: Some(start + span),
        words: (!words.is_empty()).then_some(words),
        text,
        romanized: None,
        secondary: Vec::new(),
        voice: Voice::Lead,
    })
}

fn grow(words: &mut [LyricsWord], text: &mut String, tail: &str) {
    if tail.is_empty() {
        return;
    }
    text.push_str(tail);
    if let Some(last) = words.last_mut() {
        last.text.push_str(tail);
    }
}

fn pair_of(header: &str) -> Option<(Duration, Duration)> {
    let (start, span) = header.split_once(',')?;
    Some((
        Duration::from_millis(start.trim().parse().ok()?),
        Duration::from_millis(span.trim().parse().ok()?),
    ))
}

fn stamp_of(stamp: &str) -> Option<(Duration, Duration)> {
    let mut parts = stamp.split(',');
    let start: u64 = parts.next()?.trim().parse().ok()?;
    let span: u64 = parts.next()?.trim().parse().ok()?;
    parts.next()?;
    Some((Duration::from_millis(start), Duration::from_millis(span)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_yrc_line() {
        let lines = parse_yrc(
            "{\"t\":0,\"c\":[{\"tx\":\"credits\"}]}\n[27360,1290](27360,240,0)I've (27600,90,0)been (27690,360,0)tryna (28050,600,0)call\n",
        );

        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].start, Duration::from_millis(27_360));
        assert_eq!(lines[0].end, Some(Duration::from_millis(28_650)));
        assert_eq!(lines[0].text, "I've been tryna call");

        let words = lines[0].words.as_ref().expect("the line is worded");
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].text, "I've ");
        assert_eq!(words[1].start, Duration::from_millis(27_600));
        assert_eq!(words[3].end, Duration::from_millis(28_650));
    }

    #[test]
    fn credit_headers_name_the_writers() {
        let text = "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"Abel Tesfaye\"},{\"tx\":\"/\"},{\"tx\":\"Max Martin\"}]}\n{\"t\":1,\"c\":[{\"tx\":\"作曲: \"},{\"tx\":\"Max Martin\"}]}\n{\"t\":2,\"c\":[{\"tx\":\"制作人: \"},{\"tx\":\"Oscar Holter\"}]}\n[1000,2000](1000,500,0)la\n";

        assert_eq!(
            writers(text),
            vec!["Abel Tesfaye".to_owned(), "Max Martin".to_owned()]
        );
    }

    #[test]
    fn untimed_parentheses_become_a_background_lane() {
        let lines = parse_yrc("[1000,2000](1000,500,0)la （la） (1500,500,0)again\n");

        assert_eq!(lines[0].text, "la again");
        let words = lines[0].words.as_ref().expect("the line is worded");
        assert_eq!(words[0].text.trim(), "la");
        assert_eq!(lines[0].secondary[0].text, "(la)");
        assert_eq!(lines[0].secondary[0].start, Duration::from_millis(1000));
    }

    #[test]
    fn a_cut_short_yrc_gives_way_to_the_whole_lrc() {
        let whole = lrc::parse("[00:10.00]one\n[01:00.00]two\n[03:00.00]three\n");
        let short = parse_yrc("[10000,2000](10000,500,0)one\n[60000,2000](60000,500,0)two\n");
        let full = parse_yrc("[10000,2000](10000,500,0)one\n[178000,4000](178000,500,0)three\n");

        let picked = fuller(Some(short), Some(whole.clone())).expect("a sheet is kept");
        assert!(picked.iter().all(|line| line.words.is_none()));

        let picked = fuller(Some(full), Some(whole.clone())).expect("a sheet is kept");
        assert!(picked.iter().all(|line| line.words.is_some()));

        assert_eq!(fuller(None, Some(whole.clone())), Some(whole));
    }

    #[test]
    fn a_blank_closing_stamp_never_displaces_word_timing() {
        // the last sung line starts at 3:00, and a blank stamp pads the sheet out to 4:20
        let padded = lrc::parse("[00:10.00]one\n[01:00.00]two\n[03:00.00]three\n[04:20.00]\n");
        let full = parse_yrc("[10000,2000](10000,500,0)one\n[160000,4000](160000,2000,0)three\n");

        let picked = fuller(Some(full), Some(padded)).expect("a sheet is kept");
        assert!(picked.iter().all(|line| line.words.is_some()));
    }

    #[test]
    fn a_wrong_lrc_header_never_displaces_a_right_yrc() {
        let song = Song {
            id: 1,
            name: "Blinding Lights".to_owned(),
            duration: 200_000,
            artists: vec![Named {
                name: Some("The Weeknd".to_owned()),
            }],
            album: None,
        };
        let verse = |text: &str| {
            Some(Verse {
                lyric: Some(text.to_owned()),
            })
        };
        let sheet = Sheet {
            yrc: verse("[10000,2000](10000,500,0)one\n[170000,4000](170000,2000,0)three\n"),
            lrc: verse("[00:01.00]The Weeknd - Save Your Tears\n[00:10.00]one\n[03:30.00]three\n"),
            pure_music: false,
        };

        let found = hit(&song, &sheet).expect("the yrc is kept");
        let Lyrics::Synced { lines } = found.lyrics else {
            panic!("the sheet is synced");
        };
        assert!(lines.iter().all(|line| line.words.is_some()));

        let wrong = Sheet { yrc: None, ..sheet };
        assert!(hit(&song, &wrong).is_none());
    }

    #[test]
    fn a_wrong_sheet_takes_its_credits_with_it() {
        let song = Song {
            id: 1,
            name: "Blinding Lights".to_owned(),
            duration: 200_000,
            artists: vec![Named {
                name: Some("The Weeknd".to_owned()),
            }],
            album: None,
        };
        let verse = |text: &str| {
            Some(Verse {
                lyric: Some(text.to_owned()),
            })
        };
        let right = "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"Right Writer\"}]}\n";
        let wrong = "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"Wrong Writer\"}]}\n";
        let yrc = |credit: &str, heading: &str| {
            verse(&format!(
                "{credit}{heading}[10000,2000](10000,500,0)one\n[170000,4000](170000,2000,0)three\n"
            ))
        };
        let lrc = |credit: &str, heading: &str| {
            verse(&format!(
                "{credit}{heading}[00:10.00]one\n[03:30.00]three\n"
            ))
        };
        let other = "[00:01.00]The Weeknd - Save Your Tears\n";
        let other_yrc = "[1000,500](1000,500,0)The Weeknd - Save Your Tears\n";

        let sheet = Sheet {
            yrc: yrc(right, ""),
            lrc: lrc(wrong, other),
            pure_music: false,
        };
        let found = hit(&song, &sheet).expect("the yrc is kept");
        assert_eq!(found.writers, vec!["Right Writer".to_owned()]);

        let sheet = Sheet {
            yrc: yrc(wrong, other_yrc),
            lrc: lrc(right, ""),
            pure_music: false,
        };
        let found = hit(&song, &sheet).expect("the lrc is kept");
        let Lyrics::Synced { lines } = &found.lyrics else {
            panic!("the sheet is synced");
        };
        assert!(lines.iter().all(|line| line.words.is_none()));
        assert_eq!(found.writers, vec!["Right Writer".to_owned()]);
    }

    #[test]
    fn a_bare_fullwidth_instrumental_mark_reads_as_quiet() {
        let song = Song {
            id: 1,
            name: "Blinding Lights".to_owned(),
            duration: 200_000,
            artists: vec![Named {
                name: Some("The Weeknd".to_owned()),
            }],
            album: None,
        };
        let sheet = |lrc: &str| Sheet {
            yrc: None,
            lrc: Some(Verse {
                lyric: Some(lrc.to_owned()),
            }),
            pure_music: false,
        };

        let quiet = hit(
            &song,
            &sheet("[00:00.00]作曲：Max Martin\n[00:01.00]Instrumental：\n"),
        )
        .expect("the mark is kept");
        assert!(quiet.instrumental);

        let credited = sheet("[00:00.00]Instrumental：Max Martin\n[00:10.00]one\n[03:00.00]two\n");
        let sung = hit(&song, &credited).expect("the lyrics are kept");
        assert!(!sung.instrumental);
        assert!(hit(&song, &sheet("[00:00.00]Instrumental：Max Martin\n")).is_none());
    }

    #[test]
    fn a_live_album_song_never_takes_a_shortlist_place() {
        let song = |id: u64, album: &str| Song {
            id,
            name: "Blinding Lights".to_owned(),
            duration: 200_000,
            artists: vec![Named {
                name: Some("The Weeknd".to_owned()),
            }],
            album: Some(Named {
                name: Some(album.to_owned()),
            }),
        };
        let query = LyricsQuery {
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        };
        let songs = (0..CANDIDATES as u64)
            .map(|id| song(id, "Live at SoFi Stadium"))
            .chain([song(9, "After Hours"), song(10, "Live Forever")]);

        let songs = songs.filter(|song| song.is(&query)).collect();
        let ids: Vec<u64> = shortlist(songs, query.duration)
            .iter()
            .map(|song| song.id)
            .collect();
        assert_eq!(ids, vec![9, 10]);
    }

    #[test]
    fn mismatched_songs_never_take_a_shortlist_place() {
        let song = |id: u64, name: &str, artist: &str| Song {
            id,
            name: name.to_owned(),
            duration: 200_000,
            artists: vec![Named {
                name: Some(artist.to_owned()),
            }],
            album: None,
        };
        let query = LyricsQuery {
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        };
        let songs = (0..CANDIDATES as u64)
            .map(|id| song(id, "Other Song", "Someone"))
            .chain([song(9, "Blinding Lights", "The Weeknd")]);

        let songs = songs.filter(|song| song.is(&query)).collect();
        let ids: Vec<u64> = shortlist(songs, query.duration)
            .iter()
            .map(|song| song.id)
            .collect();
        assert_eq!(ids, vec![9]);
    }

    #[test]
    fn the_closest_durations_make_the_shortlist() {
        let song = |id: u64, duration: u64| Song {
            id,
            name: String::new(),
            duration,
            artists: Vec::new(),
            album: None,
        };
        let songs = vec![
            song(1, 100_000),
            song(2, 263_000),
            song(3, 262_000),
            song(4, 500_000),
            song(5, 264_000),
        ];

        let picked = shortlist(songs, Duration::from_secs(263));
        let ids: Vec<u64> = picked.iter().map(|song| song.id).collect();
        assert_eq!(ids, vec![2, 3, 5]);
    }
}
