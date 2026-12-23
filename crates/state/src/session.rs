use std::collections::HashMap;
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Error;
use gpui::{App, Context, Entity, EventEmitter, Task};
use i18n::t;
use music::features::{Downloads, PlaylistManagement, Qualities, WholeAnswers};
use music::link::Linked;
use music::{
    Catalog, Features, ItemId, MediaKind, MusicApi, MusicProvider, Offer, PlaybackFactory,
    Playlist, PromptSink, ProviderSession, ScanDepth, ScanReport, Shape, SignIn, SignInFailure,
    SignInProblem, SignInPrompt, Track, TrackId, UserProfile,
};
use storage::Database;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

use crate::catalog::CatalogSource;
use crate::settings::AppSettings;
use crate::sign_in_window::{self, CookieWindow, SecretInput};
use crate::{Io, Network, Outcome, Scan, Shelf, Target, Toast, Toasts, join};

const HEARTBEAT: Duration = Duration::from_secs(30);
const BACKOFF: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// The saved owner could not be verified, so no cleanup or credential removal was started.
#[derive(Debug)]
struct UnverifiedOwner;

impl std::fmt::Display for UnverifiedOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot verify the saved sign-in")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub problem: Option<SignInProblem>,
    pub summary: String,
    pub detail: Option<String>,
}

impl Failure {
    pub(crate) fn new(error: &Error) -> Self {
        let reason = format!("{error:#}");
        let problem = error
            .downcast_ref::<SignInFailure>()
            .map(|failure| failure.0)
            .or_else(|| music::trouble::offline(&reason).then_some(SignInProblem::Network));
        let detail = error
            .chain()
            .skip(1)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        Self {
            problem,
            summary: error.to_string(),
            detail: (!detail.is_empty()).then(|| detail.join(": ")),
        }
    }

    /// Whether the sign-in failed because there was no network, rather than because the account
    /// was refused. A provider that was only unreachable is still the user's.
    pub fn offline(&self) -> bool {
        self.problem == Some(SignInProblem::Network)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    SignedOut,
    Restoring,
    Authorizing(Option<SignInPrompt>),
    SignedIn(UserProfile),
    /// The stored account could not be reached. It is still the user's, so nothing is signed
    /// out: the app stays on whatever the library kept and on the local files, and tries the
    /// account again by itself once the network is back.
    Offline(Failure),
    Failed(Failure),
}

pub enum SessionEvent {
    SignedIn,
    SignedOut,
    Reconnected,
    /// Offline mode let go of a live account. What was loaded stays, but nothing reaches the
    /// network until the account signs in again.
    WentOffline,
    LocalChanged,
}

pub struct ProviderInfo {
    pub slug: &'static str,
    /// The provider the account belongs to, the same for every account of one provider.
    pub kind: &'static str,
    pub name: &'static str,
    /// What tells the account apart from the provider's other accounts, for a provider that
    /// keeps one account per server: the server's own name or the username, never its address.
    pub label: Option<String>,
    /// The account's place among the provider's accounts that share its `label`, from 2 on, so
    /// a list can still tell them apart. The first of them has none.
    pub number: Option<usize>,
    /// Whether the provider has more than one account stored, so a list has to tell them apart
    /// by `label`.
    pub several: bool,
    /// Whether this is the empty slot that adds another account to a provider that already has
    /// one.
    pub spare: bool,
    pub options: Vec<SignIn>,
    /// Whether this is the Musicat account signed in through the system browser, which the
    /// welcome offers alone.
    pub browser: bool,
    pub web_sign_in: bool,
    pub stored: bool,
    /// Whether what is stored is an anonymous session rather than an account.
    pub guest: bool,
    pub active: bool,
    pub pending: bool,
    pub error: Option<Failure>,
    /// Whether the app may run on this account: one of the identity provider's, or any account
    /// when there is no identity provider. Lists that switch accounts leave the rest out.
    pub admitted: bool,
}

/// A place music can be played from: an account slot of a streaming provider, or the music
/// folders played offline. Every list that offers where to listen walks these, so offline is
/// never left out of one.
pub enum Source {
    Account(ProviderInfo),
    /// The music folders, under the slug the settings remember a local-only run by.
    Offline {
        slug: &'static str,
        active: bool,
    },
}

/// A service whose public catalog search asks beside the signed-in account, such as YouTube
/// Music while Musicat is signed in. Its results keep the service's own ids, so they are told
/// apart from the account's by this, never by their text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outside {
    /// The provider's kind, the same for each of its accounts.
    pub kind: &'static str,
    /// What the service is called, as a section of results is headed.
    pub name: &'static str,
}

/// A blocking purge closure armed under a late-write fence on sign-out.
type Purge = Box<dyn FnOnce() + Send>;

/// Which stored audio and download indices belong to the session now, for storage usage,
/// clearing cache, and removing all downloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StorageScope {
    /// One signed-in, restoring, or offline Musicat account: only its own vault folders and
    /// download rows are measured or removed, leaving every other account and service alone.
    Account {
        provider: &'static str,
        account: String,
    },
    /// A Musicat build with no active account (signed out): nothing of any account is measured or
    /// removed.
    None,
    /// A non-Musicat provider with no identity provider: preserves whole-vault storage controls.
    All,
}

pub struct Session {
    state: SessionState,
    providers: Vec<Arc<dyn MusicProvider>>,
    active: Option<usize>,
    awaiting: Option<usize>,
    resume: Option<(usize, UserProfile)>,
    /// The providers a restore has already given up on, so falling back never comes round to
    /// one of them again. A sign-in that lands empties it.
    passed: Vec<usize>,
    error: Option<(usize, Failure)>,
    settings: Entity<AppSettings>,
    database: Database,
    client: Option<Arc<dyn MusicApi>>,
    /// Incremented at sign-in before observers run. Refreshing the same session keeps it.
    streaming_epoch: u64,
    catalog: Option<Arc<CatalogSource>>,
    playback: Option<Arc<dyn PlaybackFactory>>,
    shape: Shape,
    authenticated: bool,
    features: Features,
    io: Io,
    task: Option<Task<()>>,
    prompt_task: Option<Task<()>>,
    input: Option<UnboundedSender<String>>,
    /// The browser window a `SignInPrompt::Secret` opened, while it is up.
    window: Option<webview::Page>,
    window_task: Option<Task<()>>,
    /// Whether this run uses only local folders, independently of a stored streaming account.
    local_only: bool,
    local_provider: Arc<dyn MusicProvider>,
    local_folders: Vec<PathBuf>,
    /// Retains folder ordering across multiple outstanding removal Undo actions.
    local_order: Vec<PathBuf>,
    local_client: Option<Arc<dyn MusicApi>>,
    /// The songs a scan just read, held only until the queue has taken the fresh tags of the
    /// ones it holds from them, since the library keeps its own copy of every song.
    local_tracks: HashMap<TrackId, Track>,
    local_report: ScanReport,
    local_catalog: Option<Arc<CatalogSource>>,
    local_playback: Option<Arc<dyn PlaybackFactory>>,
    local_features: Features,
    local_task: Option<Task<()>>,
    /// Protects a newer folder selection from a scan that was already finishing when cancelled.
    local_revision: u64,
    /// The scan warning for the current folder selection, withdrawn when that selection changes.
    local_warning: Option<usize>,
    /// Whether a local scan is under way, so the UI can show its progress.
    scanning: bool,
    /// The deepest scan asked for since the last one finished. One of at least `Changed` depth is
    /// one the user started, so its end is reported, and an automatic rescan that cancels it
    /// takes the depth and the report over.
    scan_depth: ScanDepth,
    /// The watch over `watched_folders`, which rescans once other apps changed files in them.
    folder_watch: Option<Task<()>>,
    watched_folders: Vec<PathBuf>,
    /// Whether the local folders changed during a scan, so one more follows it.
    folders_changed: bool,
    /// Whether the scan about to start is one a folder change asked for. It says nothing when it
    /// ends, and posts its warning again only when what it found wrong changed.
    watched_scan: bool,
    watch: Option<Task<()>>,
    reconnect: Option<Task<()>>,
    reconnecting: bool,
    attempt: usize,
    /// Whether the account signed in now is the sign-in this computer kept, reopened at launch,
    /// rather than one signed in afresh.
    reopened: bool,
    /// Counts the restores and sign-ins begun, so a sign-out's retry button, which holds the count
    /// it was made at, does nothing once a newer credential may have taken the old one's place.
    sign_ins: u64,
    signing_out: Option<Task<()>>,
    restore_after_sign_out: bool,
    /// The sign-out retry toast up now, withdrawn when a sign-in or restore begins.
    retry_toast: Option<usize>,
}

impl EventEmitter<SessionEvent> for Session {}

/// A Musicat account was signed out by a listener who asked for the account connected beside it
/// to leave with it. It is emitted after the sign-out's own event, so whoever ends that
/// connection can still tell the listener when its sign-in could not be removed.
pub(crate) struct LinkedLeft;

impl EventEmitter<LinkedLeft> for Session {}

impl CookieWindow for Session {
    fn window(&mut self) -> &mut Option<webview::Page> {
        &mut self.window
    }

    fn window_closed(&mut self, cx: &mut Context<Self>) {
        self.cancel_sign_in(cx);
    }

    fn window_cookies(&mut self, header: String, cx: &mut Context<Self>) {
        self.submit_input(header, cx);
    }
}

impl Session {
    pub fn new(
        providers: Vec<Arc<dyn MusicProvider>>,
        local_provider: Arc<dyn MusicProvider>,
        settings: Entity<AppSettings>,
        database: Database,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        let remembered = settings.read(cx).provider().to_string();
        let providers: Vec<Arc<dyn MusicProvider>> = providers
            .into_iter()
            .flat_map(|provider| {
                let siblings = provider.siblings();
                std::iter::once(provider).chain(siblings)
            })
            .collect();
        let local_folders = settings.read(cx).local_folders().to_vec();
        // a further account signed out since leaves its slug behind, and its provider's first
        // account takes over, handing on from there like any account that cannot be opened
        let active = providers
            .iter()
            .position(|provider| provider.slug() == remembered)
            .or_else(|| {
                let kind = music::credentials::kind(&remembered);
                (kind != remembered)
                    .then(|| {
                        providers
                            .iter()
                            .position(|provider| provider.slug() == kind)
                    })
                    .flatten()
            });
        let local_playback = local_provider.playback_factory();
        let mut session = Self {
            state: SessionState::SignedOut,
            providers,
            active,
            awaiting: None,
            resume: None,
            passed: Vec::new(),
            error: None,
            settings,
            database,
            client: None,
            streaming_epoch: 0,
            catalog: None,
            playback: None,
            shape: Shape::Saved,
            authenticated: false,
            features: Features::default(),
            io,
            task: None,
            prompt_task: None,
            input: None,
            window: None,
            window_task: None,
            local_only: remembered == local_provider.slug(),
            local_provider,
            local_order: local_folders.clone(),
            local_folders,
            local_client: None,
            local_tracks: HashMap::new(),
            local_report: ScanReport::default(),
            local_catalog: None,
            local_playback,
            local_features: Features::default(),
            local_task: None,
            local_revision: 0,
            local_warning: None,
            scanning: false,
            scan_depth: ScanDepth::Quick,
            folder_watch: None,
            watched_folders: Vec::new(),
            folders_changed: false,
            watched_scan: false,
            watch: None,
            reconnect: None,
            reconnecting: false,
            attempt: 0,
            reopened: false,
            sign_ins: 0,
            signing_out: None,
            restore_after_sign_out: false,
            retry_toast: None,
        };
        session.keep_spares();
        // a launch opens only on the identity provider, whatever another provider or a
        // local-only run left remembered; their kept sign-ins stay where they are
        (session.active, session.local_only) =
            launch_on(&session.kinds(), session.active, session.local_only);
        session.restore_local(cx);
        session
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Whether the account signed in now reopened the sign-in this computer kept. A queue saved
    /// before queues named their account can only be that sign-in's, since signing out used to
    /// wipe the saved queue.
    pub(crate) fn reopened(&self) -> bool {
        self.reopened
    }

    /// Whose list of downloads is in use: for Musicat, only the session's trustworthy saved
    /// account (never an ownerless key); for other providers, the stored account when present or
    /// the provider's slug.
    pub(crate) fn downloads_list(&self) -> Option<Arc<str>> {
        let provider = &self.providers[self.active?];
        let is_musicat = provider.is_musicat_account();
        let saved = match is_musicat {
            true => self.saved_account(),
            false => None,
        };
        let stored = match is_musicat {
            true => None,
            false => provider.stored_account(),
        };
        downloads_list_for(
            provider.slug(),
            is_musicat,
            saved.as_deref(),
            stored.as_deref(),
        )
    }

    /// Which stored audio and download indices the session owns right now.
    pub(crate) fn storage_scope(&self) -> StorageScope {
        let has_identity = self.identity().is_some();
        let on_musicat = has_identity && self.on_identity();
        let (slug, saved) = match on_musicat {
            true => (self.provider_slug(), self.saved_account()),
            false => (None, None),
        };
        storage_scope_for(has_identity, on_musicat, slug, saved)
    }

    /// Read the selected channel once per sign-in, including a restore without
    /// a live client. Older credentials with no page keep a local key until
    /// sign-out without ever rewriting their saved credentials.
    fn remember_timing(&self, index: usize, cx: &mut Context<Self>) {
        let provider = &self.providers[index];
        if provider.kind() != music::YOUTUBE {
            return;
        }
        self.settings.update(cx, |settings, cx| {
            let owner = if provider.stored() && !provider.stored_guest() {
                provider
                    .stored_timing_owner()
                    .or_else(|| settings.youtube_timing().map(str::to_owned))
                    .or_else(|| Some(uuid::Uuid::new_v4().to_string()))
            } else {
                None
            };
            settings.set_youtube_timing(owner, cx);
        });
    }

    /// The download list alone can name both a guest and a signed-in catalog.
    /// Keep their lyric timing separate even when restoring without a client.
    pub(crate) fn lyric_scope(&self, cx: &App) -> Option<(Arc<str>, bool)> {
        let provider = &self.providers[self.active?];
        let list = self.downloads_list()?;
        let guest = match self.client {
            Some(_) => self.guest(),
            None => self.providers[self.active?].stored_guest(),
        };
        if !guest && provider.kind() == music::YOUTUBE {
            let owner = self.settings.read(cx).youtube_timing()?;
            return Some((format!("{list}/{owner}").into(), false));
        }
        Some((list, guest))
    }

    /// The signed-in account, which the saved play queue belongs to.
    pub(crate) fn account_id(&self) -> Option<&str> {
        match &self.state {
            SessionState::SignedIn(profile) => Some(&profile.id),
            _ => None,
        }
    }

    /// The account whose saved data is in use: the signed-in one, or while a stored sign-in
    /// signs back in or carries on offline, that stored account, for a provider that can tell
    /// which it is.
    pub(crate) fn saved_account(&self) -> Option<String> {
        match &self.state {
            SessionState::Restoring | SessionState::Offline(_) => {
                self.providers[self.active?].stored_account()
            }
            _ => self.account_id().map(str::to_owned),
        }
    }

    /// Which streaming sign-in owns a pending operation, independent of client replacement.
    pub(crate) fn streaming_epoch(&self) -> Option<u64> {
        self.client.as_ref().map(|_| self.streaming_epoch)
    }

    pub fn client(&self) -> Option<Arc<dyn MusicApi>> {
        self.client.clone()
    }

    /// Whether Offline was selected as the music source. Streaming accounts remain stored.
    pub fn local_only(&self) -> bool {
        self.local_only
    }

    /// The library shown by the main Library page and searched in this run.
    pub fn primary_shelf(&self) -> Shelf {
        match self.local_only {
            true => Shelf::Local,
            false => Shelf::Streaming,
        }
    }

    /// The source for browsing and searching, without exposing a concrete provider.
    pub fn browsing_client(&self) -> Option<Arc<dyn MusicApi>> {
        self.client_of(self.primary_shelf())
    }

    /// Starts a local-only run and remembers it without opening a streaming session.
    pub fn use_local(&mut self, cx: &mut Context<Self>) {
        if self.identity().is_some() {
            log::warn!("session: a local-only run needs no identity provider, refused");
            return;
        }
        self.release(cx);
        self.active = None;
        self.local_only = true;
        self.settings.update(cx, |settings, cx| {
            settings.set_provider(self.local_slug(), cx);
        });
        self.state = SessionState::SignedIn(self.local_profile());
        cx.notify();
        cx.emit(SessionEvent::SignedIn);
    }

    /// The profile an offline run is signed in as.
    fn local_profile(&self) -> UserProfile {
        UserProfile {
            id: self.local_slug().to_owned(),
            display_name: t!("login-offline-title").to_string(),
            avatar: None,
        }
    }

    /// Takes a sign-in started offline back to the offline run it left. That run is still
    /// loaded, so nothing is released and the queue keeps playing.
    fn back_to_local(&mut self, cx: &mut Context<Self>) {
        self.state = SessionState::SignedIn(self.local_profile());
        cx.notify();
    }

    pub fn playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        self.playback.clone()
    }

    pub fn local_client(&self) -> Option<Arc<dyn MusicApi>> {
        self.local_client.clone()
    }

    /// Updated metadata for an indexed file, following an exact move when its old path is gone.
    pub(crate) fn refreshed_local_track(&self, id: &TrackId) -> Option<&Track> {
        self.local_tracks.get(id).or_else(|| {
            let moved = self
                .local_report
                .moved
                .iter()
                .find(|(from, _)| id == from.as_str())?;
            self.local_tracks.get(&TrackId::from(moved.1.as_str()))
        })
    }

    /// The client serving a shelf, if that shelf has a provider right now.
    pub fn client_of(&self, shelf: Shelf) -> Option<Arc<dyn MusicApi>> {
        match shelf {
            Shelf::Streaming => self.client.clone(),
            Shelf::Local => self.local_client.clone(),
        }
    }

    /// Whether the provider holding `shelf` lets the listener heart a `kind`, so the heart and
    /// its menu entry show only where they do something.
    pub fn saves(&self, shelf: Shelf, kind: MediaKind) -> bool {
        match shelf {
            Shelf::Streaming => self
                .active
                .is_some_and(|index| self.providers[index].saves(kind)),
            Shelf::Local => self.local_provider.saves(kind),
        }
    }

    /// Whether `playlist` can be edited or deleted on its shelf. Every non-Musicat provider edits
    /// its owned playlists through `MusicApi`; a browser-signed Musicat account edits and deletes
    /// only its own playlists and only when the API advertises `playlist_management`.
    pub fn edits_playlist(&self, playlist: &Playlist) -> bool {
        let shelf = Shelf::of(&playlist.id);
        let musicat_account = match shelf {
            Shelf::Local => false,
            Shelf::Streaming => {
                let Some(index) = self.active else {
                    return false;
                };
                self.providers[index].is_musicat_account()
            }
        };
        can_edit_playlist(playlist, musicat_account, self.features_of(shelf))
    }

    /// The playlist management capability for `playlist`, when its provider offers it and manages
    /// this playlist.
    pub fn playlist_management(&self, playlist: &Playlist) -> Option<Arc<dyn PlaylistManagement>> {
        if !playlist.owned {
            return None;
        }
        self.features_of(Shelf::of(&playlist.id))
            .get::<dyn PlaylistManagement>()
            .filter(|management| management.manages(playlist.id.as_str()))
    }

    /// What a shelf's library is made of. The local shelf is always a fixed catalog.
    pub fn shape_of(&self, shelf: Shelf) -> Shape {
        match shelf {
            Shelf::Streaming => self.shape,
            Shelf::Local => Shape::Catalog(Catalog::Fixed),
        }
    }

    pub(crate) fn catalog(&self, shelf: Shelf) -> Option<Arc<CatalogSource>> {
        match shelf {
            Shelf::Local => self.local_catalog.clone(),
            Shelf::Streaming => self.catalog.clone(),
        }
    }

    pub fn local_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        self.local_playback.clone()
    }

    /// The local provider itself, so a file can be read as a track without waiting for
    /// a scan: an explorer open may point outside every configured folder.
    pub fn local_provider(&self) -> Arc<dyn MusicProvider> {
        self.local_provider.clone()
    }

    /// The configured local library, independent of scan order or path encoding.
    pub(crate) fn local_roots(&self) -> std::collections::HashSet<PathBuf> {
        self.local_folders.iter().cloned().collect()
    }

    pub fn local_paths(&self) -> Vec<String> {
        self.local_folders
            .iter()
            .map(|path| path.display().to_string())
            .collect()
    }

    /// Every account slot worth showing, the accounts of one provider together and in the order
    /// they were added. A provider that keeps several accounts shows each stored one and a single
    /// empty slot to add another, and an empty slot shows anyway while it signs in or failed to.
    pub fn providers(&self) -> impl Iterator<Item = ProviderInfo> + '_ {
        let stored: Vec<bool> = self
            .providers
            .iter()
            .map(|provider| provider.stored())
            .collect();
        let mut kinds: Vec<&'static str> = Vec::new();
        for provider in &self.providers {
            let kind = provider.kind();
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let mut shown: Vec<(usize, bool)> = Vec::new();
        for kind in kinds {
            let slots: Vec<usize> = (0..self.providers.len())
                .filter(|&index| self.providers[index].kind() == kind)
                .collect();
            let accounts = slots.iter().filter(|&&index| stored[index]).count();
            let busy = |index: usize| {
                self.active == Some(index)
                    || self.awaiting == Some(index)
                    || self
                        .error
                        .as_ref()
                        .is_some_and(|(failed, _)| *failed == index)
            };
            let mut empty = false;
            for &index in &slots {
                let keep = stored[index] || busy(index);
                if keep {
                    empty |= !stored[index];
                    shown.push((index, accounts > 1));
                }
            }
            if !empty && let Some(&index) = slots.iter().find(|&&index| !stored[index]) {
                shown.push((index, accounts > 1));
            }
        }
        shown.sort_by_key(|&(index, _)| {
            let kind = self.providers[index].kind();
            let first = self
                .providers
                .iter()
                .position(|provider| provider.kind() == kind);
            (first, !stored[index], index)
        });
        let labels: Vec<Option<String>> = shown
            .iter()
            .map(|&(index, _)| {
                let provider = &self.providers[index];
                provider
                    .keeps_several()
                    .then(|| provider.account_name())
                    .flatten()
            })
            .collect();
        let numbers: Vec<Option<usize>> = (0..shown.len())
            .map(|place| {
                let label = labels[place].as_ref()?;
                let kind = self.providers[shown[place].0].kind();
                let before = (0..place)
                    .filter(|&earlier| {
                        labels[earlier].as_ref() == Some(label)
                            && self.providers[shown[earlier].0].kind() == kind
                    })
                    .count();
                (before > 0).then_some(before + 1)
            })
            .collect();
        shown.into_iter().zip(labels.into_iter().zip(numbers)).map(
            move |((index, several), (label, number))| {
                let provider = &self.providers[index];
                let kind = provider.kind();
                let spare = !stored[index]
                    && self
                        .providers
                        .iter()
                        .enumerate()
                        .any(|(other, sibling)| stored[other] && sibling.kind() == kind);
                ProviderInfo {
                    slug: provider.slug(),
                    kind,
                    name: provider.name(),
                    label,
                    number,
                    several,
                    spare,
                    options: provider.sign_in_options(),
                    browser: provider.is_musicat_account(),
                    // Asked in this order because answering `supported` starts a child process once
                    // on Linux, and only a provider that signs in with cookies is worth it.
                    web_sign_in: provider.web_sign_in().is_some() && webview::supported(),
                    stored: stored[index],
                    guest: provider.stored_guest(),
                    active: self.active == Some(index),
                    pending: self.awaiting == Some(index),
                    error: match &self.error {
                        Some((failed, failure)) if *failed == index => Some(failure.clone()),
                        _ => None,
                    },
                    admitted: self.admits(index),
                }
            },
        )
    }

    /// Every account slot `providers` lists, then offline unless an identity provider is
    /// required, since a local-only run would sit outside that account.
    pub fn sources(&self) -> impl Iterator<Item = Source> + '_ {
        let offline = Source::Offline {
            slug: self.local_slug(),
            active: self.local_only,
        };
        self.providers()
            .map(Source::Account)
            .chain(self.identity().is_none().then_some(offline))
    }

    /// The provider every run signs in to, Musicat: the first that is the browser-signed Musicat
    /// account. The app opens only on one of its accounts, and other services are capabilities
    /// under it.
    fn identity(&self) -> Option<usize> {
        identity_in(&self.kinds())
    }

    /// Whether the account at `index` may carry the app: one of the identity provider's, or any
    /// account when there is no identity provider.
    fn admits(&self, index: usize) -> bool {
        admitted_in(&self.kinds(), index)
    }

    /// Whether the account slot `slug` may carry the app, so a switch to it can be refused
    /// before anything waits on it. An unknown slug is not admitted.
    pub fn admits_slug(&self, slug: &str) -> bool {
        self.providers
            .iter()
            .position(|provider| provider.slug() == slug)
            .is_some_and(|index| self.admits(index))
    }

    /// Whether the session is on an account the app may run on, whatever its state. A
    /// local-only run or another provider's account is not, once an identity provider exists.
    pub fn on_identity(&self) -> bool {
        runs_on(&self.kinds(), self.active, self.local_only)
    }

    /// Whether the session is on an account of the identity provider, Musicat. Unlike
    /// [`Session::on_identity`], a build with no identity provider is never on it, so what
    /// Musicat's own catalog covers is not taken away from another provider's account.
    pub fn on_musicat(&self) -> bool {
        self.identity().is_some() && self.on_identity()
    }

    /// The account that can be connected beside the Musicat account, from the first provider
    /// that offers one, with that provider's name and kind.
    pub(crate) fn linked(&self) -> Option<crate::linked::Source> {
        self.providers.iter().find_map(|provider| {
            Some(crate::linked::Source {
                name: provider.name(),
                kind: provider.kind(),
                library: provider.linked()?,
            })
        })
    }

    /// The Musicat account a connection beside it would belong to: the one signed in now, when
    /// the session runs on a Musicat account rather than as a guest or on local files alone.
    pub(crate) fn linked_owner(&self) -> Option<String> {
        (self.on_musicat() && self.authenticated)
            .then(|| self.account_id().map(str::to_owned))
            .flatten()
    }

    /// Each account slot's provider kind and whether it can be the identity provider, the
    /// browser-signed Musicat account, for the identity rules.
    fn kinds(&self) -> Vec<(&'static str, bool)> {
        self.providers
            .iter()
            .map(|provider| (provider.kind(), provider.is_musicat_account()))
            .collect()
    }

    /// Adds an empty account slot to every provider that keeps several accounts and has none
    /// left, so there is always one to sign another server in to. A slot only joins the end of
    /// the list, which keeps every index the session holds pointing at the same account.
    fn keep_spares(&mut self) {
        let mut spares = Vec::new();
        for provider in &self.providers {
            let kind = provider.kind();
            if !provider.keeps_several() || provider.slug() != kind {
                continue;
            }
            let free = self
                .providers
                .iter()
                .any(|slot| slot.kind() == kind && !slot.stored());
            if !free {
                spares.extend(provider.spare());
            }
        }
        self.providers.extend(spares);
    }

    /// The providers with an account stored. A stored guest session is not an account, so it is
    /// left out even while it is the one in use.
    pub fn connected(&self) -> impl Iterator<Item = ProviderInfo> + '_ {
        self.providers().filter(|info| info.stored && !info.guest)
    }

    /// Whether a browser window matters right now: the current provider signs in through one,
    /// or no account is stored yet and the sign-in screen offers every provider.
    pub fn wants_browser(&self) -> bool {
        if self.local_only {
            return false;
        }
        match self.active {
            Some(index) => self.providers[index].web_sign_in().is_some(),
            None => !self.providers.iter().any(|provider| provider.stored()),
        }
    }

    pub fn forget(&mut self, slug: &str, cx: &mut Context<Self>) {
        // A replacement sign-in may have persisted its credential before the UI adopts it.
        if self.is_pending() {
            return;
        }
        if self.local_only && slug == self.local_slug() {
            return self.sign_out(cx);
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        if self.active == Some(index) {
            return self.sign_out(cx);
        }
        self.prepare_sign_out(index, false, cx);
    }

    pub fn switch(&mut self, slug: &str, cx: &mut Context<Self>) {
        if self.is_pending() {
            return;
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        if !self.admits(index) {
            log::warn!("session: switch refused because the identity provider is required");
            return;
        }
        if self.active == Some(index) && matches!(self.state, SessionState::SignedIn(_)) {
            return;
        }
        self.release(cx);
        self.local_only = false;
        self.active = Some(index);
        self.restore(cx);
    }

    pub fn provider_name(&self) -> Option<&'static str> {
        let provider = &self.providers[self.active?];
        Some(provider.name())
    }

    pub fn provider_slug(&self) -> Option<&'static str> {
        let provider = &self.providers[self.active?];
        Some(provider.slug())
    }

    /// The public catalogs of the providers that offer one, each with the provider it belongs
    /// to. Search asks them beside the signed-in account, leaving out the signed-in provider's
    /// own, which its session already searches.
    pub fn catalogs(&self) -> Vec<(Outside, Arc<dyn MusicApi>)> {
        self.providers
            .iter()
            .filter_map(|provider| {
                let outside = Outside {
                    kind: provider.kind(),
                    name: provider.name(),
                };
                Some((outside, provider.catalog()?))
            })
            .collect()
    }

    /// The provider the signed-in account belongs to, the same for each of its accounts.
    pub fn provider_kind(&self) -> Option<&'static str> {
        let provider = &self.providers[self.active?];
        Some(provider.kind())
    }

    /// The scope that owns the saved play queue, including a local-only run.
    pub(crate) fn playback_slug(&self) -> Option<&'static str> {
        match self.local_only {
            true => Some(self.local_slug()),
            false => self.provider_slug(),
        }
    }

    /// Builds the active provider's reachability check for execution on tokio.
    pub fn network_probe(&self) -> Option<futures::future::BoxFuture<'static, bool>> {
        self.providers.get(self.active?)?.network_probe()
    }

    /// What `link` points at, with the slug of the provider whose link it is. Every provider is
    /// asked, not only the current one.
    pub fn read_link(&self, link: &str) -> Option<(&'static str, Linked)> {
        self.providers
            .iter()
            .find_map(|provider| Some((provider.slug(), provider.link(link)?)))
    }

    /// The name of the provider `slug` and whether it has an account stored.
    pub fn account(&self, slug: &str) -> Option<(&'static str, bool)> {
        self.providers
            .iter()
            .find(|provider| provider.slug() == slug)
            .map(|provider| (provider.name(), provider.stored()))
    }

    pub fn local_slug(&self) -> &'static str {
        self.local_provider.slug()
    }

    /// The providers whose shelves are in use, an account kept offline included.
    pub fn active_slugs(&self) -> Vec<&'static str> {
        let mut slugs = Vec::new();
        if self.shelf_in_use(Shelf::Streaming) {
            slugs.extend(self.provider_slug());
        }
        if self.shelf_in_use(Shelf::Local) {
            slugs.push(self.local_slug());
        }
        slugs
    }

    /// Whether `shelf` belongs to an account in use, reached live or kept offline. An offline
    /// account has no client, yet its pins and what its library kept are still the listener's.
    pub fn shelf_in_use(&self, shelf: Shelf) -> bool {
        match shelf {
            Shelf::Streaming => {
                self.client.is_some() || matches!(self.state, SessionState::Offline(_))
            }
            Shelf::Local => self.local_client.is_some(),
        }
    }

    /// The slug of the provider that owns the album, artist, playlist or genre `id`.
    pub fn slug_for(&self, id: &ItemId) -> Option<&'static str> {
        match Shelf::of(id) {
            Shelf::Local => Some(self.local_provider.slug()),
            Shelf::Streaming => self.streaming_slug(),
        }
    }

    /// The slug of the signed-in streaming provider, or `None` while there is none.
    pub fn streaming_slug(&self) -> Option<&'static str> {
        self.active.map(|index| self.providers[index].slug())
    }

    /// The slug of the provider that owns the track `id`, or `None` for a station.
    pub fn track_slug(&self, id: &TrackId) -> Option<&'static str> {
        self.provider_for(id).map(|provider| provider.slug())
    }

    /// Whether the current provider's artwork urls can be handed to someone else. A
    /// self-hosted server's cannot, since they carry the credentials that fetch them.
    pub fn public_art(&self) -> bool {
        self.active
            .is_some_and(|index| self.providers[index].public_art())
    }

    /// The provider an id belongs to, whichever shelf it sits on. A radio station belongs to
    /// none, so its address never reaches a service that asks the provider of a track. Nor does
    /// an outside song, which no session of this app holds.
    pub fn provider_for(&self, id: &TrackId) -> Option<&dyn MusicProvider> {
        match id {
            TrackId::Local(_) => Some(self.local_provider.as_ref()),
            TrackId::Provider(_) => self.active.map(|index| self.providers[index].as_ref()),
            TrackId::Station(_) | TrackId::Outside(_) => None,
        }
    }

    /// The engine that plays the outside songs of the service of kind `service`, built from
    /// its public catalog with no sign-in. `None` for a service with no public catalog.
    pub fn outside_playback(&self, service: &str) -> Option<Arc<dyn PlaybackFactory>> {
        if let Some(guest) = self
            .features_of(Shelf::Streaming)
            .get::<dyn music::features::GuestCatalog>()
            && guest.service() == service
        {
            return Some(music::outside::route(guest.service(), guest.playback()));
        }
        let provider = self
            .providers
            .iter()
            .find(|provider| provider.kind() == service)?;
        Some(music::outside::route(
            provider.kind(),
            provider.catalog_playback()?,
        ))
    }

    /// Only an explicitly integrated guest can use the account's detail and radio
    /// routes. It still has no account shelf for favorites, sync or downloads.
    pub fn catalog_shelf(&self, id: &TrackId) -> Option<Shelf> {
        if let Some(service) = id.service() {
            let guest = self
                .features_of(Shelf::Streaming)
                .get::<dyn music::features::GuestCatalog>()?;
            return (guest.service() == service).then_some(Shelf::Streaming);
        }
        Shelf::of_track(id)
    }

    /// Whether the title of the song `id` opens the song's own page rather than its album's:
    /// an outside song of the public catalogue beside the account, where that service's songs
    /// stand on their own.
    pub fn song_stands_alone(&self, id: &TrackId) -> bool {
        let guest = self
            .features_of(Shelf::Streaming)
            .get::<dyn music::features::GuestCatalog>();
        stands_alone(
            id.service(),
            guest
                .as_ref()
                .map(|guest| (guest.service(), guest.songs_stand_alone())),
        )
    }

    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// Whether the active session is an anonymous guest session rather than an authenticated account.
    pub fn guest(&self) -> bool {
        self.client.is_some() && !self.authenticated
    }

    /// What the provider of `shelf` can do beyond listing and playing. Nothing is offered while
    /// that shelf has no provider, which is what the empty set means.
    pub fn features_of(&self, shelf: Shelf) -> &Features {
        match shelf {
            Shelf::Streaming => &self.features,
            Shelf::Local => &self.local_features,
        }
    }

    /// The stream levels the signed-in provider serves. The playback factory's come first when it
    /// names any, since a provider with a second engine serves other levels through it.
    pub fn qualities(&self) -> &'static [Offer] {
        self.playback
            .as_ref()
            .and_then(|playback| playback.qualities())
            .or_else(|| {
                self.features
                    .get::<Qualities>()
                    .map(|qualities| qualities.0)
            })
            .unwrap_or(&[])
    }

    /// Whether an empty playlist listing or lookup by id from the signed-in provider is an
    /// answer rather than a failure, see [`WholeAnswers`].
    pub fn answers_whole(&self) -> bool {
        self.features.has::<WholeAnswers>()
    }

    /// Whether the signed-in provider downloads tracks with the engine now in use.
    pub fn downloads(&self) -> bool {
        self.features.has::<Downloads>()
            && self
                .playback
                .as_ref()
                .is_none_or(|playback| playback.downloads())
    }

    pub(crate) fn signing_out(&self) -> bool {
        self.signing_out.is_some()
    }

    pub fn is_pending(&self) -> bool {
        self.signing_out.is_some()
            || matches!(
                self.state,
                SessionState::Restoring | SessionState::Authorizing(_)
            )
    }

    /// Opens the active provider's stored sign-in. One that cannot be opened hands over to the
    /// next provider with an account stored, so the sign-in page comes up only when there is no
    /// account at all to carry on with.
    pub fn restore(&mut self, cx: &mut Context<Self>) {
        if self.signing_out.is_some() && matches!(self.state, SessionState::Offline(_)) {
            self.restore_after_sign_out = true;
            return;
        }
        if self.is_pending() {
            return;
        }
        if self.local_only {
            return self.use_local(cx);
        }
        self.passed.clear();
        let Some(active) = self.active else {
            self.state = SessionState::SignedOut;
            cx.notify();
            cx.emit(SessionEvent::SignedOut);
            return;
        };
        self.restore_at(active, cx);
    }

    fn restore_at(&mut self, index: usize, cx: &mut Context<Self>) {
        self.supersede_retry(cx);
        self.active = Some(index);
        self.remember_timing(index, cx);
        // In offline mode the account is not reached at all. Going online tries it again.
        if self.settings.read(cx).offline_mode() && self.providers[index].stored() {
            log::info!("session: offline mode is on, carrying on offline");
            return self.carry_on_offline(offline_mode(), cx);
        }
        self.state = SessionState::Restoring;
        cx.notify();

        let provider = self.providers[index].clone();
        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let restored = join(io.spawn(async move { provider.restore().await })).await;

            this.update(cx, |this, cx| match restored {
                Ok(Some(session)) => this.signed_in(session, index, true, cx),
                Ok(None) => this.fall_back(index, None, cx),
                // An account that is only out of reach is kept, and the app carries on offline.
                Err(error) if waits_offline(&error, this.stored_active()) => {
                    this.failed(&error, cx)
                }
                Err(error) => this.fall_back(index, Some(&error), cx),
            })
            .ok();
        }));
    }

    /// Moves past a provider whose stored sign-in did not open, to the next provider with an
    /// account stored. The provider keeps its error for the settings page, and a toast says it
    /// could not sign back in, or that the provider invalidated the session when it refused the
    /// stored sign-in outright. With no account to go to, the session ends on Musicat's welcome
    /// rather than in a guest session nobody asked for; guest mode stays one choice away there.
    fn fall_back(&mut self, failed: usize, error: Option<&Error>, cx: &mut Context<Self>) {
        let provider = self.providers[failed].clone();
        self.passed.push(failed);
        let next = self
            .providers
            .iter()
            .enumerate()
            .find(|(index, provider)| {
                provider.stored() && !self.passed.contains(index) && self.admits(*index)
            })
            .map(|(index, _)| index);
        let Some(next) = next else {
            match error {
                Some(error) => self.failed(error, cx),
                None => {
                    self.state = SessionState::SignedOut;
                    cx.notify();
                    cx.emit(SessionEvent::SignedOut);
                }
            }
            return;
        };

        match error {
            Some(error) => {
                log::warn!(
                    "session: cannot restore {}, falling back: {error:#}",
                    provider.name()
                );
                self.error = Some((failed, Failure::new(error)));
                Toasts::with_detail(
                    Outcome::Failed,
                    "toast-restore-failed",
                    Some(provider.name().into()),
                    format!("{error:#}"),
                    cx,
                );
            }
            None if provider.stored() => {
                log::warn!(
                    "session: {} refused its stored sign-in, falling back",
                    provider.name()
                );
                let toast =
                    Toast::new(Outcome::Failed, "toast-session-invalidated").name(provider.name());
                Toasts::post(toast, cx);
            }
            None => log::debug!(
                "session: {} has nothing stored, falling back",
                provider.name()
            ),
        }
        // The failed provider's library goes with it, as it would on the sign-in page.
        self.client = None;
        self.catalog = None;
        self.playback = None;
        self.features = Features::default();
        cx.emit(SessionEvent::SignedOut);

        self.restore_at(next, cx);
    }

    pub fn sign_in(&mut self, slug: &str, method: SignIn, cx: &mut Context<Self>) {
        self.start_sign_in(slug, method, SecretInput::Browser, cx);
    }

    pub fn sign_in_with_cookies(&mut self, slug: &str, cx: &mut Context<Self>) {
        self.start_sign_in(slug, SignIn::Secret, SecretInput::Manual, cx);
    }

    fn start_sign_in(
        &mut self,
        slug: &str,
        method: SignIn,
        secret_input: SecretInput,
        cx: &mut Context<Self>,
    ) {
        if self.is_pending() {
            return;
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        if !self.admits(index) {
            log::warn!("session: sign-in refused because the identity provider is required");
            return;
        }
        self.supersede_retry(cx);
        self.resume = match &self.state {
            SessionState::SignedIn(profile) => self.active.map(|active| (active, profile.clone())),
            _ => None,
        };
        self.error = None;
        self.awaiting = Some(index);
        self.state = SessionState::Authorizing(None);
        cx.notify();

        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        self.input = Some(input_tx);
        let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<SignInPrompt>();
        self.prompt_task = Some(cx.spawn(async move |this, cx| {
            while let Some(prompt) = prompt_rx.recv().await {
                this.update(cx, |this, cx| {
                    if matches!(this.state, SessionState::Authorizing(_)) {
                        let secret = matches!(prompt, SignInPrompt::Secret);
                        let page = match &prompt {
                            SignInPrompt::Window(url) => Some(url.clone()),
                            _ => None,
                        };
                        // A page the sign-in finished on has done its part once anything
                        // else is asked.
                        if page.is_none() {
                            this.window = None;
                            this.window_task = None;
                        }
                        this.state = SessionState::Authorizing(Some(prompt));
                        cx.notify();
                        if secret && matches!(secret_input, SecretInput::Browser) {
                            this.open_window(cx);
                        }
                        if let Some(url) = page {
                            this.open_page(url, cx);
                        }
                    }
                })
                .ok();
            }
        }));
        let prompt: PromptSink = Arc::new(move |prompt| {
            prompt_tx.send(prompt).ok();
        });

        let provider = self.providers[index].clone();
        let request = self
            .io
            .spawn(async move { provider.sign_in(method, prompt, input_rx).await });
        let abort = DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
        self.task = Some(cx.spawn(async move |this, cx| {
            let _abort = abort;
            let authorized = join(request).await;

            this.update(cx, |this, cx| {
                this.prompt_task = None;
                this.input = None;
                this.window = None;
                match authorized {
                    Ok(session) => this.signed_in(session, index, false, cx),
                    Err(error) => this.failed(&error, cx),
                }
            })
            .ok();
        }));
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, SessionState::Authorizing(_)) {
            return;
        }
        if let Some(index) = self.awaiting {
            self.providers[index].abandon();
        }
        self.task = None;
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
        self.awaiting = None;
        self.error = None;
        if let Some((index, profile)) = self.resume.take() {
            self.active = Some(index);
            self.state = SessionState::SignedIn(profile);
            cx.notify();
            return;
        }
        if self.local_only {
            return self.back_to_local(cx);
        }
        self.state = SessionState::SignedOut;
        cx.notify();
        cx.emit(SessionEvent::SignedOut);
    }

    /// Opens the browser window for the secret prompt now showing. The window answers the prompt
    /// itself once the user is through; closing it cancels the sign-in.
    fn open_window(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.state,
            SessionState::Authorizing(Some(SignInPrompt::Secret))
        ) || self.window.is_some()
        {
            return;
        }
        let Some(index) = self.awaiting else {
            return;
        };
        let provider = &self.providers[index];
        let Some(sign_in) = provider.web_sign_in() else {
            return;
        };
        let title = t!("login-choose-title", provider = provider.name()).to_string();
        match sign_in_window::open(sign_in, title) {
            Ok(login) => self.window = Some(login),
            Err(error) => {
                log::warn!("session: cannot open the sign-in window: {error:#}");
                // Dropping the provider's task closes its prompt channel, which ends the prompt
                // task on its own; this runs inside that task, so it must not drop it here.
                self.task = None;
                self.input = None;
                return self.failed(&error, cx);
            }
        }
        self.window_task = Some(sign_in_window::watch(cx));
    }

    /// Opens a page the provider's sign-in finishes on. The window has no cookies to wait for:
    /// the provider sees the sign-in end by itself and that closes it, and closing it first
    /// cancels the sign-in. Where there is no browser window to open, the page opens in the
    /// listener's browser and its address is offered to copy.
    fn open_page(&mut self, url: String, cx: &mut Context<Self>) {
        if self.window.is_some() {
            return;
        }
        let Some(index) = self.awaiting else {
            return;
        };
        let target = webview::Target {
            url: url.clone(),
            landing: url.clone(),
            domain: url
                .split_once("://")
                .map_or(url.as_str(), |(_, rest)| rest)
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .to_owned(),
            proof: Vec::new(),
            title: t!(
                "login-window-title",
                provider = self.providers[index].name()
            )
            .to_string(),
            agent: None,
            script: None,
        };
        let opened = match webview::supported() {
            true => webview::Page::open(target),
            false => Err(anyhow::anyhow!("this system has no browser window")),
        };
        match opened {
            Ok(page) => self.window = Some(page),
            Err(error) => {
                log::warn!("session: cannot open the sign-in window: {error:#}");
                cx.open_url(&url);
                self.state = SessionState::Authorizing(Some(SignInPrompt::Url(url)));
                cx.notify();
                return;
            }
        }
        self.window_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(sign_in_window::POLL).await;
                let open = this.update(cx, |this, cx| {
                    let Some(page) = this.window.as_mut() else {
                        return false;
                    };
                    match page.poll() {
                        webview::Poll::Pending => true,
                        webview::Poll::Closed => {
                            this.window = None;
                            this.cancel_sign_in(cx);
                            false
                        }
                        webview::Poll::Cookies(_) => {
                            this.window = None;
                            false
                        }
                    }
                });
                if !open.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    pub fn submit_input(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(input) = &self.input {
            self.window = None;
            input.send(text).ok();
            if let SessionState::Authorizing(Some(
                SignInPrompt::Secret | SignInPrompt::Accounts(..),
            )) = &self.state
            {
                self.state = SessionState::Authorizing(None);
                cx.notify();
            }
        }
    }

    /// Record the account cleanup before releasing its credentials.
    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        // A replacement sign-in may have persisted its credential before the UI adopts it.
        if self.is_pending() {
            return;
        }
        if !self.local_only
            && let Some(index) = self.active.or(self.awaiting)
        {
            self.prepare_sign_out(index, true, cx);
        } else {
            self.leave(cx);
        }
    }

    /// Keep the session usable if disk failure prevents recording the sign-out.
    fn prepare_sign_out(&mut self, index: usize, leave: bool, cx: &mut Context<Self>) {
        if self.signing_out.is_some() {
            return;
        }
        let provider = self.providers[index].clone();
        let live = if self.active == Some(index) && !self.local_only {
            self.account_id()
                .map(str::to_owned)
                .or_else(|| provider.playback_account())
        } else {
            None
        };
        if !provider.is_musicat_account() {
            self.finish_sign_out(
                index,
                cleanup_owners(live, provider.stored_account()),
                leave,
                cx,
            );
            return;
        }
        let database = self.database.clone();
        let sign_ins = self.sign_ins;
        let transition = Arc::new(());
        let until = Arc::downgrade(&transition);
        let request = self.io.spawn(async move {
            let reader = provider.clone();
            let stored = join(tokio::task::spawn_blocking(move || reader.cleanup_owner()))
                .await
                .map_err(|error| error.context(UnverifiedOwner))?;
            let accounts = cleanup_owners(live, stored.clone());
            if !accounts.is_empty() {
                let guard = (provider.clone(), stored);
                crate::downloads::arm_accounts(
                    database,
                    accounts.clone(),
                    Some(guard),
                    move || provider.fence_playback(until),
                )
                .await?;
            }
            Ok(accounts)
        });
        self.signing_out = Some(cx.spawn(async move |this, cx| {
            let result = join(request).await;
            this.update(cx, |this, cx| {
                this.signing_out = None;
                let restore = std::mem::take(&mut this.restore_after_sign_out);
                cx.notify();
                let accounts = match result {
                    Ok(accounts) => accounts,
                    Err(error) => {
                        log::warn!("session: cannot record download cleanup: {error:#}");
                        let message = if error.is::<UnverifiedOwner>() {
                            "toast-sign-out-owner-unverified"
                        } else {
                            "toast-sign-out-storage-failed"
                        };
                        // A cleanup of this device with its own way to try again, so the welcome
                        // screen shows it when the try that failed was made from there. The
                        // count keeps the button from touching a sign-in begun later.
                        let slug = this.providers[index].slug();
                        let count = this.sign_ins;
                        let session = cx.entity().downgrade();
                        let toast = Toast::new(Outcome::Failed, message)
                            .action("trouble-retry", move |cx| {
                                session
                                    .update(cx, |session, cx| {
                                        if session.sign_ins == count {
                                            session.forget(slug, cx);
                                        }
                                    })
                                    .ok();
                            })
                            .device_retry()
                            .lasting();
                        Toasts::post(toast, cx);
                        if restore && !Network::lost(cx) && !this.settings.read(cx).offline_mode() {
                            this.restore_if_offline(cx);
                        }
                        return;
                    }
                };
                crate::downloads::schedule_purges(&this.io, this.database.clone());
                // A second keychain read can transiently return no credential. Only a new
                // session or an actual change of the live owner can supersede this sign-out.
                if this.sign_ins != sign_ins
                    || (this.active == Some(index)
                        && this
                            .account_id()
                            .is_some_and(|id| !accounts.iter().any(|owner| owner == id)))
                    || (leave && this.active.or(this.awaiting) != Some(index))
                {
                    return;
                }
                this.finish_sign_out(index, accounts, leave, cx);
            })
            .ok();
            drop(transition);
        }));
        cx.notify();
    }

    fn finish_sign_out(
        &mut self,
        index: usize,
        accounts: Vec<String>,
        leave: bool,
        cx: &mut Context<Self>,
    ) {
        let slug = self.providers[index].slug();
        // The account connected beside a Musicat account leaves with it only when the listener
        // asked for that. Otherwise it stays stored for when the same account signs back in.
        let together = self.settings.read(cx).linked_sign_out();
        let ends_linked = ends_linked(self.providers[index].is_musicat_account(), together);
        let mut purges: Vec<Purge> = Vec::new();
        for account in accounts {
            let scope = format!("{slug}/{account}");
            purges.push(Box::new(crate::kept_pages::forget(Some(scope))));
            purges.push(Box::new(crate::artist_cache::forget(Some(
                crate::artist_cache::Scope::of(slug, &account),
            ))));
            purges.push(Box::new(crate::imports::forget(
                self.database.clone(),
                format!("{slug}:{account}"),
            )));
        }
        if leave {
            self.leave(cx);
        } else {
            self.sign_out_of(index, cx);
        }
        // after the sign-out's own event, which clears the account's toasts
        if ends_linked {
            cx.emit(LinkedLeft);
        }
        for forget in purges {
            drop(self.io.spawn_blocking(forget));
        }
        cx.notify();
    }

    fn leave(&mut self, cx: &mut Context<Self>) {
        if self.local_only {
            self.settings
                .update(cx, |settings, cx| settings.set_provider("", cx));
            self.release(cx);
            return;
        }
        let target = self.active.or(self.awaiting);
        let pending = self.awaiting;
        if let Some(awaiting) = pending.filter(|index| Some(*index) != target) {
            self.providers[awaiting].abandon();
        }
        if let Some(index) = target {
            self.sign_out_of(index, cx);
        }
        self.release(cx);
        let remaining = self.providers.iter().enumerate().find(|(index, provider)| {
            Some(*index) != target
                && Some(*index) != pending
                && provider.stored()
                && self.admits(*index)
        });
        if let Some((index, _)) = remaining {
            self.active = Some(index);
            self.restore(cx);
        }
    }

    /// Signs the provider at `index` out. When it cannot forget what it keeps, so the account
    /// would sign back in on the next launch, a toast says so with a button that tries again;
    /// the session still lets the account go, since the provider has ended it for this run.
    fn sign_out_of(&mut self, index: usize, cx: &mut Context<Self>) {
        let provider = &self.providers[index];
        let Err(error) = provider.try_sign_out() else {
            if provider.kind() == music::YOUTUBE {
                self.settings
                    .update(cx, |settings, cx| settings.set_youtube_timing(None, cx));
            }
            return;
        };
        log::warn!(
            "session: cannot forget the {} sign-in: {error:#}",
            provider.name()
        );
        let slug = provider.slug();
        let name = provider.name();
        let detail = format!("{error:#}");
        let session = cx.entity().downgrade();
        // posted after the sign-out's own event has cleared the account's toasts, or it would
        // go with them. The button is bound to the count read here, once the sign-out is over,
        // so a restore or sign-in begun later leaves it inert and takes the toast down.
        cx.defer(move |cx| {
            let Ok(count) = session.read_with(cx, |session, _| session.sign_ins) else {
                return;
            };
            let retry = session.clone();
            let toast = Toast::new(Outcome::Failed, "toast-sign-out-failed")
                .name(name)
                .detail(detail)
                .action("trouble-retry", move |cx| {
                    retry
                        .update(cx, |session, cx| {
                            if session.sign_ins == count {
                                session.forget(slug, cx);
                            }
                        })
                        .ok();
                })
                // A cleanup of this device, so the welcome screen the sign-out leads to shows
                // it. The count above keeps its button from touching a later sign-in.
                .device_retry()
                .lasting();
            let id = Toasts::post(toast, cx);
            session
                .update(cx, |session, _| session.retry_toast = Some(id))
                .ok();
        });
    }

    /// Ends the claim of a sign-out's retry button on the credential it failed to delete, as a
    /// restore or sign-in begins and may put a new one in its place. Other toasts stay.
    fn supersede_retry(&mut self, cx: &mut Context<Self>) {
        self.sign_ins += 1;
        if let Some(id) = self.retry_toast.take() {
            Toasts::close(id, cx);
        }
    }

    /// Whether the active provider has an account stored, which is what tells a failed restore
    /// from a user who signed out.
    fn stored_active(&self) -> bool {
        self.active
            .is_some_and(|index| self.providers[index].stored())
    }

    /// Lets go of the live account when offline mode turns on, leaving the session where a launch
    /// in offline mode would put it. A sign-in in progress and an account with nothing stored
    /// are left alone.
    pub fn go_offline(&mut self, cx: &mut Context<Self>) {
        let live = matches!(
            self.state,
            SessionState::SignedIn(_) | SessionState::Restoring
        );
        if !live || !self.stored_active() {
            return;
        }
        log::info!("session: offline mode is on, letting go of the account");
        self.task = None;
        self.watch = None;
        self.reconnect = None;
        self.reconnecting = false;
        self.attempt = 0;
        self.client = None;
        self.catalog = None;
        self.shape = Shape::Saved;
        self.authenticated = false;
        self.features = Features::default();
        self.carry_on_offline(offline_mode(), cx);
        cx.emit(SessionEvent::WentOffline);
    }

    /// Tries the stored account again once the network is back, for a run that started without
    /// one. Anything but a run held up by the network is left alone.
    pub fn restore_if_offline(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, SessionState::Offline(_)) {
            self.restore(cx);
        }
    }

    fn release(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.watch = None;
        self.reconnect = None;
        self.reconnecting = false;
        self.attempt = 0;
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
        self.awaiting = None;
        self.resume = None;
        self.client = None;
        self.catalog = None;
        self.playback = None;
        self.shape = Shape::Saved;
        self.authenticated = false;
        self.features = Features::default();
        self.local_only = false;
        self.state = SessionState::SignedOut;
        cx.notify();
        cx.emit(SessionEvent::SignedOut);
    }

    /// Takes up a session. `stored` says it reopened the sign-in this computer kept rather than
    /// a new one.
    fn signed_in(
        &mut self,
        session: ProviderSession,
        index: usize,
        stored: bool,
        cx: &mut Context<Self>,
    ) {
        self.reopened = stored;
        let local = self.local_only;
        self.local_only = false;
        let replaced = self
            .resume
            .take()
            .is_some_and(|(held, profile)| held != index || profile.id != session.profile.id);
        if local || replaced {
            self.drop_previous_session(cx);
        }
        self.active = Some(index);
        self.awaiting = None;
        // A provider passed over on the way here keeps its error until it signs in again.
        self.error = self.error.take().filter(|(failed, _)| *failed != index);
        self.passed.clear();
        let slug = self.providers[index].slug();
        self.keep_spares();
        if !stored {
            self.remember_timing(index, cx);
        }
        self.settings.update(cx, |settings, cx| {
            settings.set_provider(slug, cx);
        });
        self.catalog = Some(Arc::new(CatalogSource::new(
            session.api.clone(),
            &session.features,
        )));
        self.streaming_epoch += 1;
        self.client = Some(session.api);
        self.playback = Some(session.playback);
        self.shape = session.shape;
        self.authenticated = session.authenticated;
        self.features = session.features;
        self.state = SessionState::SignedIn(session.profile);
        self.attempt = 0;
        self.start_heartbeat(cx);
        cx.notify();
        cx.emit(SessionEvent::SignedIn);
    }

    fn drop_previous_session(&mut self, cx: &mut Context<Self>) {
        self.client = None;
        self.catalog = None;
        self.playback = None;
        self.shape = Shape::Saved;
        self.authenticated = false;
        self.features = Features::default();
        self.watch = None;
        self.reconnect = None;
        self.reconnecting = false;
        self.attempt = 0;
        cx.emit(SessionEvent::SignedOut);
    }

    fn start_heartbeat(&mut self, cx: &mut Context<Self>) {
        self.watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(HEARTBEAT).await;
                if this
                    .update(cx, |this, cx| this.reconnect_if_stale(cx))
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    pub fn reconnect_if_stale(&mut self, cx: &mut Context<Self>) -> bool {
        if self.reconnecting {
            return true;
        }
        if !matches!(self.state, SessionState::SignedIn(_)) {
            return false;
        }
        let Some(client) = &self.client else {
            return false;
        };
        if client.alive() {
            self.attempt = 0;
            return false;
        }
        let Some(active) = self.active else {
            return false;
        };
        let wait = BACKOFF[self.attempt.min(BACKOFF.len() - 1)];
        self.attempt += 1;
        self.reconnecting = true;
        log::warn!(
            "session: the {} session went stale, reconnecting in {}s",
            self.providers[active].name(),
            wait.as_secs()
        );
        let provider = self.providers[active].clone();
        let io = self.io.clone();
        self.reconnect = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let restored = join(io.spawn(async move { provider.restore().await })).await;
            this.update(cx, |this, cx| {
                this.reconnecting = false;
                // A sign-in started meanwhile owns the session now, so a late answer about the
                // old account must not end it.
                let owned =
                    this.active == Some(active) && matches!(this.state, SessionState::SignedIn(_));
                match restored {
                    Ok(Some(session)) => this.reconnected(session, cx),
                    Ok(None) if owned && !this.stored_active() => {
                        log::warn!("session: nothing stored to reconnect with, ending the session");
                        this.release(cx);
                    }
                    Ok(None) => log::warn!("session: cannot reconnect yet, will try again"),
                    Err(error) => {
                        let failure = Failure::new(&error);
                        match owned && failure.problem == Some(SignInProblem::Credentials) {
                            true => {
                                log::warn!("session: the account was refused, ending the session");
                                this.release(cx);
                                this.state = SessionState::Failed(failure);
                                cx.notify();
                            }
                            false => log::warn!("session: cannot reconnect: {error:#}"),
                        }
                    }
                }
            })
            .ok();
        }));
        true
    }

    fn reconnected(&mut self, session: ProviderSession, cx: &mut Context<Self>) {
        self.attempt = 0;
        self.catalog = Some(Arc::new(CatalogSource::new(
            session.api.clone(),
            &session.features,
        )));
        self.client = Some(session.api);
        self.playback = Some(session.playback);
        self.shape = session.shape;
        self.authenticated = session.authenticated;
        self.features = session.features;
        log::debug!("session: reconnected");
        cx.notify();
        cx.emit(SessionEvent::Reconnected);
    }

    /// Keeps the stored account without reaching it, so the app runs on what the library kept
    /// and on the downloads, which still play through an engine built from the stored sign-in
    /// alone.
    fn carry_on_offline(&mut self, failure: Failure, cx: &mut Context<Self>) {
        // A provider may need the runtime to build its offline engine.
        let _runtime = self.io.handle().enter();
        self.playback = self
            .active
            .and_then(|active| self.providers[active].offline_playback());
        self.state = SessionState::Offline(failure);
        cx.notify();
    }

    fn failed(&mut self, error: &Error, cx: &mut Context<Self>) {
        let failure = Failure::new(error);
        Network::failed(&format!("{error:#}"), cx);
        if let Some(failed) = self.awaiting.or(self.active) {
            self.error = Some((failed, failure.clone()));
        }
        // Only a restore may end up offline. A sign-in the user is watching says what went
        // wrong on the page they started it from.
        let restoring = self.awaiting.is_none();
        self.awaiting = None;
        if let Some((index, profile)) = self.resume.take() {
            self.active = Some(index);
            self.state = SessionState::SignedIn(profile);
            cx.notify();
            return;
        }
        if self.local_only {
            return self.back_to_local(cx);
        }
        if restoring && failure.offline() && self.stored_active() {
            log::warn!("session: the account could not be reached, carrying on offline");
            return self.carry_on_offline(failure, cx);
        }
        self.client = None;
        self.catalog = None;
        self.playback = None;
        self.features = Features::default();
        self.state = SessionState::Failed(failure);
        cx.notify();
        cx.emit(SessionEvent::SignedOut);
    }

    fn restore_local(&mut self, cx: &mut Context<Self>) {
        if self.local_folders.is_empty() {
            return;
        }
        self.rescan_local(ScanDepth::Quick, cx);
    }

    /// Whether the local library scans `path`, because it is a configured music folder or sits
    /// inside one. Only a scanned file reaches the library, so anything else is beyond its
    /// reach until the folder is added.
    pub fn scans(&self, path: &Path) -> bool {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.local_folders.iter().any(|folder| {
            let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.clone());
            path.starts_with(&folder)
        })
    }

    /// Adds a folder to the local library, then rescans every configured folder together so
    /// artists and albums that span more than one root merge into one, seamlessly.
    pub fn add_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.add_local_folders(vec![path], cx);
    }

    /// Same as [`Session::add_local_folder`], for a batch picked in one native dialog.
    pub fn add_local_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut folders = self.local_folders.clone();
        for path in paths {
            if folders.iter().any(|existing| overlaps(existing, &path)) {
                log::warn!(
                    "session: {} overlaps an already-added local folder",
                    path.display()
                );
                continue;
            }
            self.local_order.retain(|existing| existing != &path);
            self.local_order.push(path.clone());
            folders.push(path);
        }
        if folders.len() == self.local_folders.len() {
            return;
        }
        self.set_local_folders(folders, ScanDepth::Changed, cx);
    }

    /// Drops a folder from the local library and offers to put it back.
    pub fn remove_local_folder(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(at) = self
            .local_folders
            .iter()
            .position(|existing| existing == path)
        else {
            return;
        };
        let mut folders = self.local_folders.clone();
        let removed = folders.remove(at);
        self.set_local_folders(folders, ScanDepth::Changed, cx);

        let session = cx.entity().downgrade();
        let toast = Toast::new(Outcome::Plain, "toast-folder-removed")
            .name(folder_name(&removed))
            .undo(move |cx| {
                let removed = removed.clone();
                session
                    .update(cx, |session, cx| {
                        session.restore_local_folder(removed, at, cx)
                    })
                    .ok();
            });
        Toasts::post(toast, cx);
    }

    /// Puts a folder the user just removed back where it was in the list. A folder gone from
    /// disk is reported instead, and one that overlaps a folder added since is left alone.
    fn restore_local_folder(&mut self, path: PathBuf, at: usize, cx: &mut Context<Self>) {
        if !path.is_dir() {
            Toasts::about(
                Outcome::Warning,
                "toast-folder-missing",
                folder_name(&path),
                cx,
            );
            return;
        }
        if self
            .local_folders
            .iter()
            .any(|existing| overlaps(existing, &path))
        {
            return;
        }
        let mut folders = self.local_folders.clone();
        let position = self.local_order.iter().position(|known| known == &path);
        let at = position
            .and_then(|position| {
                folders.iter().position(|folder| {
                    self.local_order
                        .iter()
                        .position(|known| known == folder)
                        .is_some_and(|rank| rank > position)
                })
            })
            .unwrap_or_else(|| match position {
                Some(_) => folders.len(),
                None => at.min(folders.len()),
            });
        folders.insert(at, path);
        self.set_local_folders(folders, ScanDepth::Changed, cx);
    }

    /// Rescans every configured local folder without changing the list, e.g. after files
    /// changed on disk or a tag was edited. Only a scan of at least `Changed` depth notices an
    /// edit made behind Musicat's back, and only such a scan reports its end in a toast.
    pub fn rescan_local(&mut self, depth: ScanDepth, cx: &mut Context<Self>) {
        self.set_local_folders(self.local_folders.clone(), depth, cx);
    }

    /// Points the local library at `folders` and scans them. A scan already under way is
    /// cancelled first: its folders may be the ones just removed, and two scans would only
    /// fight over the same disk. The new scan goes as deep as the deepest one still pending.
    fn set_local_folders(
        &mut self,
        folders: Vec<PathBuf>,
        depth: ScanDepth,
        cx: &mut Context<Self>,
    ) {
        let ticket = music::progress::reserve();
        let watched = std::mem::take(&mut self.watched_scan);
        // this scan reads whatever changed before it starts
        self.folders_changed = false;
        if !watched && let Some(warning) = self.local_warning.take() {
            Toasts::close(warning, cx);
        }
        self.local_revision = self.local_revision.wrapping_add(1);
        let revision = self.local_revision;
        self.local_task = None;
        self.local_folders = folders.clone();
        self.watch_local_folders(cx);
        self.settings.update(cx, |settings, cx| {
            settings.set_local_folders(folders.clone(), cx)
        });
        self.scan_depth = self.scan_depth.max(depth);
        if folders.is_empty() {
            self.scanning = false;
            self.scan_depth = ScanDepth::Quick;
            self.local_provider.sign_out();
            self.local_folders = Vec::new();
            self.settings.update(cx, |settings, cx| {
                settings.set_local_folders(Vec::new(), cx)
            });
            self.local_client = None;
            self.local_tracks.clear();
            self.local_report = ScanReport::default();
            self.local_catalog = None;
            self.local_features = Features::default();
            self.local_task = None;
            cx.notify();
            cx.emit(SessionEvent::LocalChanged);
            return;
        }

        let provider = self.local_provider.clone();
        let io = self.io.clone();
        let depth = self.scan_depth;
        self.scanning = true;
        cx.notify();
        self.local_task = Some(cx.spawn(async move |this, cx| {
            let signed_in = join(io.spawn(async move {
                let session = provider.scan(folders, ticket, depth).await?;
                let tracks: HashMap<TrackId, Track> = session
                    .api
                    .all_tracks()
                    .await?
                    .into_iter()
                    .filter_map(|track| Some((track.id.clone()?, track)))
                    .collect();
                let report = session.api.scan_report();
                anyhow::Ok((session, tracks, report))
            }))
            .await;

            this.update(cx, |this, cx| {
                if this.local_revision != revision {
                    return;
                }
                this.scanning = false;
                let asked = std::mem::take(&mut this.scan_depth) >= ScanDepth::Changed;
                match signed_in {
                    Ok((session, tracks, report)) => {
                        let songs = tracks.len();
                        this.local_tracks = tracks;
                        let told = watched
                            && this.local_report.issues == report.issues
                            && this.local_report.missing == report.missing;
                        this.local_report = report;
                        if !told && let Some(warning) = this.local_warning.take() {
                            Toasts::close(warning, cx);
                        }
                        let missing = this.local_report.missing;
                        if !told && missing > 0 {
                            log::warn!(
                                "session: local scan: {missing} playlist or favorite songs \
                                 point to missing files"
                            );
                        }
                        if !told && !this.local_report.issues.is_empty() {
                            for issue in &this.local_report.issues {
                                log::warn!("session: local scan: {issue}");
                            }
                            this.local_warning = Some(Toasts::post(
                                Toast::new(Outcome::Warning, "toast-scan-issues")
                                    .count(this.local_report.issues.len())
                                    .detail(this.local_report.issues.join("\n"))
                                    .open("settings-local-music-folders", Target::MusicFolders),
                                cx,
                            ));
                        } else if !told && missing > 0 {
                            // what could not be read says more, so this shows only without it
                            this.local_warning = Some(Toasts::post(
                                Toast::new(Outcome::Warning, "toast-scan-missing")
                                    .count(missing)
                                    .open("settings-local-music-folders", Target::MusicFolders),
                                cx,
                            ));
                        }
                        this.local_signed_in(session, cx);
                        // the queue reads the fresh tags as it hears `LocalChanged`, which is
                        // handled before this, so the second copy of the library goes after it
                        let io = this.io.clone();
                        let session = cx.weak_entity();
                        cx.defer(move |cx| {
                            let tracks = session
                                .update(cx, |this, _| std::mem::take(&mut this.local_tracks))
                                .unwrap_or_default();
                            let trim = io.clone();
                            drop(io.spawn_blocking(move || {
                                drop(tracks);
                                trim.trim_heap_after_burst();
                            }));
                        });
                        if asked && this.local_report.issues.is_empty() {
                            Scan::global(cx).update(cx, |scan, cx| scan.finished(songs, cx));
                        }
                    }
                    Err(error) => {
                        log::warn!("session: cannot update local music folders: {error:#}");
                        if let Some(warning) = this.local_warning.take() {
                            Toasts::close(warning, cx);
                        }
                        this.local_warning = Some(Toasts::post(
                            Toast::new(Outcome::Failed, "toast-scan-failed")
                                .detail(format!("{error:#}")),
                            cx,
                        ));
                        cx.notify();
                    }
                }
                if this.folders_changed {
                    let session = cx.weak_entity();
                    cx.defer(move |cx| {
                        session
                            .update(cx, |this, cx| this.local_folders_changed(cx))
                            .ok();
                    });
                }
            })
            .ok();
        }));
    }

    /// Watches the local folders for files other apps add, rename, retag or delete. The watch
    /// starts again only when the folder list changed, and stops once there are no folders.
    fn watch_local_folders(&mut self, cx: &mut Context<Self>) {
        if self.watched_folders == self.local_folders {
            return;
        }
        self.watched_folders = self.local_folders.clone();
        self.folder_watch = None;
        let Some(watcher) = self.local_provider.folder_watcher() else {
            return;
        };
        if self.local_folders.is_empty() {
            return;
        }
        let folders = self.local_folders.clone();
        // setting a watch up may walk every folder
        let start = self.io.spawn_blocking(move || watcher.watch(&folders));
        self.folder_watch = Some(cx.spawn(async move |this, cx| {
            let Ok(mut watch) = start.await else {
                return;
            };
            while watch.changed.recv().await.is_some() {
                if this
                    .update(cx, |this, cx| this.local_folders_changed(cx))
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    /// Rescans after files changed in the local folders. A scan under way is left to finish and
    /// one more follows it, so a busy folder never keeps a scan from ending.
    fn local_folders_changed(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            self.folders_changed = true;
            return;
        }
        log::info!("session: files changed in the local folders, rescanning");
        self.watched_scan = true;
        self.rescan_local(ScanDepth::Refresh, cx);
    }

    /// Whether a local scan is under way right now.
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    fn local_signed_in(&mut self, session: ProviderSession, cx: &mut Context<Self>) {
        self.local_catalog = Some(Arc::new(CatalogSource::new(
            session.api.clone(),
            &session.features,
        )));
        self.local_client = Some(session.api);
        if self.local_playback.is_none() {
            self.local_playback = Some(session.playback);
        }
        self.local_features = session.features;
        cx.notify();
        cx.emit(SessionEvent::LocalChanged);
    }
}

/// The failure a session kept offline on purpose reports, which reads as a lost network.
/// Whether a restore that failed with `error` keeps a `stored` account and carries on offline,
/// rather than dropping it: only an account that is out of reach is kept.
fn waits_offline(error: &Error, stored: bool) -> bool {
    stored && Failure::new(error).offline()
}

fn offline_mode() -> Failure {
    Failure {
        problem: Some(SignInProblem::Network),
        summary: "offline mode is on".to_owned(),
        detail: None,
    }
}

/// The folder's own name for a toast, or the whole path when it has none, such as `/`.
/// What a folder is called in a message about it: its own name, or its whole path when it has
/// none, as a filesystem root does.
pub(crate) fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether `a` and `b` are the same directory, or one contains the other — either way, scanning
/// both would double-count the tracks they share.
fn overlaps(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

/// Whether a song of the outside service `of` stands on its own, given the public catalogue
/// beside the account as its service and whether that service's songs do. A song of the
/// account, a file or a station names no service, so it never does.
fn stands_alone(of: Option<&str>, guest: Option<(&str, bool)>) -> bool {
    matches!((of, guest), (Some(of), Some((service, true))) if of == service)
}

/// The identity provider among account slots given as (kind, can be the identity): the first
/// that can.
fn identity_in(kinds: &[(&str, bool)]) -> Option<usize> {
    kinds.iter().position(|(_, identity)| *identity)
}

/// Whether the slot at `index` may carry the app: of the identity provider's kind, or any slot
/// when there is no identity provider.
fn admitted_in(kinds: &[(&str, bool)], index: usize) -> bool {
    match identity_in(kinds) {
        Some(identity) => kinds[index].0 == kinds[identity].0,
        None => true,
    }
}

/// Whether a session on `active`, or a local-only run, is one the app may run on.
fn runs_on(kinds: &[(&str, bool)], active: Option<usize>, local_only: bool) -> bool {
    match identity_in(kinds) {
        Some(_) => !local_only && active.is_some_and(|index| admitted_in(kinds, index)),
        None => true,
    }
}

/// The account a launch restores and whether it is local-only. With an identity provider, a
/// remembered other provider or local-only run gives way to the identity provider; a remembered
/// identity account, of any server, stays.
fn launch_on(
    kinds: &[(&str, bool)],
    active: Option<usize>,
    local_only: bool,
) -> (Option<usize>, bool) {
    match identity_in(kinds) {
        Some(identity) if !runs_on(kinds, active, local_only) => (Some(identity), false),
        _ => (active, local_only),
    }
}

/// Keep the live playback owner even if its credential is unreadable or has changed.
/// Whether signing an account out also ends the account connected beside it: only a Musicat
/// account has one, and only when the listener chose to sign out of both together.
fn ends_linked(musicat_account: bool, together: bool) -> bool {
    musicat_account && together
}

fn cleanup_owners(live: Option<String>, stored: Option<String>) -> Vec<String> {
    let mut owners: Vec<_> = live.into_iter().collect();
    if let Some(stored) = stored
        && !owners.contains(&stored)
    {
        owners.push(stored);
    }
    owners
}

/// The downloads list key for the active provider: Musicat scopes to the session's trustworthy
/// saved account and never falls back to an ownerless key, while other providers keep
/// [`MusicProvider::stored_account`] semantics.
fn downloads_list_for(
    slug: &'static str,
    is_musicat: bool,
    saved: Option<&str>,
    stored: Option<&str>,
) -> Option<Arc<str>> {
    if is_musicat {
        let account = saved.filter(|account| !account.is_empty())?;
        return Some(format!("{slug}/{account}").into());
    }
    Some(match stored {
        Some(account) => format!("{slug}/{account}").into(),
        None => slug.into(),
    })
}

/// The storage scope for the session: a Musicat build scopes to the active Musicat account, or
/// [`StorageScope::None`] when no Musicat account is active; a build without an identity
/// provider keeps whole-vault storage controls.
fn storage_scope_for(
    has_identity: bool,
    on_musicat: bool,
    slug: Option<&'static str>,
    saved: Option<String>,
) -> StorageScope {
    if !has_identity {
        return StorageScope::All;
    }
    if !on_musicat {
        return StorageScope::None;
    }
    match slug.zip(saved.filter(|account| !account.is_empty())) {
        Some((provider, account)) => StorageScope::Account { provider, account },
        None => StorageScope::None,
    }
}

/// Whether `playlist` may be edited or deleted given its shelf's `features` and whether its
/// streaming provider is a browser-signed Musicat account.
fn can_edit_playlist(playlist: &Playlist, musicat_account: bool, features: &Features) -> bool {
    if !playlist.owned {
        return false;
    }
    if !musicat_account {
        return true;
    }
    features
        .get::<dyn PlaylistManagement>()
        .is_some_and(|management| management.manages(playlist.id.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Musicat is the identity provider; Spotify and YouTube Music do not, and Musicat keeps a second slot.
    const KINDS: [(&str, bool); 4] = [
        ("youtube", false),
        ("spotify", false),
        ("musicat", true),
        ("musicat", false),
    ];

    #[test]
    fn offline_cleanup_retains_the_playback_owner_when_the_keychain_fails_or_changes() {
        let live = Some("live".to_owned());
        assert_eq!(cleanup_owners(live.clone(), None), ["live"]);
        assert_eq!(cleanup_owners(live.clone(), live.clone()), ["live"]);
        assert_eq!(
            cleanup_owners(live, Some("stored".into())),
            ["live", "stored"]
        );
        assert!(cleanup_owners(None, None).is_empty());
    }

    #[test]
    fn only_a_song_of_a_catalogue_whose_songs_stand_alone_does() {
        let soundcloud = TrackId::outside("soundcloud", "123");
        let own = TrackId::Provider("abc".to_owned());
        let guest = Some(("soundcloud", true));

        assert!(stands_alone(soundcloud.service(), guest));
        // a song of the account names no service, and one of another service is not the guest's
        assert!(!stands_alone(own.service(), guest));
        assert!(!stands_alone(
            TrackId::outside("bandcamp", "123").service(),
            guest
        ));
        // a catalogue that files its songs under albums, or none at all
        assert!(!stands_alone(
            soundcloud.service(),
            Some(("soundcloud", false))
        ));
        assert!(!stands_alone(soundcloud.service(), None));
    }

    #[test]
    fn a_connected_account_leaves_with_musicat_only_when_asked() {
        assert!(ends_linked(true, true));
        // the default: the connection stays for when the same account signs back in
        assert!(!ends_linked(true, false));
        // signing another provider's account out never touches it
        assert!(!ends_linked(false, true));
        assert!(!ends_linked(false, false));
    }

    #[test]
    fn a_launch_with_nothing_remembered_opens_on_musicat() {
        assert_eq!(launch_on(&KINDS, None, false), (Some(2), false));
    }

    #[test]
    fn a_remembered_musicat_account_is_restored_as_it_was() {
        assert_eq!(launch_on(&KINDS, Some(2), false), (Some(2), false));
        assert_eq!(launch_on(&KINDS, Some(3), false), (Some(3), false));
        assert!(runs_on(&KINDS, Some(3), false));
    }

    #[test]
    fn another_provider_or_local_music_never_carries_the_app() {
        assert_eq!(launch_on(&KINDS, Some(1), false), (Some(2), false));
        assert_eq!(launch_on(&KINDS, None, true), (Some(2), false));
        assert!(!runs_on(&KINDS, Some(1), false));
        assert!(!runs_on(&KINDS, Some(0), false));
        assert!(!runs_on(&KINDS, None, true));
        assert!(!admitted_in(&KINDS, 1));
        assert!(admitted_in(&KINDS, 3));
    }

    /// A stored account whose restore met an unreachable service stays and the app carries on
    /// offline; one with nothing stored, or refused outright, does not.
    #[test]
    fn only_a_stored_account_out_of_reach_carries_on_offline() {
        let unreachable = anyhow::anyhow!("the Musicat API answered 503 Service Unavailable")
            .context(SignInFailure(SignInProblem::Network));
        assert!(waits_offline(&unreachable, true));
        assert!(!waits_offline(&unreachable, false));
        let refused = anyhow::anyhow!("the Musicat API answered 401 Unauthorized")
            .context(SignInFailure(SignInProblem::Credentials));
        assert!(!waits_offline(&refused, true));
    }

    #[test]
    fn without_an_identity_provider_any_account_runs_the_app() {
        let kinds = [("spotify", false), ("youtube", false)];
        assert_eq!(launch_on(&kinds, Some(1), false), (Some(1), false));
        assert!(runs_on(&kinds, None, true));
        // running on anything is not running on Musicat, so no catalog is left out for it
        assert!(identity_in(&kinds).is_none());
    }

    #[test]
    fn downloads_list_scopes_saved_account_to_musicat_only() {
        assert_eq!(
            downloads_list_for("musicat-account", true, Some("acc-1"), None).as_deref(),
            Some("musicat-account/acc-1")
        );
        assert_eq!(
            downloads_list_for("musicat-account", true, None, Some("acc-1")),
            None
        );
        assert_eq!(
            downloads_list_for("musicat-account", true, Some(""), None),
            None
        );
        assert_eq!(
            downloads_list_for("youtube", false, Some("prof-1"), None).as_deref(),
            Some("youtube")
        );
        assert_eq!(
            downloads_list_for("custom", false, Some("prof-1"), Some("acct-9")).as_deref(),
            Some("custom/acct-9")
        );
    }

    #[test]
    fn storage_scope_never_falls_back_to_all_on_musicat_build() {
        assert_eq!(
            storage_scope_for(
                true,
                true,
                Some("musicat-account"),
                Some("acc-1".to_owned())
            ),
            StorageScope::Account {
                provider: "musicat-account",
                account: "acc-1".to_owned(),
            }
        );
        assert_eq!(
            storage_scope_for(true, true, Some("musicat-account"), None),
            StorageScope::None
        );
        assert_eq!(
            storage_scope_for(true, true, Some("musicat-account"), Some(String::new())),
            StorageScope::None
        );
        assert_eq!(
            storage_scope_for(true, false, None, None),
            StorageScope::None
        );
        assert_eq!(
            storage_scope_for(false, false, Some("youtube"), Some("prof-1".to_owned())),
            StorageScope::All
        );
    }

    struct ManagedUuidsOnly;

    #[async_trait::async_trait]
    impl PlaylistManagement for ManagedUuidsOnly {
        fn manages(&self, playlist_id: &str) -> bool {
            playlist_id == "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11"
        }

        async fn update_playlist(
            &self,
            _playlist_id: &str,
            _base_revision: Option<&[u8]>,
            _patch: &music::features::PlaylistPatch,
        ) -> anyhow::Result<music::PlaylistDetail> {
            anyhow::bail!("unused in capability gate test")
        }

        async fn delete_playlist(
            &self,
            _playlist_id: &str,
            _base_revision: Option<&[u8]>,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unused in capability gate test")
        }
    }

    /// Musicat edit/delete controls appear only when `PlaylistManagement` is offered and manages
    /// the playlist's id, while non-Musicat providers keep their existing owned-playlist editing.
    #[test]
    fn playlist_editing_gates_on_capability_and_ownership() {
        let own = Playlist {
            id: ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11"),
            owned: true,
            ..Playlist::default()
        };
        let foreign = Playlist {
            id: ItemId::provider("VLPLpublic"),
            owned: true,
            ..Playlist::default()
        };
        let unowned = Playlist {
            owned: false,
            ..own.clone()
        };
        let local = Playlist {
            id: ItemId::local("mix"),
            owned: true,
            ..Playlist::default()
        };

        let none = Features::default();
        let capable =
            Features::default().with::<dyn PlaylistManagement>(Arc::new(ManagedUuidsOnly));

        assert!(!can_edit_playlist(&own, true, &none));
        assert!(can_edit_playlist(&own, true, &capable));
        assert!(!can_edit_playlist(&foreign, true, &capable));
        assert!(!can_edit_playlist(&unowned, true, &capable));
        assert!(can_edit_playlist(&own, false, &none));
        assert!(can_edit_playlist(&local, false, &none));
        assert!(!can_edit_playlist(&unowned, false, &none));
    }
}
