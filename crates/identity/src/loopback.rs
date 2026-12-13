//! The temporary listener the browser comes back to: bound to 127.0.0.1 on a free port for one
//! attempt, and closed as soon as the attempt settles.

use std::net::Ipv4Addr;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use reqwest::Url;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::{Pages, Problem};

/// The path the browser is sent back to.
pub(crate) const PATH: &str = "/callback";
/// How long one connection may take to send its request.
const REQUEST_WAIT: Duration = Duration::from_secs(10);
/// The most of a request that is read. A callback is one line and a few headers.
const REQUEST_LIMIT: u64 = 16 * 1024;

/// A listener on a free loopback port, waiting for this attempt's callback.
pub(crate) struct Listener {
    listener: TcpListener,
    redirect_uri: String,
}

/// What one request to the listener turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// Not this attempt's callback: a favicon, a stray request, or a callback whose state is not
    /// the one this attempt sent.
    Stray,
    /// The authorization code to exchange.
    Code(String),
    /// ZITADEL sent the browser back with an error, such as `access_denied`.
    Error {
        error: String,
        description: Option<String>,
    },
}

impl Listener {
    pub(crate) async fn bind() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("cannot listen for the browser on 127.0.0.1")?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}{PATH}"),
        })
    }

    /// `http://127.0.0.1:<port>/callback`, the address ZITADEL sends the browser back to.
    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Waits for the callback carrying `state` and answers the browser with one of `pages`.
    /// Anything else that reaches the port is answered and ignored, so a stray request never
    /// ends the attempt.
    pub(crate) async fn code(&self, state: &str, issuer: &str, pages: &Pages) -> Result<String> {
        loop {
            let (mut socket, _) = self
                .listener
                .accept()
                .await
                .context("cannot accept the browser's callback")?;
            let line = match tokio::time::timeout(REQUEST_WAIT, request_line(&mut socket)).await {
                Ok(Ok(line)) => line,
                _ => continue,
            };
            match arrival(&line, state, issuer) {
                Arrival::Stray => respond(&mut socket, "404 Not Found", None).await,
                Arrival::Code(code) => {
                    respond(&mut socket, "200 OK", Some(&pages.done)).await;
                    return Ok(code);
                }
                Arrival::Error { error, description } => {
                    respond(&mut socket, "200 OK", Some(&pages.failed)).await;
                    let problem = match error.as_str() {
                        "access_denied" => Problem::Declined,
                        _ => Problem::Refused,
                    };
                    let said = match description {
                        Some(description) => format!("ZITADEL answered {error}: {description}"),
                        None => format!("ZITADEL answered {error}"),
                    };
                    return Err(anyhow!(said).context(problem));
                }
            }
        }
    }
}

/// Reads a request's head and returns its first line. The rest is read too, so the socket
/// closes cleanly rather than resetting the browser's connection over unread bytes.
async fn request_line(socket: &mut TcpStream) -> Result<String> {
    let mut reader = BufReader::new(socket).take(REQUEST_LIMIT);
    let mut first = String::new();
    reader.read_line(&mut first).await?;
    let mut header = String::new();
    loop {
        header.clear();
        let read = reader.read_line(&mut header).await?;
        if read == 0 || header == "\r\n" || header == "\n" {
            return Ok(first);
        }
    }
}

/// Reads a request line as this attempt's callback. It must be a `GET` of the callback path
/// carrying exactly one `state`, equal to the one sent, and, when ZITADEL names itself with
/// `iss` (RFC 9207), naming the expected issuer.
pub(crate) fn arrival(line: &str, state: &str, issuer: &str) -> Arrival {
    let mut parts = line.split_ascii_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Arrival::Stray;
    };
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Arrival::Stray;
    };
    if url.path() != PATH {
        return Arrival::Stray;
    }
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let all = |key: &str| -> Vec<&str> {
        pairs
            .iter()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    if all("state") != [state] {
        return Arrival::Stray;
    }
    match all("iss").as_slice() {
        [] => {}
        [named] if *named == issuer => {}
        _ => return Arrival::Stray,
    }
    if let [error] = all("error").as_slice() {
        return Arrival::Error {
            error: (*error).to_owned(),
            description: all("error_description")
                .first()
                .map(|said| (*said).to_owned()),
        };
    }
    match all("code").as_slice() {
        [code] if !code.is_empty() => Arrival::Code((*code).to_owned()),
        _ => Arrival::Stray,
    }
}

/// Answers the browser and closes the connection. A page that cannot be written changes
/// nothing, since the attempt's outcome is decided already.
async fn respond(socket: &mut TcpStream, status: &str, page: Option<&str>) {
    let body = page.map(html).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let written = async {
        socket.write_all(head.as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
        socket.shutdown().await
    };
    if let Err(error) = written.await {
        log::debug!("identity: cannot answer the browser: {error}");
    }
}

/// The page the browser shows once it is back: one line telling the person where to go next.
fn html(message: &str) -> String {
    let message = escape(message);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Musicat</title>\
         <meta name=\"viewport\" content=\"width=device-width\"></head>\
         <body style=\"font-family:system-ui,sans-serif;display:grid;place-items:center;\
         min-height:90vh;margin:0\"><p>{message}</p></body></html>"
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::{Arrival, arrival};

    const ISSUER: &str = "https://auth.example/application/o/musicat/";

    fn line(query: &str) -> String {
        format!("GET /callback?{query} HTTP/1.1\r\n")
    }

    #[test]
    fn only_this_attempts_state_is_accepted() {
        assert_eq!(
            arrival(&line("code=abc&state=s1"), "s1", ISSUER),
            Arrival::Code("abc".to_owned())
        );
        // another attempt's state, a missing one, and a doubled one are all ignored
        for query in [
            "code=abc&state=s2",
            "code=abc",
            "code=abc&state=s1&state=s1",
        ] {
            assert_eq!(
                arrival(&line(query), "s1", ISSUER),
                Arrival::Stray,
                "{query}"
            );
        }
    }

    #[test]
    fn a_named_issuer_must_be_the_expected_one() {
        let named = format!(
            "code=abc&state=s1&iss={}",
            "https%3A%2F%2Fauth.example%2Fapplication%2Fo%2Fmusicat%2F"
        );
        assert_eq!(
            arrival(&line(&named), "s1", ISSUER),
            Arrival::Code("abc".to_owned())
        );
        let other = "code=abc&state=s1&iss=https%3A%2F%2Fevil.example%2F";
        assert_eq!(arrival(&line(other), "s1", ISSUER), Arrival::Stray);
    }

    #[test]
    fn a_refusal_carries_its_error() {
        assert_eq!(
            arrival(
                &line("error=access_denied&error_description=User+cancelled&state=s1"),
                "s1",
                ISSUER
            ),
            Arrival::Error {
                error: "access_denied".to_owned(),
                description: Some("User cancelled".to_owned()),
            }
        );
    }

    #[test]
    fn other_paths_and_methods_are_strays() {
        for request in [
            "GET /favicon.ico HTTP/1.1\r\n",
            "POST /callback?code=abc&state=s1 HTTP/1.1\r\n",
            "GET /callback/x?code=abc&state=s1 HTTP/1.1\r\n",
            "GET /callback?code=&state=s1 HTTP/1.1\r\n",
            "",
        ] {
            assert_eq!(
                arrival(request, "s1", ISSUER),
                Arrival::Stray,
                "{request:?}"
            );
        }
    }
}
