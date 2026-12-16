//! QQ Music, through the public endpoints its web player calls without signing in: the smartbox
//! search, then one batched `musicu` request for each listed song's details and sheet. A sheet
//! is QRC, timed word by word, or LRC for a song without one. Undocumented and unofficial, so
//! any of it may change without notice.

mod des;
mod qrc;

use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::{Lyrics, LyricsHit, LyricsProvider, LyricsQuery};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use qrc::Sheet;

const SOURCE: &str = "QQ Music";
const SEARCH: &str = "https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg";
const MUSICU: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const REFERER: &str = "https://y.qq.com/";
/// The most listed songs whose details and sheets one lookup asks for.
const SONGS: usize = 4;
/// The most matching sheets one lookup reads.
const SHEETS: usize = 2;
/// A search answer, or a batch of details and sheets, after HTTP decompression. Real ones stay
/// under 100 KiB.
const MAX_BYTES: usize = 1024 * 1024;
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop)"
);

/// The QQ Music lyrics source.
pub struct QqMusic {
    http: reqwest::Client,
}

impl QqMusic {
    /// Sends every request through `http`, which the app shares between its lyrics sources.
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    /// Prefer native QRC among matching songs, then the closest length within each format.
    async fn lookup(&self, query: &LyricsQuery, wanted: &str) -> Result<Vec<LyricsHit>> {
        let songs = self.listed(wanted).await?;
        if songs.is_empty() {
            return Ok(Vec::new());
        }
        // a song the lookup would drop for not being the track is never read
        let mut found: Vec<(Track, Lyric)> = self
            .opened(&songs)
            .await?
            .into_iter()
            .filter(|(track, _)| track.is(query))
            .collect();
        found.sort_by_key(|(track, lyric)| {
            let worded = lyric.data.as_ref().is_some_and(|data| data.qrc == 1);
            (!worded, track.gap(query.duration))
        });
        Ok(found
            .iter()
            .filter_map(|(track, lyric)| hit(track, lyric))
            .take(SHEETS)
            .collect())
    }

    async fn listed(&self, wanted: &str) -> Result<Vec<Listed>> {
        let response = self
            .http
            .get(SEARCH)
            .query(&[("format", "json"), ("key", wanted)])
            .header("User-Agent", AGENT)
            .header("Referer", REFERER)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach the qq music search")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the qq music search answered with status {status}");
        }
        let answer: Smartbox =
            serde_json::from_slice(&crate::read_limited(response, MAX_BYTES).await?)
                .context("cannot read the qq music search response")?;
        anyhow::ensure!(answer.code == 0, "qq music search failed");
        let mut songs: Vec<Listed> = answer
            .data
            .and_then(|data| data.song)
            .map(|song| song.itemlist)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                Some(Listed {
                    id: item.id.parse().ok()?,
                    mid: item.mid,
                })
            })
            .collect();
        songs.truncate(SONGS);
        Ok(songs)
    }

    /// Each song's details and sheet, asked for in one request.
    async fn opened(&self, songs: &[Listed]) -> Result<Vec<(Track, Lyric)>> {
        let mut body = Map::new();
        body.insert("comm".to_owned(), json!({ "ct": "24", "cv": "0" }));
        for (index, song) in songs.iter().enumerate() {
            body.insert(
                format!("d{index}"),
                json!({
                    "module": "music.pf_song_detail_svr",
                    "method": "get_song_detail_yqq",
                    "param": { "song_type": 0, "song_mid": song.mid },
                }),
            );
            body.insert(
                format!("l{index}"),
                json!({
                    "module": "music.musichallSong.PlayLyricInfo",
                    "method": "GetPlayLyricInfo",
                    "param": {
                        "songMID": song.mid,
                        "songID": song.id,
                        "qrc": 1,
                        "trans": 0,
                        "roma": 0,
                        "crypt": 1,
                        "type": 0,
                    },
                }),
            );
        }
        let response = self
            .http
            .post(MUSICU)
            .json(&body)
            .header("User-Agent", AGENT)
            .header("Referer", REFERER)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot reach qq music")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("qq music answered with status {status}");
        }
        let mut answer: Map<String, Value> =
            serde_json::from_slice(&crate::read_limited(response, MAX_BYTES).await?)
                .context("cannot read the qq music response")?;
        anyhow::ensure!(
            answer.get("code").and_then(Value::as_i64) == Some(0),
            "qq music batch failed"
        );
        let opened: Vec<_> = (0..songs.len())
            .filter_map(|index| {
                let detail: Detail = part(&mut answer, &format!("d{index}"))?;
                let lyric: Lyric = part(&mut answer, &format!("l{index}"))?;
                matches!(lyric.code, 0 | 24001).then_some((detail.data?.track_info, lyric))
            })
            .collect();
        anyhow::ensure!(!opened.is_empty(), "no usable qq music reply");
        Ok(opened)
    }
}

#[derive(Deserialize)]
struct Smartbox {
    code: i64,
    data: Option<SmartboxData>,
}

#[derive(Deserialize)]
struct SmartboxData {
    song: Option<SmartboxSongs>,
}

#[derive(Deserialize)]
struct SmartboxSongs {
    #[serde(default)]
    itemlist: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    id: String,
    mid: String,
}

/// A song the search listed: its numeric id and its media id, which the sheet request needs both of.
struct Listed {
    id: u64,
    mid: String,
}

#[derive(Deserialize)]
struct Detail {
    data: Option<DetailData>,
}

#[derive(Deserialize)]
struct DetailData {
    track_info: Track,
}

/// The exact recording QQ Music holds the sheet for.
#[derive(Deserialize)]
struct Track {
    /// QQ strips live and remix qualifiers from `name` but keeps them in `title`.
    title: String,
    /// The length in whole seconds.
    #[serde(default)]
    interval: u64,
    album: Option<Named>,
    #[serde(default)]
    singer: Vec<Named>,
}

impl Track {
    /// Whether this is the queried track, judged as the lookup judges the hit built from it,
    /// album included.
    fn is(&self, query: &LyricsQuery) -> bool {
        lyrics::same_recording(
            query,
            &self.title,
            &self.artist(),
            self.album(),
            self.length(),
        )
    }

    fn artists(&self) -> Vec<String> {
        self.singer
            .iter()
            .map(|singer| singer.name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn artist(&self) -> String {
        self.artists().join(", ")
    }

    fn album(&self) -> Option<&str> {
        self.album
            .as_ref()
            .map(|album| album.name.trim())
            .filter(|name| !name.is_empty())
    }

    fn length(&self) -> Option<Duration> {
        (self.interval > 0).then(|| Duration::from_secs(self.interval))
    }

    /// How many whole seconds this song's length lies from `duration`, the shortlist's order.
    fn gap(&self, duration: Duration) -> u64 {
        self.interval.abs_diff(duration.as_secs())
    }
}

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    name: String,
}

/// A sheet answer. A song without lyrics answers a nonzero code and no sheet.
#[derive(Deserialize)]
struct Lyric {
    #[serde(default)]
    code: i64,
    data: Option<LyricData>,
}

#[derive(Deserialize)]
struct LyricData {
    /// The encrypted sheet as hex.
    #[serde(default)]
    lyric: String,
    /// 1 when the sheet is QRC, 0 when it is LRC.
    #[serde(default)]
    qrc: u8,
}

#[async_trait]
impl LyricsProvider for QqMusic {
    fn name(&self) -> &'static str {
        SOURCE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let hits = self
            .lookup(query, &format!("{} {}", query.title, query.artist))
            .await?;
        // the search suggests by prefix, so a title it knows can go unlisted once the artist is
        // added to it
        if hits.is_empty() && !query.artist.trim().is_empty() {
            return self.lookup(query, &query.title).await;
        }
        Ok(hits)
    }
}

/// Takes one request's answer out of a batched response, or `None` when it is missing or
/// unreadable.
fn part<T: DeserializeOwned>(answer: &mut Map<String, Value>, key: &str) -> Option<T> {
    serde_json::from_value(answer.remove(key)?).ok()
}

fn hit(track: &Track, lyric: &Lyric) -> Option<LyricsHit> {
    let data = lyric.data.as_ref().filter(|_| lyric.code == 0)?;
    if data.lyric.is_empty() {
        return None;
    }
    let text = qrc::open(&data.lyric)
        .inspect_err(|_| log::warn!("lyrics: qq music handed over an unreadable sheet"))
        .ok()?;
    let mut lines = match qrc::read(&text, data.qrc == 1)? {
        Sheet::Qrc(lines) => lines,
        Sheet::Lrc(text) => lyrics::lrc::parse(&text),
    };
    let (writers, quiet) = crate::credits::read(&mut lines, &track.title, &track.artists())?;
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
        title: track.title.clone(),
        artist: track.artist(),
        album: track.album().map(str::to_owned),
        duration: track.length(),
        writers,
        candidate: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, singer: &str, album: &str, interval: u64) -> Track {
        Track {
            title: name.to_owned(),
            interval,
            album: Some(Named {
                name: album.to_owned(),
            }),
            singer: vec![Named {
                name: singer.to_owned(),
            }],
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

    /// A sheet answer holding `content` as QQ Music sends it: a QRC document, compressed,
    /// encrypted and hex encoded.
    fn answer(content: &str) -> Lyric {
        use std::io::Write as _;
        let document = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<QrcInfos>\n<LyricInfo LyricCount=\"1\">\n<Lyric_1 LyricType=\"1\" LyricContent=\"{content}\"/>\n</LyricInfo>\n</QrcInfos>"
        );
        let mut packed =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        packed.write_all(document.as_bytes()).unwrap();
        let mut packed = packed.finish().unwrap();
        packed.resize(packed.len().next_multiple_of(8), 0);
        des::encrypt(&mut packed);
        Lyric {
            code: 0,
            data: Some(LyricData {
                lyric: packed.iter().map(|byte| format!("{byte:02X}")).collect(),
                qrc: 1,
            }),
        }
    }

    #[test]
    fn a_qrc_sheet_keeps_word_timing_and_credits() {
        let track = track("Blinding Lights", "The Weeknd", "After Hours", 200);
        let lyric = answer(
            "[ti:Blinding Lights]\n[ar:The Weeknd]\n[offset:0]\n\
             [0,1000]Blinding Lights - The Weeknd(0,500)\n\
             [1000,1000]Lyrics by\u{ff1a}Abel \"The Weeknd\" Tesfaye/Max Martin(1000,1000)\n\
             [12000,2000]One (12000,400)two (12400,600)three(13000,1000)\n\
             [15000,2000]Four (15000,500)five(15500,1500)",
        );
        let hit = hit(&track, &lyric).unwrap();
        assert_eq!(hit.source, "QQ Music");
        assert_eq!(hit.album.as_deref(), Some("After Hours"));
        assert_eq!(hit.duration, Some(Duration::from_secs(200)));
        assert_eq!(
            hit.writers,
            vec!["Abel \"The Weeknd\" Tesfaye", "Max Martin"]
        );
        let Lyrics::Synced { lines } = &hit.lyrics else {
            panic!("the sheet should be synced");
        };
        assert_eq!(lines[0].text, "One two three");
        let words = lines[0].words.as_ref().unwrap();
        assert_eq!(words[1].start, Duration::from_millis(12400));
        assert_eq!(words[1].end, Duration::from_millis(13000));
    }

    #[test]
    fn a_bare_instrumental_marker_survives_credit_cleanup() {
        let song = track("Night Drive", "Test Band", "Album", 200);
        let marker = answer("[1000,1000]Instrumental：(1000,1000)");
        assert!(hit(&song, &marker).unwrap().instrumental);
        let credit = answer("[1000,1000]Instrumental：Writer(1000,1000)");
        assert!(hit(&song, &credit).is_none());
    }

    #[test]
    fn a_song_without_lyrics_gives_no_hit() {
        let track = track("Blinding Lights", "The Weeknd", "After Hours", 200);
        let missing = Lyric {
            code: 24001,
            data: None,
        };
        assert!(hit(&track, &missing).is_none());
    }

    #[test]
    fn only_the_queried_recording_is_read() {
        let query = query();
        assert!(track("Blinding Lights", "The Weeknd", "After Hours", 200).is(&query));
        assert!(!track("Blinding Lights", "The Weeknd", "After Hours", 261).is(&query));
        assert!(!track("Blinding Lights", "Someone", "After Hours", 200).is(&query));
        assert!(!track("Blinding Lights", "The Weeknd", "Live at SoFi Stadium", 200).is(&query));
    }

    #[test]
    fn a_batched_answer_is_read_by_key() {
        let mut answer: Map<String, Value> = serde_json::from_str(
            r#"{"code":0,"d0":{"data":{"track_info":{"name":"Song","title":"Song (Live at the Hall)","interval":200,"album":{"name":"Album"},"singer":[{"name":"Singer"}]}}},"l0":{"code":24001,"data":{}}}"#,
        )
        .unwrap();
        let detail: Detail = part(&mut answer, "d0").unwrap();
        let track = detail.data.unwrap().track_info;
        assert_eq!(track.artist(), "Singer");
        assert!(!track.is(&LyricsQuery {
            title: "Song".to_owned(),
            artist: "Singer".to_owned(),
            duration: Duration::from_secs(200),
            ..LyricsQuery::default()
        }));
        let lyric: Lyric = part(&mut answer, "l0").unwrap();
        assert_eq!(lyric.code, 24001);
        assert!(part::<Lyric>(&mut answer, "l1").is_none());
    }
}
