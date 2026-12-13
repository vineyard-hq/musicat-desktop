//! Authentik as an OpenID provider: its discovery document, the authorization request with PKCE,
//! the code exchange and the account's own claims.

use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{ACCEPT, AUTHORIZATION};
use reqwest::{Client, StatusCode, Url};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::Deserialize;

use crate::Problem;

/// What the browser is asked to let Musicat see: who the account is, its name and its email,
/// and a refresh token so the sign-in outlasts the run.
const SCOPES: &str = "openid profile email offline_access";
/// The errors with which the token endpoint says a refresh token will never work again. Any
/// other answer may pass, so the kept sign-in survives it.
const ENDED: [&str; 3] = ["invalid_grant", "invalid_client", "unauthorized_client"];

/// The endpoints the issuer's discovery document names.
pub(crate) struct Provider {
    authorization: Url,
    token: Url,
    userinfo: Url,
}

/// The two values one attempt keeps to itself: the `state` that ties the callback to it, and
/// the PKCE verifier whose S256 challenge goes out with the authorization request.
pub(crate) struct Secrets {
    pub(crate) state: String,
    pub(crate) verifier: String,
}

/// The issuer's answer to the code exchange or a refresh.
#[derive(Deserialize)]
pub(crate) struct Tokens {
    pub(crate) access_token: String,
    #[serde(default)]
    token_type: String,
    #[serde(default, rename = "expires_in", deserialize_with = "expiry")]
    pub(crate) expires_at: Option<SystemTime>,
    /// A new refresh token. An issuer that rotates them sends one with every refresh, and the
    /// one it replaces stops working.
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
}

/// Start the lifetime at token receipt, before the user info and account requests.
fn expiry<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SystemTime>, D::Error> {
    Option::<u64>::deserialize(deserializer)?
        .map(|seconds| {
            SystemTime::now()
                .checked_add(Duration::from_secs(seconds))
                .ok_or_else(|| serde::de::Error::custom("invalid token lifetime"))
        })
        .transpose()
}

/// The account as the issuer describes it to the holder of its access token.
#[derive(Deserialize)]
pub(crate) struct Claims {
    pub(crate) sub: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) preferred_username: Option<String>,
    #[serde(default)]
    pub(crate) email: Option<String>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
    #[serde(default)]
    code_challenge_methods_supported: Option<Vec<String>>,
}

/// What the issuer says when it turns a request down.
#[derive(Deserialize)]
struct Refusal {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

impl Provider {
    /// Reads the issuer's discovery document. It must name `issuer` exactly, offer S256, and
    /// keep every endpoint on the issuer's own origin, since the access token goes to them.
    pub(crate) async fn discover(http: &Client, issuer: &str) -> Result<Self> {
        let address = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let response = http
            .get(&address)
            .header(ACCEPT, "application/json")
            .send()
            .await
            .context("cannot reach the Musicat sign-in service")
            .context(Problem::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("discovery answered {status}").context(Problem::Unreachable));
        }
        let document: Discovery = response
            .json()
            .await
            .context("cannot read the discovery document")
            .context(Problem::Refused)?;
        Self::from_document(document, issuer).context(Problem::Refused)
    }

    fn from_document(document: Discovery, issuer: &str) -> Result<Self> {
        anyhow::ensure!(
            document.issuer == issuer,
            "the discovery document names {} rather than {issuer}",
            document.issuer
        );
        if let Some(methods) = &document.code_challenge_methods_supported {
            anyhow::ensure!(
                methods.iter().any(|method| method == "S256"),
                "the issuer does not offer PKCE with S256"
            );
        }
        let origin = Url::parse(issuer)?.origin();
        let endpoint = |address: &str, name: &str| -> Result<Url> {
            let url = Url::parse(address).with_context(|| format!("cannot read {name}"))?;
            anyhow::ensure!(
                url.origin() == origin,
                "{name} is not on the issuer's origin"
            );
            Ok(url)
        };
        Ok(Self {
            authorization: endpoint(&document.authorization_endpoint, "authorization_endpoint")?,
            token: endpoint(&document.token_endpoint, "token_endpoint")?,
            userinfo: endpoint(&document.userinfo_endpoint, "userinfo_endpoint")?,
        })
    }

    /// The address the browser opens to sign in.
    pub(crate) fn authorize_url(
        &self,
        client_id: &str,
        redirect_uri: &str,
        secrets: &Secrets,
    ) -> Url {
        let mut url = self.authorization.clone();
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPES),
            ("state", &secrets.state),
            ("code_challenge", &challenge(&secrets.verifier)),
            ("code_challenge_method", "S256"),
        ]);
        url
    }

    /// Exchanges the code for tokens, proving the attempt with its PKCE verifier. A public
    /// client sends no secret.
    pub(crate) async fn exchange(
        &self,
        http: &Client,
        client_id: &str,
        redirect_uri: &str,
        code: &str,
        verifier: &str,
    ) -> Result<Tokens> {
        let response = http
            .post(self.token.clone())
            .header(ACCEPT, "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("redirect_uri", redirect_uri),
                ("code", code),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .context("cannot reach the Musicat sign-in service")
            .context(Problem::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            let said = response.json::<Refusal>().await.ok();
            return Err(refused("the code exchange", status, said).context(Problem::Refused));
        }
        let tokens: Tokens = response
            .json()
            .await
            .context("cannot read the issued tokens")
            .context(Problem::Refused)?;
        tokens.checked().context(Problem::Refused)
    }

    /// Trades a refresh token for fresh tokens. The answer carries [`Problem::Refused`] only
    /// when the issuer says the refresh token will never work again, and
    /// [`Problem::Unreachable`] for anything that may pass, so only the first ends a kept
    /// sign-in.
    pub(crate) async fn refresh(
        &self,
        http: &Client,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<Tokens> {
        let response = http
            .post(self.token.clone())
            .header(ACCEPT, "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh_token),
            ])
            .send()
            .await
            .context("cannot reach the Musicat sign-in service")
            .context(Problem::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            let said = response.json::<Refusal>().await.ok();
            let problem = match ended(status, said.as_ref()) {
                true => Problem::Refused,
                false => Problem::Unreachable,
            };
            return Err(refused("the refresh", status, said).context(problem));
        }
        let tokens: Tokens = response
            .json()
            .await
            .context("cannot read the refreshed tokens")
            .context(Problem::Unreachable)?;
        tokens.checked().context(Problem::Unreachable)
    }

    /// The account's claims, as the issuer gives them for `access_token`.
    pub(crate) async fn claims(&self, http: &Client, access_token: &str) -> Result<Claims> {
        let response = http
            .get(self.userinfo.clone())
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, format!("Bearer {access_token}"))
            .send()
            .await
            .context("cannot reach the Musicat sign-in service")
            .context(Problem::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(refused("userinfo", status, None).context(Problem::Refused));
        }
        let claims: Claims = response
            .json()
            .await
            .context("cannot read the account's claims")
            .context(Problem::Refused)?;
        anyhow::ensure!(!claims.sub.is_empty(), Problem::Refused);
        Ok(claims)
    }
}

impl Tokens {
    /// The tokens, once they hold a bearer access token.
    fn checked(self) -> Result<Self> {
        anyhow::ensure!(
            !self.access_token.is_empty() && self.token_type.eq_ignore_ascii_case("bearer"),
            "the issuer sent no bearer access token"
        );
        Ok(self)
    }
}

impl Secrets {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            state: random()?,
            verifier: random()?,
        })
    }
}

/// The S256 challenge of a PKCE verifier.
pub(crate) fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()))
}

/// 32 bytes from the system's random source, as 43 URL-safe characters: a valid PKCE verifier
/// and an unguessable state.
fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("cannot draw a random value"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Whether the token endpoint's refusal says the refresh token is dead for good, rather than an
/// outage or a hiccup that a later try gets past.
fn ended(status: StatusCode, said: Option<&Refusal>) -> bool {
    match said {
        Some(refusal) => {
            status.is_client_error()
                && status != StatusCode::TOO_MANY_REQUESTS
                && ENDED.contains(&refusal.error.as_str())
        }
        None => status == StatusCode::UNAUTHORIZED,
    }
}

fn refused(what: &str, status: StatusCode, said: Option<Refusal>) -> anyhow::Error {
    match said {
        Some(Refusal {
            error,
            error_description: Some(description),
        }) => anyhow!("{what} answered {status}: {error}: {description}"),
        Some(Refusal { error, .. }) => anyhow!("{what} answered {status}: {error}"),
        None => anyhow!("{what} answered {status}"),
    }
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use super::{Discovery, Provider, Refusal, ended};

    const ISSUER: &str = "https://auth.example/application/o/musicat/";

    fn document(issuer: &str, token: &str, methods: Option<&[&str]>) -> Discovery {
        Discovery {
            issuer: issuer.to_owned(),
            authorization_endpoint: "https://auth.example/application/o/authorize/".to_owned(),
            token_endpoint: token.to_owned(),
            userinfo_endpoint: "https://auth.example/application/o/userinfo/".to_owned(),
            code_challenge_methods_supported: methods
                .map(|methods| methods.iter().map(|method| (*method).to_owned()).collect()),
        }
    }

    #[test]
    fn discovery_must_name_the_issuer_and_keep_endpoints_on_its_origin() {
        let token = "https://auth.example/application/o/token/";
        assert!(Provider::from_document(document(ISSUER, token, Some(&["S256"])), ISSUER).is_ok());
        assert!(Provider::from_document(document(ISSUER, token, None), ISSUER).is_ok());
        // another application on the same server is another issuer
        let other = "https://auth.example/application/o/other/";
        assert!(Provider::from_document(document(other, token, None), ISSUER).is_err());
        let elsewhere = "https://evil.example/token/";
        assert!(Provider::from_document(document(ISSUER, elsewhere, None), ISSUER).is_err());
        assert!(
            Provider::from_document(document(ISSUER, token, Some(&["plain"])), ISSUER).is_err()
        );
    }

    /// Only the issuer saying the refresh token is dead ends a kept sign-in. An outage, a rate
    /// limit or a refusal it does not explain keeps it for the next try.
    #[test]
    fn only_a_dead_refresh_token_ends_the_sign_in() {
        let said = |error: &str| Refusal {
            error: error.to_owned(),
            error_description: None,
        };
        assert!(ended(StatusCode::BAD_REQUEST, Some(&said("invalid_grant"))));
        assert!(ended(
            StatusCode::UNAUTHORIZED,
            Some(&said("invalid_client"))
        ));
        assert!(ended(StatusCode::UNAUTHORIZED, None));
        assert!(!ended(StatusCode::BAD_REQUEST, None));
        assert!(!ended(
            StatusCode::BAD_REQUEST,
            Some(&said("invalid_request"))
        ));
        assert!(!ended(
            StatusCode::TOO_MANY_REQUESTS,
            Some(&said("invalid_grant"))
        ));
        assert!(!ended(
            StatusCode::INTERNAL_SERVER_ERROR,
            Some(&said("invalid_grant"))
        ));
        assert!(!ended(StatusCode::SERVICE_UNAVAILABLE, None));
    }
}
