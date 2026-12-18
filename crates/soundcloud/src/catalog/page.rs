//! What SoundCloud's own page of a public track shows beside it: what its uploader wrote, its
//! tags, how many comments it has, how loud it is along its length and who played it the most.
//! Everything is read through the same anonymous requests the web player makes for a listener
//! who is not signed in, and nothing is written.

use std::collections::{HashMap, VecDeque};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::features::SongPages;
use music::{Contributor, Fan, Fans, ItemId, SongNotes, Track};
use reqwest::Url;
use serde_json::{Value, json};

use super::wire::{self, WireTrack};
use super::{fetch, parse_numeric_id};
use crate::Client;

/// How many tracks the client keeps notes of between reading a track and its page asking for
/// them. A song page asks right after the track itself lands, so a few are plenty.
const NOTED: usize = 32;
/// The most a waveform file may weigh. SoundCloud's hold under twenty kilobytes.
const WAVEFORM_LIMIT: usize = 512 * 1024;
/// The hosts SoundCloud serves waveforms from.
const WAVEFORM_HOST: &str = ".sndcdn.com";
/// How large a fan's picture is fetched.
const FACE: &str = "t120x120";
/// What GraphQL names a user by, before their numeric id.
const USER_URN: &str = "soundcloud:users:";
/// The query behind the side column of the web player's track page, which ranks the fans.
const TOP_FANS: &str = "query TopFans($trackUrn: ID!) {
  topFans(input: {trackUrn: $trackUrn}) {
    firstPeriodDays
    hasArtistOptedOut
    allTime { fans { fan { urn username avatarUrl verified } totalPlays } }
    firstPeriod { fans { fan { urn username avatarUrl verified } totalPlays } }
  }
}";

/// What a read of a track noted for its page: its notes and where its waveform is kept.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Noted {
    notes: SongNotes,
    waveform: Option<Url>,
    /// Whether the notes were handed out already.
    notes_taken: bool,
}

impl Noted {
    /// What `track`, a full track as api-v2 lists it, says for its page.
    pub(super) fn of(track: &WireTrack) -> Self {
        Self {
            notes: SongNotes {
                description: track.description.as_deref().and_then(plain),
                tags: tags(track.tag_list.as_deref().unwrap_or_default()),
                comments: track.comment_count,
            },
            waveform: track.waveform_url.as_deref().and_then(waveform_address),
            notes_taken: false,
        }
    }

    #[cfg(test)]
    pub(super) fn notes(&self) -> &SongNotes {
        &self.notes
    }

    #[cfg(test)]
    pub(super) fn has_waveform(&self) -> bool {
        self.waveform.is_some()
    }
}

/// What the tracks lately read one by one noted for their pages, by track number. Their notes
/// are handed out once, so a page opened again reads its counts afresh, while where a waveform
/// is kept stays for as long as the track does.
#[derive(Default)]
pub(crate) struct Notes {
    noted: HashMap<u64, Noted>,
    order: VecDeque<u64>,
}

impl Notes {
    /// Keeps what `track` noted, letting go of the oldest past `NOTED`.
    pub(crate) fn keep(&mut self, track: u64, noted: Noted) {
        if self.noted.insert(track, noted).is_none() {
            self.order.push_back(track);
        }
        while self.order.len() > NOTED {
            if let Some(old) = self.order.pop_front() {
                self.noted.remove(&old);
            }
        }
    }

    /// The notes of `track`, which a later ask has to read again.
    fn take(&mut self, track: u64) -> Option<SongNotes> {
        let noted = self.noted.get_mut(&track)?;
        // what was read once is gone, and a later ask reads the track afresh
        if noted.notes_taken {
            return None;
        }
        noted.notes_taken = true;
        Some(std::mem::take(&mut noted.notes))
    }

    /// Where the waveform of `track` is kept, when the track is.
    fn waveform(&self, track: u64) -> Option<Option<Url>> {
        self.noted.get(&track).map(|noted| noted.waveform.clone())
    }
}

/// What a tag a description holds does to its text.
enum Tag {
    /// starts a new line
    Break,
    /// changes only how the words look
    Quiet,
    /// opens a link to the web address, when it names a safe one
    Link(Option<String>),
    /// closes a link
    Unlink,
}

#[async_trait]
impl SongPages for Client {
    async fn notes(&self, track: &Track) -> Result<SongNotes> {
        let id = number(track)?;
        let kept = self.notes().take(id);
        match kept {
            Some(notes) => Ok(notes),
            None => Ok(self.noted(id).await?.notes),
        }
    }

    async fn waveform(&self, track: &Track) -> Result<Option<Vec<f32>>> {
        let id = number(track)?;
        let kept = self.notes().waveform(id);
        let address = match kept {
            Some(address) => address,
            None => self.noted(id).await?.waveform,
        };
        let Some(address) = address else {
            return Ok(None);
        };
        let drawn = self
            .waveform_file(address, WAVEFORM_LIMIT)
            .await
            .context("cannot read the waveform")?;
        let drawn: Value = serde_json::from_slice(&drawn).context("cannot decode the waveform")?;
        Ok(levels(&drawn))
    }

    async fn fans(&self, track: &Track) -> Result<Option<Fans>> {
        let id = number(track)?;
        let urn = format!("soundcloud:tracks:{id}");
        let data = self
            .graph("TopFans", TOP_FANS, json!({ "trackUrn": urn }))
            .await
            .context("cannot load the track's fans")?;
        Ok(fans(&data["topFans"]))
    }
}

impl Client {
    fn notes(&self) -> std::sync::MutexGuard<'_, Notes> {
        self.notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads the track `id` for what its page shows. What it read is not kept, so notes handed
    /// out from here never come back from the store on a later ask.
    async fn noted(&self, id: u64) -> Result<Noted> {
        let wire: WireTrack = fetch(self, &format!("/tracks/{id}"), &[])
            .await
            .context("cannot load the track's page")?;
        anyhow::ensure!(
            wire.numeric_id() == Some(id),
            "unexpected soundcloud recording"
        );
        Ok(Noted::of(&wire))
    }
}

/// The SoundCloud track number of `track`, an outside song of SoundCloud.
fn number(track: &Track) -> Result<u64> {
    let id = track
        .id
        .as_ref()
        .filter(|id| id.service() == Some(music::SOUNDCLOUD))
        .and_then(|id| id.inside())
        .and_then(|id| id.into_provider())
        .and_then(|id| music::soundcloud_track(&id))
        .context("the track has no soundcloud id")?;
    parse_numeric_id(&id.to_string(), "track")
}

/// Where a track's waveform is kept, when `address` names a JSON file on SoundCloud's own hosts
/// over https. Old tracks name a picture of the waveform instead, which holds no levels.
fn waveform_address(address: &str) -> Option<Url> {
    let address = Url::parse(address.trim()).ok()?;
    let ours = address.scheme() == "https"
        && address.port().is_none()
        && address.username().is_empty()
        && address.password().is_none()
        && address
            .host_str()
            .is_some_and(|host| host.to_ascii_lowercase().ends_with(WAVEFORM_HOST))
        && address.path().ends_with(".json");
    ours.then_some(address)
}

/// The levels of a waveform file, whose samples run from nothing up to its `height`.
fn levels(drawn: &Value) -> Option<Vec<f32>> {
    let height = drawn["height"].as_f64().filter(|height| *height > 0.)?;
    let levels: Vec<f32> = drawn["samples"]
        .as_array()?
        .iter()
        // a sample that is no number stays in its place as silence, so the rest keep theirs
        .map(|sample| (sample.as_f64().unwrap_or(0.) / height).clamp(0., 1.) as f32)
        .collect();
    (!levels.is_empty()).then_some(levels)
}

/// The two boards of a `topFans` answer. `None` for an artist who hides them, for a track
/// nobody is ranked on yet and for an id that names no track.
fn fans(board: &Value) -> Option<Fans> {
    if board.is_null() || board["hasArtistOptedOut"].as_bool() == Some(true) {
        return None;
    }
    let ranked = |period: &Value| -> Vec<Fan> {
        period["fans"]
            .as_array()
            .map(|fans| fans.iter().filter_map(fan).collect())
            .unwrap_or_default()
    };
    let fans = Fans {
        top: ranked(&board["allTime"]),
        first: ranked(&board["firstPeriod"]),
        first_days: board["firstPeriodDays"]
            .as_u64()
            .and_then(|days| u32::try_from(days).ok())
            .unwrap_or_default(),
    };
    (!fans.is_empty()).then_some(fans)
}

/// One ranked fan and how many times they played the track, with their SoundCloud page.
fn fan(entry: &Value) -> Option<Fan> {
    let user = &entry["fan"];
    let id = user["urn"].as_str()?.strip_prefix(USER_URN)?;
    let id = parse_numeric_id(id, "user").ok()?.to_string();
    let name = user["username"].as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    Some(Fan {
        page: Some(ItemId::soundcloud(&id)),
        who: Contributor {
            id,
            name: name.to_owned(),
            avatar: user["avatarUrl"]
                .as_str()
                .and_then(|url| wire::sized_artwork_url(url, FACE)),
        },
        plays: entry["totalPlays"].as_u64()?,
        verified: user["verified"].as_bool() == Some(true),
    })
}

/// The words a track was tagged with, from SoundCloud's `tag_list`: separated by spaces, a tag
/// of several words in double quotes. The machine tags uploaders' tools leave, such as
/// `soundcloud:source=iphone`, are left out, and a tag named twice shows once.
fn tags(list: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut rest = list.trim();
    while !rest.is_empty() {
        let (tag, after) = match rest.strip_prefix('"') {
            Some(quoted) => match quoted.split_once('"') {
                Some((tag, after)) => (tag, after),
                None => (quoted, ""),
            },
            None => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
        };
        let tag = tag.trim();
        let machine = tag.contains(':') && tag.contains('=');
        let known = tags.iter().any(|kept| kept.eq_ignore_ascii_case(tag));
        if !tag.is_empty() && !machine && !known {
            tags.push(tag.to_owned());
        }
        rest = after.trim_start();
    }
    tags
}

/// A description as plain text. Older uploads keep it as a little HTML, so its links, line
/// breaks and paragraphs become text and its entities characters. A description that is only
/// space is none.
fn plain(description: &str) -> Option<String> {
    let mut text = String::with_capacity(description.len());
    let mut rest = description;
    // the web address of the link being read, and where its words start in `text`
    let mut link: Option<(String, usize)> = None;
    while let Some(open) = rest.find('<') {
        text.push_str(&rest[..open]);
        let tag = &rest[open..];
        match markup(tag) {
            Some((len, kind)) => {
                match kind {
                    Tag::Break => text.push('\n'),
                    Tag::Quiet => {}
                    Tag::Link(address) => link = address.map(|address| (address, text.len())),
                    Tag::Unlink => {
                        if let Some((address, start)) = link.take() {
                            let words = entities(&text[start..]);
                            let words = words.trim();
                            let same = words == address
                                || Url::parse(words).is_ok_and(|words| words.as_str() == address);
                            if !same {
                                // escaped, since the whole text is decoded once it is read
                                text.push_str(&format!(" ({})", address.replace('&', "&amp;")));
                            }
                        }
                    }
                }
                rest = &tag[len..];
            }
            None => {
                text.push('<');
                rest = &tag[1..];
            }
        }
    }
    text.push_str(rest);
    let text = entities(&text);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// How long the HTML tag `tag` starts with is, and what it does to the text, for the few
/// tags a description holds. Anything else is text, such as `<3`.
fn markup(tag: &str) -> Option<(usize, Tag)> {
    let end = tag.find('>')?;
    let inner = tag[1..end].trim().trim_end_matches('/').trim();
    let closing = inner.starts_with('/');
    let name = inner.trim_start_matches('/');
    let name = name
        .split(|letter: char| letter.is_whitespace())
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kind = match (name.as_str(), closing) {
        ("br" | "p", _) => Tag::Break,
        ("a", false) => Tag::Link(destination(inner)),
        ("a", true) => Tag::Unlink,
        ("b" | "i" | "em" | "strong" | "span" | "u", _) => Tag::Quiet,
        _ => return None,
    };
    Some((end + 1, kind))
}

/// The web address an anchor's `href` names, when it is an http or https one. Any other
/// scheme, such as `javascript:`, is dropped.
fn destination(anchor: &str) -> Option<String> {
    let at = anchor.to_ascii_lowercase().find("href=")? + "href=".len();
    let value = &anchor[at..];
    let value = match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split(quote).next()?,
        _ => value.split(|letter: char| letter.is_whitespace()).next()?,
    };
    let address = Url::parse(entities(value).trim()).ok()?;
    matches!(address.scheme(), "http" | "https").then(|| address.to_string())
}

/// `text` with the character references HTML spells, named or numbered, as characters.
fn entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let decoded = tail.find(';').filter(|end| *end <= 10).and_then(|end| {
            let name = &tail[1..end];
            let letter = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                    .and_then(char::from_u32),
            }?;
            Some((letter, end + 1))
        });
        match decoded {
            Some((letter, len)) => {
                out.push(letter);
                rest = &tail[len..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_scaled_by_the_height_of_the_file() {
        let drawn = json!({ "width": 4, "height": 140, "samples": [0, 70, 140, 200] });
        assert_eq!(levels(&drawn), Some(vec![0., 0.5, 1., 1.]));
        assert_eq!(levels(&json!({ "height": 140, "samples": [] })), None);
        assert_eq!(levels(&json!({ "height": 0, "samples": [1] })), None);
        let holed = json!({ "height": 140, "samples": [140, null, 70] });
        assert_eq!(levels(&holed), Some(vec![1., 0., 0.5]));
    }

    #[test]
    fn only_a_json_file_on_soundcloud_is_fetched() {
        assert!(waveform_address("https://wave.sndcdn.com/abc_m.json").is_some());
        assert!(waveform_address("https://w1.sndcdn.com/abc_m.png").is_none());
        assert!(waveform_address("https://example.com/abc_m.json").is_none());
        assert!(waveform_address("https://sndcdn.com.example.com/abc_m.json").is_none());
        assert!(waveform_address("http://wave.sndcdn.com/abc_m.json").is_none());
        assert!(waveform_address("https://user@wave.sndcdn.com/abc_m.json").is_none());
    }

    #[test]
    fn tags_keep_quoted_words_together_and_drop_machine_tags() {
        assert_eq!(
            tags(r#"downtempo "deep house" chill soundcloud:source=iphone Chill """#),
            ["downtempo", "deep house", "chill"]
        );
        assert_eq!(tags("  "), Vec::<String>::new());
        assert_eq!(tags(r#""unclosed tag"#), ["unclosed tag"]);
    }

    #[test]
    fn an_old_html_description_reads_as_text() {
        let old = "From the Soulhack album,&nbsp;featured <a href=\"https://example.com/ad\">https://example.com/ad</a><br/>Thanks &amp; enjoy &#8211; &#x2764; ";
        assert_eq!(
            plain(old).as_deref(),
            Some("From the Soulhack album, featured https://example.com/ad\nThanks & enjoy – ❤")
        );
        // text that only looks like markup stays as it was written
        assert_eq!(
            plain("I <3 this & that").as_deref(),
            Some("I <3 this & that")
        );
        assert_eq!(plain(" &nbsp; "), None);
    }

    #[test]
    fn a_link_keeps_its_web_address() {
        assert_eq!(
            plain("Get it <a href='https://example.com/buy?a=1&amp;b=2' rel=nofollow>here</a>!")
                .as_deref(),
            Some("Get it here (https://example.com/buy?a=1&b=2)!")
        );
        assert_eq!(
            plain("<a href=\"https://example.com\">https://example.com</a>").as_deref(),
            Some("https://example.com")
        );
        // only web addresses are kept
        assert_eq!(
            plain("<a href=\"javascript:alert(1)\">click</a> <A HREF=mailto:x@y.z>mail</A>")
                .as_deref(),
            Some("click mail")
        );
    }

    #[test]
    fn fans_read_both_boards_with_their_pages() {
        let board = json!({
            "firstPeriodDays": 7,
            "hasArtistOptedOut": false,
            "allTime": { "fans": [
                { "fan": { "urn": "soundcloud:users:94001148", "username": "Ada",
                    "avatarUrl": "https://i1.sndcdn.com/avatars-000215099586-7753i8-large.jpg",
                    "verified": true }, "totalPlays": 165 },
                { "fan": { "urn": "soundcloud:users:0", "username": "Bad" }, "totalPlays": 1 },
                { "fan": { "urn": "soundcloud:users:7", "username": " " }, "totalPlays": 1 }
            ] },
            "firstPeriod": { "fans": [] }
        });
        let fans = fans(&board).expect("a ranked board");
        assert_eq!(fans.first_days, 7);
        assert!(fans.first.is_empty());
        let [ada] = fans.top.as_slice() else {
            panic!("one well-formed fan: {:?}", fans.top);
        };
        assert_eq!(ada.page, Some(ItemId::soundcloud("94001148")));
        assert_eq!(ada.plays, 165);
        assert!(ada.verified);
        assert!(
            ada.who
                .avatar
                .as_deref()
                .is_some_and(|url| url.ends_with("-t120x120.jpg"))
        );
    }

    #[test]
    fn hidden_or_missing_fans_show_no_board() {
        assert_eq!(fans(&Value::Null), None);
        assert_eq!(fans(&json!({ "hasArtistOptedOut": true })), None);
        assert_eq!(
            fans(&json!({ "allTime": { "fans": [] }, "firstPeriod": null })),
            None
        );
    }

    #[test]
    fn notes_are_handed_out_once_and_kept_within_bounds() {
        let mut notes = Notes::default();
        for track in 0..(NOTED as u64 + 3) {
            notes.keep(track, Noted::default());
        }
        assert!(notes.waveform(0).is_none());
        assert!(notes.waveform(NOTED as u64 + 2).is_some());
        assert!(notes.take(NOTED as u64 + 2).is_some());
        assert!(notes.take(NOTED as u64 + 2).is_none());
        // the waveform's address outlives the notes handed out
        assert!(notes.waveform(NOTED as u64 + 2).is_some());
        assert_eq!(notes.noted.len(), notes.order.len());
    }
}
