//! The Musicat account signed in through the system browser with the Musicat application's
//! public client. It keeps one account in the keychain and reaches the Musicat API with that
//! account's bearer token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use identity::{Account, Attempt, Config, Pages, Problem};
use music::{
    InputSource, MUSICAT_ACCOUNT, MediaKind, MusicProvider, PlaybackFactory, PromptSink,
    ProviderSession, SignIn, SignInFailure, SignInProblem, SignInPrompt,
};
use tokio::sync::oneshot;

use crate::api::{CoverStore, LookupAccount};

/// Makes the public catalog session the Musicat account browses through.
type Catalog = Arc<dyn Fn() -> ProviderSession + Send + Sync>;
/// Makes the guest playback engine for one Musicat account, scoped to its vault shelf. `left`
/// flips true on explicit sign-out before the account's vault is cleared, fencing any late write.
/// With `online` false, the engine plays only kept tracks with no network.
type Playback = Arc<dyn Fn(&str, Arc<AtomicBool>, bool) -> Arc<dyn PlaybackFactory> + Send + Sync>;

/// The Musicat account behind the browser sign-in.
pub struct BrowserProvider {
    config: Config,
    pages: fn() -> Pages,
    /// A fresh public catalog session for each account that restores or signs in.
    catalog: Catalog,
    soundcloud_search: Arc<AtomicBool>,
    /// The account another provider offers to connect beside this one, whose playlists each
    /// session reads under linked ids.
    linked: Option<Arc<dyn music::linked::LinkedLibrary>>,
    /// A fresh account-scoped guest playback engine for online or offline playback.
    playback: Playback,
    /// The newest sign-in, shared with [`MusicProvider::abandon`] so a cancel and the keeping
    /// of its account never cross.
    pending: Mutex<Pending>,
    /// The account and engine fences opened in this run, so an explicit sign-out fences every
    /// live or offline engine and purges that account's vault even if the keychain fails.
    active: Mutex<Active>,
    /// Whether the newest account to restore or sign in has its library kept by the API. It is
    /// set before that account's session is returned and cleared on sign-out.
    library_sync: AtomicBool,
    /// Weak handle to the active session's cover cache, upgraded on sign-out or replacement so
    /// private playlist covers are purged immediately and also drop on their own when the final
    /// session reference ends.
    covers: CoverSlot,
    lyrics: LookupAccount,
}

/// Holds a weak handle to the active session's cover cache so dropping the final session
/// reference purges cached files automatically while explicit sign-out or replacement purges
/// eagerly.
#[derive(Default)]
struct CoverSlot(Mutex<Weak<CoverStore>>);

impl CoverSlot {
    fn lock(&self) -> MutexGuard<'_, Weak<CoverStore>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Tracks `next` weakly and purges any prior live session cache.
    fn replace(&self, next: &Arc<CoverStore>) {
        let previous = {
            let mut slot = self.lock();
            std::mem::replace(&mut *slot, Arc::downgrade(next))
        };
        if let Some(previous) = previous.upgrade() {
            previous.purge();
        }
    }

    /// Clears the tracked handle and purges the active session cache if it is still alive.
    fn purge(&self) {
        let previous = {
            let mut slot = self.lock();
            std::mem::take(&mut *slot)
        };
        if let Some(covers) = previous.upgrade() {
            covers.purge();
        }
    }
}

/// The account and live engine fences opened in this run.
#[derive(Default)]
struct Active {
    account: Option<String>,
    fences: Vec<Arc<AtomicBool>>,
    signing_out: Weak<()>,
}

impl Active {
    /// A heartbeat or offline transition can replace the engine while cleanup runs.
    fn open(&mut self, account: &str) -> Arc<AtomicBool> {
        if self.account.as_deref() != Some(account) {
            self.stop_writes();
            self.account = Some(account.to_owned());
        } else {
            self.fences.retain(|fence| Arc::strong_count(fence) > 1);
        }
        let left = Arc::new(AtomicBool::new(self.signing_out.upgrade().is_some()));
        self.fences.push(left.clone());
        left
    }

    fn stop_writes(&mut self) {
        for fence in self.fences.drain(..) {
            fence.store(true, Ordering::Release);
        }
    }

    fn fence_until(&mut self, until: Weak<()>) {
        self.signing_out = until;
        self.stop_writes();
    }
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
    /// `catalog` makes the public catalog session each restored or signed-in account reads
    /// through, and `playback` makes the account-scoped guest playback engine.
    pub fn new(config: Config, pages: fn() -> Pages, catalog: Catalog, playback: Playback) -> Self {
        Self {
            config,
            pages,
            catalog,
            soundcloud_search: Arc::new(AtomicBool::new(true)),
            linked: None,
            playback,
            pending: Mutex::default(),
            active: Mutex::default(),
            library_sync: AtomicBool::new(false),
            covers: CoverSlot::default(),
            lyrics: LookupAccount::default(),
        }
    }

    /// Shares the desktop's search preference with existing and future Musicat sessions.
    pub fn with_soundcloud_search(mut self, include: Arc<AtomicBool>) -> Self {
        self.soundcloud_search = include;
        self
    }

    /// Reads the playlists of the account `linked` connects beside this one, when a provider
    /// offers one. The session only ever reads through it, as the account signed in.
    pub fn with_linked(mut self, linked: Option<Arc<dyn music::linked::LinkedLibrary>>) -> Self {
        self.linked = linked;
        self
    }

    /// Only the built-in Musicat API receives online lyrics traffic.
    pub fn online_lyrics(&self) -> Option<crate::OnlineLyrics> {
        (self.config.api == identity::API)
            .then(|| crate::OnlineLyrics::for_account(self.lyrics.clone()))
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn active(&self) -> MutexGuard<'_, Active> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Builds an account-scoped playback engine and records its late-write fence under `account`.
    fn open_playback(&self, account: &str, online: bool) -> Arc<dyn PlaybackFactory> {
        let left = self.active().open(account);
        (self.playback)(account, left, online)
    }

    /// Purges and fences any prior session's cover cache, then opens a signed-in session bound
    /// to an account-scoped playback engine and a fresh [`CoverStore`].
    fn start_session(&self, account: Account) -> ProviderSession {
        let playback = self.open_playback(&account.id, true);
        let covers = Arc::new(CoverStore::new());
        self.covers.replace(&covers);
        crate::api::session(
            account,
            self.config.clone(),
            &self.lyrics,
            (self.catalog)(),
            playback,
            covers,
            crate::api::Beside {
                soundcloud_search: self.soundcloud_search.clone(),
                linked: self.linked.clone(),
            },
        )
    }

    /// Purges and fences the active session's cover cache if one is still alive.
    fn purge_covers(&self) {
        self.covers.purge();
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

    fn link(&self, link: &str) -> Option<music::link::Linked> {
        music::link::soundcloud(link).then(|| music::link::Linked::Guest(link.trim().to_owned()))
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

    fn cleanup_owner(&self) -> Result<Option<String>> {
        Account::cleanup_owner(&self.config)
    }

    fn publish_sign_out(
        &self,
        owner: Option<&str>,
        staged: &mut tempfile::TempPath,
        publish: Box<dyn FnOnce() -> Result<()> + '_>,
    ) -> Result<()> {
        Account::publish_sign_out(&self.config, owner, staged, publish)
    }

    fn fence_playback(&self, until: Weak<()>) {
        self.active().fence_until(until);
    }

    fn playback_account(&self) -> Option<String> {
        self.active().account.clone()
    }

    /// The Musicat API's host.
    fn reach(&self) -> Option<String> {
        let url = reqwest::Url::parse(&self.config.api).ok()?;
        url.host_str().map(str::to_owned)
    }

    /// Plays the kept songs and downloads of the stored Musicat account while offline, with no
    /// network access.
    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        let account = Account::stored_id(&self.config).or_else(|| self.playback_account())?;
        Some(self.open_playback(&account, false))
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
                self.lyrics.clear();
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
        self.lyrics.clear();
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

    /// Session has already journaled the exact audio owners. Do not select them again
    /// from the keychain or let an audio retry prevent credential removal.
    fn try_sign_out(&self) -> Result<()> {
        self.lyrics.clear();
        self.library_sync.store(false, Ordering::Release);
        {
            let mut active = self.active();
            active.stop_writes();
            active.account = None;
        }
        self.purge_covers();
        Account::forget(&self.config)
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
    use std::path::PathBuf;
    use std::sync::Arc;

    use anyhow::anyhow;
    use identity::Problem;
    use music::{MediaKind, SignInFailure, SignInProblem};
    use uuid::Uuid;

    use super::{CoverSlot, failure, saves};
    use crate::api::CoverStore;

    fn problem(error: &anyhow::Error) -> Option<SignInProblem> {
        error
            .downcast_ref::<SignInFailure>()
            .map(|failure| failure.0)
    }

    /// A restore of a stored account that meets a Musicat API answering 503 reads as a lost
    /// network, so the app keeps the account and carries on offline instead of dropping it.
    /// The text alone does not read as offline, so the mapping is what keeps it.
    #[test]
    fn sign_out_fences_a_reconnected_engine_but_not_a_later_sign_in() {
        let mut active = super::Active::default();
        let original = active.open("a");
        let transition = std::sync::Arc::new(());
        active.fence_until(std::sync::Arc::downgrade(&transition));
        let replacement = active.open("a");
        drop(transition);
        assert!(original.load(std::sync::atomic::Ordering::Acquire));
        assert!(replacement.load(std::sync::atomic::Ordering::Acquire));
        assert!(!active.open("a").load(std::sync::atomic::Ordering::Acquire));
    }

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

    /// The provider's weak cover slot lets dropping the last session reference purge cached files
    /// automatically, upgrades to purge on replacement or sign-out, and is a no-op when empty.
    #[test]
    fn cover_slot_purges_on_session_drop_replacement_and_explicit_purge() {
        const SAMPLE_WEBP: &[u8] = b"RIFF\x04\x00\x00\x00WEBPVP8L";
        let playlist = Uuid::from_u128(1);
        let file_of = |url: &str| PathBuf::from(url.strip_prefix("file://").unwrap());

        let slot = CoverSlot::default();
        slot.purge();

        // Dropping the last strong session reference purges files even without sign-out.
        let root_a = tempfile::tempdir().unwrap();
        let session_a = Arc::new(CoverStore::with_dir(root_a.path().to_path_buf()));
        slot.replace(&session_a);
        let path_a = file_of(&session_a.store_for_test(playlist, 1, SAMPLE_WEBP).unwrap());
        let dir_a = path_a.parent().unwrap().to_path_buf();
        assert!(path_a.exists());
        drop(session_a);
        assert!(!path_a.exists());
        assert!(!dir_a.exists());
        slot.purge();

        // Replacing a live session upgrades and purges the prior cache while keeping the new one.
        let root_b = tempfile::tempdir().unwrap();
        let root_c = tempfile::tempdir().unwrap();
        let session_b = Arc::new(CoverStore::with_dir(root_b.path().to_path_buf()));
        let session_c = Arc::new(CoverStore::with_dir(root_c.path().to_path_buf()));
        slot.replace(&session_b);
        let path_b = file_of(&session_b.store_for_test(playlist, 1, SAMPLE_WEBP).unwrap());
        assert!(path_b.exists());
        slot.replace(&session_c);
        assert!(!path_b.exists());
        assert_eq!(session_b.store_for_test(playlist, 2, SAMPLE_WEBP), None);

        // Explicit purge upgrades and fences the live session cache.
        let path_c = file_of(&session_c.store_for_test(playlist, 1, SAMPLE_WEBP).unwrap());
        assert!(path_c.exists());
        slot.purge();
        assert!(!path_c.exists());
        assert_eq!(session_c.store_for_test(playlist, 2, SAMPLE_WEBP), None);
    }
}
