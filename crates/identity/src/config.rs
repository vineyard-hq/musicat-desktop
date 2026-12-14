use std::ffi::OsString;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context as _, Result};
use reqwest::Url;

use crate::keep::Store;

/// The official Musicat application in ZITADEL, which every Musicat account signs in through.
pub const ISSUER: &str = "https://account.vinn.network";

/// The official Musicat application's public client id in ZITADEL. It is not a secret.
pub const CLIENT_ID: &str = "403830027201871877";
/// The hosted Musicat API every release asks who signed in.
pub const API: &str = "https://musicat-api.vinn.network";

/// The environment variables that point a run at another client or API, for development and
/// tests. They are read only while the app runs, so no build can change the official values.
const CLIENT_VAR: &str = "MUSICAT_CLIENT_ID";
const API_VAR: &str = "MUSICAT_API_URL";

/// How long the browser has to come back before the sign-in gives up.
const WAIT: Duration = Duration::from_secs(5 * 60);

/// Where a browser sign-in goes, which API it asks who signed in, and where the sign-in is
/// kept.
#[derive(Clone, Debug)]
pub struct Config {
    /// The application's issuer, exactly as its discovery document
    /// spells it.
    pub issuer: String,
    /// The application's public client id. It is not a secret.
    pub client_id: String,
    /// The Musicat API's base address with no trailing slash.
    pub api: String,
    /// How long the browser has to come back.
    pub wait: Duration,
    /// Where the sign-in is kept between runs: this instance's keychain entry for this
    /// issuer, client and API.
    pub(crate) store: Store,
}

impl Config {
    /// The configuration this run signs in with: the official client and API, unless
    /// `MUSICAT_CLIENT_ID` or `MUSICAT_API_URL` names another. An override that is set but
    /// unusable is an error rather than a quiet return to the official value, and an API
    /// address that would carry the access token in the clear to another machine is refused.
    pub fn configured() -> Result<Self> {
        Self::with_overrides(
            std::env::var_os(CLIENT_VAR),
            std::env::var_os(API_VAR),
            Store::keychain,
        )
    }

    /// The configuration with the given overrides in place of the official values, keeping its
    /// sign-in where `store` puts one for its issuer, client and API.
    fn with_overrides(
        client: Option<OsString>,
        api: Option<OsString>,
        store: impl FnOnce(&str, &str, &str) -> Store,
    ) -> Result<Self> {
        let client_id = match client {
            Some(value) => {
                client_id(&text(value)?).with_context(|| format!("{CLIENT_VAR} is not usable"))?
            }
            None => CLIENT_ID.to_owned(),
        };
        let api = match api {
            Some(value) => {
                api_address(&text(value)?).with_context(|| format!("{API_VAR} is not usable"))?
            }
            None => API.to_owned(),
        };
        Ok(Self {
            store: store(ISSUER, &client_id, &api),
            issuer: ISSUER.to_owned(),
            client_id,
            api,
            wait: WAIT,
        })
    }
}

/// An override's value as text.
fn text(value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|_| anyhow::anyhow!("the value is not valid unicode"))
}

/// A public client id with its surrounding whitespace removed. Anything else is kept as typed,
/// since the request builders percent-encode it, so only an empty id or one holding a control
/// character is refused.
fn client_id(typed: &str) -> Result<String> {
    let id = typed.trim();
    anyhow::ensure!(!id.is_empty(), "the client id is empty");
    anyhow::ensure!(
        !id.chars().any(char::is_control),
        "the client id must not hold control characters"
    );
    Ok(id.to_owned())
}

/// The API's base address with no trailing slash. It must be https, or plain http to this
/// machine alone, since every request carries the access token.
pub(crate) fn api_address(typed: &str) -> Result<String> {
    let url = Url::parse(typed.trim()).context("cannot read the address")?;
    let local = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        _ => anyhow::bail!("the address must be https, or http to this machine"),
    }
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "the address must not carry a user name or password"
    );
    anyhow::ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "the address must not carry a query or a fragment"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{API, CLIENT_ID, Config, api_address};
    use crate::keep::Store;

    fn config(client: Option<&str>, api: Option<&str>) -> anyhow::Result<Config> {
        Config::with_overrides(
            client.map(OsString::from),
            api.map(OsString::from),
            |_, _, _| Store::memory(),
        )
    }

    #[test]
    fn a_run_without_overrides_signs_in_with_the_official_client_and_api() {
        let official = config(None, None).unwrap();
        assert_eq!(official.client_id, CLIENT_ID);
        assert_eq!(official.api, API);
        assert_eq!(official.issuer, super::ISSUER);
    }

    #[test]
    fn an_override_wins_and_an_unusable_one_is_an_error() {
        let dev = config(Some(" dev client:1 "), Some("http://127.0.0.1:3000/")).unwrap();
        assert_eq!(dev.client_id, "dev client:1");
        assert_eq!(dev.api, "http://127.0.0.1:3000");

        for client in ["", "  ", "a\nb", "a\0b"] {
            assert!(config(Some(client), None).is_err(), "{client:?}");
        }
        for api in [
            "",
            "not a url",
            "http://api.example.com",
            "https://user:pw@api.example.com",
        ] {
            assert!(config(None, Some(api)).is_err(), "{api:?}");
        }
    }

    #[test]
    fn the_token_never_travels_in_the_clear_to_another_machine() {
        assert_eq!(
            api_address("http://127.0.0.1:3000/").unwrap(),
            "http://127.0.0.1:3000"
        );
        assert_eq!(
            api_address("http://localhost:3000").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            api_address("https://api.example.com/v1/").unwrap(),
            "https://api.example.com/v1"
        );
        assert!(api_address("http://api.example.com").is_err());
        assert!(api_address("http://192.168.1.10:3000").is_err());
        assert!(api_address("ftp://127.0.0.1").is_err());
    }
}
