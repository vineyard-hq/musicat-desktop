//! The Musicat API's answer to who an access token belongs to.

use anyhow::{Context as _, Result, anyhow};
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::Problem;

/// The Musicat account `GET /me` answers with, made on the account's first sign-in.
#[derive(Deserialize)]
pub(crate) struct Me {
    pub(crate) id: String,
    pub(crate) issuer: String,
    pub(crate) subject: String,
    /// Whether the API keeps this account's library. An API that predates library sync does not
    /// send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) library_sync: bool,
    /// Whether the API keeps this account's listening history and playback state across devices.
    /// An API that predates playback sync does not send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) playback_sync: bool,
    /// Whether the API lets this account edit and delete its playlists. An API that predates
    /// playlist management does not send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) playlist_management: bool,
    /// Whether the API lets this account set and remove custom playlist covers. An API that
    /// predates playlist covers does not send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) playlist_covers: bool,
    /// Whether the API classifies YouTube video ids as songs or videos. An API that predates track
    /// classification does not send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) track_classification: bool,
    /// Whether the API signs listen together tickets for this account. An API that predates
    /// listen together, or has it turned off, does not send the field, which reads as `false`.
    #[serde(default)]
    pub(crate) listen_together: bool,
}

/// Asks the API at `api` which account `access_token` signs in to.
pub(crate) async fn me(http: &Client, api: &str, access_token: &str) -> Result<Me> {
    let response = http
        .get(format!("{api}/me"))
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await
        .with_context(|| format!("cannot reach the Musicat API at {api}"))
        .context(Problem::Unreachable)?;
    let status = response.status();
    match status {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(anyhow!("the Musicat API answered {status}").context(Problem::Rejected));
        }
        _ => {
            return Err(anyhow!("the Musicat API answered {status}").context(Problem::Unreachable));
        }
    }
    let account: Me = response
        .json()
        .await
        .context("cannot read the Musicat API's account")
        .context(Problem::Rejected)?;
    if account.id.is_empty() {
        return Err(anyhow!("missing Musicat account id").context(Problem::Rejected));
    }
    Ok(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_contract_reads_account_capabilities() {
        let contract: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/desktop.json")).unwrap();
        let me: Me = serde_json::from_value(contract["me"].clone()).unwrap();
        assert_eq!(me.subject, "alice");
        assert!(me.library_sync && me.playlist_management && me.playback_sync);
        assert!(!me.playlist_covers);
    }
}
