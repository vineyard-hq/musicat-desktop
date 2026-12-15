//! What a signed-in account holds: its tokens and whether its sign-in is kept, and the refresh
//! that keeps the access token fresh.
//!
//! One refresh goes out at a time per keychain entry, so two never spend the same refresh token
//! of an issuer that rotates them. A kept sign-in refreshes from the token the keychain holds,
//! which is the newest even when another account in this run restored the same sign-in, and
//! writes the rotated one back only while no sign-out has happened since it read it.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::keep::{Record, Store};
use crate::provider::{Claims, Provider, Tokens};
use crate::{Account, Config, Problem, api, http};

/// How long before it runs out an access token is refreshed, so one handed out still works
/// when its request arrives.
const EARLY: Duration = Duration::from_secs(60);

/// The tokens of one sign-in, shared by every clone of its [`Account`].
pub(crate) struct Grant {
    config: Config,
    provider: Provider,
    now: Mutex<Now>,
}

struct Now {
    access_token: String,
    expires_at: Option<SystemTime>,
    refresh_token: Option<String>,
    /// The store's epoch this sign-in belongs to. Once the store moves past it, the account
    /// was signed out or replaced and hands out no token.
    epoch: u64,
    /// Whether the sign-in is kept in the keychain.
    kept: bool,
    /// Whether the keychain failed to take the newest refresh token, which only this account
    /// still holds.
    unsaved: bool,
    /// Whether the issuer refused the refresh token, which ends the sign-in for good.
    ended: bool,
}

impl Grant {
    /// The grant a sign-in or a restore just made, belonging to the store's epoch `epoch`.
    pub(crate) fn new(
        config: Config,
        provider: Provider,
        tokens: Tokens,
        refresh_token: Option<String>,
        epoch: u64,
        kept: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            provider,
            now: Mutex::new(Now {
                expires_at: tokens.expires_at,
                access_token: tokens.access_token,
                refresh_token,
                epoch,
                kept,
                unsaved: false,
                ended: false,
            }),
        })
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The access token while it lasts, `None` once it needs a refresh, and an error once the
    /// sign-in has ended or was signed out.
    fn fresh(&self) -> Result<Option<String>> {
        let now = self.now();
        if now.ended || now.epoch != self.config.store.epoch() {
            return Err(ended());
        }
        let fresh = now
            .expires_at
            .is_none_or(|expires_at| SystemTime::now() + EARLY < expires_at);
        Ok(fresh.then(|| now.access_token.clone()))
    }

    /// Marks the sign-in ended and returns the error that says so.
    fn end(&self) -> anyhow::Error {
        self.now().ended = true;
        ended()
    }

    #[cfg(test)]
    pub(crate) fn expire(&self) {
        self.now().expires_at = Some(SystemTime::UNIX_EPOCH);
    }
}

impl Account {
    /// Keeps the sign-in in this instance's keychain entry, replacing any sign-in kept there,
    /// so [`Account::restore`] finds it on the next run. Call it once a sign-in has finished;
    /// it fails when the issuer gave no refresh token or the keychain will not take it, and
    /// the account then still works for this run.
    pub fn persist(&self, config: &Config) -> Result<()> {
        let grant = &self.grant;
        anyhow::ensure!(
            same_service(config, &grant.config),
            "the sign-in was made for another Musicat service"
        );
        let mut now = grant.now();
        if now.ended {
            return Err(ended());
        }
        let refresh_token = now
            .refresh_token
            .clone()
            .context("the issuer gave no refresh token, so the sign-in cannot be kept")?;
        let record = self.record(config, refresh_token);
        let Some(epoch) = config.store.replace(&record, now.epoch)? else {
            bail!("the kept sign-in was not written");
        };
        now.epoch = epoch;
        now.kept = true;
        now.unsaved = false;
        log::info!("identity: kept the Musicat sign-in");
        Ok(())
    }

    /// The sign-in kept in this instance's keychain entry, refreshed and checked with the
    /// issuer and the Musicat API.
    ///
    /// `Ok(None)` means nothing usable is kept: there is no entry, it was made for another
    /// issuer, client or API, or the issuer or the API refused it, in which case the entry is
    /// removed. An error means the sign-in could not be checked this time, because the keychain,
    /// the issuer or the API did not answer, and the entry is left for a later try;
    /// [`Problem::Unreachable`] in its chain marks an outage.
    pub async fn restore(config: &Config) -> Result<Option<Account>> {
        let store = config.store.clone();
        let _turn = store.shelf().turn.lock().await;
        let (epoch, record) = blocking(&store, Store::read).await?;
        let Some(record) = record else {
            return Ok(None);
        };
        if !record.binds(config) {
            log::info!("identity: the kept sign-in is for another Musicat service");
            return Ok(None);
        }
        let http = http()?;
        let provider = Provider::discover(http, &config.issuer).await?;
        let tokens = match provider
            .refresh(http, &config.client_id, &record.refresh_token)
            .await
        {
            Ok(tokens) => tokens,
            Err(error) if Problem::of(&error) == Some(Problem::Refused) => {
                log::info!("identity: the kept Musicat sign-in has ended: {error:#}");
                drop_kept(&store, epoch).await;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let refresh_token = tokens
            .refresh_token
            .clone()
            .unwrap_or_else(|| record.refresh_token.clone());
        // the old refresh token may be spent now, so the new one is kept before anything else
        let rotated = Record {
            refresh_token: refresh_token.clone(),
            ..record.clone()
        };
        let unsaved = match blocking(&store, move |store| store.write(&rotated, epoch)).await {
            Ok(Some(_)) => false,
            Ok(None) => return Ok(None),
            Err(error) => {
                log::warn!("identity: cannot keep the refreshed sign-in: {error:#}");
                true
            }
        };

        // Both answers are needed and neither depends on the other, so they are asked at once. A
        // failed userinfo still wins over the API's answer, as when they were asked in turn.
        let (claims, me) = tokio::join!(
            provider.claims(http, &tokens.access_token),
            api::me(http, &config.api, &tokens.access_token),
        );
        let claims = claims?;
        let me = match me {
            Ok(me) => me,
            Err(error) if Problem::of(&error) == Some(Problem::Rejected) => {
                log::info!("identity: the Musicat API no longer accepts the kept sign-in");
                drop_kept(&store, epoch).await;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let same = claims.sub == record.subject
            && me.subject == record.subject
            && me.issuer == config.issuer
            && me.id == record.id;
        if !same {
            log::warn!("identity: the kept sign-in now answers for another account");
            drop_kept(&store, epoch).await;
            return Ok(None);
        }
        log::info!("identity: restored the Musicat sign-in");
        let account = Account::new(
            me,
            claims,
            Grant::new(
                config.clone(),
                provider,
                tokens,
                Some(refresh_token),
                epoch,
                true,
            ),
        );
        account.grant.now().unsaved = unsaved;
        Ok(Some(account))
    }

    /// The id of the account kept in this instance's keychain entry for `config`, without
    /// checking it with anyone. A keychain that does not answer reads as none.
    pub fn stored_id(config: &Config) -> Option<String> {
        match config.store.read() {
            Ok((_, Some(record))) if record.binds(config) => Some(record.id),
            Ok(_) => None,
            Err(error) => {
                log::warn!("identity: {error:#}");
                None
            }
        }
    }

    /// A credential must be readable and belong to this service before sign-out may erase it.
    pub fn cleanup_owner(config: &Config) -> Result<Option<String>> {
        let Some(record) = config.store.read_for_cleanup()? else {
            return Ok(None);
        };
        anyhow::ensure!(
            record.binds(config),
            "stored sign-in belongs to another service"
        );
        Ok(Some(record.id))
    }

    /// Prevent restoration of the verified credential across an interrupted sign-out.
    pub fn publish_sign_out(
        config: &Config,
        owner: Option<&str>,
        staged: &mut tempfile::TempPath,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        config
            .store
            .publish_sign_out(config, owner, staged, publish)
    }

    /// Signs out: removes the kept sign-in and ends every account of this run, so none hands
    /// out a token again and no refresh still under way keeps its rotated token. The account
    /// is ended even when the keychain fails to remove the entry, which the error reports.
    pub fn forget(config: &Config) -> Result<()> {
        config.store.erase(None)?;
        log::info!("identity: forgot the kept Musicat sign-in");
        Ok(())
    }

    /// A bearer token for the Musicat API, refreshed first when it is about to run out. Calls
    /// that overlap share one refresh.
    ///
    /// [`Problem::Refused`] in the error's chain means the sign-in has ended, because it was
    /// signed out, replaced by another, or refused by the issuer, and a new sign-in is needed.
    /// [`Problem::Unreachable`] means the issuer did not answer, and a later call may succeed.
    pub async fn bearer(&self) -> Result<String> {
        let grant = &self.grant;
        if let Some(token) = grant.fresh()? {
            return Ok(token);
        }
        let store = grant.config.store.clone();
        let _turn = store.shelf().turn.lock().await;
        // another call may have refreshed while this one waited its turn
        if let Some(token) = grant.fresh()? {
            return Ok(token);
        }
        let (epoch, kept, unsaved, held) = {
            let now = grant.now();
            (now.epoch, now.kept, now.unsaved, now.refresh_token.clone())
        };
        let refresh_token = match (kept && !unsaved, held) {
            (true, _) => {
                let (read, record) = blocking(&store, Store::read).await?;
                match record {
                    Some(record)
                        if read == epoch && record.id == self.id && record.binds(&grant.config) =>
                    {
                        record.refresh_token
                    }
                    _ => return Err(grant.end()),
                }
            }
            (false, Some(held)) => held,
            (false, None) => return Err(grant.end()),
        };

        let refreshed = grant
            .provider
            .refresh(http()?, &grant.config.client_id, &refresh_token)
            .await;
        let tokens = match refreshed {
            Ok(tokens) => tokens,
            Err(error) if Problem::of(&error) == Some(Problem::Refused) => {
                log::info!("identity: the Musicat sign-in has ended: {error:#}");
                grant.end();
                if kept {
                    drop_kept(&store, epoch).await;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let refresh_token = tokens.refresh_token.clone().unwrap_or(refresh_token);
        let unsaved = match kept {
            true => {
                let record = self.record(&grant.config, refresh_token.clone());
                match blocking(&store, move |store| store.write(&record, epoch)).await {
                    Ok(Some(_)) => false,
                    // signed out or replaced while the refresh was out
                    Ok(None) => return Err(grant.end()),
                    Err(error) => {
                        log::warn!("identity: cannot keep the refreshed sign-in: {error:#}");
                        true
                    }
                }
            }
            false if store.epoch() != epoch => return Err(grant.end()),
            false => false,
        };
        let mut now = grant.now();
        now.expires_at = tokens.expires_at;
        now.access_token = tokens.access_token;
        now.refresh_token = Some(refresh_token);
        now.unsaved = unsaved;
        Ok(now.access_token.clone())
    }

    /// The account the claims and the API describe, holding `grant`.
    pub(crate) fn new(me: api::Me, claims: Claims, grant: Arc<Grant>) -> Self {
        Self {
            id: me.id,
            library_sync: me.library_sync,
            playback_sync: me.playback_sync,
            playlist_management: me.playlist_management,
            playlist_covers: me.playlist_covers,
            track_classification: me.track_classification,
            listen_together: me.listen_together,
            subject: claims.sub,
            name: claims.name,
            username: claims.preferred_username,
            email: claims.email,
            grant,
        }
    }

    fn record(&self, config: &Config, refresh_token: String) -> Record {
        Record {
            issuer: config.issuer.clone(),
            client_id: config.client_id.clone(),
            api: config.api.clone(),
            id: self.id.clone(),
            subject: self.subject.clone(),
            refresh_token,
            signing_out: false,
        }
    }
}

/// The error an ended sign-in answers with.
fn ended() -> anyhow::Error {
    anyhow!("the Musicat sign-in has ended").context(Problem::Refused)
}

/// Whether two configs sign in to the same issuer, client and API.
fn same_service(a: &Config, b: &Config) -> bool {
    a.issuer == b.issuer && a.client_id == b.client_id && a.api == b.api
}

/// Removes a kept sign-in that has ended, unless a sign-out or another sign-in has moved the
/// store past `epoch` since it was read.
async fn drop_kept(store: &Store, epoch: u64) {
    if let Err(error) = blocking(store, move |store| store.erase(Some(epoch))).await {
        log::warn!("identity: cannot remove the ended sign-in: {error:#}");
    }
}

/// Runs a keychain call off the async threads, since the keychain may block or prompt.
async fn blocking<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || work(&store))
        .await
        .context("the keychain call stopped")?
}
