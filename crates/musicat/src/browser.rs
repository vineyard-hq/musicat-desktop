//! The Musicat account signed in through the system browser with the Musicat application's
//! public client. It keeps one account in the keychain and reaches the Musicat API with that
//! account's bearer token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use identity::{Account, Attempt, Config, Pages, Problem};
use music::{
    InputSource, MUSICAT_ACCOUNT, MediaKind, MusicProvider, PromptSink, ProviderSession, SignIn,
    SignInFailure, SignInProblem, SignInPrompt,
};
use tokio::sync::oneshot;

use crate::api::CoverStore;

/// Makes the public catalog session the Musicat account browses and plays through.
type Catalog = Arc<dyn Fn() -> ProviderSession + Send + Sync>;

/// The Musicat account behind the browser sign-in.
pub struct BrowserProvider {
    config: Config,
    pages: fn() -> Pages,
    /// A fresh public catalog session for each account that restores or signs in.
    catalog: Catalog,
    /// The newest sign-in, shared with [`MusicProvider::abandon`] so a cancel and the keeping
    /// of its account never cross.
    pending: Mutex<Pending>,
    /// Whether the newest account to restore or sign in has its library kept by the API. It is
    /// set before that account's session is returned and cleared on sign-out.
    library_sync: AtomicBool,
    /// The active session's cover cache, purged and fenced on sign-out or replacement so private
    /// playlist covers never outlive the signed-in account.
    covers: Mutex<Option<CoverStore>>,
}

/// Where the newest sign-in stands, as far as cancelling it is concerned.
#[derive(Default)]
struct Pending {
    /// Counts sign-ins, so an older one that finishes late sees it has been overtaken.
    serial: u64,
    /// Whether the app cancelled it. Nothing is kept once it is.
    abandoned: bool,
    /// Whether it has kept its account, which a cancel that comes after that must forget.
    kept: bool,
}

impl BrowserProvider {
    /// A provider that signs in with `config`. `pages` gives the text of the pages the browser
    /// lands on once the sign-in comes back, resolved in the app's language at that moment.
    /// `catalog` makes the public catalog session each restored or signed-in account reads and
    /// plays through.
    pub fn new(config: Config, pages: fn() -> Pages, catalog: Catalog) -> Self {
        Self {
            config,
            pages,
            catalog,
            pending: Mutex::default(),
            library_sync: AtomicBool::new(false),
            covers: Mutex::default(),
        }
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn covers(&self) -> MutexGuard<'_, Option<CoverStore>> {
        self.covers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Purges and fences any prior session's cover cache, then opens a signed-in session bound
    /// to a fresh [`CoverStore`].
    fn start_session(&self, account: Account) -> ProviderSession {
        let covers = {
            let mut slot = self.covers();
            if let Some(previous) = slot.take() {
                previous.purge();
            }
            let covers = CoverStore::new();
            *slot = Some(covers.clone());
            covers
        };
        crate::api::session(account, self.config.clone(), (self.catalog)(), covers)
    }

    /// Purges and fences the active session's cover cache, or clears any leftover disk cache when
    /// no session is active in memory.
    fn purge_covers(&self) {
        let mut slot = self.covers();
        match slot.take() {
            Some(covers) => covers.purge(),
            None => CoverStore::new().purge(),
        }
    }
}

#[async_trait]
impl MusicProvider for BrowserProvider {
    fn name(&self) -> &'static str {
        crate::NAME
    }

    /// It differs from the retired project's slug, so the two never share stored settings.
    fn slug(&self) -> &'static str {
        MUSICAT_ACCOUNT
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Default]
    }

    /// Hearts show for tracks, albums and artists once the API reports it keeps this account's
    /// library, and never for playlists.
    fn saves(&self, kind: MediaKind) -> bool {
        saves(self.library_sync.load(Ordering::Acquire), kind)
    }

    fn stored(&self) -> bool {
        Account::stored_id(&self.config).is_some()
    }

    /// The account's id in the Musicat API, read from the keychain.
    fn stored_account(&self) -> Option<String> {
        Account::stored_id(&self.config)
    }

    /// The Musicat API's host.
    fn reach(&self) -> Option<String> {
        let url = reqwest::Url::parse(&self.config.api).ok()?;
        url.host_str().map(str::to_owned)
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        let account = Account::restore(&self.config).await.map_err(failure)?;
        // set before the session is returned, so no heart is asked about on a stale answer
        self.library_sync.store(
            account.as_ref().is_some_and(|account| account.library_sync),
            Ordering::Release,
        );
        match account {
            Some(account) => Ok(Some(self.start_session(account))),
            None => {
                self.purge_covers();
                Ok(None)
            }
        }
    }

    /// Opens the Musicat sign-in in the browser and waits for it to come back. The app closing
    /// the input cancels the wait, and a cancelled sign-in keeps nothing: the account is kept
    /// only under the lock [`MusicProvider::abandon`] takes, and only if it has not cancelled.
    async fn sign_in(
        &self,
        method: SignIn,
        prompt: PromptSink,
        mut input: InputSource,
    ) -> Result<ProviderSession> {
        anyhow::ensure!(
            method == SignIn::Default,
            "the Musicat account signs in in the browser"
        );
        let serial = {
            let mut pending = self.pending();
            pending.serial += 1;
            pending.abandoned = false;
            pending.kept = false;
            pending.serial
        };
        let pages = (self.pages)();
        let attempt = tokio::select! {
            biased;
            () = closed(&mut input) => return Err(cancelled()),
            attempt = Attempt::begin(self.config.clone()) => attempt.map_err(failure)?,
        };
        prompt(SignInPrompt::Url(attempt.url().to_owned()));
        // the sender stays alive for the wait, since dropping it cancels the attempt
        let (_cancel, waiting) = oneshot::channel();
        let account = tokio::select! {
            biased;
            () = closed(&mut input) => return Err(cancelled()),
            account = attempt.finish(pages, waiting) => account.map_err(failure)?,
        };
        let mut pending = self.pending();
        // a cancel may land after the wait finished and before the input was seen closed
        if pending.abandoned || pending.serial != serial {
            return Err(cancelled());
        }
        account.persist(&self.config)?;
        pending.kept = true;
        self.library_sync
            .store(account.library_sync, Ordering::Release);
        drop(pending);
        Ok(self.start_session(account))
    }

    /// Cancels the sign-in under way. One that already kept its account, because the app
    /// cancelled after it finished but before taking it, forgets that account again, since
    /// keeping it replaced whatever was kept before.
    fn abandon(&self) {
        let mut pending = self.pending();
        pending.abandoned = true;
        if !std::mem::take(&mut pending.kept) {
            return;
        }
        self.library_sync.store(false, Ordering::Release);
        let forgotten = Account::forget(&self.config);
        self.purge_covers();
        if let Err(error) = forgotten {
            log::warn!("musicat: cannot forget the cancelled browser sign-in: {error:#}");
        }
    }

    fn sign_out(&self) {
        if let Err(error) = self.try_sign_out() {
            log::warn!("musicat: cannot forget the browser sign-in: {error:#}");
        }
    }

    /// Ends the account for this run even when the keychain keeps its entry, which the error
    /// reports. Trying again removes the entry once the keychain lets it.
    fn try_sign_out(&self) -> Result<()> {
        self.library_sync.store(false, Ordering::Release);
        let forgotten = Account::forget(&self.config);
        self.purge_covers();
        forgotten
    }
}

/// Waits until the app closes the sign-in's input, which is how it says the listener cancelled.
async fn closed(input: &mut InputSource) {
    while input.recv().await.is_some() {}
}

fn cancelled() -> anyhow::Error {
    anyhow!(Problem::Cancelled).context(SignInFailure(SignInProblem::Cancelled))
}

/// Whether a heart shows for `kind`: tracks, albums and artists when the API keeps the library
/// (`library_sync`), and never playlists.
fn saves(library_sync: bool, kind: MediaKind) -> bool {
    library_sync && !matches!(kind, MediaKind::Playlist)
}

/// The browser sign-in's error, with the sign-in problem the app shows for it.
fn failure(error: anyhow::Error) -> anyhow::Error {
    let problem = match Problem::of(&error) {
        Some(Problem::Cancelled | Problem::Declined) => SignInProblem::Cancelled,
        Some(Problem::Unreachable) => SignInProblem::Network,
        Some(Problem::Refused) => SignInProblem::Refused,
        Some(Problem::Rejected) => SignInProblem::Credentials,
        Some(Problem::TimedOut) | None => return error,
    };
    error.context(SignInFailure(problem))
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use identity::Problem;
    use music::{MediaKind, SignInFailure, SignInProblem};

    use super::{failure, saves};

    fn problem(error: &anyhow::Error) -> Option<SignInProblem> {
        error
            .downcast_ref::<SignInFailure>()
            .map(|failure| failure.0)
    }

    /// A restore of a stored account that meets a Musicat API answering 503 reads as a lost
    /// network, so the app keeps the account and carries on offline instead of dropping it.
    /// The text alone does not read as offline, so the mapping is what keeps it.
    #[test]
    fn an_unavailable_api_reads_as_a_lost_network() {
        let error = anyhow!("the Musicat API answered 503 Service Unavailable")
            .context(Problem::Unreachable);
        assert!(!music::trouble::offline(&format!("{error:#}")));
        assert_eq!(problem(&failure(error)), Some(SignInProblem::Network));
    }

    /// An API without library sync shows no heart; one with it shows them for everything but
    /// playlists.
    #[test]
    fn hearts_need_library_sync_and_skip_playlists() {
        let kinds = [
            MediaKind::Track,
            MediaKind::Album,
            MediaKind::Artist,
            MediaKind::Playlist,
        ];
        assert!(kinds.iter().all(|kind| !saves(false, *kind)));
        let shown: Vec<bool> = kinds.iter().map(|kind| saves(true, *kind)).collect();
        assert_eq!(shown, [true, true, true, false]);
    }

    #[test]
    fn a_rejected_sign_in_reads_as_stale_credentials() {
        let error = anyhow!("cannot read the Musicat API's account").context(Problem::Rejected);
        assert_eq!(problem(&failure(error)), Some(SignInProblem::Credentials));
    }
}
