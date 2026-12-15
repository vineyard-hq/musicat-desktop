//! Finding a listen in MusicBrainz, for the services whose records link a play to its recording,
//! release and artist there.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use music::Version;
use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use unicode_normalization::UnicodeNormalization as _;

use super::Play;

const SEARCH: &str = "https://musicbrainz.org/ws/2/recording";
const RELEASES: &str = "https://musicbrainz.org/ws/2/release";
const RESULTS: &str = "10";
/// How many releases of one recording are weighed for the one a play links to.
const RELEASE_RESULTS: &str = "50";
/// MusicBrainz refuses a client that does not say who it is.
const AGENT: &str = concat!(
    "musicat/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/vineyard-hq/musicat-desktop)"
);
/// MusicBrainz allows one request a second from a client, and answers 503 to one that sends more.
const SPACING: Duration = Duration::from_secs(1);
/// How long to wait before asking again after MusicBrainz said it was busy, which is what its
/// `Retry-After` asks for, and how many times to ask before giving up. Under load it sheds about
/// half of all searches.
const BUSY_WAIT: Duration = Duration::from_secs(1);
const ATTEMPTS: usize = 5;
const REQUEST_WAIT: Duration = Duration::from_secs(10);
/// How far the length of a recording may stray from the play's before it counts as another take.
const LENGTH_SLACK: Duration = Duration::from_secs(10);
/// How many recent answers are kept, so a now-playing report and the listen that follows it ask
/// once between them.
const REMEMBERED: usize = 32;
/// What follows an artist's name when a service joins several artists into one, such as
/// `A & B` or `A feat. B`. Each is matched lowercase.
const JOINERS: &[&str] = &[
    ",",
    ";",
    "&",
    "×",
    " x ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " with ",
];
/// Release group types that gather recordings released before, so they are not where a song
/// first came out.
const GATHERED: &[&str] = &["Compilation", "DJ-mix", "Mixtape/Street"];

/// What MusicBrainz knows a listen as. The ids are bare UUIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub recording: String,
    pub release: Option<String>,
    /// The release group `release` belongs to.
    pub release_group: Option<String>,
    /// The recording's track on `release`.
    pub track: Option<String>,
    /// The id of the credited artist whose name is the play's artist.
    pub artist: Option<String>,
    pub isrc: Option<String>,
}

/// The recording `play` is, found by its ISRC when the provider gave one, and otherwise by a search
/// on its title and artist that only takes a recording whose title, artist and length agree with
/// the play. `None` when nothing matches or MusicBrainz cannot be asked, since the listen is sent
/// either way.
pub async fn identify(play: &Play) -> Option<Identity> {
    let key = Key::of(play);
    if let Some(known) = recall(&key) {
        return known;
    }
    match lookup(play).await {
        Ok(found) => {
            remember(key, found.clone());
            found
        }
        Err(error) => {
            log::info!("scrobble: cannot find the listen in musicbrainz: {error:#}");
            None
        }
    }
}

/// The answer already kept for `play`, without asking MusicBrainz.
pub fn known(play: &Play) -> Option<Identity> {
    recall(&Key::of(play)).flatten()
}

/// Which play an answer belongs to.
#[derive(Clone, PartialEq, Eq)]
struct Key {
    artist: String,
    title: String,
    album: Option<String>,
    isrc: Option<String>,
    seconds: u64,
}

impl Key {
    fn of(play: &Play) -> Self {
        Self {
            artist: play.artist.clone(),
            title: play.title.clone(),
            album: play.album.clone(),
            isrc: play.isrc.clone(),
            seconds: play.duration.as_secs(),
        }
    }
}

#[derive(Deserialize)]
struct Found {
    #[serde(default)]
    recordings: Vec<Recording>,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
    title: String,
    /// What tells this recording from others of the same name, such as `live, 1995-06-04` or
    /// `radio edit`.
    #[serde(default)]
    disambiguation: String,
    /// Whether it is a music video rather than an audio recording.
    #[serde(default)]
    video: bool,
    /// The length in milliseconds, absent when nobody entered one.
    length: Option<u64>,
    #[serde(rename = "artist-credit", default)]
    credit: Vec<Credit>,
    #[serde(default)]
    releases: Vec<Release>,
    #[serde(default)]
    isrcs: Vec<String>,
}

#[derive(Deserialize)]
struct Credit {
    /// The name as this recording credits it, which may differ from the artist's own.
    name: String,
    /// What joins this credit to the next, such as ` & ` or ` feat. `.
    #[serde(default)]
    joinphrase: String,
    artist: CreditedArtist,
}

#[derive(Deserialize)]
struct CreditedArtist {
    id: String,
    name: String,
    /// The name as it sorts, which MusicBrainz writes in Latin letters for an artist named in
    /// another script, such as `Yonezu, Kenshi` for 米津玄師.
    #[serde(rename = "sort-name", default)]
    sort_name: String,
}

#[derive(Deserialize)]
struct Releases {
    #[serde(default)]
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    id: String,
    title: String,
    status: Option<String>,
    /// When the release came out, as `YYYY`, `YYYY-MM` or `YYYY-MM-DD`, or empty when unknown.
    #[serde(default)]
    date: String,
    /// What the Cover Art Archive holds for the release. Only a release lookup or browse says, a
    /// search leaves it out.
    #[serde(rename = "cover-art-archive")]
    art: Option<Art>,
    #[serde(rename = "release-group")]
    group: Option<Group>,
    /// The release's discs. A search lists only the searched recording's track on each, a
    /// release lookup with its recordings lists every track, and a browse lists none.
    #[serde(default)]
    media: Vec<Medium>,
}

#[derive(Deserialize)]
struct Group {
    id: String,
    /// Such as `Compilation` or `Live`, on top of the group's primary type.
    #[serde(rename = "secondary-types", default)]
    secondary: Vec<String>,
}

#[derive(Deserialize)]
struct Medium {
    /// A search names the list `track` and a lookup names it `tracks`.
    #[serde(alias = "track", default)]
    tracks: Vec<ReleaseTrack>,
}

#[derive(Deserialize)]
struct ReleaseTrack {
    id: String,
    /// What the track is a recording of. Only a release lookup says, since a search lists only
    /// the searched recording's track.
    recording: Option<RecordingRef>,
}

#[derive(Deserialize)]
struct RecordingRef {
    id: String,
}

#[derive(Deserialize)]
struct Art {
    #[serde(default)]
    front: bool,
}

/// The answer kept for `key`, `Some(None)` when MusicBrainz was asked and knew nothing.
fn recall(key: &Key) -> Option<Option<Identity>> {
    let remembered = answers().lock().ok()?;
    remembered
        .iter()
        .find(|(known, _)| known == key)
        .map(|(_, found)| found.clone())
}

fn remember(key: Key, found: Option<Identity>) {
    let Ok(mut remembered) = answers().lock() else {
        return;
    };
    remembered.retain(|(known, _)| *known != key);
    if remembered.len() >= REMEMBERED {
        remembered.pop_front();
    }
    remembered.push_back((key, found));
}

fn answers() -> &'static Mutex<VecDeque<(Key, Option<Identity>)>> {
    static ANSWERS: Mutex<VecDeque<(Key, Option<Identity>)>> = Mutex::new(VecDeque::new());
    &ANSWERS
}

/// Asks by ISRC first, then by title and artist. An ISRC MusicBrainz does not know falls through
/// to the search, since many recordings there carry none.
async fn lookup(play: &Play) -> Result<Option<Identity>> {
    if let Some(isrc) = play.isrc.as_deref().filter(|isrc| !isrc.is_empty()) {
        let found = recordings(&format!("isrc:\"{}\"", quoted(isrc))).await?;
        if let Some(recording) = by_isrc(&play.title, &found) {
            return Ok(Some(identity(recording, play).await));
        }
    }

    let wanted = Wanted::of(play);
    if wanted.titles.is_empty() {
        return Ok(None);
    }
    let found = recordings(&wanted.query(play)).await?;
    let Some(recording) = wanted.best(&found) else {
        return Ok(None);
    };
    Ok(Some(identity(recording, play).await))
}

/// An ISRC may cover several entries. Prefer the supplied title and its direct forms
/// over an alternate spelling, then audio. Keep search order if no title matches.
fn by_isrc<'a>(title: &str, found: &'a [Recording]) -> Option<&'a Recording> {
    let titles = titles(title);
    found.iter().min_by_key(|recording| {
        let name = fold(&recording.title);
        match titles.iter().position(|title| title == &name) {
            Some(rank) => (rank, recording.video),
            None => (usize::MAX, false),
        }
    })
}

/// The recordings a search finds, best scored first.
async fn recordings(query: &str) -> Result<Vec<Recording>> {
    let found: Found = ask(
        SEARCH,
        &[("query", query), ("fmt", "json"), ("limit", RESULTS)],
    )
    .await
    .context("cannot search musicbrainz")?;
    Ok(found.recordings)
}

/// Every release a recording appears on, with whether each has front art and its release group.
async fn releases(recording: &str) -> Result<Vec<Release>> {
    let found: Releases = ask(
        RELEASES,
        &[
            ("recording", recording),
            ("inc", "release-groups"),
            ("fmt", "json"),
            ("limit", RELEASE_RESULTS),
        ],
    )
    .await
    .context("cannot list the releases of a musicbrainz recording")?;
    Ok(found.releases)
}

/// The recording's track on the release `release`, from a lookup of the release's tracks.
async fn track_on(release: &str, recording: &str) -> Result<Option<String>> {
    let found: Release = ask(
        &format!("{RELEASES}/{release}"),
        &[("inc", "recordings"), ("fmt", "json")],
    )
    .await
    .context("cannot read the tracks of a musicbrainz release")?;
    Ok(found
        .media
        .into_iter()
        .flat_map(|medium| medium.tracks)
        .find(|track| {
            track
                .recording
                .as_ref()
                .is_some_and(|found| found.id == recording)
        })
        .map(|track| track.id))
}

/// Sends one request, waiting its turn under MusicBrainz's rate limit and asking again while the
/// server says it is busy.
async fn ask<T: DeserializeOwned>(url: &str, query: &[(&str, &str)]) -> Result<T> {
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(BUSY_WAIT).await;
        }
        turn().await;
        let answer = super::http()
            .get(url)
            .header(reqwest::header::USER_AGENT, AGENT)
            .query(query)
            .timeout(REQUEST_WAIT)
            .send()
            .await
            .context("cannot reach musicbrainz")?;
        if answer.status() == StatusCode::SERVICE_UNAVAILABLE {
            continue;
        }
        return answer
            .error_for_status()
            .context("musicbrainz refused the request")?
            .json()
            .await
            .context("cannot read the musicbrainz answer");
    }
    anyhow::bail!("musicbrainz stayed busy")
}

/// Waits until a second has passed since the last request any lookup sent.
async fn turn() {
    static LAST: tokio::sync::Mutex<Option<Instant>> = tokio::sync::Mutex::const_new(None);
    let mut last = LAST.lock().await;
    if let Some(sent) = *last {
        let due = sent + SPACING;
        let now = Instant::now();
        if due > now {
            tokio::time::sleep(due - now).await;
        }
    }
    *last = Some(Instant::now());
}

/// What a recording has to agree with to be the play: its titles, the names its artist may be
/// credited under, the versions it names and its length.
struct Wanted {
    titles: Vec<String>,
    artists: Vec<String>,
    /// The versions the play's title names, which the recording has to name too.
    named: Vec<Version>,
    /// Those and the ones its album adds, such as the live of `Live in London`, the only ones
    /// the recording may name.
    allowed: Vec<Version>,
    duration: Duration,
}

impl Wanted {
    fn of(play: &Play) -> Self {
        let artist = fold(&play.artist);
        let lead = fold(lead(&play.artist));
        let mut artists = vec![artist, lead];
        artists.retain(|name| !name.is_empty());
        artists.dedup();
        Self {
            titles: titles(&play.title),
            artists,
            named: versions(&play.title, ""),
            allowed: versions(&play.title, play.release().unwrap_or_default()),
            duration: play.duration,
        }
    }

    /// The search for the play: any of its titles by the artist as the play names them, or by
    /// the lead artist alone when a service joined several into one name.
    fn query(&self, play: &Play) -> String {
        let titles = self
            .titles
            .iter()
            .map(|title| format!("recording:\"{}\"", quoted(title)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut names = vec![play.artist.trim(), lead(&play.artist)];
        names.retain(|name| !name.is_empty());
        names.dedup();
        let artists = names
            .iter()
            .map(|name| format!("artist:\"{}\"", quoted(name)))
            .collect::<Vec<_>>()
            .join(" OR ");
        format!("({titles}) AND ({artists})")
    }

    /// The search result that is the play. Among several, the one naming the most of the
    /// versions the play's album adds comes first, so a song from a live album finds the live
    /// take over the studio one. Prefer audio, then a full artist credit over a lead-only match.
    /// MusicBrainz search order breaks any remaining ties.
    fn best<'a>(&self, found: &'a [Recording]) -> Option<&'a Recording> {
        found
            .iter()
            .filter(|recording| self.matches(recording))
            .min_by_key(|recording| {
                let versions = recording_versions(recording).len();
                let full = self
                    .artists
                    .first()
                    .is_some_and(|name| *name == whole_credit(recording));
                (std::cmp::Reverse(versions), recording.video, !full)
            })
    }

    /// Whether a search result is the play rather than a namesake, a live take or another edit:
    /// it carries one of the play's titles, credits its artist, names every version the play's
    /// title does and none the play does not, and runs about as long.
    fn matches(&self, recording: &Recording) -> bool {
        let length = match (recording.length, self.duration.is_zero()) {
            (Some(millis), false) => {
                Duration::from_millis(millis).abs_diff(self.duration) <= LENGTH_SLACK
            }
            _ => true,
        };
        length
            && self.titles.contains(&fold(&recording.title))
            && self.credit(recording).is_some()
            && self.versions_agree(&recording_versions(recording))
    }

    fn versions_agree(&self, versions: &[Version]) -> bool {
        self.named.iter().all(|version| versions.contains(version))
            && versions
                .iter()
                .all(|version| self.allowed.contains(version))
    }

    /// The credit on `recording` that names the play's artist, in any of the spellings
    /// MusicBrainz keeps for it. A credit of several artists that reads as the play's artist
    /// whole answers its first artist.
    fn credit<'a>(&self, recording: &'a Recording) -> Option<&'a Credit> {
        let named = |name: &str| {
            let name = fold(name);
            !name.is_empty() && self.artists.contains(&name)
        };
        if self.artists.contains(&whole_credit(recording)) {
            return recording.credit.first();
        }
        recording.credit.iter().find(|credit| {
            named(&credit.name)
                || named(&credit.artist.name)
                || named(&credit.artist.sort_name)
                || unsorted(&credit.artist.sort_name).is_some_and(|name| named(&name))
        })
    }
}

/// The complete artist credit, with the join phrases MusicBrainz supplied.
fn whole_credit(recording: &Recording) -> String {
    let whole: String = recording
        .credit
        .iter()
        .map(|credit| format!("{}{}", credit.name, credit.joinphrase))
        .collect();
    fold(&whole)
}

/// The ids a matched recording gives the play. The release is looked up among all of the
/// recording's releases, falling back to the few the search listed when that lookup fails. The
/// recording's track on it comes from the search when the search listed that release, and from
/// a lookup of the release otherwise.
async fn identity(recording: &Recording, play: &Play) -> Identity {
    let listed = releases(&recording.id).await.unwrap_or_else(|error| {
        log::info!("scrobble: {error:#}");
        Vec::new()
    });
    let release = match listed.is_empty() {
        true => best_release(&recording.releases, play),
        false => best_release(&listed, play),
    };
    let searched = release.and_then(|release| {
        recording
            .releases
            .iter()
            .find(|listed| listed.id == release.id)
            .and_then(|listed| listed.media.iter().flat_map(|medium| &medium.tracks).next())
            .map(|track| track.id.clone())
    });
    let track = match (searched, release) {
        (Some(track), _) => Some(track),
        (None, Some(release)) => {
            track_on(&release.id, &recording.id)
                .await
                .unwrap_or_else(|error| {
                    log::info!("scrobble: {error:#}");
                    None
                })
        }
        (None, None) => None,
    };
    Identity {
        recording: recording.id.clone(),
        release: release.map(|release| release.id.clone()),
        release_group: release
            .and_then(|release| release.group.as_ref())
            .map(|group| group.id.clone()),
        track,
        artist: Wanted::of(play)
            .credit(recording)
            .map(|credit| credit.artist.id.clone()),
        isrc: play
            .isrc
            .clone()
            .filter(|isrc| !isrc.is_empty())
            .or_else(|| recording.isrcs.first().cloned()),
    }
}

/// The release a play links to, which is where teal.fm takes its cover from. A pseudo-release,
/// which only lists another release under a translated title and seldom has art, comes last.
/// Otherwise the play's own album comes first, then a release where the song first came out
/// rather than a compilation of it, then one with front art, then an official one over a
/// bootleg, then the earliest, and among equals the first MusicBrainz listed.
fn best_release<'a>(releases: &'a [Release], play: &Play) -> Option<&'a Release> {
    let album = play.release().map(fold);
    let rank = |release: &'a Release| {
        let gathered = release.group.as_ref().is_some_and(|group| {
            group
                .secondary
                .iter()
                .any(|kind| GATHERED.contains(&kind.as_str()))
        });
        // an unknown date sorts after every known one
        let date = match release.date.is_empty() {
            true => "~",
            false => release.date.as_str(),
        };
        (
            release.status.as_deref() != Some("Pseudo-Release"),
            album.as_deref() == Some(fold(&release.title).as_str()),
            !gathered,
            release.art.as_ref().is_some_and(|art| art.front),
            release.status.as_deref() == Some("Official"),
            std::cmp::Reverse(date),
        )
    };
    releases.iter().rev().max_by_key(|release| rank(release))
}

/// The titles a recording of the play may carry in MusicBrainz, folded: the title as the provider
/// gave it, without a bracketed featured-artist note, and without a ` - ` translation after it,
/// since MusicBrainz credits featured artists apart and keeps a title in its own script. A title
/// given in two scripts, such as `プラスティック・ラブ - Plastic Love` or `강남스타일 (Gangnam Style)`,
/// adds each spelling. When every note on the title is one of those or names a version, the bare
/// name is added too, since MusicBrainz tells a live take or an edit apart in its disambiguation
/// rather than its title, and the versions are compared on their own.
fn titles(title: &str) -> Vec<String> {
    let title = title.nfkc().collect::<String>();
    let bare = unfeatured(&title);
    let mut titles = vec![fold(&title), fold(&bare)];
    if let Some((before, _)) = bare.split_once(" - ") {
        titles.push(fold(before));
    }
    let name = music::version::plain(&bare);
    // ISRC ranking follows this order. Once validated, the original name belongs
    // after the supplied title but before translations drawn from its notes.
    let before_aliases = titles.len();
    let notes = notes(&bare);
    let mut plain = true;
    for note in &notes {
        // These cuts can be credited in the title alone. Keep karaoke and speed
        // variants out of the bare-title search.
        let version = music::version::versioned_release(note)
            || music::version::named_by(&note.to_lowercase())
                .iter()
                .any(|kind| {
                    matches!(
                        kind,
                        Version::Edit | Version::Extended | Version::Instrumental
                    )
                });
        match (in_other_script(note, &name), version) {
            (true, false) => titles.push(fold(note)),
            (_, true) => {}
            _ => plain = false,
        }
    }
    if plain {
        titles.insert(before_aliases, fold(&name));
    }
    titles.retain(|title| !title.is_empty());
    let mut seen = Vec::with_capacity(titles.len());
    titles.retain(|title| match seen.contains(title) {
        true => false,
        false => {
            seen.push(title.clone());
            true
        }
    });
    titles
}

/// The notes on a title: what sits in its outermost brackets and what follows each ` - `
/// outside them, in order.
fn notes(title: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let mut outside = String::with_capacity(title.len());
    let mut inside = String::new();
    let mut depth = 0usize;
    for character in title.chars() {
        match character {
            '(' | '[' => {
                depth += 1;
                if depth > 1 {
                    inside.push(character);
                }
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                match depth {
                    0 => notes.push(std::mem::take(&mut inside).trim().to_owned()),
                    _ => inside.push(character),
                }
            }
            _ if depth > 0 => inside.push(character),
            _ => outside.push(character),
        }
    }
    notes.extend(
        outside
            .split(" - ")
            .skip(1)
            .map(|part| part.trim().to_owned()),
    );
    notes.retain(|note| !note.is_empty());
    notes
}

/// Whether `note` spells the song's `name` in another script, the way a title in two languages
/// does: one of the two is written in Latin letters and the other is not.
fn in_other_script(note: &str, name: &str) -> bool {
    matches!((latin(note), latin(name)), (Some(a), Some(b)) if a != b)
}

/// Whether every letter of `text` is a Latin one, or `None` when it has no letters at all.
fn latin(text: &str) -> Option<bool> {
    let mut letters = text.chars().filter(|character| character.is_alphabetic());
    let first = letters.next()?;
    Some(std::iter::once(first).chain(letters).all(|letter| {
        letter.is_ascii_alphabetic()
            || matches!(letter, '\u{00C0}'..='\u{024F}' | '\u{1E00}'..='\u{1EFF}')
    }))
}

/// The versions `title` and its `album` name, leaving out the ones that are the same
/// performance, since MusicBrainz keeps one recording for every remaster and video cut of it.
fn versions(title: &str, album: &str) -> Vec<Version> {
    let title = title.nfkc().collect::<String>();
    let album = album.nfkc().collect::<String>();
    let mut versions = music::version::versions(&title, &album);
    versions
        .retain(|version| !matches!(version, Version::Remaster | Version::Video | Version::Album));
    versions
}

/// The versions a recording's title and disambiguation name, as [`versions`] reads them.
fn recording_versions(recording: &Recording) -> Vec<Version> {
    let told = recording.disambiguation.replace(['(', ')', '[', ']'], " ");
    match told.trim().is_empty() {
        true => versions(&recording.title, ""),
        false => versions(&format!("{} ({})", recording.title, told.trim()), ""),
    }
}

/// The lead artist of a name a service may have joined from several, such as `A` of `A & B` or
/// `A feat. B`, or the whole name when nothing joins it.
fn lead(artist: &str) -> &str {
    // ASCII lowercasing keeps every byte where it was, so an index into it is one into `artist`
    let lower = artist.to_ascii_lowercase();
    let end = JOINERS
        .iter()
        .filter_map(|joiner| lower.find(joiner))
        .filter(|&at| !artist[..at].trim().is_empty())
        .min()
        .unwrap_or(artist.len());
    artist[..end].trim()
}

/// A sort name such as `Yonezu, Kenshi` read the way the name is written, `Kenshi Yonezu`.
fn unsorted(sort_name: &str) -> Option<String> {
    let (last, first) = sort_name.split_once(", ")?;
    Some(format!("{} {}", first.trim(), last.trim()))
}

/// `title` without the bracketed notes that name a featured artist, such as `(feat. X)`.
fn unfeatured(title: &str) -> String {
    let mut kept = String::with_capacity(title.len());
    let mut rest = title;
    while let Some(open) = rest.find(['(', '[']) {
        let close = match rest.as_bytes()[open] {
            b'(' => ')',
            _ => ']',
        };
        let Some(length) = rest[open..].find(close) else {
            break;
        };
        let inside = rest[open + 1..open + length].trim_start().to_lowercase();
        let featuring = ["feat.", "feat ", "featuring ", "ft.", "ft ", "with "]
            .iter()
            .any(|word| inside.starts_with(word));
        kept.push_str(&rest[..open]);
        if !featuring {
            kept.push_str(&rest[open..=open + length]);
        }
        rest = &rest[open + length + 1..];
    }
    kept.push_str(rest);
    kept
}

/// A name the way two catalogues are compared: lowercase with its spaces collapsed, with the
/// typographic apostrophes, quotes, dashes and ellipses MusicBrainz prefers spelled the plain way
/// most providers write them, and without the accents of Latin letters or the width of
/// full-width ones, which services drop or keep as they please. Marks of other scripts stay,
/// since they tell words apart there.
fn fold(text: &str) -> String {
    let mut latin_base = false;
    let plain: String = text
        .replace(['’', '‘', 'ʼ', '＇'], "'")
        .replace(['“', '”'], "\"")
        .replace(['‐', '‑', '–', '—'], "-")
        .replace('…', "...")
        .nfkd()
        .filter(|&character| {
            if matches!(character, '\u{0300}'..='\u{036F}') {
                return !latin_base;
            }
            latin_base = character.is_ascii_alphabetic()
                || matches!(character, '\u{00C0}'..='\u{024F}' | '\u{1E00}'..='\u{1EFF}');
            true
        })
        .collect();
    plain
        .nfc()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `text` made safe inside a quoted Lucene term, which MusicBrainz searches are.
fn quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn play(artist: &str, title: &str, album: &str, secs: u64) -> Play {
        Play {
            artist: artist.into(),
            title: title.into(),
            album: (!album.is_empty()).then(|| album.into()),
            duration: Duration::from_secs(secs),
            at: SystemTime::UNIX_EPOCH,
            isrc: None,
            artists: vec![artist.into()],
            track_number: None,
            disc_number: None,
            source: None,
        }
    }

    /// A recording as a MusicBrainz search lists it, credited to `credits` as
    /// `(name, joinphrase, sort name)`.
    fn recording(
        title: &str,
        disambiguation: &str,
        secs: u64,
        credits: &[(&str, &str, &str)],
    ) -> Recording {
        let credit: Vec<_> = credits
            .iter()
            .enumerate()
            .map(|(at, (name, join, sort))| {
                serde_json::json!({
                    "name": name,
                    "joinphrase": join,
                    "artist": { "id": format!("a{at}"), "name": name, "sort-name": sort },
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": "r",
            "title": title,
            "disambiguation": disambiguation,
            "length": secs * 1000,
            "artist-credit": credit,
        }))
        .unwrap()
    }

    fn release(id: &str, title: &str, date: &str, secondary: &[&str]) -> Release {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "status": "Official",
            "date": date,
            "release-group": { "id": format!("g-{id}"), "secondary-types": secondary },
        }))
        .unwrap()
    }

    fn found(play: &Play, recording: &Recording) -> bool {
        Wanted::of(play).matches(recording)
    }

    #[test]
    fn a_title_in_two_scripts_is_searched_by_each_spelling() {
        let found = titles("Plastic Love - プラスティック・ラブ");
        assert!(found.contains(&fold("Plastic Love")));
        assert!(found.contains(&fold("プラスティック・ラブ")));
        let found = titles("강남스타일 (Gangnam Style)");
        assert!(found.contains(&fold("강남스타일")));
        assert!(found.contains(&fold("Gangnam Style")));
        let found = titles("Пачка сигарет [Pachka sigaret]");
        assert!(found.contains(&fold("Пачка сигарет")));
        assert!(found.contains(&fold("Pachka sigaret")));
    }

    #[test]
    fn a_note_in_the_same_script_is_no_other_spelling() {
        assert!(!titles("Despacito - Remix").contains(&fold("Remix")));
        assert!(!titles("Song (Live)").contains(&fold("Live")));
        // a note neither a spelling nor a version keeps the title whole, as a karaoke cut
        // of a song is no recording of it
        assert!(!titles("Song (Karaoke Version)").contains(&fold("Song")));
        assert!(!titles("Song (Sped Up)").contains(&fold("Song")));
    }

    #[test]
    fn a_song_in_two_scripts_matches_its_recording_in_either() {
        let original = recording(
            "プラスティック・ラブ",
            "",
            474,
            &[("竹内まりや", "", "Takeuchi, Mariya")],
        );
        assert!(found(
            &play(
                "Mariya Takeuchi",
                "Plastic Love - プラスティック・ラブ",
                "",
                475
            ),
            &original
        ));
        let gangnam = recording("Gangnam Style", "", 219, &[("PSY", "", "PSY")]);
        assert!(found(
            &play("PSY", "강남스타일 (Gangnam Style)", "", 219),
            &gangnam
        ));
    }

    #[test]
    fn an_artist_in_another_script_matches_by_its_sort_name() {
        let lemon = recording("Lemon", "", 255, &[("米津玄師", "", "Yonezu, Kenshi")]);
        assert!(found(&play("Kenshi Yonezu", "Lemon", "", 256), &lemon));
        assert!(!found(&play("Kenshi Yonezawa", "Lemon", "", 256), &lemon));
    }

    #[test]
    fn artists_a_service_joined_into_one_name_match_their_credit() {
        let duet = recording(
            "Under Pressure",
            "",
            248,
            &[
                ("Queen", " & ", "Queen"),
                ("David Bowie", "", "Bowie, David"),
            ],
        );
        assert!(found(
            &play("Queen & David Bowie", "Under Pressure", "", 248),
            &duet
        ));
        assert!(found(
            &play("Queen, David Bowie", "Under Pressure", "", 248),
            &duet
        ));
        let featured = recording(
            "Get Lucky",
            "",
            369,
            &[
                ("Daft Punk", " feat. ", "Daft Punk"),
                ("Pharrell Williams", "", "Williams, Pharrell"),
            ],
        );
        assert!(found(
            &play("Daft Punk feat. Pharrell Williams", "Get Lucky", "", 369),
            &featured
        ));
        // the lead artist has to be credited, not only someone it was joined with
        assert!(!found(
            &play("Somebody & Pharrell Williams", "Get Lucky", "", 369),
            &featured
        ));
        // a name with a joiner in it is still the whole artist
        let duo = recording(
            "The Boxer",
            "",
            308,
            &[("Simon & Garfunkel", "", "Simon & Garfunkel")],
        );
        assert!(found(
            &play("Simon & Garfunkel", "The Boxer", "", 308),
            &duo
        ));
    }

    #[test]
    fn accents_and_full_width_letters_fold_away() {
        let halo = recording("Halo", "", 261, &[("Beyoncé", "", "Beyoncé")]);
        assert!(found(&play("Beyonce", "Halo", "", 261), &halo));
        assert_eq!(fold("ＡＢＣ"), fold("abc"));
        // marks of other scripts tell words apart there and stay
        assert_ne!(fold("ガ"), fold("カ"));
        assert_ne!(fold("Йод"), fold("Иод"));
        assert_ne!(fold("ё"), fold("е"));
    }

    #[test]
    fn a_live_take_or_an_edit_is_not_the_studio_recording() {
        let studio = play(
            "Oasis",
            "Wonderwall",
            "(What's the Story) Morning Glory?",
            258,
        );
        let live = recording(
            "Wonderwall",
            "live, 1996-08-10: Knebworth Park",
            255,
            &[("Oasis", "", "Oasis")],
        );
        let edit = recording("Wonderwall", "radio edit", 250, &[("Oasis", "", "Oasis")]);
        let album = recording("Wonderwall", "", 258, &[("Oasis", "", "Oasis")]);
        assert!(!found(&studio, &live));
        assert!(!found(&studio, &edit));
        assert!(found(&studio, &album));
    }

    #[test]
    fn a_live_play_matches_the_live_recording_by_its_disambiguation() {
        let played = play(
            "Oasis",
            "Wonderwall (Live at Knebworth)",
            "Knebworth 1996",
            255,
        );
        let live = recording(
            "Wonderwall",
            "live, 1996-08-10: Knebworth Park",
            255,
            &[("Oasis", "", "Oasis")],
        );
        let album = recording("Wonderwall", "", 258, &[("Oasis", "", "Oasis")]);
        assert!(found(&played, &live));
        assert!(!found(&played, &album));
    }

    #[test]
    fn a_song_from_a_live_album_prefers_the_live_recording() {
        let played = play("Nirvana", "About a Girl", "MTV Unplugged in New York", 217);
        let live = recording(
            "About a Girl",
            "live, 1993-11-18: Sony Music Studios, New York City",
            217,
            &[("Nirvana", "", "Nirvana")],
        );
        let studio = recording("About a Girl", "", 218, &[("Nirvana", "", "Nirvana")]);
        let edit = recording(
            "About a Girl",
            "radio edit",
            216,
            &[("Nirvana", "", "Nirvana")],
        );
        assert!(found(&played, &live));
        assert!(!found(&played, &edit));
        let wanted = Wanted::of(&played);
        let listed = [studio, live];
        assert_eq!(
            wanted
                .best(&listed)
                .map(|recording| recording.disambiguation.as_str()),
            Some("live, 1993-11-18: Sony Music Studios, New York City")
        );
    }

    #[test]
    fn a_full_credit_beats_a_lead_only_match() {
        let played = play("A & B", "Duet", "", 180);
        let solo = recording("Duet", "", 180, &[("A", "", "A")]);
        let duet = recording("Duet", "", 180, &[("A", " & ", "A"), ("B", "", "B")]);
        let listed = [solo, duet];
        assert_eq!(Wanted::of(&played).best(&listed).unwrap().credit.len(), 2);
    }

    #[test]
    fn a_version_note_can_use_a_different_script() {
        let played = play("A", "夜に駆ける (Live)", "", 180);
        let live = recording("夜に駆ける", "live", 180, &[("A", "", "A")]);
        assert!(found(&played, &live));
    }

    #[test]
    fn an_isrc_match_keeps_the_full_title_ahead_of_an_alias() {
        let title = "강남스타일 (Gangnam Style)";
        let mut alias = recording("Gangnam Style", "", 219, &[("PSY", "", "PSY")]);
        alias.video = true;
        let audio = recording(title, "", 219, &[("PSY", "", "PSY")]);
        let results = [alias, audio];
        assert_eq!(by_isrc(title, &results).unwrap().title, title);
        assert!(by_isrc(title, &results[..1]).unwrap().video);
        assert!(by_isrc("unrelated", &results).unwrap().video);
        let [mut video, audio] = results;
        video.title = title.into();
        assert!(!by_isrc(title, &[video, audio]).unwrap().video);
    }

    #[test]
    fn an_isrc_match_prefers_the_original_title_to_a_translated_video() {
        let title = "강남스타일 (Gangnam Style)";
        let mut video = recording("Gangnam Style", "", 219, &[("PSY", "", "PSY")]);
        video.video = true;
        let original = recording("강남스타일", "", 219, &[("PSY", "", "PSY")]);
        let mut results = [original, video];
        assert_eq!(by_isrc(title, &results).unwrap().title, "강남스타일");
        results.reverse();
        assert_eq!(by_isrc(title, &results).unwrap().title, "강남스타일");
    }

    #[test]
    fn title_only_versions_match_their_recording_notes_but_not_the_studio_cut() {
        let studio = recording("Song", "", 180, &[("A", "", "A")]);
        for (note, description) in [
            ("Radio Version", "radio edit"),
            ("Extended Mix", "extended mix"),
            ("Off Vocal", "instrumental"),
        ] {
            let played = play("A", &format!("Song ({note})"), "", 180);
            let edited = recording("Song", description, 180, &[("A", "", "A")]);
            assert!(found(&played, &edited), "{note}");
            assert!(!found(&played, &studio), "{note}");
        }
    }

    #[test]
    fn full_width_version_notes_distinguish_the_performance_on_both_sides() {
        let played = play("A", "Song (Ｌｉｖｅ)", "", 180);
        let studio = recording("Song", "", 180, &[("A", "", "A")]);
        assert!(!found(&played, &studio));
        let live = recording("Song", "Ｌｉｖｅ", 180, &[("A", "", "A")]);
        assert!(found(&played, &live));
        assert!(!found(&play("A", "Song", "", 180), &live));
        assert!(found(&play("A", "Song", "Ｌｉｖｅ", 180), &live));
    }

    #[test]
    fn an_audio_recording_beats_a_music_video() {
        let played = play("Oasis", "Wonderwall", "", 258);
        let mut video = recording("Wonderwall", "music video", 258, &[("Oasis", "", "Oasis")]);
        video.video = true;
        let audio = recording("Wonderwall", "", 258, &[("Oasis", "", "Oasis")]);
        let wanted = Wanted::of(&played);
        let listed = [video, audio];
        assert_eq!(
            wanted.best(&listed).map(|recording| recording.video),
            Some(false)
        );
    }

    #[test]
    fn a_remaster_is_the_same_recording() {
        let played = play(
            "Queen",
            "Bohemian Rhapsody - Remastered 2011",
            "A Night at the Opera",
            355,
        );
        let original = recording("Bohemian Rhapsody", "", 354, &[("Queen", "", "Queen")]);
        assert!(found(&played, &original));
    }

    #[test]
    fn the_original_release_beats_a_compilation_and_a_later_one() {
        let played = play("Queen", "Bohemian Rhapsody", "", 355);
        let releases = [
            release("hits", "Greatest Hits", "1981-10-26", &["Compilation"]),
            release("reissue", "A Night at the Opera", "2011-03-14", &[]),
            release("first", "A Night at the Opera", "1975-11-21", &[]),
            release("undated", "A Night at the Opera", "", &[]),
        ];
        assert_eq!(
            best_release(&releases, &played).map(|r| r.id.as_str()),
            Some("first")
        );
        // the play's own album still comes first, a compilation included
        let from_hits = play("Queen", "Bohemian Rhapsody", "Greatest Hits", 355);
        assert_eq!(
            best_release(&releases, &from_hits).map(|r| r.id.as_str()),
            Some("hits")
        );
    }

    #[test]
    fn the_lead_of_a_joined_name_is_what_comes_before_the_joiner() {
        assert_eq!(lead("Queen & David Bowie"), "Queen");
        assert_eq!(lead("Daft Punk feat. Pharrell Williams"), "Daft Punk");
        assert_eq!(lead("Lil Nas X"), "Lil Nas X");
        assert_eq!(lead("AC/DC"), "AC/DC");
        assert_eq!(unsorted("Yonezu, Kenshi").as_deref(), Some("Kenshi Yonezu"));
    }

    #[test]
    fn the_search_asks_for_the_lead_artist_too() {
        let wanted = Wanted::of(&play("Queen & David Bowie", "Under Pressure", "", 248));
        let query = wanted.query(&play("Queen & David Bowie", "Under Pressure", "", 248));
        assert!(query.contains("artist:\"Queen & David Bowie\""));
        assert!(query.contains("artist:\"Queen\""));
    }

    /// A search names a disc's tracks `track` and a release lookup names them `tracks`.
    #[test]
    fn reads_tracks_of_a_search_and_a_lookup() {
        let searched: Release = serde_json::from_str(
            r#"{"id":"r","title":"t","media":[{"track":[{"id":"s","number":"7"}]}]}"#,
        )
        .unwrap();
        let looked_up: Release = serde_json::from_str(
            r#"{"id":"r","title":"t","release-group":{"id":"g"},
                "media":[{"tracks":[{"id":"l","recording":{"id":"x"}}]}]}"#,
        )
        .unwrap();
        assert_eq!(searched.media[0].tracks[0].id, "s");
        assert_eq!(looked_up.media[0].tracks[0].id, "l");
        assert_eq!(looked_up.group.map(|group| group.id).as_deref(), Some("g"));
    }
}
