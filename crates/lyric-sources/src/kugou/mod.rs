use std::io::Read as _;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lyrics::sheet;
use music::{
    Lyrics, LyricsHit, LyricsLine, LyricsProvider, LyricsQuery, LyricsWord, Voice, escape,
};
use serde::Deserialize;

use crate::candidates::{Found, Songs};

const SOURCE: &str = "Kugou";
const SEARCH: &str = "https://mobiles.kugou.com/api/v3/search/song";
const CANDIDATES: &str = "https://lyrics.kugou.com/search";
const DOWNLOAD: &str = "https://lyrics.kugou.com/download";
const SONGS: usize = 4;
const PAGE: usize = 20;
const SHEETS: usize = 2;
/// The most candidates one song may open, so a sheet that fails to download or parse falls back
/// to the next candidate rather than leaving the song empty.
const TRIES: usize = 4;
const SHEET_BYTES: usize = 1024 * 1024;
const CIPHER: [u8; 16] = [
    0x40, 0x47, 0x61, 0x77, 0x5e, 0x32, 0x74, 0x47, 0x51, 0x36, 0x31, 0x2d, 0xce, 0xd2, 0x6e, 0x69,
];
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop)"
);

pub struct Kugou {
    http: reqwest::Client,
}

impl Kugou {
    /// Sends every request through `http`, which the app shares between its lyrics sources.
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    async fn songs(&self, wanted: &str) -> Result<Vec<Song>> {
        let keyword = escape::component(wanted);
        let response = self
            .http
            .get(format!(
                "{SEARCH}?format=json&keyword={keyword}&page=1&pagesize={PAGE}&showtype=1"
            ))
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach kugou")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("kugou answered with status {status}");
        }
        let answer: SearchAnswer = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot read the kugou search response")?;
        Ok(answer.data.map(|data| data.info).unwrap_or_default())
    }

    async fn candidates(&self, song: &Song) -> Result<Vec<Candidate>> {
        let response = self
            .http
            .get(CANDIDATES)
            .query(&[
                ("ver", "1"),
                ("man", "yes"),
                ("client", "mobi"),
                ("hash", song.hash.as_str()),
                ("duration", &(song.duration * 1000).to_string()),
            ])
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the kugou lyric index")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the kugou lyric index answered with status {status}");
        }
        let answer: CandidateAnswer = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot read the kugou candidate response")?;
        Ok(answer.candidates)
    }

    async fn krc(&self, candidate: &Candidate) -> Result<Option<String>> {
        let response = self
            .http
            .get(DOWNLOAD)
            .query(&[
                ("ver", "1"),
                ("client", "pc"),
                ("id", candidate.id.to_string().as_str()),
                ("accesskey", candidate.accesskey.as_str()),
                ("fmt", "krc"),
                ("charset", "utf8"),
            ])
            .header("User-Agent", AGENT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the kugou lyric download")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the kugou lyric download answered with status {status}");
        }
        let answer: Download =
            serde_json::from_slice(&crate::read_limited(response, SHEET_BYTES).await?)
                .context("cannot read the kugou download response")?;
        // A missing or corrupt sheet is a completed miss. Only a failed request needs retrying.
        Ok(answer
            .content
            .as_deref()
            .and_then(|content| decode(content).ok()))
    }
}

#[derive(Deserialize)]
struct SearchAnswer {
    data: Option<SearchData>,
}

#[derive(Deserialize)]
struct SearchData {
    #[serde(default)]
    info: Vec<Song>,
}

#[derive(Clone, Deserialize)]
struct Song {
    hash: String,
    #[serde(default)]
    duration: u64,
    #[serde(default, rename = "songname")]
    name: String,
    #[serde(default, rename = "singername")]
    singer: String,
    #[serde(default, rename = "album_name")]
    album: String,
}

impl Song {
    /// Whether this is the queried track, judged as the lookup judges the hits built from it,
    /// album included.
    fn is(&self, query: &LyricsQuery) -> bool {
        let album = (!self.album.is_empty()).then_some(self.album.as_str());
        lyrics::released(query, &self.name, &self.singer, album, self.length())
    }

    fn length(&self) -> Option<Duration> {
        (self.duration > 0).then(|| Duration::from_secs(self.duration))
    }

    /// How many whole seconds this song's length lies from `duration`, the shortlist's order.
    fn gap(&self, duration: Duration) -> u64 {
        self.duration.abs_diff(duration.as_secs())
    }
}

#[derive(Deserialize)]
struct CandidateAnswer {
    #[serde(default)]
    candidates: Vec<Candidate>,
}

#[derive(Clone, Deserialize)]
struct Candidate {
    id: String,
    accesskey: String,
    #[serde(default)]
    krctype: u8,
}

#[derive(Deserialize)]
struct Download {
    content: Option<String>,
}

#[async_trait]
impl LyricsProvider for Kugou {
    fn name(&self) -> &'static str {
        SOURCE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let wanted = format!("{} {}", query.artist, query.title);
        // a song the lookup would drop for not being the track is never opened, and it never
        // takes a shortlist place from one that is
        let songs = self.songs(&wanted).await?;
        let songs = shortlist(
            songs.into_iter().filter(|song| song.is(query)).collect(),
            query.duration,
        );

        let mut asked = Songs::default();
        for song in songs {
            let kugou = Self {
                http: self.http.clone(),
            };
            let title = query.title.clone();
            let query = query.clone();
            asked.spawn(song.gap(query.duration), async move {
                let Ok(candidates) = kugou
                    .candidates(&song)
                    .await
                    .inspect_err(|_| log::warn!("lyrics: kugou did not list a song's sheets"))
                else {
                    return Found::Failed;
                };
                let mut hits: Vec<LyricsHit> = Vec::new();
                let mut failed = false;
                for candidate in worded_first(candidates) {
                    let Ok(krc) = kugou
                        .krc(&candidate)
                        .await
                        .inspect_err(|_| log::warn!("lyrics: kugou did not hand over a sheet"))
                    else {
                        failed = true;
                        continue;
                    };
                    let Some(krc) = krc else { continue };
                    hits.extend(hit(&song, &krc, &title));
                    if enough(&query, &hits) {
                        break;
                    }
                }
                match hits.is_empty() && failed {
                    true => Found::Failed,
                    false => Found::Hits(hits),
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

/// The candidates worth opening, worded ones first, capped at [`TRIES`] so a failed download
/// moves on to the next without opening the whole index.
fn worded_first(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut candidates = candidates;
    candidates.sort_by_key(|candidate| u8::from(candidate.krctype != 2));
    candidates.truncate(TRIES);
    candidates
}

/// Whether a song needs no more of its candidates opened: one sheet already has excellent timing for
/// the track, or [`SHEETS`] usable sheets are in hand for the ranking to choose between.
fn enough(query: &LyricsQuery, hits: &[LyricsHit]) -> bool {
    hits.len() >= SHEETS || hits.iter().any(|hit| lyrics::excellent(query, hit))
}

fn decode(content: &str) -> Result<String> {
    let packed = STANDARD
        .decode(content)
        .context("cannot decode the kugou sheet")?;
    let body = packed
        .get(4..)
        .context("the kugou sheet is missing its header")?;
    let unmasked: Vec<u8> = body
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ CIPHER[index % CIPHER.len()])
        .collect();
    let mut text = String::new();
    flate2::read::ZlibDecoder::new(unmasked.as_slice())
        .take(SHEET_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .context("cannot inflate the kugou sheet")?;
    anyhow::ensure!(text.len() <= SHEET_BYTES, "oversized kugou sheet");
    Ok(text)
}

fn hit(song: &Song, krc: &str, title: &str) -> Option<LyricsHit> {
    let mut lines = parse(krc);
    let artists: Vec<String> = song
        .singer
        .split(['、', ',', '&'])
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
        .map(str::to_owned)
        .collect();
    if !sheet::headed(&mut lines, title, &artists) {
        return None;
    }
    let quiet = sheet::instrumental(&lines);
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
        artist: song.singer.clone(),
        album: (!song.album.is_empty()).then(|| song.album.clone()),
        duration: song.length(),
        writers: Vec::new(),
        candidate: None,
    })
}

fn parse(krc: &str) -> Vec<LyricsLine> {
    krc.lines().filter_map(read).collect()
}

fn read(line: &str) -> Option<LyricsLine> {
    let (header, rest) = line.strip_prefix('[')?.split_once(']')?;
    let (start, span) = pair_of(header)?;

    let mut words = Vec::new();
    let mut text = String::new();
    let mut rest = rest;
    while let Some(open) = rest.find('<') {
        let tail = &rest[open + 1..];
        let Some(shut) = tail.find('>') else { break };
        if !text.is_empty() || open > 0 {
            text.push_str(&rest[..open]);
        }
        let stamp = stamp_of(&tail[..shut]);
        rest = &tail[shut + 1..];
        let spoken = rest.find('<').map(|next| &rest[..next]).unwrap_or(rest);
        if let Some((at, length)) = stamp {
            words.push(LyricsWord {
                start: start + at,
                end: start + at + length,
                text: spoken.to_owned(),
            });
        }
        text.push_str(spoken);
        rest = &rest[spoken.len()..];
    }
    text.push_str(rest);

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

fn pair_of(header: &str) -> Option<(Duration, Duration)> {
    let (start, span) = header.split_once(',')?;
    Some((
        Duration::from_millis(start.trim().parse().ok()?),
        Duration::from_millis(span.trim().parse().ok()?),
    ))
}

fn stamp_of(stamp: &str) -> Option<(Duration, Duration)> {
    let mut parts = stamp.split(',');
    let at = parts.next()?.trim().parse().ok()?;
    let length = parts.next()?.trim().parse().ok()?;
    Some((Duration::from_millis(at), Duration::from_millis(length)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(hash: &str, name: &str, singer: &str, duration: u64) -> Song {
        Song {
            hash: hash.to_owned(),
            duration,
            name: name.to_owned(),
            singer: singer.to_owned(),
            album: String::new(),
        }
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Blinding Lights".to_owned(),
            artist: "The Weeknd".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        }
    }

    fn synced(name: &str, end: u64) -> LyricsHit {
        LyricsHit {
            source: SOURCE,
            trust: 0,
            lyrics: Lyrics::Synced {
                lines: vec![LyricsLine {
                    start: Duration::from_secs(10),
                    end: Some(Duration::from_secs(end)),
                    words: None,
                    text: "la".to_owned(),
                    romanized: None,
                    secondary: Vec::new(),
                    voice: Voice::Lead,
                }]
                .into(),
            },
            instrumental: false,
            title: name.to_owned(),
            artist: "The Weeknd".to_owned(),
            album: None,
            duration: Some(Duration::from_secs(200)),
            writers: Vec::new(),
            candidate: None,
        }
    }

    #[test]
    fn mismatched_songs_never_take_a_shortlist_place() {
        let query = query();
        let songs = (0..SONGS)
            .map(|index| song(&format!("cover{index}"), "Other Song", "Someone", 200))
            .chain([song("right", "Blinding Lights", "The Weeknd", 203)]);

        let picked = shortlist(
            songs.filter(|song| song.is(&query)).collect(),
            query.duration,
        );
        let hashes: Vec<&str> = picked.iter().map(|song| song.hash.as_str()).collect();
        assert_eq!(hashes, vec!["right"]);
    }

    #[test]
    fn a_live_album_song_never_takes_a_shortlist_place() {
        let query = query();
        let on = |hash: &str, album: &str| Song {
            album: album.to_owned(),
            ..song(hash, "Blinding Lights", "The Weeknd", 200)
        };
        let songs = (0..SONGS)
            .map(|index| on(&format!("live{index}"), "Live at SoFi Stadium"))
            .chain([on("right", "After Hours")]);

        let picked = shortlist(
            songs.filter(|song| song.is(&query)).collect(),
            query.duration,
        );
        let hashes: Vec<&str> = picked.iter().map(|song| song.hash.as_str()).collect();
        assert_eq!(hashes, vec!["right"]);
    }

    #[test]
    fn a_line_sheet_leaves_room_for_word_timing() {
        let query = query();
        assert!(!enough(&query, &[]));
        assert!(!enough(&query, &[synced("Blinding Lights", 60)]));
        assert!(!enough(&query, &[synced("Blinding Lights", 190)]));
        assert!(enough(
            &query,
            &[synced("Blinding Lights", 60), synced("Blinding Lights", 70)]
        ));
    }

    #[test]
    fn candidates_fall_back_within_a_bound() {
        let candidate = |id: &str, krctype: u8| Candidate {
            id: id.to_owned(),
            accesskey: String::new(),
            krctype,
        };
        let picked = worded_first(vec![
            candidate("a", 1),
            candidate("b", 2),
            candidate("c", 1),
            candidate("d", 1),
            candidate("e", 2),
            candidate("f", 1),
        ]);
        let ids: Vec<&str> = picked
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect();
        assert_eq!(ids, vec!["b", "e", "a", "c"]);
    }
}
