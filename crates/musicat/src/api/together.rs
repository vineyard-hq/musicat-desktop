//! Listen together tickets from the Musicat API.
//!
//! [`ListenTogether`] is registered on a session only when `GET /me` reports
//! `listen_together: true`. A ticket names the signed-in Musicat account, so the listen together
//! server never takes a client's word for who it is.

use anyhow::{Result, ensure};
use async_trait::async_trait;
use music::features::{ListenTicket, ListenTogether, listener_name, shared_picture};
use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::ApiClient;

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
            ListenTicket::safe_url(&answer.url),
            "the musicat api named no secure websocket for listen together"
        );
        Ok(ListenTicket {
            url: answer.url,
            ticket: answer.ticket,
        })
    }
}

/// The request for `name` and `picture`, each cleaned or left out the way the API, the listen
/// together server and the other members' apps read them, so the API never refuses a ticket over
/// a profile's name or picture.
fn request<'a>(name: Option<&str>, picture: Option<&'a str>) -> TicketRequest<'a> {
    TicketRequest {
        display_name: name.and_then(listener_name),
        avatar: picture.filter(|picture| shared_picture(picture)),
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
        assert_eq!(
            body.display_name.unwrap().chars().count(),
            music::features::LISTENER_NAME
        );
        assert!(body.avatar.is_none());
        let body = request(Some("   "), Some("https://example.com/a.png"));
        assert!(body.display_name.is_none());
        assert_eq!(body.avatar, Some("https://example.com/a.png"));
        let body = request(Some("\u{2003}Al\u{7}ice\u{85}\n"), None);
        assert_eq!(body.display_name.as_deref(), Some("Alice"));
        for picture in [
            "https://user:pass@example.com/a.png",
            "https:///a.png",
            "https://example.com/a\u{a0}b.png",
            "https://example.com/a\u{2028}b.png",
            "https://example.com/a\u{7}.png",
            "https://example.com/a\"b.png",
        ] {
            assert!(request(None, Some(picture)).avatar.is_none(), "{picture:?}");
        }
    }
}
