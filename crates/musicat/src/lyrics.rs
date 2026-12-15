use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use music::lyrics_wire::{Event, ONLINE, RESPONSE_LIMIT, Request, SOURCES, answers};
use music::{LyricsHit, LyricsProvider, LyricsQuery, Streamed, TrackKey};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::{NAME, SLUG};

/// Keeps a track of the retired Musicat project from every other lyrics source. Musicat decided
/// which of its uploads could be looked up elsewhere, so such a track is still claimed here
/// alone, and answered with nothing, since the project is no longer asked.
#[derive(Default)]
pub struct MusicatLyrics;

impl MusicatLyrics {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LyricsProvider for MusicatLyrics {
    fn name(&self) -> &'static str {
        NAME
    }

    /// A Musicat track is asked about here and nowhere else.
    fn sole(&self, track: &TrackKey) -> bool {
        music::credentials::kind(track.provider) == SLUG
    }

    async fn search(&self, _query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        Ok(Vec::new())
    }
}

/// All public lookups use the configured Musicat API, without account tokens or redirects.
pub struct OnlineLyrics {
    endpoint: String,
    http: reqwest::Result<reqwest::Client>,
}

impl OnlineLyrics {
    pub fn new(api: &str) -> Self {
        let http = music::tls::preconfigure(reqwest::Client::builder())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build();
        Self {
            endpoint: format!("{api}/lyrics"),
            http,
        }
    }

    /// One response may carry several independent answers. Only a Done event confirms the
    /// lookup completed. A dropped connection must not cache a failure as an empty answer.
    /// Returns whether the completed answer was a saved one the server marked stale.
    async fn receive(
        &self,
        query: &LyricsQuery,
        replies: UnboundedSender<(&'static str, Vec<LyricsHit>)>,
    ) -> Result<bool> {
        ensure!(!query.title.trim().is_empty(), "missing lyrics title");
        let client = self
            .http
            .as_ref()
            .map_err(|_| anyhow::anyhow!("cannot build lyrics client"))?;
        let mut response = client
            .post(&self.endpoint)
            .json(&Request::from(query))
            .send()
            .await
            .context("cannot fetch lyrics")?;
        ensure!(
            response.status().is_success(),
            "lyrics server returned {}",
            response.status()
        );
        let mut stream = Stream::default();
        while let Some(chunk) = response.chunk().await? {
            if let Some(stale) = stream.push(&chunk, &replies)? {
                return Ok(stale);
            }
        }
        anyhow::bail!("incomplete lyrics stream")
    }
}

#[async_trait]
impl LyricsProvider for OnlineLyrics {
    fn name(&self) -> &'static str {
        ONLINE
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.receive(query, tx).await?;
        let mut all = Vec::new();
        while let Some((_, mut hits)) = rx.recv().await {
            all.append(&mut hits);
        }
        Ok(all)
    }

    async fn search_stream(
        &self,
        query: &LyricsQuery,
        replies: UnboundedSender<(&'static str, Vec<LyricsHit>)>,
    ) -> Result<Streamed> {
        let stale = self.receive(query, replies).await?;
        Ok(Streamed {
            hits: Vec::new(),
            stale,
        })
    }
}

/// HTTP chunk boundaries can occur anywhere inside JSON or a UTF-8 character.
#[derive(Default)]
struct Stream {
    line: Vec<u8>,
    /// Bytes received so far, counted against [`RESPONSE_LIMIT`].
    received: usize,
    seen: HashSet<&'static str>,
    /// A core source replied, or an optional one found sheets.
    answered: bool,
}

impl Stream {
    /// Return `Some(stale)` at the terminal event, where `stale` holds only for a complete
    /// answer in which every core source replied. Limit partial lines as well as complete ones,
    /// and the whole response as well as each line.
    fn push(
        &mut self,
        bytes: &[u8],
        replies: &UnboundedSender<(&'static str, Vec<LyricsHit>)>,
    ) -> Result<Option<bool>> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            self.received = self.received.saturating_add(part.len());
            ensure!(self.received <= RESPONSE_LIMIT, "oversize lyrics answer");
            self.line.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            // The parser's message can quote the line, and the line can hold lyrics.
            let event = serde_json::from_slice::<Event>(&self.line)
                .map_err(|_| anyhow::anyhow!("cannot parse lyrics event"))?;
            self.line.clear();
            if let Event::Done { stale } = event {
                ensure!(self.answered, "no core lyrics source answered");
                let complete = SOURCES.iter().all(|source| self.seen.contains(source));
                return Ok(Some(stale && complete));
            }
            // A newer worker may know sources this build cannot credit yet.
            let Ok(Some((source, hits))) = event.into_reply() else {
                continue;
            };
            ensure!(self.seen.insert(source), "duplicate lyrics answer");
            // Empty trial replies neither complete the core lookup nor supply a sheet.
            // Passing them to gather would turn a core outage into a confirmed miss.
            if answers(source, !hits.is_empty()) {
                self.answered = true;
                replies
                    .send((source, hits))
                    .map_err(|_| anyhow::anyhow!("lyrics lookup cancelled"))?;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(event: Event) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&event).unwrap();
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn delivers_a_split_reply_before_the_last_chunk() {
        let mut stream = Stream::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            stream
                .push(&line(Event::reply("Unrecognized", vec![])), &tx)
                .unwrap()
                .is_none()
        );
        let first = line(Event::reply("Kugou", vec![]));
        for byte in first {
            assert!(stream.push(&[byte], &tx).unwrap().is_none());
        }
        assert_eq!(rx.try_recv().unwrap().0, "Kugou");
        let rest = [line(Event::reply("LrcLib", vec![])), line(Event::DONE)].concat();
        assert_eq!(stream.push(&rest, &tx).unwrap(), Some(false));
        assert_eq!(rx.try_recv().unwrap().0, "LrcLib");
    }

    #[test]
    fn a_failed_lookup_is_distinct_from_an_empty_answer() {
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(Stream::default().push(&line(Event::DONE), &tx).is_err());
        let mut stream = Stream::default();
        let batch = line(Event::reply("Kugou", vec![]));
        assert!(stream.push(&batch, &tx).unwrap().is_none());
        assert!(stream.push(&batch, &tx).is_err());
    }

    fn sheet(source: &'static str) -> LyricsHit {
        LyricsHit {
            source,
            title: "Synthetic".to_owned(),
            lyrics: music::Lyrics::Plain {
                text: "one".to_owned(),
                romanized: None,
            },
            ..LyricsHit::default()
        }
    }

    #[test]
    fn empty_optional_replies_alone_are_a_failure_and_are_never_passed_on() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut stream = Stream::default();
        let batch = [
            line(Event::reply("QQ Music", vec![])),
            line(Event::reply("Kuwo", vec![])),
            line(Event::DONE),
        ]
        .concat();
        assert!(stream.push(&batch, &tx).is_err());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_optional_sheet_answers_even_when_every_core_source_failed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut stream = Stream::default();
        let batch = [
            line(Event::reply("Kuwo", vec![])),
            line(Event::reply("QQ Music", vec![sheet("QQ Music")])),
            line(Event::DONE),
        ]
        .concat();
        assert_eq!(stream.push(&batch, &tx).unwrap(), Some(false));
        let found = rx.try_recv().unwrap();
        assert_eq!((found.0, found.1.len()), ("QQ Music", 1));
    }

    fn every_core_reply() -> Vec<u8> {
        SOURCES
            .iter()
            .flat_map(|source| line(Event::reply(source, vec![])))
            .collect()
    }

    #[test]
    fn a_complete_stale_answer_says_so() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let batch = [every_core_reply(), line(Event::Done { stale: true })].concat();
        assert_eq!(Stream::default().push(&batch, &tx).unwrap(), Some(true));
        let mut sources = Vec::new();
        while let Ok((source, _)) = rx.try_recv() {
            sources.push(source);
        }
        assert_eq!(sources, SOURCES);
    }

    #[test]
    fn a_partial_stale_answer_is_not_called_stale() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let batch = [
            line(Event::reply("Kugou", vec![])),
            line(Event::Done { stale: true }),
        ]
        .concat();
        assert_eq!(Stream::default().push(&batch, &tx).unwrap(), Some(false));
        assert_eq!(rx.try_recv().unwrap().0, "Kugou");
    }

    #[test]
    fn an_old_server_end_reads_as_fresh() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let batch = [every_core_reply(), b"{\"type\":\"done\"}\n".to_vec()].concat();
        assert_eq!(Stream::default().push(&batch, &tx).unwrap(), Some(false));
    }

    #[test]
    fn a_malformed_line_fails_without_quoting_it() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = Stream::default()
            .push(b"{\"type\":\"done\",\"stale\":\"secret words\"}\n", &tx)
            .unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }

    #[test]
    fn the_whole_response_is_bounded_but_earlier_replies_stay_delivered() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut stream = Stream::default();
        assert!(
            stream
                .push(&line(Event::reply("Kugou", vec![])), &tx)
                .unwrap()
                .is_none()
        );
        let filler = vec![b' '; RESPONSE_LIMIT / 2];
        assert!(stream.push(&filler, &tx).unwrap().is_none());
        assert!(stream.push(&filler, &tx).is_err());
        assert_eq!(rx.try_recv().unwrap().0, "Kugou");
    }
}
