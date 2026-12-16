//! Signing in to a Musicat account in the system browser, and asking the Musicat API who signed
//! in.
//!
//! The sign-in is OpenID Connect's authorization code flow with PKCE (S256) against the Musicat
//! application in ZITADEL, as a public client: no secret ships in the app. Each attempt listens
//! on 127.0.0.1 on a free port, sends the browser to ZITADEL with a fresh `state` and verifier,
//! and takes the code only from the callback that carries that `state`. The access token is then
//! shown to the Musicat API's `GET /me`, which answers with the account.
//!
//! A finished sign-in is kept only once [`Account::persist`] is called: its refresh token goes
//! into this instance's keychain entry, and [`Account::restore`] signs in from it on a later
//! run. The access token itself never leaves memory.

mod api;
mod config;
mod grant;
mod keep;
mod loopback;
mod provider;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use reqwest::Client;
use tokio::sync::oneshot;

pub use config::{API, Config, ISSUER};

use grant::Grant;
use loopback::Listener;
use provider::{Provider, Secrets};

/// How long one request to ZITADEL or the API may take.
const REQUEST_WAIT: Duration = Duration::from_secs(15);

/// Why a browser sign-in did not finish. It is found in the error's chain, so a caller can say
/// what happened while the chain keeps the details for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The sign-in was cancelled in the app.
    Cancelled,
    /// The person turned the sign-in down in the browser.
    Declined,
    /// The browser did not come back in time.
    TimedOut,
    /// ZITADEL answered with an error of its own, or refused the code.
    Refused,
    /// ZITADEL or the Musicat API could not be reached, or could not answer.
    Unreachable,
    /// The Musicat API did not accept the access token, or answered for another account.
    Rejected,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "the browser sign-in was cancelled",
            Self::Declined => "the browser sign-in was declined",
            Self::TimedOut => "the browser did not come back in time",
            Self::Refused => "the Musicat sign-in service refused the sign-in",
            Self::Unreachable => "cannot reach Musicat",
            Self::Rejected => "the Musicat API did not accept the sign-in",
        })
    }
}

impl std::error::Error for Problem {}

impl Problem {
    /// The problem somewhere in `error`'s chain, if it has one.
    pub fn of(error: &anyhow::Error) -> Option<Self> {
        // anyhow finds a problem added as context, where walking the chain would not
        error.downcast_ref::<Self>().copied()
    }
}

/// The two lines the browser shows once it comes back, in the app's language.
#[derive(Clone, Debug)]
pub struct Pages {
    /// Shown when the browser brought a code back.
    pub done: String,
    /// Shown when ZITADEL sent the browser back with an error.
    pub failed: String,
}

/// A signed-in Musicat account, as the API and ZITADEL describe it. Its clones share one set
/// of tokens, and [`Account::bearer`] hands out a fresh access token.
#[derive(Clone)]
pub struct Account {
    /// The account's id in the Musicat API.
    pub id: String,
    /// Whether the Musicat API keeps this account's library, as `GET /me` said at sign-in or
    /// restore. It is `false` for an API that does not report it, and is not kept in the keychain.
    pub library_sync: bool,
    /// Whether the Musicat API keeps this account's listening history and playback state across
    /// devices, as `GET /me` said at sign-in or restore. It is `false` for an API that does not
    /// report it, and is not kept in the keychain.
    pub playback_sync: bool,
    /// Whether the Musicat API lets this account edit and delete its playlists, as `GET /me` said
    /// at sign-in or restore. It is `false` for an API that does not report it, and is not kept in
    /// the keychain.
    pub playlist_management: bool,
    /// Whether the Musicat API lets this account set and remove custom playlist covers, as
    /// `GET /me` said at sign-in or restore. It is `false` for an API that does not report it,
    /// and is not kept in the keychain.
    pub playlist_covers: bool,
    /// Whether the Musicat API classifies YouTube video ids as songs or videos, as `GET /me` said
    /// at sign-in or restore. It is `false` for an API that does not report it, and is not kept in
    /// the keychain.
    pub track_classification: bool,
    /// Whether the Musicat API signs listen together tickets for this account, as `GET /me` said
    /// at sign-in or restore. It is `false` for an API that does not report it, and is not kept in
    /// the keychain.
    pub listen_together: bool,
    /// The account's subject at the issuer.
    pub subject: String,
    pub name: Option<String>,
    pub username: Option<String>,
    pub email: Option<String>,
    grant: Arc<Grant>,
}

/// Prints no field at all, so an account printed into a log never carries its id, name, email
/// or token.
impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").finish_non_exhaustive()
    }
}

impl Account {
    /// What the account is called where one name is shown: its name, its username, its email,
    /// or as a last resort its subject.
    pub fn label(&self) -> &str {
        [&self.name, &self.username, &self.email]
            .into_iter()
            .flatten()
            .map(|said| said.trim())
            .find(|said| !said.is_empty())
            .unwrap_or(&self.subject)
    }
}

/// One browser sign-in under way: the listener is bound and the address to open is ready. It
/// is dropped, and the port closed, as soon as it settles or is abandoned.
pub struct Attempt {
    config: Config,
    provider: Provider,
    listener: Listener,
    secrets: Secrets,
    url: String,
}

impl Attempt {
    /// Reads the issuer's endpoints, binds the listener and builds the address the browser
    /// opens. Nothing is shown to the person yet.
    pub async fn begin(config: Config) -> Result<Self> {
        let provider = Provider::discover(http()?, &config.issuer).await?;
        let listener = Listener::bind().await?;
        let secrets = Secrets::new()?;
        let url = provider
            .authorize_url(&config.client_id, listener.redirect_uri(), &secrets)
            .to_string();
        log::info!(
            "identity: waiting for the browser at {}",
            listener.redirect_uri()
        );
        Ok(Self {
            config,
            provider,
            listener,
            secrets,
            url,
        })
    }

    /// The address the system browser opens.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Waits for the browser to come back, exchanges the code and asks the API who signed in.
    /// Nothing is kept until [`Account::persist`] is called. The wait ends with [`Problem::TimedOut`] after the configured time, and with
    /// [`Problem::Cancelled`] as soon as `cancel` is sent or dropped.
    pub async fn finish(self, pages: Pages, cancel: oneshot::Receiver<()>) -> Result<Account> {
        tokio::select! {
            result = self.complete(pages) => result,
            _ = cancel => Err(anyhow!(Problem::Cancelled)),
        }
    }

    /// Includes the exchange and both account lookups in the cancellable operation.
    async fn complete(self, pages: Pages) -> Result<Account> {
        let Self {
            config,
            provider,
            listener,
            secrets,
            url: _,
        } = self;
        let code = tokio::time::timeout(
            config.wait,
            listener.code(&secrets.state, &config.issuer, &pages),
        )
        .await
        .map_err(|_| anyhow!("no callback within {:?}", config.wait))
        .context(Problem::TimedOut)??;
        let redirect_uri = listener.redirect_uri().to_owned();
        // the port is of no more use once the code is in
        drop(listener);

        let http = http()?;
        let tokens = provider
            .exchange(
                http,
                &config.client_id,
                &redirect_uri,
                &code,
                &secrets.verifier,
            )
            .await?;
        let claims = provider.claims(http, &tokens.access_token).await?;
        let me = api::me(http, &config.api, &tokens.access_token).await?;
        if me.issuer != config.issuer || me.subject != claims.sub {
            return Err(
                anyhow!("the Musicat API answered for another account").context(Problem::Rejected)
            );
        }
        log::info!("identity: Musicat sign-in succeeded");
        let epoch = config.store.epoch();
        let refresh_token = tokens.refresh_token.clone();
        let grant = Grant::new(config, provider, tokens, refresh_token, epoch, false);
        Ok(Account::new(me, claims, grant))
    }
}

/// The client every request goes through. It follows no redirects, so a bearer token never
/// lands anywhere the request did not name.
fn http() -> Result<&'static Client> {
    static CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .timeout(REQUEST_WAIT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| anyhow!("cannot build the sign-in http client: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use reqwest::Url;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::{Account, Attempt, Config, Pages, Problem, keep, provider};

    /// What the fake issuer learned from the authorization request, to check the exchange by,
    /// and how it answers a refresh.
    #[derive(Default)]
    struct Seen {
        challenge: Option<String>,
        exchanged: bool,
        /// The one refresh token that works. Every refresh rotates it.
        refresh: Option<String>,
        refreshes: u32,
        /// The token endpoint answers 503 to a refresh.
        down: bool,
        /// Pause a refresh after it reaches the issuer until the test signs out.
        pause_refresh: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
        /// What `/me` says about library sync; `None` leaves the field out, like an older API.
        library_sync: Option<bool>,
        /// What `/me` says about playback sync; `None` leaves the field out, like an older API.
        playback_sync: Option<bool>,
        /// What `/me` says about playlist management; `None` leaves the field out, like an older API.
        playlist_management: Option<bool>,
        /// What `/me` says about playlist covers; `None` leaves the field out, like an older API.
        playlist_covers: Option<bool>,
        /// What `/me` says about track classification; `None` leaves the field out, like an older API.
        track_classification: Option<bool>,
        /// Count all requests, including discovery.
        requests: usize,
    }

    /// An issuer and a Musicat API on one loopback port: discovery, token, userinfo and `/me`.
    /// The token endpoint gives out the access token only for a verifier that matches the
    /// challenge the browser was sent with, and refreshes only with the newest refresh token.
    async fn fake(seen: Arc<Mutex<Seen>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let issuer = format!("{base}/application/o/musicat/");
        let served = base.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (base, issuer, seen) = (served.clone(), issuer.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut socket);
                    let mut first = String::new();
                    reader.read_line(&mut first).await.unwrap();
                    let mut headers = HashMap::new();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        let Some((name, value)) = line.trim_end().split_once(": ") else {
                            break;
                        };
                        headers.insert(name.to_ascii_lowercase(), value.to_owned());
                    }
                    let length = headers
                        .get("content-length")
                        .map_or(0, |length| length.parse().unwrap());
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).await.unwrap();
                    let body = String::from_utf8(body).unwrap();
                    let bearer = headers
                        .get("authorization")
                        .is_some_and(|said| said.starts_with("Bearer access-"));
                    let path = first.split_whitespace().nth(1).unwrap().to_owned();
                    seen.lock().unwrap().requests += 1;
                    let form: HashMap<String, String> = Url::parse(&format!("http://x/?{body}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                    let (status, json) = match path.as_str() {
                        "/application/o/musicat/.well-known/openid-configuration" => (
                            "200 OK",
                            serde_json::json!({
                                "issuer": issuer,
                                "authorization_endpoint": format!("{base}/authorize/"),
                                "token_endpoint": format!("{base}/token/"),
                                "userinfo_endpoint": format!("{base}/userinfo/"),
                                "code_challenge_methods_supported": ["S256"],
                            }),
                        ),
                        "/token/" if form["grant_type"] == "refresh_token" => {
                            let pause = seen.lock().unwrap().pause_refresh.take();
                            if let Some((started, resume)) = pause {
                                let _ = started.send(());
                                let _ = resume.await;
                            }
                            refresh(&mut seen.lock().unwrap(), &form)
                        }
                        "/token/" => exchange(&mut seen.lock().unwrap(), &form),
                        "/userinfo/" if bearer => (
                            "200 OK",
                            serde_json::json!({ "sub": "subject-1", "name": "Ada", "email": "ada@example.com" }),
                        ),
                        "/me" if bearer => {
                            let mut me = serde_json::json!({
                                "id": "account-1",
                                "issuer": issuer,
                                "subject": "subject-1",
                                "created_at": "2026-12-11T00:00:00Z",
                            });
                            let (
                                library_sync,
                                playback_sync,
                                playlist_management,
                                playlist_covers,
                                track_classification,
                            ) = {
                                let seen = seen.lock().unwrap();
                                (
                                    seen.library_sync,
                                    seen.playback_sync,
                                    seen.playlist_management,
                                    seen.playlist_covers,
                                    seen.track_classification,
                                )
                            };
                            if let Some(sync) = library_sync {
                                me["library_sync"] = sync.into();
                            }
                            if let Some(sync) = playback_sync {
                                me["playback_sync"] = sync.into();
                            }
                            if let Some(management) = playlist_management {
                                me["playlist_management"] = management.into();
                            }
                            if let Some(covers) = playlist_covers {
                                me["playlist_covers"] = covers.into();
                            }
                            if let Some(classification) = track_classification {
                                me["track_classification"] = classification.into();
                            }
                            ("200 OK", me)
                        }
                        _ => ("401 Unauthorized", serde_json::json!({})),
                    };
                    let json = json.to_string();
                    let answer = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    socket.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        base
    }

    fn exchange(
        seen: &mut Seen,
        form: &HashMap<String, String>,
    ) -> (&'static str, serde_json::Value) {
        let proved =
            seen.challenge.as_deref() == Some(provider::challenge(&form["code_verifier"]).as_str());
        match proved && form["code"] == "code-1" && form["client_id"] == "client-1" {
            true => {
                seen.exchanged = true;
                seen.refresh = Some("refresh-1".to_owned());
                (
                    "200 OK",
                    serde_json::json!({
                        "access_token": "access-1",
                        "token_type": "Bearer",
                        "expires_in": 300,
                        "refresh_token": "refresh-1",
                    }),
                )
            }
            false => (
                "400 Bad Request",
                serde_json::json!({ "error": "invalid_grant" }),
            ),
        }
    }

    fn refresh(
        seen: &mut Seen,
        form: &HashMap<String, String>,
    ) -> (&'static str, serde_json::Value) {
        if seen.down {
            return ("503 Service Unavailable", serde_json::json!({}));
        }
        if seen.refresh.as_deref() != Some(form["refresh_token"].as_str()) {
            return (
                "400 Bad Request",
                serde_json::json!({ "error": "invalid_grant" }),
            );
        }
        seen.refreshes += 1;
        let next = seen.refreshes + 1;
        seen.refresh = Some(format!("refresh-{next}"));
        (
            "200 OK",
            serde_json::json!({
                "access_token": format!("access-{next}"),
                "token_type": "Bearer",
                "expires_in": 300,
                "refresh_token": format!("refresh-{next}"),
            }),
        )
    }

    fn config(base: &str, wait: Duration) -> Config {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Config {
            issuer: format!("{base}/application/o/musicat/"),
            client_id: "client-1".to_owned(),
            api: base.to_owned(),
            wait,
            store: keep::Store::memory(),
        }
    }

    fn pages() -> Pages {
        Pages {
            done: "done".to_owned(),
            failed: "failed".to_owned(),
        }
    }

    /// Plays the browser: reads the authorization request, notes its challenge for the issuer,
    /// and returns the redirect address and the state it was sent with.
    fn browse(attempt: &Attempt, seen: &Mutex<Seen>) -> (String, String) {
        let url = Url::parse(attempt.url()).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["response_type"], "code");
        assert!(
            query["scope"]
                .split(' ')
                .any(|scope| scope == "offline_access")
        );
        seen.lock().unwrap().challenge = Some(query["code_challenge"].clone());
        (query["redirect_uri"].clone(), query["state"].clone())
    }

    async fn visit(url: String) -> reqwest::StatusCode {
        reqwest::get(url).await.unwrap().status()
    }

    /// A whole browser sign-in against the fake issuer, kept in the config's store.
    async fn kept(seen: &Arc<Mutex<Seen>>) -> (Config, Account) {
        let base = fake(seen.clone()).await;
        let config = config(&base, Duration::from_secs(10));
        let attempt = Attempt::begin(config.clone()).await.unwrap();
        let (redirect, state) = browse(&attempt, seen);
        let (_cancel, cancelled) = oneshot::channel();
        let finished = tokio::spawn(attempt.finish(pages(), cancelled));
        visit(format!("{redirect}?code=code-1&state={state}")).await;
        let account = finished.await.unwrap().unwrap();
        assert_eq!(Account::stored_id(&config), None, "finish keeps nothing");
        account.persist(&config).unwrap();
        (config, account)
    }

    fn kept_token(config: &Config) -> Option<String> {
        config
            .store
            .read()
            .unwrap()
            .1
            .map(|record| record.refresh_token)
    }

    #[tokio::test]
    async fn a_callback_with_its_state_signs_in_and_any_other_is_ignored() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base = fake(seen.clone()).await;
        let attempt = Attempt::begin(config(&base, Duration::from_secs(10)))
            .await
            .unwrap();
        let (redirect, state) = browse(&attempt, &seen);
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"));

        let (_cancel, cancelled) = oneshot::channel();
        let finished = tokio::spawn(attempt.finish(pages(), cancelled));
        // a forged callback with another state is answered and changes nothing
        let forged = visit(format!("{redirect}?code=forged&state=not-{state}")).await;
        assert_eq!(forged, reqwest::StatusCode::NOT_FOUND);
        let real = visit(format!("{redirect}?code=code-1&state={state}")).await;
        assert_eq!(real, reqwest::StatusCode::OK);

        let account = finished.await.unwrap().unwrap();
        assert_eq!(account.id, "account-1");
        assert_eq!(account.label(), "Ada");
        assert_eq!(account.bearer().await.unwrap(), "access-1");
        assert!(seen.lock().unwrap().exchanged);
        // the listener is gone with the attempt
        assert!(reqwest::get(redirect).await.is_err());

        // a printed account carries nothing that identifies it
        let printed = format!("{account:?}");
        for secret in [
            "account-1",
            "subject-1",
            "Ada",
            "ada@example.com",
            "access-1",
            "refresh-1",
        ] {
            assert!(!printed.contains(secret), "{secret} was printed");
        }
    }

    /// The kept sign-in comes back on the next run with its refresh token rotated, and only
    /// for the issuer, client and API it was issued for.
    #[tokio::test]
    async fn a_kept_sign_in_is_restored_with_a_rotated_refresh_token() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, _) = kept(&seen).await;
        assert_eq!(Account::stored_id(&config).as_deref(), Some("account-1"));
        let other = Config {
            client_id: "client-2".to_owned(),
            ..config.clone()
        };
        assert_eq!(Account::stored_id(&other), None);
        assert!(Account::restore(&other).await.unwrap().is_none());

        let restored = Account::restore(&config).await.unwrap().unwrap();
        assert_eq!(
            (restored.id.as_str(), restored.label()),
            ("account-1", "Ada")
        );
        assert_eq!(restored.bearer().await.unwrap(), "access-2");
        assert_eq!(kept_token(&config).as_deref(), Some("refresh-2"));

        // overlapping calls on an expired token spend the refresh token once
        restored.grant.expire();
        let (a, b) = tokio::join!(restored.bearer(), restored.bearer());
        assert_eq!(
            (a.unwrap(), b.unwrap()),
            ("access-3".into(), "access-3".into())
        );
        assert_eq!(seen.lock().unwrap().refreshes, 2);
        assert_eq!(kept_token(&config).as_deref(), Some("refresh-3"));
    }

    /// `library_sync` comes from `/me` on sign-in and on restore, reads `false` when an older API
    /// leaves it out, and follows the API's latest answer rather than anything kept.
    #[tokio::test]
    async fn library_sync_follows_the_api_at_sign_in_and_restore() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        assert!(!account.library_sync, "an older API sends no field");
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .library_sync
        );

        seen.lock().unwrap().library_sync = Some(true);
        assert!(
            Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .library_sync
        );

        seen.lock().unwrap().library_sync = Some(false);
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .library_sync
        );

        let seen = Arc::new(Mutex::new(Seen {
            library_sync: Some(true),
            ..Seen::default()
        }));
        let (_, account) = kept(&seen).await;
        assert!(account.library_sync);
    }

    /// `playback_sync` comes from `/me` on sign-in and on restore, reads `false` when an older
    /// API leaves it out, and follows the API's latest answer rather than anything kept.
    #[tokio::test]
    async fn playback_sync_follows_the_api_at_sign_in_and_restore() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        assert!(!account.playback_sync, "an older API sends no field");
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playback_sync
        );

        seen.lock().unwrap().playback_sync = Some(true);
        let restored = Account::restore(&config).await.unwrap().unwrap();
        assert!(restored.playback_sync);
        assert!(!restored.library_sync);

        seen.lock().unwrap().playback_sync = Some(false);
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playback_sync
        );

        let seen = Arc::new(Mutex::new(Seen {
            playback_sync: Some(true),
            ..Seen::default()
        }));
        let (_, account) = kept(&seen).await;
        assert!(account.playback_sync);
    }

    /// `playlist_management` comes from `/me` on sign-in and on restore, reads `false` when an
    /// older API leaves it out, and follows the API's latest answer rather than anything kept.
    #[tokio::test]
    async fn playlist_management_follows_the_api_at_sign_in_and_restore() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        assert!(
            !account.playlist_management,
            "an older API sends no playlist_management field"
        );
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_management
        );

        seen.lock().unwrap().playlist_management = Some(true);
        assert!(
            Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_management
        );

        seen.lock().unwrap().playlist_management = Some(false);
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_management
        );

        let seen = Arc::new(Mutex::new(Seen {
            playlist_management: Some(true),
            ..Seen::default()
        }));
        let (_, account) = kept(&seen).await;
        assert!(account.playlist_management);
    }

    /// `playlist_covers` comes from `/me` on sign-in and on restore, reads `false` when an older
    /// API leaves it out, and follows the API's latest answer rather than anything kept.
    #[tokio::test]
    async fn playlist_covers_follows_the_api_at_sign_in_and_restore() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        assert!(
            !account.playlist_covers,
            "an older API sends no playlist_covers field"
        );
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_covers
        );

        seen.lock().unwrap().playlist_covers = Some(true);
        assert!(
            Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_covers
        );

        seen.lock().unwrap().playlist_covers = Some(false);
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .playlist_covers
        );

        let seen = Arc::new(Mutex::new(Seen {
            playlist_covers: Some(true),
            ..Seen::default()
        }));
        let (_, account) = kept(&seen).await;
        assert!(account.playlist_covers);
    }

    /// `track_classification` comes from `/me` on sign-in and on restore, reads `false` when an
    /// older API leaves it out, and follows the API's latest answer rather than anything kept.
    #[tokio::test]
    async fn track_classification_follows_the_api_at_sign_in_and_restore() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        assert!(
            !account.track_classification,
            "an older API sends no track_classification field"
        );
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .track_classification
        );

        seen.lock().unwrap().track_classification = Some(true);
        assert!(
            Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .track_classification
        );

        seen.lock().unwrap().track_classification = Some(false);
        assert!(
            !Account::restore(&config)
                .await
                .unwrap()
                .unwrap()
                .track_classification
        );

        let seen = Arc::new(Mutex::new(Seen {
            track_classification: Some(true),
            ..Seen::default()
        }));
        let (_, account) = kept(&seen).await;
        assert!(account.track_classification);
    }

    /// An outage keeps the sign-in for a later try. The issuer refusing the refresh token
    /// removes it.
    #[tokio::test]
    async fn an_outage_keeps_the_sign_in_and_a_refusal_forgets_it() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;

        seen.lock().unwrap().down = true;
        let error = Account::restore(&config).await.unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Unreachable));
        account.grant.expire();
        let error = account.bearer().await.unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Unreachable));
        assert_eq!(kept_token(&config).as_deref(), Some("refresh-1"));

        {
            let mut issuer = seen.lock().unwrap();
            issuer.down = false;
            issuer.refresh = Some("revoked".to_owned());
        }
        let error = account.bearer().await.unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Refused));
        assert_eq!(Account::stored_id(&config), None);
        assert!(Account::restore(&config).await.unwrap().is_none());
    }

    /// A sign-in kept from the retired Authentik issuer is never offered for offline use, never
    /// sent to the new issuer or the API, and left untouched for rollback even when its
    /// client, API, account and subject all match. Only a new sign-in brings an account back.
    #[tokio::test]
    async fn a_sign_in_from_the_retired_issuer_is_never_used() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base = fake(seen.clone()).await;
        let config = config(&base, Duration::from_secs(10));
        let legacy = keep::Record {
            issuer: "https://account.vinn.network/application/o/musicat/".to_owned(),
            client_id: config.client_id.clone(),
            api: config.api.clone(),
            id: "account-1".to_owned(),
            subject: "subject-1".to_owned(),
            refresh_token: "refresh-1".to_owned(),
            signing_out: false,
        };
        seen.lock().unwrap().refresh = Some("refresh-1".to_owned());
        config.store.replace(&legacy, config.store.epoch()).unwrap();

        // the offline start and sign-out read this, and must not find an account
        assert_eq!(Account::stored_id(&config), None);
        assert!(Account::restore(&config).await.unwrap().is_none());
        assert_eq!(seen.lock().unwrap().requests, 0);
        assert_eq!(kept_token(&config).as_deref(), Some("refresh-1"));
        assert!(Account::cleanup_owner(&config).is_err());
    }

    /// A sign-in kept for this issuer with another client or API, as a development override
    /// leaves it, is ignored but kept.
    #[tokio::test]
    async fn a_sign_in_for_another_client_of_this_issuer_is_kept() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, _) = kept(&seen).await;
        let other = Config {
            client_id: "client-2".to_owned(),
            ..config.clone()
        };
        let before = seen.lock().unwrap().requests;
        assert!(Account::restore(&other).await.unwrap().is_none());
        assert_eq!(seen.lock().unwrap().requests, before);
        assert_eq!(kept_token(&config).as_deref(), Some("refresh-1"));
    }

    /// A refresh still out when the person signs out lands after it, and neither keeps its
    /// rotated token nor hands out its access token.
    #[tokio::test]
    async fn a_refresh_that_lands_after_sign_out_keeps_nothing() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (config, account) = kept(&seen).await;
        let (started, received) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        seen.lock().unwrap().pause_refresh = Some((started, paused));
        account.grant.expire();
        let refreshing = tokio::spawn({
            let account = account.clone();
            async move { account.bearer().await }
        });
        tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        Account::forget(&config).unwrap();
        assert!(account.persist(&config).is_err());
        resume.send(()).unwrap();

        let error = refreshing.await.unwrap().unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Refused));
        assert_eq!(seen.lock().unwrap().refreshes, 1, "the refresh did land");
        assert_eq!(kept_token(&config), None);
        assert!(account.bearer().await.is_err());
        assert!(account.persist(&config).is_err());
    }

    #[tokio::test]
    async fn a_decline_in_the_browser_ends_the_attempt() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base = fake(seen.clone()).await;
        let attempt = Attempt::begin(config(&base, Duration::from_secs(10)))
            .await
            .unwrap();
        let (redirect, state) = browse(&attempt, &seen);
        let (_cancel, cancelled) = oneshot::channel();
        let finished = tokio::spawn(attempt.finish(pages(), cancelled));
        visit(format!("{redirect}?error=access_denied&state={state}")).await;

        let error = finished.await.unwrap().unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Declined));
        assert!(!seen.lock().unwrap().exchanged);
    }

    #[tokio::test]
    async fn an_attempt_times_out_or_is_cancelled_and_frees_its_port() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let base = fake(seen.clone()).await;

        let attempt = Attempt::begin(config(&base, Duration::from_millis(200)))
            .await
            .unwrap();
        let (_cancel, cancelled) = oneshot::channel();
        let error = attempt.finish(pages(), cancelled).await.unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::TimedOut));

        let attempt = Attempt::begin(config(&base, Duration::from_secs(10)))
            .await
            .unwrap();
        let (redirect, _) = browse(&attempt, &seen);
        let (cancel, cancelled) = oneshot::channel::<()>();
        let finished = tokio::spawn(attempt.finish(pages(), cancelled));
        drop(cancel);
        let error = finished.await.unwrap().unwrap_err();
        assert_eq!(Problem::of(&error), Some(Problem::Cancelled));
        assert!(reqwest::get(redirect).await.is_err());
    }
}
