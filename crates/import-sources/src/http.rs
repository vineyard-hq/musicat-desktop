//! The one way every reader here asks a service for something: paced, retried with backoff on
//! failures that pass, and turned into a typed error when the service keeps refusing.

use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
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
}

/// What a service answered: its status and its body as text. A success status says nothing
/// about the body, which every reader still checks for an error shape.
pub(crate) struct Answer {
    pub status: StatusCode,
    pub body: String,
}

impl Http {
    pub fn new(client: reqwest::Client, gap: Duration) -> Self {
        Self {
            client,
            gap,
            next: Mutex::new(Instant::now()),
            sent: AtomicU64::new(0),
        }
    }

    /// How many requests this client sent, retries included.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Sends a GET with `headers` and the generic agent.
    pub async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Answer, RetrieveError> {
        self.send(|| {
            headers
                .iter()
                .fold(self.client.get(url), |request, (name, value)| {
                    request.header(*name, *value)
                })
        })
        .await
    }

    /// Sends `body` as JSON in a POST with `headers` and the generic agent.
    pub async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &serde_json::Value,
    ) -> Result<Answer, RetrieveError> {
        let body = body.to_string();
        self.send(|| {
            headers
                .iter()
                .fold(self.client.post(url), |request, (name, value)| {
                    request.header(*name, *value)
                })
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.clone())
        })
        .await
    }

    /// Sends the request `build` makes until it is answered, waiting out failures that pass. A
    /// 429 with a short `Retry-After` is waited out too; a long one, or one that repeats, comes
    /// back as `RateLimited`. A service that keeps failing or cannot be reached is `Offline`.
    async fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Answer, RetrieveError> {
        let mut wait = FIRST_WAIT;
        for attempt in 1..=ATTEMPTS {
            self.pace().await;
            self.sent.fetch_add(1, Ordering::Relaxed);
            let last = attempt == ATTEMPTS;
            let response = match build()
                .header(header::USER_AGENT, AGENT)
                .timeout(TIMEOUT)
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!("import: a request failed on attempt {attempt}: {error}");
                    if last {
                        return Err(RetrieveError::Offline);
                    }
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                    continue;
                }
            };
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let after = retry_after(&response);
                log::warn!("import: throttled on attempt {attempt}, retry after {after:?}");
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
                log::warn!("import: the service answered {status} on attempt {attempt}");
                if last {
                    return Err(RetrieveError::Offline);
                }
                tokio::time::sleep(wait).await;
                wait *= 2;
                continue;
            }
            match read(response).await {
                Ok(body) => return Ok(Answer { status, body }),
                Err(error) => {
                    log::warn!("import: an answer broke off on attempt {attempt}: {error}");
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

/// Reads a body up to [`BODY_LIMIT`], unpacking it when a CDN sent it gzipped without saying so.
async fn read(mut response: reqwest::Response) -> Result<String, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > BODY_LIMIT {
            return Err("the answer is too large".to_owned());
        }
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .take(BODY_LIMIT as u64)
            .read_to_end(&mut unpacked)
            .map_err(|error| error.to_string())?;
        bytes = unpacked;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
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
