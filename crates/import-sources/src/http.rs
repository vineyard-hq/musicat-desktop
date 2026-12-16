//! The one way every reader here asks a service for something: paced, retried with backoff on
//! failures that pass, and turned into a typed error when the service keeps refusing.

use std::io::Read as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use music::import::RetrieveError;
use reqwest::{RequestBuilder, StatusCode, header};
use tokio::sync::Mutex;

/// The User-Agent every request carries. It names no app, project or person, and it is the one
/// agent that Spotify answers with its server-rendered page rather than an empty shell.
pub(crate) const AGENT: &str = "Mozilla/5.0";
/// How many times one request is sent before its failure is given back.
const ATTEMPTS: u32 = 4;
/// The wait after the first failure, doubled after each one that follows.
const FIRST_WAIT: Duration = Duration::from_millis(800);
/// The longest `Retry-After` waited out in place. A longer one is handed back to the caller as
/// [`RetrieveError::RateLimited`].
const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// How long one request may take, body included.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The largest answer read. A web player's script is the largest thing fetched, a few megabytes.
const BODY_LIMIT: usize = 24 * 1024 * 1024;

/// A shared HTTP client with a pace of its own: requests through one `Http` start at least
/// `gap` apart, however many tasks send them. The client keeps no cookies, so nothing carries
/// over from one import to the next.
pub(crate) struct Http {
    client: reqwest::Client,
    gap: Duration,
    next: Mutex<Instant>,
    /// Every request sent so far, retries included, for checks that hold a read to its budget.
    sent: AtomicU64,
    /// Answers every request in place of the network, in tests.
    #[cfg(test)]
    fake: Option<Fake>,
}

/// What a service answered: its status and its body as text. A success status says nothing
/// about the body, which every reader still checks for an error shape.
pub(crate) struct Answer {
    pub status: StatusCode,
    pub body: String,
}

/// One exchange as the retry loop sees it: the status, the wait a 429 asks for, and the body,
/// read only when the status is one a reader looks at.
pub(crate) struct Reply {
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
    pub body: Result<Vec<u8>, Cut>,
}

/// Why a body could not be read whole.
#[derive(Debug)]
pub(crate) enum Cut {
    /// The answer is larger than any the readers expect, so it is no answer they know.
    TooLarge,
    /// The connection broke off while the body came in.
    BrokeOff(String),
}

/// A request as a fake transport sees it.
#[cfg(test)]
pub(crate) struct Asked {
    pub url: String,
    pub body: Option<String>,
}

/// A transport that answers each request from a script: `Err` stands for a request that never
/// reached the service.
#[cfg(test)]
type Fake = Box<dyn Fn(&Asked) -> Result<Reply, ()> + Send + Sync>;

impl Http {
    pub fn new(client: reqwest::Client, gap: Duration) -> Self {
        Self {
            client,
            gap,
            next: Mutex::new(Instant::now()),
            sent: AtomicU64::new(0),
            #[cfg(test)]
            fake: None,
        }
    }

    /// A client whose every request is answered by `fake`, unpaced, for tests.
    #[cfg(test)]
    pub fn fake(fake: impl Fn(&Asked) -> Result<Reply, ()> + Send + Sync + 'static) -> Self {
        // the client is never used to send, but building one needs a crypto provider
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        Self {
            fake: Some(Box::new(fake)),
            ..Self::new(reqwest::Client::new(), Duration::ZERO)
        }
    }

    /// How many requests this client sent, retries included.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Sends a GET with `headers` and the generic agent.
    pub async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Answer, RetrieveError> {
        self.get_until(url, headers, None).await
    }

    /// Like [`Http::get`], sending nothing, the first attempt or a retry, once `stop` is set: the
    /// call then ends as `Offline`.
    pub async fn get_until(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: Option<&AtomicBool>,
    ) -> Result<Answer, RetrieveError> {
        self.send(
            || {
                headers
                    .iter()
                    .fold(self.client.get(url), |request, (name, value)| {
                        request.header(*name, *value)
                    })
            },
            stop,
        )
        .await
    }

    /// Sends `body` as JSON in a POST with `headers` and the generic agent, sending nothing once
    /// `stop` is set, as [`Http::get_until`] does.
    pub async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &serde_json::Value,
        stop: Option<&AtomicBool>,
    ) -> Result<Answer, RetrieveError> {
        let body = body.to_string();
        let build = || {
            headers
                .iter()
                .fold(self.client.post(url), |request, (name, value)| {
                    request.header(*name, *value)
                })
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.clone())
        };
        self.send(build, stop).await
    }

    /// Sends the request `build` makes until it is answered, waiting out failures that pass. A
    /// 429 with a short `Retry-After` is waited out too; a long one, or one that repeats, comes
    /// back as `RateLimited`. A service that keeps failing or cannot be reached is `Offline`, and
    /// an answer larger than any a reader expects is `Changed`. Logs name the host and the kind
    /// of path alone, since a search's query holds titles and artists. Once `stop` is set no
    /// attempt more is sent and the call ends as `Offline`.
    async fn send(
        &self,
        build: impl Fn() -> RequestBuilder,
        stop: Option<&AtomicBool>,
    ) -> Result<Answer, RetrieveError> {
        let mut wait = FIRST_WAIT;
        for attempt in 1..=ATTEMPTS {
            self.pace().await;
            if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(RetrieveError::Offline);
            }
            self.sent.fetch_add(1, Ordering::Relaxed);
            let last = attempt == ATTEMPTS;
            let request = build()
                .header(header::USER_AGENT, AGENT)
                .timeout(TIMEOUT)
                .build()
                .map_err(|_| RetrieveError::Changed)?;
            let place = place(request.url());
            let reply = match self.exchange(request).await {
                Ok(reply) => reply,
                Err(error) => {
                    log::warn!("import: a request to {place} failed on attempt {attempt}: {error}");
                    if last {
                        return Err(RetrieveError::Offline);
                    }
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                    continue;
                }
            };
            let status = reply.status;
            if status == StatusCode::TOO_MANY_REQUESTS {
                let after = reply.retry_after;
                log::warn!("import: {place} throttled on attempt {attempt}, retry after {after:?}");
                match after {
                    Some(after) if after > LONGEST_WAIT || last => {
                        return Err(RetrieveError::RateLimited {
                            retry_after: Some(after),
                        });
                    }
                    None if last => return Err(RetrieveError::RateLimited { retry_after: None }),
                    after => tokio::time::sleep(after.unwrap_or(wait).max(wait)).await,
                }
                wait *= 2;
                continue;
            }
            if status.is_server_error() {
                log::warn!("import: {place} answered {status} on attempt {attempt}");
                // a 503 may say when to come back: a long wait is handed back as a throttle is,
                // rather than asked again before it is over
                if let Some(after) = reply.retry_after.filter(|after| *after > LONGEST_WAIT) {
                    return Err(RetrieveError::RateLimited {
                        retry_after: Some(after),
                    });
                }
                if last {
                    return Err(RetrieveError::Offline);
                }
                tokio::time::sleep(reply.retry_after.unwrap_or(wait).max(wait)).await;
                wait *= 2;
                continue;
            }
            match reply.body.and_then(unpack) {
                Ok(body) => return Ok(Answer { status, body }),
                Err(Cut::TooLarge) => {
                    log::warn!("import: {place} answered with more than any answer holds");
                    return Err(RetrieveError::Changed);
                }
                Err(Cut::BrokeOff(error)) => {
                    log::warn!(
                        "import: an answer of {place} broke off on attempt {attempt}: {error}"
                    );
                    if last {
                        return Err(RetrieveError::Offline);
                    }
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                }
            }
        }
        Err(RetrieveError::Offline)
    }

    /// Sends `request` and reads what came back. The error is the transport's, with the address
    /// left out.
    async fn exchange(&self, request: reqwest::Request) -> Result<Reply, String> {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            let asked = Asked {
                url: request.url().to_string(),
                body: request
                    .body()
                    .and_then(reqwest::Body::as_bytes)
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
            };
            return fake(&asked).map_err(|()| "refused by the fake".to_owned());
        }
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|error| error.without_url().to_string())?;
        let status = response.status();
        let retry_after = retry_after(&response);
        let body = match status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            true => Ok(Vec::new()),
            false => read(response).await,
        };
        Ok(Reply {
            status,
            retry_after,
            body,
        })
    }

    /// Waits until this client's next request may start, and books the one after it.
    async fn pace(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }
}

/// Reads a body up to [`BODY_LIMIT`].
async fn read(mut response: reqwest::Response) -> Result<Vec<u8>, Cut> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Cut::BrokeOff(error.without_url().to_string()))?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > BODY_LIMIT {
            return Err(Cut::TooLarge);
        }
    }
    Ok(bytes)
}

/// A body as text, unpacked when a CDN sent it gzipped without saying so, every member of it
/// when it came as several gzip streams one after another. An unpacked body
/// larger than [`BODY_LIMIT`] is too large, never cut to a shorter one that may still parse.
fn unpack(bytes: Vec<u8>) -> Result<String, Cut> {
    let bytes = match bytes.starts_with(&[0x1f, 0x8b]) {
        true => {
            let mut unpacked = Vec::new();
            flate2::read::MultiGzDecoder::new(bytes.as_slice())
                .take(BODY_LIMIT as u64 + 1)
                .read_to_end(&mut unpacked)
                .map_err(|error| Cut::BrokeOff(error.to_string()))?;
            if unpacked.len() > BODY_LIMIT {
                return Err(Cut::TooLarge);
            }
            unpacked
        }
        false => bytes,
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Where a request went, for a log: the host and the first part of the path, never the rest of
/// the path or the query, which can hold an ISRC, a title or an artist.
fn place(url: &reqwest::Url) -> String {
    let kind = url
        .path_segments()
        .and_then(|mut parts| parts.next())
        .unwrap_or_default();
    format!("{}/{kind}", url.host_str().unwrap_or_default())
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
pub(crate) mod tests {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::Mutex as Plain;

    use super::*;

    /// A reply with `status` and `body`.
    pub(crate) fn reply(status: u16, body: &str) -> Result<Reply, ()> {
        Ok(Reply {
            status: StatusCode::from_u16(status).unwrap(),
            retry_after: None,
            body: Ok(body.as_bytes().to_vec()),
        })
    }

    /// A client answering from `replies` in turn, the last one again once they run out.
    fn scripted(replies: Vec<Result<Reply, ()>>) -> Http {
        let replies = Arc::new(Plain::new(replies.into_iter()));
        Http::fake(move |_| {
            replies
                .lock()
                .unwrap()
                .next()
                .unwrap_or_else(|| reply(500, ""))
        })
    }

    fn throttled(after: Option<u64>) -> Result<Reply, ()> {
        Ok(Reply {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: after.map(Duration::from_secs),
            body: Ok(Vec::new()),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_that_passes_is_retried_and_one_that_stays_is_offline() {
        let http = scripted(vec![Err(()), reply(503, ""), reply(200, "ok")]);
        let answer = http.get("https://example.com/a", &[]).await.unwrap();
        assert_eq!(answer.body, "ok");
        assert_eq!(http.sent(), 3);

        let http = scripted(vec![Err(()), Err(()), Err(()), Err(())]);
        let error = http.get("https://example.com/a", &[]).await.err();
        assert_eq!(error, Some(RetrieveError::Offline));
        assert_eq!(http.sent(), u64::from(ATTEMPTS));
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_retry_after_is_waited_out_and_a_long_one_handed_back() {
        let http = scripted(vec![throttled(Some(2)), reply(200, "ok")]);
        let start = tokio::time::Instant::now();
        let answer = http.get("https://example.com/a", &[]).await.unwrap();
        assert_eq!(answer.body, "ok");
        assert!(start.elapsed() >= Duration::from_secs(2));

        let http = scripted(vec![throttled(Some(3600))]);
        let error = http.get("https://example.com/a", &[]).await.err();
        assert_eq!(
            error,
            Some(RetrieveError::RateLimited {
                retry_after: Some(Duration::from_secs(3600))
            })
        );
        assert_eq!(http.sent(), 1);

        // a server error that names a long wait is handed back the same way, sent once
        let http = scripted(vec![Ok(Reply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some(Duration::from_secs(120)),
            body: Ok(Vec::new()),
        })]);
        let error = http.get("https://example.com/a", &[]).await.err();
        assert_eq!(
            error,
            Some(RetrieveError::RateLimited {
                retry_after: Some(Duration::from_secs(120))
            })
        );
        assert_eq!(http.sent(), 1);

        let http = scripted((0..ATTEMPTS).map(|_| throttled(None)).collect());
        let error = http.get("https://example.com/a", &[]).await.err();
        assert_eq!(
            error,
            Some(RetrieveError::RateLimited { retry_after: None })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_too_large_is_changed_and_never_retried() {
        let http = scripted(vec![Ok(Reply {
            status: StatusCode::OK,
            retry_after: None,
            body: Err(Cut::TooLarge),
        })]);
        let error = http.get("https://example.com/a", &[]).await.err();
        assert_eq!(error, Some(RetrieveError::Changed));
        assert_eq!(http.sent(), 1);
    }

    #[test]
    fn a_gzipped_body_past_the_limit_is_too_large_rather_than_cut() {
        let pack = |size: usize| {
            let mut packer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            packer.write_all(&vec![b'a'; size]).unwrap();
            packer.finish().unwrap()
        };
        assert_eq!(unpack(pack(10)).unwrap(), "a".repeat(10));
        // two members one after another, as a CDN may join them
        assert_eq!(unpack([pack(3), pack(2)].concat()).unwrap(), "a".repeat(5));
        assert_eq!(unpack(pack(BODY_LIMIT)).unwrap().len(), BODY_LIMIT);
        assert!(matches!(unpack(pack(BODY_LIMIT + 1)), Err(Cut::TooLarge)));
    }

    #[test]
    fn a_log_names_the_host_and_the_kind_of_path_alone() {
        let url =
            reqwest::Url::parse("https://api.deezer.com/search/track?q=artist:%22Daft%20Punk%22")
                .unwrap();
        assert_eq!(place(&url), "api.deezer.com/search");
        let url = reqwest::Url::parse("https://musicbrainz.org/ws/2/isrc/GBARL9300135").unwrap();
        assert_eq!(place(&url), "musicbrainz.org/ws");
    }
}
