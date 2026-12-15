//! MusicBrainz as an enrichment catalog: the length and first release year of the recordings
//! carrying an ISRC, and the other names of an artist, in every script MusicBrainz holds, when
//! exactly one artist answers to the name. Each is asked only when it could add something.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use music::import::enrich::{
    Alias, AliasKind, Catalog, EnrichError, Enricher, Enrichment, Found, How, LENGTH_SLACK, Names,
};
use music::import::{Isrc, SourceRecording};
use music::{musicbrainz, text};
use reqwest::{StatusCode, header};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::read;

const API: &str = "https://musicbrainz.org/ws/2";
/// How many times one request is sent before its failure is given back.
const ATTEMPTS: u32 = 5;
/// The wait after the first failure, doubled after each one that follows.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest `Retry-After` waited out in place. A longer one is handed back to the caller.
const LONGEST_WAIT: Duration = musicbrainz::LONGEST_HOLD;
/// How long one request may take, body included.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The largest answer read. An ISRC or artist answer is a few kilobytes.
const BODY_LIMIT: usize = 2 * 1024 * 1024;
/// How many artists a name search weighs. Namesakes of an exact name come first.
const ARTISTS: &str = "10";
/// How many artist names are remembered with what MusicBrainz said of them, so a playlist that
/// names one artist many times asks once.
const REMEMBERED: usize = 1024;

/// Looks recordings and artists up on MusicBrainz, at most one request a second across the
/// whole process, naming itself with [`musicbrainz::AGENT`] as MusicBrainz asks.
///
/// What leaves the machine, as the path and query of a GET to `musicbrainz.org`: for a
/// recording with an ISRC that lacks a length or a year, that ISRC (`/ws/2/isrc/<code>`); for a
/// recording whose artists kept it undecided, the name of its main artist
/// (`/ws/2/artist?query=artist:"…" OR alias:"…"`), once per name in the life of the enricher.
/// Titles, the list, its name and the person importing it are never sent.
pub struct MusicBrainzEnricher {
    client: reqwest::Client,
    /// What a name search found, by the name's comparison key.
    artists: Mutex<HashMap<String, Option<Names>>>,
    /// Answers every request in place of the network, in tests.
    #[cfg(test)]
    fake: Option<Fake>,
}

/// One exchange as the retry loop sees it: the status, the wait a busy answer asks for, and a
/// success's body, `None` when it is larger than any MusicBrainz sends.
struct Reply {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: Result<Option<String>, String>,
}

/// A transport that answers each request, by its address, from a script.
#[cfg(test)]
type Fake = Box<dyn Fn(&str) -> Result<Reply, String> + Send + Sync>;

/// An ISRC's recordings. The list is required: an answer without it is in a shape this does not
/// know, never a recording with none.
#[derive(Deserialize)]
struct IsrcAnswer {
    recordings: Vec<Recording>,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
    /// In milliseconds.
    #[serde(default)]
    length: Option<u64>,
    #[serde(default, rename = "first-release-date")]
    first_release: Option<String>,
    #[serde(default, rename = "artist-credit")]
    credit: Vec<Credited>,
}

#[derive(Deserialize)]
struct Credited {
    name: String,
}

/// An artist search's answers. The list is required, so an answer in an unknown shape is never
/// remembered as a name nobody answers to.
#[derive(Deserialize)]
struct ArtistAnswer {
    artists: Vec<Artist>,
}

#[derive(Deserialize)]
struct Artist {
    id: String,
    name: String,
    #[serde(default, rename = "sort-name")]
    sort: Option<String>,
    #[serde(default)]
    aliases: Vec<AliasRow>,
}

#[derive(Deserialize)]
struct AliasRow {
    name: String,
    #[serde(default, rename = "sort-name")]
    sort: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    locale: Option<String>,
}

impl MusicBrainzEnricher {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            artists: Mutex::new(HashMap::new()),
            #[cfg(test)]
            fake: None,
        }
    }

    /// The recording MusicBrainz files under `isrc` that best fits `source`, or `None` when it
    /// files none.
    async fn by_isrc(
        &self,
        source: &SourceRecording,
        isrc: &Isrc,
        stop: &AtomicBool,
    ) -> Result<Option<Found>, EnrichError> {
        let answer: IsrcAnswer = match self
            .get(&format!("/isrc/{isrc}"), &[("inc", "artist-credits")], stop)
            .await
        {
            Ok(answer) => answer,
            Err(EnrichError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(chosen(source, answer.recordings))
    }

    /// The other names of the one artist answering to `name`, asked once per name.
    async fn names(&self, name: &str, stop: &AtomicBool) -> Result<Option<Names>, EnrichError> {
        let key = text::key(name);
        if key.is_empty() {
            return Ok(None);
        }
        if let Some(known) = self.remembered(&key) {
            return Ok(known.map(|names| Names {
                of: name.to_owned(),
                ..names
            }));
        }
        let query = format!("artist:\"{0}\" OR alias:\"{0}\"", escaped(name));
        let answer: ArtistAnswer = self
            .get(
                "/artist",
                &[("query", query.as_str()), ("limit", ARTISTS)],
                stop,
            )
            .await?;
        let found = answering(name, answer.artists);
        self.remember(key, found.clone());
        Ok(found)
    }

    fn remembered(&self, key: &str) -> Option<Option<Names>> {
        let artists = self
            .artists
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        artists.get(key).cloned()
    }

    fn remember(&self, key: String, found: Option<Names>) {
        let mut artists = self
            .artists
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if artists.len() >= REMEMBERED {
            artists.clear();
        }
        artists.insert(key, found);
    }

    /// Sends a GET for `path` with `query` in its turn under the process's MusicBrainz pace, and
    /// reads the answer as `T`. A 503 or 429 holds every MusicBrainz request of the process back
    /// for its `Retry-After`; a long one, or one that repeats to the last attempt, comes back as
    /// `RateLimited`. A service that keeps failing or cannot be reached is `Offline`, and a 404
    /// is `NotFound`. Once `stop` is set no attempt more is sent and the call ends as `Offline`.
    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        stop: &AtomicBool,
    ) -> Result<T, EnrichError> {
        let url = format!("{API}{path}");
        let mut wait = FIRST_WAIT;
        for attempt in 1..=ATTEMPTS {
            musicbrainz::turn().await;
            if stop.load(Ordering::Relaxed) {
                return Err(EnrichError::Offline);
            }
            let last = attempt == ATTEMPTS;
            let reply = match self.exchange(&url, query).await {
                Ok(reply) => reply,
                Err(error) => {
                    log::warn!(
                        "import: a musicbrainz request failed on attempt {attempt}: {error}"
                    );
                    if last {
                        return Err(EnrichError::Offline);
                    }
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                    continue;
                }
            };
            let status = reply.status;
            if matches!(
                status,
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
            ) {
                let after = reply.retry_after.unwrap_or(wait);
                log::warn!("import: musicbrainz busy on attempt {attempt}, retry after {after:?}");
                // the shared hold is capped, so a long wait stalls no other lookup for long
                musicbrainz::hold(after).await;
                if after > LONGEST_WAIT || last {
                    return Err(EnrichError::RateLimited {
                        retry_after: Some(after),
                    });
                }
                wait *= 2;
                continue;
            }
            if status == StatusCode::NOT_FOUND {
                return Err(EnrichError::NotFound);
            }
            if status.is_server_error() {
                log::warn!("import: musicbrainz answered {status} on attempt {attempt}");
                if last {
                    return Err(EnrichError::Offline);
                }
                tokio::time::sleep(wait).await;
                wait *= 2;
                continue;
            }
            if !status.is_success() {
                log::warn!("import: musicbrainz refused with {status}");
                return Err(EnrichError::Refused);
            }
            match reply.body {
                Ok(Some(body)) => {
                    return serde_json::from_str(&body).map_err(|error| {
                        log::warn!("import: musicbrainz answered in an unknown shape: {error}");
                        EnrichError::Changed
                    });
                }
                Ok(None) => {
                    log::warn!("import: a musicbrainz answer is larger than any it sends");
                    return Err(EnrichError::Changed);
                }
                Err(error) => {
                    log::warn!(
                        "import: a musicbrainz answer broke off on attempt {attempt}: {error}"
                    );
                    if last {
                        return Err(EnrichError::Offline);
                    }
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                }
            }
        }
        Err(EnrichError::Offline)
    }

    /// Sends one GET and reads what came back, the body only for a success. The error is the
    /// transport's, with the address left out, since a query holds an artist's name.
    async fn exchange(&self, url: &str, query: &[(&str, &str)]) -> Result<Reply, String> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake(url);
        }
        let response = self
            .client
            .get(url)
            .query(query)
            .query(&[("fmt", "json")])
            .header(header::USER_AGENT, musicbrainz::AGENT)
            .header(header::ACCEPT, "application/json")
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        let status = response.status();
        let retry_after = retry_after(&response);
        let body = match status.is_success() {
            true => body(response)
                .await
                .map_err(|error| error.without_url().to_string()),
            false => Ok(None),
        };
        Ok(Reply {
            status,
            retry_after,
            body,
        })
    }
}

#[async_trait]
impl Enricher for MusicBrainzEnricher {
    fn catalog(&self) -> Catalog {
        Catalog::MusicBrainz
    }

    /// Both lookups asked must answer: a recording whose artist search failed is given back as
    /// that failure, to be asked again, rather than with half of what it could learn. The ISRC
    /// is asked about only while the source lacks a length or a year, the artist only when
    /// `names` says another name could help.
    async fn enrich(
        &self,
        recording: &SourceRecording,
        names: bool,
        stop: &AtomicBool,
    ) -> Result<Enrichment, EnrichError> {
        let found = match &recording.isrc {
            Some(isrc) if wants_isrc(recording) => self.by_isrc(recording, isrc, stop).await?,
            _ => None,
        };
        let artist = match recording.primary() {
            Some(name) if names => self.names(name, stop).await?,
            _ => None,
        };
        let enrichment = Enrichment {
            catalog: Catalog::MusicBrainz,
            recording: found,
            artist,
        };
        match enrichment.is_empty() {
            true => Err(EnrichError::NotFound),
            false => Ok(enrichment),
        }
    }
}

/// The recording of an ISRC's that fits `source`: of those crediting one of the source's
/// artists, or of all when none does, the closest in length to the source, or the first when
/// the source gives none. Its length is kept only when the source gives one or every
/// candidate's agrees, since one ISRC can name takes of different lengths; its year is the
/// earliest any candidate came out.
fn chosen(source: &SourceRecording, recordings: Vec<Recording>) -> Option<Found> {
    let credited: Vec<_> = source
        .artists
        .iter()
        .map(|credit| text::key(&credit.name))
        .collect();
    let agrees = |recording: &Recording| {
        recording
            .credit
            .iter()
            .any(|part| credited.contains(&text::key(&part.name)))
    };
    let candidates: Vec<_> = match recordings.iter().any(agrees) {
        true => recordings.into_iter().filter(agrees).collect(),
        false => recordings,
    };
    let length = |recording: &Recording| recording.length.map(Duration::from_millis);
    let best =
        candidates
            .iter()
            .min_by_key(|recording| match (source.duration, length(recording)) {
                (Some(said), Some(found)) => said.abs_diff(found),
                (Some(_), None) => Duration::MAX,
                (None, _) => Duration::ZERO,
            })?;
    // only every candidate measured, and within the slack of each other, agree on a length: one
    // without a length leaves the length unknown, whichever order the answer lists them in
    let lengths: Vec<_> = candidates.iter().filter_map(length).collect();
    let agreed = lengths.len() == candidates.len()
        && lengths.iter().all(|one| {
            lengths
                .iter()
                .all(|other| one.abs_diff(*other) <= LENGTH_SLACK)
        });
    Some(Found {
        how: How::Isrc,
        id: best.id.clone(),
        duration: length(best).filter(|_| source.duration.is_some() || agreed),
        isrc: None,
        album: None,
        year: candidates
            .iter()
            .filter_map(|recording| recording.first_release.as_deref().and_then(read::year))
            .min(),
    })
}

/// The names of the one artist among `artists` whose name, sort name or an alias compares
/// equal to `name` under [`text::key`], or `None` when none or several do.
fn answering(name: &str, artists: Vec<Artist>) -> Option<Names> {
    let key = text::key(name);
    let same = |text: &str| text::key(text) == key;
    let mut matching = artists.into_iter().filter(|artist| {
        same(&artist.name)
            || artist.sort.as_deref().is_some_and(same)
            || artist
                .aliases
                .iter()
                .any(|alias| same(&alias.name) || alias.sort.as_deref().is_some_and(same))
    });
    let artist = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let mut names = vec![Alias {
        name: artist.name,
        kind: AliasKind::Name,
        locale: None,
    }];
    if let Some(sort) = artist.sort {
        names.push(Alias {
            name: sort,
            kind: AliasKind::Sort,
            locale: None,
        });
    }
    for alias in artist.aliases {
        names.push(Alias {
            name: alias.name,
            kind: match alias.kind.as_deref() {
                Some("Legal name") => AliasKind::Legal,
                Some("Search hint") => AliasKind::Hint,
                _ => AliasKind::Alias,
            },
            locale: alias.locale,
        });
    }
    let mut seen = Vec::new();
    names.retain(|alias| {
        let fresh = !seen.contains(&alias.name);
        seen.push(alias.name.clone());
        fresh
    });
    Some(Names {
        of: name.to_owned(),
        id: artist.id,
        names,
    })
}

/// Whether an ISRC lookup, which gives a length and a year alone, could fill a gap of `source`.
fn wants_isrc(source: &SourceRecording) -> bool {
    source.duration.is_none_or(|length| length.is_zero()) || source.year.is_none()
}

/// Reads a body up to [`BODY_LIMIT`], or `None` when it is larger.
async fn body(mut response: reqwest::Response) -> Result<Option<String>, reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > BODY_LIMIT {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// `text` safe inside a quoted Lucene term.
fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The wait a `Retry-After` header asks for, when it gives one in seconds.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    use music::import::Credit;

    use super::*;

    /// The shape of `/ws/2/isrc/GBARL9300135?inc=artist-credits`: one code, two takes.
    const TWO_TAKES: &str = r#"{"isrc":"GBARL9300135","recordings":[
        {"id":"e00ebb77","title":"Never Gonna Give You Up","length":178933,
         "first-release-date":"2002-12-09","artist-credit":[{"name":"Rick Astley","joinphrase":""}]},
        {"id":"8f3471b5","title":"Never Gonna Give You Up","length":212946,
         "first-release-date":"1987-07-27","artist-credit":[{"name":"Rick Astley","joinphrase":""}]}
    ]}"#;

    fn source(duration: Option<u64>) -> SourceRecording {
        let mut source = SourceRecording::new(0, "Never Gonna Give You Up");
        source.artists = vec![Credit::primary("Rick Astley")];
        source.duration = duration.map(Duration::from_secs);
        source
    }

    fn recordings(body: &str) -> Vec<Recording> {
        serde_json::from_str::<IsrcAnswer>(body).unwrap().recordings
    }

    #[test]
    fn the_take_closest_in_length_is_chosen_with_the_earliest_year() {
        let found = chosen(&source(Some(213)), recordings(TWO_TAKES)).unwrap();
        assert_eq!(found.id, "8f3471b5");
        assert_eq!(found.duration, Some(Duration::from_millis(212_946)));
        assert_eq!(found.year, Some(1987));
        assert_eq!(found.how, How::Isrc);
        assert_eq!(found.isrc, None);
    }

    #[test]
    fn takes_of_different_lengths_give_no_length_to_a_source_without_one() {
        let found = chosen(&source(None), recordings(TWO_TAKES)).unwrap();
        assert_eq!(found.duration, None);
        assert_eq!(found.year, Some(1987));
        assert!(chosen(&source(None), Vec::new()).is_none());
    }

    #[test]
    fn a_take_without_a_length_leaves_the_length_unknown_in_either_order() {
        let measured = r#"{"id":"a","length":200000,"artist-credit":[{"name":"Rick Astley"}]}"#;
        let unmeasured = r#"{"id":"b","artist-credit":[{"name":"Rick Astley"}]}"#;
        for (first, second) in [(measured, unmeasured), (unmeasured, measured)] {
            let body = format!(r#"{{"recordings":[{first},{second}]}}"#);
            let found = chosen(&source(None), recordings(&body)).unwrap();
            assert_eq!(found.duration, None);
        }
    }

    #[test]
    fn an_answer_without_its_list_is_not_an_empty_one() {
        assert!(serde_json::from_str::<IsrcAnswer>("{}").is_err());
        assert!(serde_json::from_str::<ArtistAnswer>("{}").is_err());
        assert!(serde_json::from_str::<ArtistAnswer>(r#"{"artists":[]}"#).is_ok());
    }

    #[test]
    fn an_isrc_is_asked_about_only_while_a_length_or_a_year_is_missing() {
        let mut full = source(Some(213));
        assert!(wants_isrc(&full));
        full.year = Some(1987);
        assert!(!wants_isrc(&full));
        full.duration = None;
        assert!(wants_isrc(&full));
    }

    /// The shape of an artist search: names, sort names and aliases with their types.
    const YONEZU: &str = r#"{"artists":[
        {"id":"a1","name":"米津玄師","sort-name":"Yonezu, Kenshi","aliases":[
            {"name":"Kenshi Yonezu","sort-name":"Yonezu, Kenshi","type":"Artist name","locale":"en"},
            {"name":"ハチ","sort-name":"Hachi","type":"Artist name","locale":null},
            {"name":"米津玄師","sort-name":"よねづけんし","type":"Legal name","locale":"ja"}]},
        {"id":"a2","name":"Kenshi","sort-name":"Kenshi","aliases":[]}
    ]}"#;

    fn artists(body: &str) -> Vec<Artist> {
        serde_json::from_str::<ArtistAnswer>(body).unwrap().artists
    }

    #[test]
    fn an_artist_s_names_are_learned_from_any_script_it_answers_to() {
        for name in ["米津玄師", "Kenshi Yonezu", "kenshi yonezu"] {
            let names = answering(name, artists(YONEZU)).unwrap();
            assert_eq!(names.id, "a1");
            assert_eq!(names.of, name);
            assert_eq!(names.names[0].name, "米津玄師");
            assert_eq!(names.names[0].kind, AliasKind::Name);
            assert!(names.names.iter().any(|alias| alias.name == "Kenshi Yonezu"
                && alias.kind == AliasKind::Alias
                && alias.locale.as_deref() == Some("en")));
            assert_eq!(
                names
                    .names
                    .iter()
                    .filter(|alias| alias.name == "米津玄師")
                    .count(),
                1
            );
        }
        assert!(answering("Yonezu", artists(YONEZU)).is_none());
    }

    #[test]
    fn names_are_learned_only_when_exactly_one_artist_answers() {
        let namesakes = r#"{"artists":[
            {"id":"n1","name":"Nirvana","sort-name":"Nirvana","aliases":[]},
            {"id":"n2","name":"Nirvana","sort-name":"Nirvana","aliases":[]}
        ]}"#;
        assert!(answering("Nirvana", artists(namesakes)).is_none());
        assert!(answering("Nobody", artists(namesakes)).is_none());
    }

    #[test]
    fn a_quote_cannot_end_a_lucene_term() {
        assert_eq!(escaped(r#"A "B" \C"#), r#"A \"B\" \\C"#);
    }

    fn fake(replies: Vec<Reply>) -> (MusicBrainzEnricher, Arc<AtomicU32>) {
        let sent = Arc::new(AtomicU32::new(0));
        let counted = sent.clone();
        let replies = std::sync::Mutex::new(replies.into_iter());
        // the client is never used to send, but building one needs a crypto provider
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let mut enricher = MusicBrainzEnricher::new(reqwest::Client::new());
        enricher.fake = Some(Box::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            replies
                .lock()
                .unwrap()
                .next()
                .ok_or_else(|| "nothing more scripted".to_owned())
        }));
        (enricher, sent)
    }

    fn busy() -> Reply {
        Reply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some(Duration::from_secs(1)),
            body: Ok(None),
        }
    }

    /// The answers the third VM run met: busy twice with `Retry-After: 1`, then the artist.
    #[tokio::test(start_paused = true)]
    async fn two_busy_answers_are_waited_out_and_the_third_is_read() {
        let (enricher, sent) = fake(vec![
            busy(),
            busy(),
            Reply {
                status: StatusCode::OK,
                retry_after: None,
                body: Ok(Some(YONEZU.to_owned())),
            },
        ]);
        let mut source = SourceRecording::new(0, "Lemon");
        source.artists = vec![Credit::primary("Kenshi Yonezu")];
        source.duration = Some(Duration::from_secs(255));
        source.year = Some(2018);
        let start = tokio::time::Instant::now();
        let found = tokio::time::timeout(
            Duration::from_secs(120),
            enricher.enrich(&source, true, &AtomicBool::new(false)),
        )
        .await
        .expect("the lookup ends")
        .expect("the third answer is read");
        assert_eq!(found.artist.unwrap().id, "a1");
        assert_eq!(sent.load(Ordering::Relaxed), 3);
        assert!(start.elapsed() >= Duration::from_secs(2));
        // a stop pressed meanwhile sends nothing more
        let (enricher, sent) = fake(vec![busy(), busy(), busy()]);
        let stop = AtomicBool::new(true);
        let mut other = source.clone();
        other.artists = vec![Credit::primary("Someone Else")];
        assert_eq!(
            enricher.enrich(&other, true, &stop).await,
            Err(EnrichError::Offline)
        );
        assert_eq!(sent.load(Ordering::Relaxed), 0);
    }
}
