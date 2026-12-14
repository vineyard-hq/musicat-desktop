//! Listen together tickets from the Musicat API.
//!
//! [`ListenTogether`] is registered on a session only when `GET /me` reports
//! `listen_together: true`. A ticket names the signed-in Musicat account, so the listen together
//! server never takes a client's word for who it is.

use anyhow::{Result, ensure};
use async_trait::async_trait;
use music::features::{ListenTicket, ListenTogether};
use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::ApiClient;

/// The longest name the API takes, in characters.
const NAME: usize = 64;
/// The longest picture address the API takes, in bytes.
const PICTURE: usize = 1024;

/// Implements [`ListenTogether`] over the shared Musicat [`ApiClient`].
pub(super) struct TicketApi(pub(super) ApiClient);

/// Body of `POST /listen-together/tickets`.
#[derive(Serialize)]
struct TicketRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar: Option<&'a str>,
}

/// Answer to `POST /listen-together/tickets`.
#[derive(Deserialize)]
struct TicketResponse {
    ticket: String,
    url: String,
}

#[async_trait]
impl ListenTogether for TicketApi {
    async fn ticket(&self, name: Option<&str>, picture: Option<&str>) -> Result<ListenTicket> {
        let body = request(name, picture);
        let answer: TicketResponse = self
            .0
            .write(Method::POST, "/listen-together/tickets", &body)
            .await?;
        ensure!(
            answer.url.starts_with("wss://") || answer.url.starts_with("ws://"),
            "the musicat api named no websocket for listen together"
        );
        Ok(ListenTicket {
            url: answer.url,
            ticket: answer.ticket,
        })
    }
}

/// The request for `name` and `picture`, each left out when the API would refuse it rather than
/// failing the whole ticket.
fn request<'a>(name: Option<&str>, picture: Option<&'a str>) -> TicketRequest<'a> {
    let display_name = name
        .map(|name| name.trim().chars().take(NAME).collect::<String>())
        .filter(|name| !name.is_empty());
    let avatar = picture.filter(|picture| {
        picture.starts_with("https://")
            && picture.len() <= PICTURE
            && !picture.bytes().any(|byte| byte.is_ascii_whitespace())
    });
    TicketRequest {
        display_name,
        avatar,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name past the API's limit is cut, and a picture it would refuse is left out, so a long
    /// profile name or a private cover never stops a listener from joining.
    #[test]
    fn the_request_stays_within_what_the_api_takes() {
        let long = "n".repeat(200);
        let body = request(Some(&long), Some("http://example.com/a.png"));
        assert_eq!(body.display_name.unwrap().chars().count(), NAME);
        assert!(body.avatar.is_none());
        let body = request(Some("   "), Some("https://example.com/a.png"));
        assert!(body.display_name.is_none());
        assert_eq!(body.avatar, Some("https://example.com/a.png"));
    }
}
