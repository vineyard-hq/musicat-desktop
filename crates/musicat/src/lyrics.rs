use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use music::lyrics_wire::{
    Approval, ApprovalRequest, BACKGROUND_HEADER, Background, BackgroundRequest, CHECK_TIME, Event,
    HANDLE, ONLINE, RESPONSE_LIMIT, Report, Request, Revision, SOURCES, answers, valid_handle,
};
use music::{LyricsHit, LyricsProvider, LyricsQuery, Streamed, TrackKey};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderMap, IF_NONE_MATCH,
};
use reqwest::{Response, StatusCode};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::{NAME, SLUG, api::LookupAccount};

type Batch = (&'static str, Vec<LyricsHit>);
/// The whole budget of one lyrics report, connection included.
const REPORT_TIME: Duration = Duration::from_secs(10);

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

    /// Only the retired uploads are private. The browser account's public catalog
    /// shares their slug prefix, but is a separate provider.
    fn sole(&self, track: &TrackKey) -> bool {
        music::credentials::kind(track.provider) == SLUG
            && !(track.is_musicat_catalog() && crate::api::video_id(&track.id))
    }

    async fn search(&self, _query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        Ok(Vec::new())
    }
}

/// Lookups may use the current Musicat account. Reports remain anonymous.
pub struct OnlineLyrics {
    account: LookupAccount,
    endpoint: String,
    http: reqwest::Result<reqwest::Client>,
    /// Conditional checks read the exact bytes the tag was computed over, so this client never
    /// decompresses on its own.
    check: reqwest::Result<reqwest::Client>,
    /// Where voluntary lyrics reports go.
    reports: String,
    /// Reports travel on a client of their own, so they never queue behind or share a
    /// connection with a lookup, and are never retried, redirected or decompressed.
    report: reqwest::Result<reqwest::Client>,
}

/// Why a conditional check gave no usable answer.
enum Refusal {
    /// The handle, tag or body could not be trusted, or the check failed in transit. One
    /// ordinary lookup may replace it.
    Recover,
    /// The server answered 404: it no longer knows the handle. In the foreground this is one
    /// more reason to recover, in the background the one sign the handle is gone.
    Gone,
    /// The lookup was cancelled or the server refused this client. Asking again would be a
    /// second request it does not want.
    Stop(anyhow::Error),
}

impl OnlineLyrics {
    pub(super) fn for_account(account: LookupAccount) -> Self {
        Self {
            account,
            ..Self::new(identity::API)
        }
    }

    /// Standalone clients always use the guest allowance.
    pub fn new(api: &str) -> Self {
        let client = || {
            music::tls::preconfigure(reqwest::Client::builder())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
        };
        Self {
            endpoint: format!("{api}/lyrics"),
            account: LookupAccount::default(),
            http: client().build(),
            check: client().no_gzip().build(),
            reports: format!("{api}/lyrics/reports"),
            report: music::tls::preconfigure(reqwest::Client::builder())
                .connect_timeout(Duration::from_secs(5))
                .timeout(REPORT_TIME)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_gzip()
                .build(),
        }
    }

    async fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.account.token(&self.endpoint).await {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// One response may carry several independent answers. Only a Done event confirms the
    /// lookup completed. A dropped connection must not cache a failure as an empty answer.
    /// Returns whether the completed answer was a saved one the server marked stale, and, when
    /// `keep` is set, the revision a fresh complete answer with a handle can be checked by later.
    /// A `background` lookup is marked as such and, stale or not, needs a clean end.
    async fn receive(
        &self,
        query: &LyricsQuery,
        replies: UnboundedSender<Batch>,
        keep: bool,
        background: bool,
    ) -> Result<(bool, Option<Revision>)> {
        ensure!(!query.title.trim().is_empty(), "missing lyrics title");
        let client = self
            .http
            .as_ref()
            .map_err(|_| anyhow::anyhow!("cannot build lyrics client"))?;
        let request = Request::from(query);
        let mut post = client.post(&self.endpoint).json(&request);
        if background {
            post = post.header(BACKGROUND_HEADER, "1");
        }
        let mut response = self
            .authorize(post)
            .await
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("cannot fetch lyrics"))?;
        ensure!(
            response.status() == StatusCode::OK,
            "lyrics server returned {}",
            response.status()
        );
        // Only a body that is kept whole from its first byte can become a revision.
        let handle = keep.then(|| handle_of(response.headers())).flatten();
        let mut raw = handle.as_ref().map(|_| Vec::new());
        let mut stream = Stream::default();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("interrupted lyrics stream"))?
        {
            if let Some(kept) = &mut raw {
                ensure!(
                    kept.len() + chunk.len() <= RESPONSE_LIMIT,
                    "oversize lyrics answer"
                );
                kept.extend_from_slice(&chunk);
            }
            let end = stream.received + chunk.len();
            let Some(stale) = stream.push(&chunk, &replies)? else {
                continue;
            };
            ensure!(stream.received == end, "invalid lyrics stream ending");
            // Freshness needs a clean EOF within the existing request deadline. Stale answers
            // only start a retry cooldown and can be used as soon as Done arrives.
            if (keep && !stale) || background {
                ensure!(
                    matches!(response.chunk().await, Ok(None)),
                    "invalid lyrics stream ending"
                );
            }
            let revision = match (stale, handle, raw) {
                (false, Some(handle), Some(raw)) => {
                    Revision::new(request.fingerprint(), &handle, &raw)
                }
                _ => None,
            };
            return Ok((stale, revision));
        }
        anyhow::bail!("incomplete lyrics stream")
    }

    /// Ask whether `prior` is still the representation the server holds for `request`. Returns
    /// the revision to replay: `prior` itself after a matching 304, or the validated new one
    /// after a 200. Nothing from the response is trusted before it is validated whole. A
    /// `background` check is marked as such.
    async fn check(
        &self,
        request: &Request,
        prior: &Revision,
        background: bool,
    ) -> Result<Revision, Refusal> {
        let client = self.check.as_ref().map_err(|_| Refusal::Recover)?;
        let mut get = client
            .get(&self.endpoint)
            .header(HANDLE, prior.handle())
            .header(IF_NONE_MATCH, prior.etag())
            .header(ACCEPT_ENCODING, "identity")
            .timeout(CHECK_TIME);
        if background {
            get = get.header(BACKGROUND_HEADER, "1");
        }
        let response = self
            .authorize(get)
            .await
            .send()
            .await
            .map_err(|_| Refusal::Recover)?;
        let status = response.status();
        match status {
            StatusCode::NOT_MODIFIED => {
                let same = tag_of(response.headers()) == Some(prior.etag());
                let body = read_body(response).await.ok_or(Refusal::Recover)?;
                match same && body.is_empty() {
                    true => Ok(prior.clone()),
                    false => Err(Refusal::Recover),
                }
            }
            StatusCode::OK => {
                let headers = response.headers();
                if !single(headers, CONTENT_TYPE)
                    .and_then(|value| value.split(';').next())
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/x-ndjson"))
                {
                    return Err(Refusal::Recover);
                }
                let tag = tag_of(headers).map(str::to_owned).ok_or(Refusal::Recover)?;
                let body = read_body(response).await.ok_or(Refusal::Recover)?;
                let revision = Revision::new(request.fingerprint(), prior.handle(), &body)
                    .ok_or(Refusal::Recover)?;
                match revision.etag() == tag && revision.body().as_bytes() == body {
                    true => Ok(revision),
                    false => Err(Refusal::Recover),
                }
            }
            StatusCode::NOT_FOUND => Err(Refusal::Gone),
            StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::SERVICE_UNAVAILABLE => Err(Refusal::Stop(anyhow::anyhow!(
                "lyrics server returned {status}"
            ))),
            _ => Err(Refusal::Recover),
        }
    }
}

#[async_trait]
impl LyricsProvider for OnlineLyrics {
    fn name(&self) -> &'static str {
        ONLINE
    }

    /// A local replay or a 304 left the API no line to pin. Ask once by handle, without
    /// metadata or a validator. Only the original line digest can support the report.
    async fn replay_for_report(&self, prior: &Revision, candidate: music::lyrics_wire::Candidate) {
        let Ok(client) = &self.report else { return };
        if !prior.valid()
            || !prior.body().split_terminator('\n').any(|line| {
                music::lyrics_wire::Candidate::of_line(line.as_bytes(), candidate.index().into())
                    == Some(candidate)
            })
        {
            return;
        }
        if let Ok(response) = client
            .get(&self.endpoint)
            .header(HANDLE, prior.handle())
            .header(BACKGROUND_HEADER, "1")
            .header(ACCEPT_ENCODING, "identity")
            .timeout(CHECK_TIME)
            .send()
            .await
            && response.status() == StatusCode::OK
        {
            // Drain the bounded reply so all complete lines reach the relay. Never adopt it.
            let _ = read_body(response).await;
        }
    }

    async fn approvals(&self, request: ApprovalRequest) -> Result<Vec<Approval>> {
        let client = self
            .check
            .as_ref()
            .map_err(|_| anyhow::anyhow!("cannot build approval client"))?;
        let endpoint = format!("{}/approved", self.endpoint);
        // A warm play of an ordinary song never sends its identity to check for corrections.
        let index = client
            .get(&endpoint)
            .timeout(Duration::from_secs(1))
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        ensure!(
            index.status() == StatusCode::OK,
            "cannot read approval index"
        );
        let bytes = read_body(index)
            .await
            .ok_or_else(|| anyhow::anyhow!("incomplete approval index"))?;
        if !request.listed(&bytes)? {
            return Ok(Vec::new());
        }
        let response = client
            .post(&endpoint)
            .json(&request)
            // Leave time for audio verification inside the three-second display budget.
            .timeout(Duration::from_millis(1400))
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(Vec::new());
        }
        ensure!(
            response.status() == StatusCode::OK
                && single(response.headers(), CONTENT_TYPE)
                    .is_some_and(|s| s.split(';').next().is_some_and(|mime| mime
                        .trim()
                        .eq_ignore_ascii_case("application/x-ndjson"))),
            "cannot read approved lyrics"
        );
        let body = read_body(response)
            .await
            .ok_or_else(|| anyhow::anyhow!("incomplete approved lyrics"))?;
        Approval::read(&body)
    }

    /// Sends one voluntary lyrics report, once. Only a 204 counts as delivered: anything else,
    /// a redirect included, is a failure the listener may retry by hand with the same report.
    /// Errors never carry the report, the address or what the server said beyond its status.
    async fn report(&self, report: &Report) -> Result<()> {
        let client = self
            .report
            .as_ref()
            .map_err(|_| anyhow::anyhow!("cannot build lyrics report client"))?;
        let response = client
            .post(&self.reports)
            .json(report)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("cannot send lyrics report"))?;
        let status = response.status();
        ensure!(
            status == StatusCode::NO_CONTENT,
            "lyrics report returned {}",
            status.as_u16()
        );
        Ok(())
    }

    async fn search(&self, query: &LyricsQuery) -> Result<Vec<LyricsHit>> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.receive(query, tx, false, false).await?;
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
        let (stale, _) = self.receive(query, replies, false, false).await?;
        Ok(Streamed {
            hits: Vec::new(),
            stale,
        })
    }

    /// A held revision of this recording is checked with a conditional GET first. A 304 or a
    /// validated 200 replays a complete fresh lookup. A failed check can fall back to one
    /// ordinary lookup unless the server refused the request or asked the client to wait.
    async fn revalidate(
        &self,
        query: &LyricsQuery,
        replies: UnboundedSender<(&'static str, Vec<LyricsHit>)>,
        prior: Option<Revision>,
    ) -> Result<(Streamed, Option<Revision>)> {
        ensure!(!query.title.trim().is_empty(), "missing lyrics title");
        let request = Request::from(query);
        // A stored revision is trusted only once it is shown to be this recording and intact.
        if let Some(prior) = prior.filter(|prior| prior.matches(&request) && prior.valid()) {
            ensure!(!replies.is_closed(), "lyrics lookup cancelled");
            match self.check(&request, &prior, false).await {
                Ok(revision) => {
                    // Both status paths have already validated the whole body. Replaying the
                    // batches keeps the same source coverage and matching as a fresh lookup.
                    let end = Stream::default().push(revision.body().as_bytes(), &replies)?;
                    ensure!(end == Some(false), "incomplete lyrics revision");
                    return Ok((Streamed::default(), Some(revision)));
                }
                Err(Refusal::Stop(error)) => return Err(error),
                Err(Refusal::Recover | Refusal::Gone) => {
                    log::debug!("lyrics: conditional check unusable, asking once more");
                }
            }
        }
        ensure!(!replies.is_closed(), "lyrics lookup cancelled");
        let (stale, revision) = self.receive(query, replies, true, false).await?;
        Ok((
            Streamed {
                hits: Vec::new(),
                stale,
            },
            revision,
        ))
    }

    /// With `prior`, exactly one marked conditional GET for that held revision and nothing
    /// else: a matching 304 or a validated whole 200 is fresh, a 404 is gone, and anything else
    /// fails. Without it, exactly one marked discovery POST, collected whole. Neither retries,
    /// falls back or logs.
    async fn background(
        &self,
        query: &LyricsQuery,
        request: BackgroundRequest,
    ) -> Result<Background> {
        ensure!(!query.title.trim().is_empty(), "missing lyrics title");
        let BackgroundRequest::Check(prior) = request else {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (stale, revision) = self.receive(query, tx, true, true).await?;
            let mut replies = Vec::new();
            while let Ok(batch) = rx.try_recv() {
                replies.push(batch);
            }
            return Ok(Background::Discovery {
                stale,
                revision,
                replies,
            });
        };
        let request = Request::from(query);
        ensure!(
            prior.matches(&request) && prior.valid(),
            "held lyrics revision does not fit"
        );
        match self.check(&request, &prior, true).await {
            Ok(revision) => Ok(Background::Fresh(revision)),
            Err(Refusal::Gone) => Ok(Background::Gone),
            Err(Refusal::Stop(error)) => Err(error),
            Err(Refusal::Recover) => anyhow::bail!("lyrics check unusable"),
        }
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
            let line = std::mem::take(&mut self.line);
            if let Event::Done { stale } = event {
                ensure!(self.answered, "no core lyrics source answered");
                let complete = SOURCES.iter().all(|source| self.seen.contains(source));
                return Ok(Some(stale && complete));
            }
            // A newer worker may know sources this build cannot credit yet.
            // Each hit is bound to the exact bytes of its line, carriage return included,
            // before anything ranks or reshapes it.
            let exact = line.strip_suffix(b"\n").unwrap_or(&line);
            let Ok(Some((source, hits))) = event.into_received(exact) else {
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

/// The single valid opaque handle the response carries, if any.
fn handle_of(headers: &HeaderMap) -> Option<String> {
    let value = single(headers, HANDLE)?;
    valid_handle(value).then(|| value.to_owned())
}

/// The single entity tag the response carries, without a weak prefix. A list, a repeated header
/// or a malformed value is no tag, so it can never equal a held one.
fn tag_of(headers: &HeaderMap) -> Option<&str> {
    let value = single(headers, ETAG)?;
    Some(value.strip_prefix("W/").unwrap_or(value))
}

fn single(headers: &HeaderMap, name: impl reqwest::header::AsHeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    match values.next() {
        Some(_) => None,
        None => value.to_str().ok(),
    }
}

/// The whole identity-encoded body of a conditional answer, or `None` when it is encoded,
/// oversized or cut off.
async fn read_body(mut response: Response) -> Option<Vec<u8>> {
    let identity = response
        .headers()
        .get_all(CONTENT_ENCODING)
        .iter()
        .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"));
    let declared = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<usize>().ok())
        .unwrap_or(0);
    if !identity || declared > RESPONSE_LIMIT {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > RESPONSE_LIMIT {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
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

    mod conditional {
        use std::sync::{Arc, Mutex};

        use music::lyrics_wire::{Candidate, Issue};

        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::TcpListener;

        use super::*;

        const HANDLE_A: &str = "0123456789abcdef0123456789abcdef";
        const HANDLE_B: &str = "fedcba9876543210fedcba9876543210";

        struct Seen {
            method: String,
            path: String,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        }

        impl Seen {
            fn header(&self, name: &str) -> Option<&str> {
                self.headers
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.as_str())
            }
        }

        type Log = Arc<Mutex<Vec<Seen>>>;

        /// A loopback server that answers each request with `respond` and closes the
        /// connection, recording what it was asked. Nothing leaves the machine.
        async fn serve(
            respond: impl Fn(&Seen) -> Vec<u8> + Send + Sync + 'static,
        ) -> (String, Log) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let log: Log = Arc::default();
            let recorded = log.clone();
            let respond = Arc::new(respond);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let recorded = recorded.clone();
                    let respond = respond.clone();
                    tokio::spawn(async move {
                        let seen = read(&mut socket).await;
                        let reply = respond(&seen);
                        recorded.lock().unwrap().push(seen);
                        let _ = socket.write_all(&reply).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            (base, log)
        }

        async fn read(socket: &mut tokio::net::TcpStream) -> Seen {
            let mut reader = BufReader::new(socket);
            let mut first = String::new();
            reader.read_line(&mut first).await.unwrap();
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().unwrap_or_default().to_owned();
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let Some((name, value)) = line.trim_end().split_once(": ") else {
                    break;
                };
                headers.push((name.to_ascii_lowercase(), value.to_owned()));
            }
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            Seen {
                method,
                path,
                headers,
                body,
            }
        }

        fn http(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
            let mut out = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
            for (name, value) in headers {
                out.push_str(&format!("{name}: {value}\r\n"));
            }
            if !status.starts_with("304") {
                out.push_str("content-type: application/x-ndjson\r\n");
                out.push_str(&format!("content-length: {}\r\n", body.len()));
            }
            out.push_str("\r\n");
            [out.into_bytes(), body.to_vec()].concat()
        }

        #[tokio::test]
        async fn only_a_listed_approval_sends_the_public_asset_and_legacy_lookups_still_work() {
            let (base, seen) =
                serve(
                    |request| match (request.method.as_str(), request.path.as_str()) {
                        ("GET", "/lyrics/approved") => http("404 Not Found", &[], b""),
                        ("POST", "/lyrics") => discovery(None, Some("synthetic")),
                        _ => panic!("unexpected request"),
                    },
                )
                .await;
            let old = OnlineLyrics::new(&base);
            assert!(old.approvals(ApprovalRequest::new([1; 32])).await.is_err());
            assert_eq!(old.search(&query()).await.unwrap().len(), 1);
            assert!(seen.lock().unwrap()[0].body.is_empty());

            let (base, seen) = serve(|_| http("200 OK", &[], b"<html>unavailable</html>")).await;
            let broken = OnlineLyrics::new(&base);
            assert!(
                broken
                    .approvals(ApprovalRequest::new([1; 32]))
                    .await
                    .is_err()
            );
            assert_eq!(seen.lock().unwrap().len(), 1);

            let (base, seen) = serve(|request| match request.method.as_str() {
                "GET" => http("200 OK", &[], "01".repeat(32).as_bytes()),
                _ => http("204 No Content", &[], b""),
            })
            .await;
            let current = OnlineLyrics::new(&base);
            for asset in [[2; 32], [1; 32]] {
                assert!(
                    current
                        .approvals(ApprovalRequest::new(asset))
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests.iter().all(|r| r.header("authorization").is_none()
                && r.header("cookie").is_none()
                && r.path == "/lyrics/approved"));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&requests[2].body).unwrap(),
                serde_json::json!({"asset":"01".repeat(32)})
            );
        }

        fn query() -> LyricsQuery {
            LyricsQuery {
                title: "Synthetic Song".to_owned(),
                artist: "Synthetic Artist".to_owned(),
                duration: Duration::from_secs(200),
                ..LyricsQuery::default()
            }
        }

        /// A complete fresh body with its core replies in a non-canonical order. `words`
        /// gives LrcLib a sheet, so two bodies can differ.
        fn body(words: Option<&'static str>) -> Vec<u8> {
            let mut sources: Vec<&'static str> = SOURCES.to_vec();
            sources.reverse();
            let mut out = Vec::new();
            for source in sources {
                let hits = match (source, words) {
                    ("LrcLib", Some(words)) => vec![LyricsHit {
                        title: words.to_owned(),
                        ..sheet("LrcLib")
                    }],
                    _ => vec![],
                };
                out.extend(line(Event::reply(source, hits)));
            }
            out.extend(line(Event::DONE));
            out
        }

        fn revision(handle: &str, words: Option<&'static str>) -> Revision {
            let recording = Request::from(&query()).fingerprint();
            Revision::new(recording, handle, &body(words)).unwrap()
        }

        fn drain(rx: &mut mpsc::UnboundedReceiver<Batch>) -> Vec<Batch> {
            let mut batches = Vec::new();
            while let Ok(batch) = rx.try_recv() {
                batches.push(batch);
            }
            batches
        }

        fn titles(batches: &[Batch]) -> Vec<String> {
            batches
                .iter()
                .flat_map(|(_, hits)| hits.iter().map(|hit| hit.title.clone()))
                .collect()
        }

        /// What a POST answers: a fresh complete stream, with a handle unless `handle` is None.
        fn discovery(handle: Option<&str>, words: Option<&'static str>) -> Vec<u8> {
            let headers: Vec<_> = handle.map(|handle| (HANDLE, handle)).into_iter().collect();
            http("200 OK", &headers, &body(words))
        }

        #[tokio::test]
        async fn lookups_follow_the_live_session_but_reports_stay_anonymous() {
            use crate::api::ApiClient;

            let prior = revision(HANDLE_A, Some("held"));
            let tag = prior.etag().to_owned();
            let (base, log) = serve(move |seen| match seen.path.as_str() {
                "/lyrics/reports" => http("204 No Content", &[], b""),
                _ if seen.method == "GET" => http("304 Not Modified", &[("etag", &tag)], b""),
                _ => discovery(Some(HANDLE_A), Some("held")),
            })
            .await;
            let online = OnlineLyrics::new(&base);
            online.search(&query()).await.unwrap();
            let first = ApiClient::for_test(base.clone(), "first", false);
            online.account.attach(&first);
            online.search(&query()).await.unwrap();
            let (tx, _rx) = mpsc::unbounded_channel();
            online.revalidate(&query(), tx, Some(prior)).await.unwrap();
            online.report(&report()).await.unwrap();
            let second = ApiClient::for_test(base.clone(), "second", false);
            online.account.attach(&second);
            online.search(&query()).await.unwrap();
            online.account.clear();
            online.search(&query()).await.unwrap();
            online.account.attach(&first);
            first.mark_rejected();
            online.search(&query()).await.unwrap();
            let other = ApiClient::for_test(format!("{base}/other"), "other", false);
            online.account.attach(&other);
            online.search(&query()).await.unwrap();
            let log = log.lock().unwrap();
            assert_eq!(
                log.iter()
                    .map(|seen| seen.header("authorization"))
                    .collect::<Vec<_>>(),
                [
                    None,
                    Some("Bearer first"),
                    Some("Bearer first"),
                    None,
                    Some("Bearer second"),
                    None,
                    None,
                    None
                ]
            );
            assert_eq!(log[2].method, "GET");
        }

        #[tokio::test]
        async fn a_signed_lookup_never_follows_a_redirect() {
            let (target, redirected) = serve(|_| http("204 No Content", &[], b"")).await;
            let (base, log) =
                serve(move |_| http("307 Temporary Redirect", &[("location", &target)], b"")).await;
            let online = OnlineLyrics::new(&base);
            let client = crate::api::ApiClient::for_test(base, "fixture", false);
            online.account.attach(&client);
            assert!(online.search(&query()).await.is_err());
            assert_eq!(
                log.lock().unwrap()[0].header("authorization"),
                Some("Bearer fixture")
            );
            assert!(redirected.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn an_unchanged_sheet_is_confirmed_by_a_bodyless_304_and_replayed() {
            let prior = revision(HANDLE_A, Some("held"));
            let tag = prior.etag().to_owned();
            let (base, log) =
                serve(move |_| http("304 Not Modified", &[("etag", &tag)], b"")).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (streamed, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(prior.clone()))
                .await
                .unwrap();
            assert!(!streamed.stale);
            assert!(kept.unwrap().same_content(&prior));
            let batches = drain(&mut rx);
            let sources: Vec<_> = batches.iter().map(|(source, _)| *source).collect();
            assert_eq!(sources, SOURCES);
            assert_eq!(titles(&batches), ["held"]);

            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            let get = &log[0];
            assert_eq!((get.method.as_str(), get.path.as_str()), ("GET", "/lyrics"));
            assert_eq!(get.header(HANDLE), Some(HANDLE_A));
            assert_eq!(get.header("if-none-match"), Some(prior.etag()));
            assert_eq!(get.header("accept-encoding"), Some("identity"));
            assert!(get.header(BACKGROUND_HEADER).is_none());
            assert!(get.body.is_empty());
            // Neither the URL nor any header carries what the recording is.
            assert!(
                !get.headers
                    .iter()
                    .any(|(_, value)| value.contains("Synthetic"))
            );
        }

        #[tokio::test]
        async fn a_weak_304_counts_only_with_the_exact_tag() {
            let prior = revision(HANDLE_A, None);
            let weak = format!("W/{}", prior.etag());
            let (base, log) =
                serve(move |_| http("304 Not Modified", &[("etag", &weak)], b"")).await;
            let (tx, _rx) = mpsc::unbounded_channel();
            let (_, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(prior.clone()))
                .await
                .unwrap();
            assert!(kept.unwrap().same_content(&prior));
            assert_eq!(log.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_changed_sheet_arrives_whole_with_its_new_tag() {
            let prior = revision(HANDLE_A, Some("old"));
            let next = revision(HANDLE_A, Some("corrected"));
            let expected = next.clone();
            let (base, _) = serve(move |_| {
                http(
                    "200 OK",
                    &[("etag", expected.etag())],
                    expected.body().as_bytes(),
                )
            })
            .await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (streamed, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(prior))
                .await
                .unwrap();
            assert!(!streamed.stale);
            let kept = kept.unwrap();
            assert!(kept.same_content(&next));
            assert_eq!((kept.handle(), kept.etag()), (HANDLE_A, next.etag()));
            assert_eq!(titles(&drain(&mut rx)), ["corrected"]);
        }

        /// Each of these GET answers is untrustworthy. None of it reaches the caller, and one
        /// ordinary lookup replaces it.
        #[tokio::test]
        async fn an_untrustworthy_check_emits_nothing_and_asks_once_more() {
            let prior = revision(HANDLE_A, Some("held"));
            let next = revision(HANDLE_A, Some("changed"));
            let held = prior.etag().to_owned();
            let changed = next.etag().to_owned();
            let both = format!("{held}, {changed}");
            let wrong = [
                // A 304 naming another tag, a list, or none at all.
                http("304 Not Modified", &[("etag", &changed)], b""),
                http("304 Not Modified", &[("etag", &both)], b""),
                http("304 Not Modified", &[], b""),
                // A 200 whose tag is not the body's, or which has none.
                http("200 OK", &[("etag", &held)], next.body().as_bytes()),
                http("200 OK", &[], next.body().as_bytes()),
                // A 200 that is partial, trailed, encoded or reordered relative to the tag.
                http(
                    "200 OK",
                    &[("etag", &changed)],
                    &next.body().as_bytes()[..40],
                ),
                http(
                    "200 OK",
                    &[("etag", &changed)],
                    &[next.body().as_bytes(), &b"{\"type\":\"done\"}\n"[..]].concat(),
                ),
                http(
                    "200 OK",
                    &[("etag", &changed), ("content-encoding", "gzip")],
                    next.body().as_bytes(),
                ),
                http("200 OK", &[("etag", &changed)], &body(Some("changed"))),
                // An unknown or evicted handle, a server fault and a redirect.
                http("404 Not Found", &[], b""),
                http("500 Internal Server Error", &[], b""),
                http("302 Found", &[("location", "http://127.0.0.1:1/x")], b""),
            ];
            for (case, answer) in wrong.into_iter().enumerate() {
                let (base, log) = serve(move |seen| match seen.method.as_str() {
                    "GET" => answer.clone(),
                    _ => discovery(Some(HANDLE_B), Some("posted")),
                })
                .await;
                let (tx, mut rx) = mpsc::unbounded_channel();
                let (streamed, kept) = OnlineLyrics::new(&base)
                    .revalidate(&query(), tx, Some(prior.clone()))
                    .await
                    .unwrap();
                assert!(!streamed.stale, "case {case}");
                assert_eq!(titles(&drain(&mut rx)), ["posted"], "case {case}");
                let kept = kept.unwrap();
                assert_eq!(kept.handle(), HANDLE_B, "case {case}");
                let methods: Vec<_> = log
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|seen| seen.method.clone())
                    .collect();
                assert_eq!(methods, ["GET", "POST"], "case {case}");
            }
        }

        #[tokio::test]
        async fn a_refusal_or_a_cancelled_lookup_never_asks_twice() {
            let prior = revision(HANDLE_A, None);
            for status in [
                "403 Forbidden",
                "429 Too Many Requests",
                "503 Service Unavailable",
            ] {
                let (base, log) = serve(move |_| http(status, &[], b"")).await;
                let (tx, _rx) = mpsc::unbounded_channel();
                let error = OnlineLyrics::new(&base)
                    .revalidate(&query(), tx, Some(prior.clone()))
                    .await
                    .unwrap_err();
                let text = format!("{error:#}");
                assert!(!text.contains(HANDLE_A) && !text.contains(prior.etag()));
                assert!(!text.contains("127.0.0.1"));
                assert_eq!(log.lock().unwrap().len(), 1, "{status}");
            }

            let (base, log) = serve(|_| http("404 Not Found", &[], b"")).await;
            let (tx, rx) = mpsc::unbounded_channel();
            drop(rx);
            assert!(
                OnlineLyrics::new(&base)
                    .revalidate(&query(), tx, Some(prior.clone()))
                    .await
                    .is_err()
            );
            assert!(log.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_revision_of_another_recording_is_never_sent() {
            let other = LyricsQuery {
                title: "Another Song".to_owned(),
                ..query()
            };
            let recording = Request::from(&other).fingerprint();
            let foreign = Revision::new(recording, HANDLE_A, &body(None)).unwrap();
            let (base, log) = serve(|_| discovery(Some(HANDLE_B), None)).await;
            let (tx, _rx) = mpsc::unbounded_channel();
            let (_, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(foreign))
                .await
                .unwrap();
            assert_eq!(kept.unwrap().handle(), HANDLE_B);
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].method, "POST");
            assert!(log[0].header(HANDLE).is_none() && log[0].header("if-none-match").is_none());
        }

        #[tokio::test]
        async fn discovery_keeps_only_a_whole_fresh_stream_with_a_handle() {
            let expected = revision(HANDLE_B, Some("posted"));
            let stale = [
                &body(None)[..body(None).len() - 16],
                b"{\"type\":\"done\",\"stale\":true}\n",
            ]
            .concat();
            let cases = [
                (discovery(Some(HANDLE_B), Some("posted")), true),
                (discovery(None, Some("posted")), false),
                (discovery(Some("not-a-handle"), Some("posted")), false),
                (http("200 OK", &[(HANDLE, HANDLE_B)], &stale), false),
            ];
            for (case, (answer, keeps)) in cases.into_iter().enumerate() {
                let (base, _) = serve(move |_| answer.clone()).await;
                let (tx, mut rx) = mpsc::unbounded_channel();
                let (_, kept) = OnlineLyrics::new(&base)
                    .revalidate(&query(), tx, None)
                    .await
                    .unwrap();
                assert!(!drain(&mut rx).is_empty(), "case {case}");
                assert_eq!(kept.is_some(), keeps, "case {case}");
                if let Some(kept) = kept {
                    assert!(kept.same_content(&expected) && kept.etag() == expected.etag());
                }
            }
            let (base, _) = serve(|_| {
                http(
                    "200 OK",
                    &[(HANDLE, HANDLE_B)],
                    &[&body(Some("posted"))[..], b"trailing"].concat(),
                )
            })
            .await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            assert!(
                OnlineLyrics::new(&base)
                    .revalidate(&query(), tx, None)
                    .await
                    .is_err()
            );
            assert_eq!(titles(&drain(&mut rx)), ["posted"]);
        }

        #[tokio::test]
        async fn an_ordinary_stream_neither_checks_nor_keeps() {
            let (base, log) = serve(|_| discovery(Some(HANDLE_B), Some("posted"))).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let streamed = OnlineLyrics::new(&base)
                .search_stream(&query(), tx)
                .await
                .unwrap();
            assert!(!streamed.stale);
            assert_eq!(titles(&drain(&mut rx)), ["posted"]);
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].method, "POST");
            assert!(log[0].header(BACKGROUND_HEADER).is_none());
        }

        fn methods(log: &Log) -> Vec<String> {
            log.lock()
                .unwrap()
                .iter()
                .map(|seen| seen.method.clone())
                .collect()
        }

        /// Every request was marked as background work and none named the recording outside
        /// a POST body.
        fn all_marked(log: &Log) {
            for seen in log.lock().unwrap().iter() {
                assert_eq!(seen.header(BACKGROUND_HEADER), Some("1"));
                assert!(seen.header("authorization").is_none());
                assert!(seen.header("cookie").is_none());
                assert!(!seen.path.contains("Synthetic"));
                assert!(!seen.headers.iter().any(|(_, v)| v.contains("Synthetic")));
            }
        }

        #[tokio::test]
        async fn a_background_304_is_fresh_after_one_marked_get() {
            let prior = revision(HANDLE_A, Some("held"));
            let tag = prior.etag().to_owned();
            let (base, log) =
                serve(move |_| http("304 Not Modified", &[("etag", &tag)], b"")).await;
            let answer = OnlineLyrics::new(&base)
                .background(&query(), BackgroundRequest::Check(prior.clone()))
                .await
                .unwrap();
            let Background::Fresh(kept) = answer else {
                panic!("expected fresh");
            };
            assert!(kept.same_content(&prior));
            assert_eq!(methods(&log), ["GET"]);
            all_marked(&log);
            let log = log.lock().unwrap();
            assert_eq!(log[0].header(HANDLE), Some(HANDLE_A));
            assert_eq!(log[0].header("if-none-match"), Some(prior.etag()));
            assert!(log[0].body.is_empty());
        }

        #[tokio::test]
        async fn a_background_200_is_the_validated_new_revision() {
            let prior = revision(HANDLE_A, Some("old"));
            let next = revision(HANDLE_A, Some("corrected"));
            let expected = next.clone();
            let (base, log) = serve(move |_| {
                http(
                    "200 OK",
                    &[("etag", expected.etag())],
                    expected.body().as_bytes(),
                )
            })
            .await;
            let answer = OnlineLyrics::new(&base)
                .background(&query(), BackgroundRequest::Check(prior))
                .await
                .unwrap();
            let Background::Fresh(kept) = answer else {
                panic!("expected fresh");
            };
            assert!(kept.same_content(&next));
            assert_eq!(kept.hits().unwrap()[0].title, "corrected");
            assert_eq!(methods(&log), ["GET"]);
            all_marked(&log);
        }

        #[tokio::test]
        async fn only_a_404_says_a_background_handle_is_gone() {
            let prior = revision(HANDLE_A, None);
            let (base, log) = serve(|seen| match seen.method.as_str() {
                "GET" => http("404 Not Found", &[], b""),
                _ => discovery(Some(HANDLE_B), Some("posted")),
            })
            .await;
            let answer = OnlineLyrics::new(&base)
                .background(&query(), BackgroundRequest::Check(prior))
                .await
                .unwrap();
            assert!(matches!(answer, Background::Gone));
            // A gone handle is reported, never recovered here with a metadata POST.
            assert_eq!(methods(&log), ["GET"]);
            all_marked(&log);
        }

        /// Malformed, mismatched, refused, overloaded and failed checks are errors. None falls
        /// back to a POST and none leaks the handle, the tag or the server in its message.
        #[tokio::test]
        async fn a_failed_background_check_never_falls_back_or_leaks() {
            let prior = revision(HANDLE_A, Some("held"));
            let next = revision(HANDLE_A, Some("changed"));
            let held = prior.etag().to_owned();
            let changed = next.etag().to_owned();
            let wrong = [
                http("304 Not Modified", &[("etag", &changed)], b""),
                http("304 Not Modified", &[], b""),
                http("200 OK", &[("etag", &held)], next.body().as_bytes()),
                http(
                    "200 OK",
                    &[("etag", &changed)],
                    &next.body().as_bytes()[..40],
                ),
                http(
                    "200 OK",
                    &[("etag", &changed), ("content-encoding", "gzip")],
                    next.body().as_bytes(),
                ),
                http("200 OK", &[("etag", &changed)], b"{not json}\n"),
                http("302 Found", &[("location", "http://127.0.0.1:1/x")], b""),
                http("403 Forbidden", &[], b""),
                http("410 Gone", &[], b""),
                http("429 Too Many Requests", &[], b""),
                http("500 Internal Server Error", &[], b""),
                http("503 Service Unavailable", &[], b""),
            ];
            for (case, answer) in wrong.into_iter().enumerate() {
                let (base, log) = serve(move |seen| match seen.method.as_str() {
                    "GET" => answer.clone(),
                    _ => discovery(Some(HANDLE_B), Some("posted")),
                })
                .await;
                let error = OnlineLyrics::new(&base)
                    .background(&query(), BackgroundRequest::Check(prior.clone()))
                    .await
                    .unwrap_err();
                let text = format!("{error:#}");
                for secret in [
                    HANDLE_A,
                    held.as_str(),
                    changed.as_str(),
                    "127.0.0.1",
                    "held",
                ] {
                    assert!(!text.contains(secret), "case {case}");
                }
                assert_eq!(methods(&log), ["GET"], "case {case}");
                all_marked(&log);
            }
        }

        #[tokio::test]
        async fn a_background_prior_that_does_not_fit_is_never_sent() {
            let other = LyricsQuery {
                title: "Another Song".to_owned(),
                ..query()
            };
            let foreign =
                Revision::new(Request::from(&other).fingerprint(), HANDLE_A, &body(None)).unwrap();
            let (base, log) = serve(|_| discovery(Some(HANDLE_B), None)).await;
            let online = OnlineLyrics::new(&base);
            assert!(
                online
                    .background(&query(), BackgroundRequest::Check(foreign))
                    .await
                    .is_err()
            );
            let untitled = LyricsQuery {
                title: " ".to_owned(),
                ..query()
            };
            assert!(
                online
                    .background(&untitled, BackgroundRequest::Backfill)
                    .await
                    .is_err()
            );
            assert!(log.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn background_discovery_is_one_marked_post_collected_whole() {
            let expected = revision(HANDLE_B, Some("posted"));
            let (base, log) = serve(|_| discovery(Some(HANDLE_B), Some("posted"))).await;
            let answer = OnlineLyrics::new(&base)
                .background(&query(), BackgroundRequest::Backfill)
                .await
                .unwrap();
            let Background::Discovery {
                stale,
                revision,
                replies,
            } = answer
            else {
                panic!("expected discovery");
            };
            assert!(!stale);
            assert!(revision.unwrap().same_content(&expected));
            assert_eq!(titles(&replies), ["posted"]);
            let mut sources: Vec<_> = replies.iter().map(|(source, _)| *source).collect();
            sources.sort_unstable();
            let mut core = SOURCES.to_vec();
            core.sort_unstable();
            assert_eq!(sources, core);
            assert_eq!(methods(&log), ["POST"]);
            all_marked(&log);
            let log = log.lock().unwrap();
            assert!(log[0].header(HANDLE).is_none() && log[0].header("if-none-match").is_none());
        }

        /// A server without handles, or one answering from a saved lookup, still backfills a
        /// download. Neither answer yields a revision.
        #[tokio::test]
        async fn background_discovery_backfills_from_legacy_and_stale_servers() {
            let stale = [
                &body(Some("saved"))[..body(Some("saved")).len() - 16],
                b"{\"type\":\"done\",\"stale\":true}\n",
            ]
            .concat();
            let cases = [
                (discovery(None, Some("legacy")), false, "legacy"),
                (http("200 OK", &[(HANDLE, HANDLE_B)], &stale), true, "saved"),
            ];
            for (answer, expect_stale, title) in cases {
                let (base, log) = serve(move |_| answer.clone()).await;
                let answer = OnlineLyrics::new(&base)
                    .background(&query(), BackgroundRequest::Backfill)
                    .await
                    .unwrap();
                let Background::Discovery {
                    stale,
                    revision,
                    replies,
                } = answer
                else {
                    panic!("expected discovery");
                };
                assert_eq!(stale, expect_stale, "{title}");
                assert!(revision.is_none(), "{title}");
                assert_eq!(titles(&replies), [title]);
                assert_eq!(methods(&log), ["POST"]);
                all_marked(&log);
            }
        }

        /// Discovery succeeds only after a clean end, whether fresh or stale, and an overloaded
        /// or refusing server is a single failed request.
        #[tokio::test]
        async fn background_discovery_fails_on_any_unclean_or_refused_answer() {
            let fresh = body(Some("posted"));
            let stale = [
                &fresh[..fresh.len() - 16],
                b"{\"type\":\"done\",\"stale\":true}\n",
            ]
            .concat();
            let cases = [
                http(
                    "200 OK",
                    &[(HANDLE, HANDLE_B)],
                    &[&fresh[..], b"trailing"].concat(),
                ),
                http("200 OK", &[], &[&stale[..], b"trailing"].concat()),
                http("200 OK", &[], &fresh[..fresh.len() - 16]),
                http("200 OK", &[], b"{\"type\":\"done\"}\n"),
                http("200 OK", &[], b"{broken\n"),
                http("503 Service Unavailable", &[], b""),
                http("429 Too Many Requests", &[], b""),
                http("302 Found", &[("location", "http://127.0.0.1:1/x")], b""),
            ];
            for (case, answer) in cases.into_iter().enumerate() {
                let (base, log) = serve(move |_| answer.clone()).await;
                let error = OnlineLyrics::new(&base)
                    .background(&query(), BackgroundRequest::Backfill)
                    .await
                    .unwrap_err();
                let text = format!("{error:#}");
                assert!(
                    !text.contains("posted") && !text.contains("127.0.0.1"),
                    "case {case}"
                );
                assert_eq!(methods(&log), ["POST"], "case {case}");
                all_marked(&log);
            }
        }

        #[tokio::test]
        async fn sources_without_revisions_refuse_background_work_offline() {
            assert!(
                MusicatLyrics::new()
                    .background(&query(), BackgroundRequest::Backfill)
                    .await
                    .is_err()
            );
        }

        /// A body whose Kugou reply always holds the same sheet and whose LrcLib reply holds
        /// two sheets titled after `words`, each line ending with `end`.
        fn paired(words: &'static str, end: &str) -> (Vec<u8>, Vec<Vec<u8>>) {
            let mut lines = Vec::new();
            for &source in SOURCES.iter().rev() {
                let hits = match source {
                    "Kugou" => vec![sheet("Kugou")],
                    "LrcLib" => vec![
                        LyricsHit {
                            title: format!("{words} one"),
                            ..sheet("LrcLib")
                        },
                        LyricsHit {
                            title: format!("{words} two"),
                            ..sheet("LrcLib")
                        },
                    ],
                    _ => vec![],
                };
                lines.push(serde_json::to_vec(&Event::reply(source, hits)).unwrap());
            }
            let mut out = Vec::new();
            for exact in &lines {
                out.extend_from_slice(exact);
                out.extend_from_slice(end.as_bytes());
            }
            out.extend_from_slice(b"{\"type\":\"done\"}");
            out.extend_from_slice(end.as_bytes());
            (out, lines)
        }

        /// Each hit's candidate as `(source, title, candidate)`, in arrival order.
        fn bound(batches: &[Batch]) -> Vec<(&'static str, String, Option<Candidate>)> {
            batches
                .iter()
                .flat_map(|(source, hits)| {
                    hits.iter()
                        .map(|hit| (*source, hit.title.clone(), hit.candidate))
                })
                .collect()
        }

        /// What each hit of `lines`, the exact reply lines without their ends, must carry.
        fn expected(
            lines: &[Vec<u8>],
            words: &str,
        ) -> Vec<(&'static str, String, Option<Candidate>)> {
            let at = |source: &str| SOURCES.iter().rev().position(|s| *s == source).unwrap();
            let kugou = &lines[at("Kugou")];
            let lrclib = &lines[at("LrcLib")];
            let mut all = vec![
                (
                    "Kugou",
                    "Synthetic".to_owned(),
                    Candidate::of_line(kugou, 0),
                ),
                (
                    "LrcLib",
                    format!("{words} one"),
                    Candidate::of_line(lrclib, 0),
                ),
                (
                    "LrcLib",
                    format!("{words} two"),
                    Candidate::of_line(lrclib, 1),
                ),
            ];
            all.sort_by_key(|(source, ..)| at(source));
            all
        }

        /// A versioned answer binds each hit to its exact line and place, and the kept
        /// revision and its replay after a 304 bind them identically.
        #[tokio::test]
        async fn every_server_hit_is_bound_to_its_exact_line_and_place() {
            let (body, lines) = paired("posted", "\n");
            let answer = http("200 OK", &[(HANDLE, HANDLE_B)], &body);
            let (base, _) = serve(move |_| answer.clone()).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (_, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, None)
                .await
                .unwrap();
            let received = bound(&drain(&mut rx));
            assert_eq!(received, expected(&lines, "posted"));
            assert!(received.iter().all(|(.., candidate)| candidate.is_some()));
            // the two sheets of one line share its digest but not their place
            assert_eq!(
                received[0].2.unwrap().revision(),
                received[1].2.unwrap().revision()
            );
            assert_ne!(received[0].2, received[1].2);

            let kept = kept.unwrap();
            let mut stored: Vec<_> = kept
                .hits()
                .unwrap()
                .into_iter()
                .map(|hit| (hit.source, hit.title, hit.candidate))
                .collect();
            let mut sorted = received.clone();
            stored.sort_by(|a, b| a.1.cmp(&b.1));
            sorted.sort_by(|a, b| a.1.cmp(&b.1));
            assert_eq!(stored, sorted);

            let tag = kept.etag().to_owned();
            let (base, _) = serve(move |_| http("304 Not Modified", &[("etag", &tag)], b"")).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(kept))
                .await
                .unwrap();
            let mut replayed = bound(&drain(&mut rx));
            replayed.sort_by(|a, b| a.1.cmp(&b.1));
            assert_eq!(replayed, sorted);
        }

        /// An early server answered without a handle, possibly with CRLF line ends. Its hits
        /// are still bound, with the carriage return counted as part of each line.
        #[tokio::test]
        async fn an_early_legacy_answer_binds_its_carriage_returns_too() {
            let (body, lines) = paired("legacy", "\r\n");
            let answer = http("200 OK", &[], &body);
            let (base, _) = serve(move |_| answer.clone()).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (_, kept) = OnlineLyrics::new(&base)
                .revalidate(&query(), tx, None)
                .await
                .unwrap();
            assert!(kept.is_none());
            let with_cr: Vec<Vec<u8>> = lines
                .iter()
                .map(|line| [line.as_slice(), b"\r"].concat())
                .collect();
            let received = bound(&drain(&mut rx));
            assert_eq!(received, expected(&with_cr, "legacy"));
            assert_ne!(received, expected(&lines, "legacy"));
        }

        /// A later answer that changed one reply binds that reply's hits anew and leaves the
        /// unchanged reply's candidate exactly as it was.
        #[tokio::test]
        async fn a_changed_later_reply_binds_only_its_own_hits_anew() {
            let recording = Request::from(&query()).fingerprint();
            let (old, _) = paired("old", "\n");
            let prior = Revision::new(recording, HANDLE_A, &old).unwrap();
            let (new, lines) = paired("corrected", "\n");
            let next = Revision::new(recording, HANDLE_A, &new).unwrap();
            let sent = next.clone();
            let (base, _) =
                serve(move |_| http("200 OK", &[("etag", sent.etag())], sent.body().as_bytes()))
                    .await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            OnlineLyrics::new(&base)
                .revalidate(&query(), tx, Some(prior.clone()))
                .await
                .unwrap();
            let mut received = bound(&drain(&mut rx));
            let mut want = expected(&lines, "corrected");
            received.sort_by(|a, b| a.1.cmp(&b.1));
            want.sort_by(|a, b| a.1.cmp(&b.1));
            assert_eq!(received, want);

            let before = prior.hits().unwrap();
            let after = next.hits().unwrap();
            let kugou = |hits: &[LyricsHit]| {
                hits.iter()
                    .find(|hit| hit.source == "Kugou")
                    .unwrap()
                    .candidate
            };
            assert_eq!(kugou(&before), kugou(&after));
            let lrclib = |hits: &[LyricsHit]| -> Vec<_> {
                hits.iter()
                    .filter(|hit| hit.source == "LrcLib")
                    .map(|hit| hit.candidate.unwrap())
                    .collect()
            };
            assert_ne!(lrclib(&before)[0].revision(), lrclib(&after)[0].revision());
            assert_eq!(lrclib(&after)[1].index(), 1);
        }

        fn report() -> Report {
            let candidate = Candidate::of_line(b"{\"type\":\"reply\"}", 3).unwrap();
            Report::new(
                candidate,
                [0x5a; 32],
                [0xc3; 32],
                Issue::WrongWords,
                music::lyrics_wire::ShownTiming::Plain,
                Duration::from_millis(42_000),
                -300,
            )
            .unwrap()
        }

        #[tokio::test]
        async fn only_a_held_line_can_prompt_one_anonymous_report_replay() {
            let prior = revision(HANDLE_A, Some("held"));
            let candidate = prior.hits().unwrap().remove(0).candidate.unwrap();
            let (base, log) = serve(|_| http("404 Not Found", &[], b"")).await;
            let online = OnlineLyrics::new(&base);
            let client = crate::api::ApiClient::for_test(base, "fixture", false);
            online.account.attach(&client);
            online
                .replay_for_report(&prior, Candidate::of_line(b"foreign", 0).unwrap())
                .await;
            assert!(log.lock().unwrap().is_empty());
            online.replay_for_report(&prior, candidate).await;
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            let get = &log[0];
            assert_eq!((get.method.as_str(), get.path.as_str()), ("GET", "/lyrics"));
            assert_eq!(get.header(HANDLE), Some(HANDLE_A));
            assert_eq!(get.header(BACKGROUND_HEADER), Some("1"));
            assert!(get.body.is_empty());
            for absent in ["cookie", "authorization", "if-none-match"] {
                assert!(get.header(absent).is_none());
            }
        }

        #[tokio::test]
        async fn a_report_is_one_bare_post_and_only_a_204_delivers_it() {
            let (base, log) = serve(|_| http("204 No Content", &[], b"")).await;
            OnlineLyrics::new(&base).report(&report()).await.unwrap();
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            let post = &log[0];
            assert_eq!(
                (post.method.as_str(), post.path.as_str()),
                ("POST", "/lyrics/reports")
            );
            assert_eq!(post.body, serde_json::to_vec(&report()).unwrap());
            assert_eq!(post.header("content-type"), Some("application/json"));
            for absent in ["cookie", "authorization", BACKGROUND_HEADER, HANDLE] {
                assert!(post.header(absent).is_none(), "{absent}");
            }
        }

        /// Anything but a 204 fails after exactly one request, never following a redirect or
        /// retrying, and the error names neither the report nor the server.
        #[tokio::test]
        async fn a_report_answered_otherwise_fails_once_without_leaking() {
            let answers = [
                "200 OK",
                "202 Accepted",
                "400 Bad Request",
                "429 Too Many Requests",
                "500 Internal Server Error",
                "503 Service Unavailable",
            ];
            for status in answers {
                let (base, log) = serve(move |_| http(status, &[], b"secret words")).await;
                let error = OnlineLyrics::new(&base)
                    .report(&report())
                    .await
                    .unwrap_err();
                let text = format!("{error:#}");
                for secret in ["5a5a", "c3c3", "127.0.0.1", "secret", "reports"] {
                    assert!(!text.contains(secret), "{status}: {text}");
                }
                assert_eq!(methods(&log), ["POST"], "{status}");
            }
            let (base, log) = serve(|seen| match seen.path.as_str() {
                "/lyrics/reports" => http("307 Temporary Redirect", &[("location", "/moved")], b""),
                _ => http("204 No Content", &[], b""),
            })
            .await;
            assert!(OnlineLyrics::new(&base).report(&report()).await.is_err());
            assert_eq!(methods(&log), ["POST"]);

            // nothing listens here, so the send itself fails, quietly
            let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", closed.local_addr().unwrap().port());
            drop(closed);
            let text = format!(
                "{:#}",
                OnlineLyrics::new(&base)
                    .report(&report())
                    .await
                    .unwrap_err()
            );
            assert!(!text.contains("127.0.0.1") && !text.contains("5a5a"));
        }
    }
}
