mod ahead;
mod ai_filter;
mod artist;
mod artist_cache;
mod autostart;
mod catalog;
mod comments;
mod contributors;
mod control;
mod cover;
mod detail;
mod devices;
mod discord;
mod downloads;
mod equalizer;
mod folder;
mod gate;
mod genre;
mod history;
mod home;
mod import_said;
mod imports;
mod kept_pages;
mod library;
mod linked;
mod links;
mod listening;
mod logging;
mod lyrics;
pub mod match_catalog;
mod mosaic;
mod network;
mod outline;
mod outputs;
mod overload;
mod panels;
mod pins;
mod playback;
mod portraits;
mod potoken;
mod profile;
mod queue;
mod releases;
mod remote;
mod requirements;
mod scan;
mod scrobble;
mod search;
mod session;
mod settings;
mod sheets;
mod sign_in_window;
mod signal;
mod smart;
mod snapshot;
mod song;
mod sponsorblock;
mod tags;
mod toast;
mod updates;
mod vault;
mod wake;
mod window_shape;

pub use ahead::{Ahead, Peek, Spot};
pub use ai_filter::AiFilter;
pub use artist::{ArtistDetail, ArtistDetailEvent, OutsidePage, ProfileCheck};
pub use autostart::Autostart;
pub use comments::{Comments, CommentsState};
pub use contributors::{Contributor, Contributors};
pub use control::Control;
pub use cover::Cover;
pub use detail::{Collection, Detail, DetailEvent, Header, Reorder};
pub use devices::Devices;
pub use downloads::{
    Active, Downloads, DownloadsChanged, Pending, Progress, Remaining, Subject, downloaded,
};
pub use equalizer::{DeviceRule, Equalizer, RuleDevice, Sound};
pub use folder::FolderShuffle;
pub use genre::{BrowsePage, GenreDetails, Genres};
pub use history::{History, HistoryKey, HistoryState};
pub use home::Home;
pub use import_said::ImportSaid;
pub use imports::{
    Arriving as ImportArriving, FileFacts as ImportFile, FileFormat as ImportFileFormat, Found,
    Imports, LIST_EXTENSIONS as IMPORT_LIST_EXTENSIONS, Left as ImportLeft,
    M3U_EXTENSIONS as IMPORT_M3U_EXTENSIONS, Problem as ImportProblem, Progress as ImportProgress,
    Recognition, ReviewKey, Searched, Start as ImportStart, Stopped as ImportStopped, Unresolved,
};
pub use library::{
    Addition, CoverEdit, Leaving, Library, LibraryEvent, LibraryPart, LibraryState, Problem,
    QueuePlan, Ready, Shelf, cover_problem,
};
pub use linked::{Linked, LinkedChanged, LinkedStatus};
pub use links::{Links, Opened};
pub use listening::{
    CODE_LENGTH as SESSION_CODE_LENGTH, HeldSong, Listening, Member as RoomMember, Room,
};
pub use logging::log_file;
pub use logic::live::ListenMode;
pub use lyrics::{Lyrics, LyricsState, ReportState};
pub use music::connect::{Elsewhere, Repeat, Shuffle};
pub use network::{Network, Reconnected};
pub use outline::{Filed, Folder, Outline};
pub use outputs::Outputs;
pub use overload::OutputLevel;
pub use panels::{Item, Panels, Slot, Variant};
pub use pins::{PinSort, Pins, pinned_item, pinned_track};
pub use playback::{
    DeletionOwner, Origin, Playback, PlaybackState, PositionTick, Sleep, Unreachable, VOLUME_STEP,
    Whence,
};
pub use portraits::Portraits;
pub use profile::Profile;
pub use queue::{
    Queue, QueueKind, QueuePlacement, QueuePosition, QueueSections, QueueSlot, QueueView,
    RemoteQueuePick, Resume, Stub,
};
pub use releases::{
    NewRelease, ReleaseGroup, ReleaseKind, ReleasePeriod, Releases, ReleasesState,
    groups as release_groups,
};
pub use remote::{Remote, attach as attach_remote};
pub use requirements::{Requirement, Requirements};
pub use scan::Scan;
pub use scrobble::{ScrobbleRow, ScrobbleState, Scrobbling};
pub use search::{AlbumHit, Answer, ArtistHit, Hit, Kind, PlaylistHit, Search, Section};
pub use session::{Failure, Outside, ProviderInfo, Session, SessionEvent, SessionState, Source};
pub use settings::{
    AppSettings, DiscordBadge, DiscordName, FilterValue, FullscreenControlsAutohide,
    MUSICAT_SOURCE, PageWidth, PlayerBarIsland, PlayerBarLayout, Reloaded, RomanizationScripts,
    SYSTEM_FONT, SideTab, ThemeFamily, ThemeOffer, ThemeVariant, VisualizerScreens, YOUTUBE_SOURCE,
    check_settings, equalizer_profile_label, remember_window, window_placement,
};
pub use signal::{Change, Equalizing, FLOAT_BITS, Following, Signal, SignalPath};
pub use smart::SmartShuffle;
pub use song::{SongDetail, SongPageChanged};
pub use sponsorblock::SponsorBlock;
pub use tags::{TagState, Tags};
pub use toast::{Outcome, Target, Toast, ToastAction, Toasts};
pub use updates::{
    Channel, Release, UpdateState, Updates, commit, start_staged, updates_enabled, updates_itself,
    version,
};

/// The name the app goes by wherever the system shows it: the window title, the taskbar, the
/// tray and the system's media controls.
pub const APP_NAME: &str = "Musicat";
pub use vault::CACHE_GB_RANGE;
pub use wake::Wake;
pub use window_shape::{apply_window_rounding, install_rounded_window_hook};

use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use music::{LyricsProvider, MusicProvider};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

/// The shared runtime for network and blocking work in state.
#[derive(Clone)]
pub struct Io {
    runtime: Arc<Runtime>,
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    heap_trim: tokio::sync::watch::Sender<()>,
}

impl Global for Io {}

/// Worker threads for the tokio runtime. The work here is network calls and the json they
/// answer with, never a long computation, so the default of one worker per core buys nothing
/// and costs a stack and an allocator arena each.
const WORKERS: usize = 4;
/// The ceiling on blocking threads, which is where the sqlite reads, the artwork disk cache and
/// DNS lookups go. The artwork cache sits behind one lock, so threads past a handful only queue
/// on it while each holds a stack and an allocator arena. The default is 512.
const BLOCKING: usize = 8;
/// How long an idle blocking thread lingers before it exits. A burst of cover reads should not
/// leave its threads parked for the default ten seconds.
const LINGER: Duration = Duration::from_secs(2);
/// How long library work can go quiet before its freed pages are returned to the kernel.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TRIM_QUIET: Duration = Duration::from_secs(2);

impl Io {
    pub fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .max_blocking_threads(BLOCKING)
            .thread_keep_alive(LINGER)
            .thread_name("musicat-io")
            .enable_all()
            .build()?;

        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let heap_trim = {
            let (requests, receiver) = tokio::sync::watch::channel(());
            drop(runtime.spawn(trim_when_quiet(receiver)));
            requests
        };
        Ok(Self {
            runtime: Arc::new(runtime),
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            heap_trim,
        })
    }

    pub fn global(cx: &App) -> Self {
        cx.global::<Self>().clone()
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(future)
    }

    /// Loads on tokio and applies the result on the entity's thread. The caller retains the task.
    pub fn load<E: 'static, T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
        apply: impl FnOnce(&mut E, Result<T>, &mut Context<E>) + 'static,
        cx: &mut Context<E>,
    ) -> Task<()> {
        let io = self.clone();
        cx.spawn(async move |this, cx| {
            let loaded = join(io.spawn(work)).await;
            this.update(cx, |this, cx| apply(this, loaded, cx)).ok();
        })
    }

    /// Like [`Self::load`], and stops the work on tokio if the caller drops the task.
    pub(crate) fn load_halted<E: 'static, T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
        apply: impl FnOnce(&mut E, Result<T>, &mut Context<E>) + 'static,
        cx: &mut Context<E>,
    ) -> Task<()> {
        let work = self.spawn(work);
        let halt = Halt::of(&work);
        cx.spawn(async move |this, cx| {
            let _halt = halt;
            let loaded = join(work).await;
            this.update(cx, |this, cx| apply(this, loaded, cx)).ok();
        })
    }

    pub fn spawn_blocking<F, R>(&self, func: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.runtime.spawn_blocking(func)
    }

    /// Schedules a single glibc heap trim when requests from library work stop arriving.
    pub(crate) fn trim_heap_after_burst(&self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        self.heap_trim.send_replace(());
    }
}

pub(crate) async fn join<T>(handle: JoinHandle<Result<T>>) -> Result<T> {
    handle.await?
}

/// Stops work on the runtime when the task waiting for it is dropped, so work nobody waits for
/// any more asks its provider nothing further. Dropping a GPUI task alone only stops the answer
/// from landing.
pub(crate) struct Halt(tokio::task::AbortHandle);

impl Halt {
    /// The guard of `work`, to be held by whatever awaits it.
    pub(crate) fn of<T>(work: &JoinHandle<T>) -> Self {
        Self(work.abort_handle())
    }
}

impl Drop for Halt {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Waits for library work to go quiet before taking the allocator lock on a blocking thread.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn trim_when_quiet(mut requests: tokio::sync::watch::Receiver<()>) {
    while requests.changed().await.is_ok() {
        loop {
            match tokio::time::timeout(TRIM_QUIET, requests.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => return,
                Err(_) => break,
            }
        }
        tokio::task::spawn_blocking(trim_heap).await.ok();
    }
}

/// Returns free glibc heap pages to the kernel. Call it off the main thread, since it locks the
/// heap while it walks it.
pub(crate) fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Flattens a failed call's reason and tells `Network` about it, so one screen's failure puts
/// the whole app offline rather than only its own page.
pub(crate) fn blamed(error: &anyhow::Error, cx: &mut gpui::App) -> String {
    let reason = format!("{error:#}");
    Network::failed(&reason, cx);
    reason
}

/// Tells `Network` about a failure a caller only logs. An outage is then noticed at the first
/// call that runs into it, rather than the first one that happens to put its reason on a page.
pub(crate) fn noted(error: &anyhow::Error, cx: &mut gpui::App) {
    Network::failed(&format!("{error:#}"), cx);
}

/// Reports a network call's outcome to `Network` and turns its failure into the reason a screen
/// stores. A success is what puts the app back online the moment one load gets through.
pub(crate) fn settled<T>(result: Result<T>, cx: &mut gpui::App) -> std::result::Result<T, String> {
    match result {
        Ok(value) => {
            Network::reached(cx);
            Ok(value)
        }
        Err(error) => Err(blamed(&error, cx)),
    }
}

/// How long shutdown waits for an external quit caller (such as the CLI socket thread) to flush
/// its reply before exiting the process.
pub(crate) const QUIT_REPLY_FLUSH: Duration = Duration::from_millis(500);

/// The outcome of a quit request once any deferred playlist removals have settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitOutcome {
    /// Shutdown is proceeding.
    Proceed,
    /// Shutdown was cancelled so pending playlist changes stay visible.
    Cancelled,
}

type QuitNotify = Box<dyn FnOnce(QuitOutcome)>;

/// An external caller waiting for a quit request to either proceed or be cancelled.
pub(crate) struct QuitWaiter {
    notify: QuitNotify,
    flushed: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Collects external quit callers until shutdown either commits or cancels.
#[derive(Default)]
pub(crate) struct QuitWaiters {
    pending: Vec<QuitWaiter>,
    flushes: Vec<tokio::sync::oneshot::Receiver<()>>,
}

impl QuitWaiters {
    pub(crate) fn push(&mut self, waiter: QuitWaiter) {
        self.pending.push(waiter);
    }

    /// Answers every waiting caller with `outcome`, retaining any flush acknowledgments only when
    /// shutdown is proceeding.
    pub(crate) fn resolve(&mut self, outcome: QuitOutcome) {
        for waiter in self.pending.drain(..) {
            (waiter.notify)(outcome);
            if outcome == QuitOutcome::Proceed
                && let Some(flushed) = waiter.flushed
            {
                self.flushes.push(flushed);
            }
        }
    }

    /// Takes every flush acknowledgment queued by callers that were answered with `Proceed`.
    pub(crate) fn take_flushes(&mut self) -> Vec<tokio::sync::oneshot::Receiver<()>> {
        std::mem::take(&mut self.flushes)
    }

    pub(crate) fn has_flushes(&self) -> bool {
        !self.flushes.is_empty()
    }
}

/// The next action [`Library`] takes after a [`QuitGate`] transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuitStep {
    /// No timer change or exit is needed yet.
    Wait,
    /// Arm the drain timeout timer and release pending playlist removals.
    Drain,
    /// Disarm any drain timeout timer without notifying quit-cancelled hooks.
    Disarm,
    /// Shutdown is committed: flush any CLI quit replies and exit.
    Commit,
}

/// Which stage of shutdown or pre-install update handoff the app is in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuitPhase {
    /// Normal operation; new playlist removals are admitted.
    #[default]
    Idle,
    /// Draining pending playlist removals before quitting or swapping an update.
    Draining,
    /// Pending removals drained; an update swap is running and new removals are refused.
    Swapping,
    /// Shutdown is committed; new removals are refused while replies flush or the app exits.
    Committed,
}

/// Coordinates normal quits, CLI quit replies, and pre-install update drains so an update never
/// swaps ahead of pending removals and a late removal never lands after quit commits.
#[derive(Default)]
pub(crate) struct QuitGate {
    phase: QuitPhase,
    quit_requested: bool,
    waiters: QuitWaiters,
    update: Option<tokio::sync::oneshot::Sender<QuitOutcome>>,
}

impl QuitGate {
    /// Whether new playlist removals may be admitted. Admission closes once an update swap starts
    /// or shutdown commits, and reopens if a drain cancels or a swap fails without a normal quit.
    pub(crate) fn accepts_removals(&self) -> bool {
        matches!(self.phase, QuitPhase::Idle | QuitPhase::Draining)
    }

    /// Whether the gate is actively draining deferred playlist removals.
    pub(crate) fn is_draining(&self) -> bool {
        self.phase == QuitPhase::Draining
    }

    /// Whether closing the last window must wait on a drain, update swap, or committed quit.
    pub(crate) fn is_pending(&self, has_held_rows: bool) -> bool {
        self.phase != QuitPhase::Idle || has_held_rows
    }

    /// Whether any committed CLI quit reply is still waiting to flush on its socket thread.
    pub(crate) fn has_flushes(&self) -> bool {
        self.waiters.has_flushes()
    }

    /// Takes every flush acknowledgment queued for committed CLI quit callers.
    pub(crate) fn take_flushes(&mut self) -> Vec<tokio::sync::oneshot::Receiver<()>> {
        self.waiters.take_flushes()
    }

    /// Records a normal or CLI quit request and returns what the caller should do next.
    pub(crate) fn request_quit(
        &mut self,
        waiter: Option<QuitWaiter>,
        has_held_rows: bool,
    ) -> QuitStep {
        if let Some(waiter) = waiter {
            self.waiters.push(waiter);
        }
        self.quit_requested = true;
        match self.phase {
            QuitPhase::Committed => {
                self.waiters.resolve(QuitOutcome::Proceed);
                QuitStep::Commit
            }
            QuitPhase::Swapping | QuitPhase::Draining => QuitStep::Wait,
            QuitPhase::Idle if !has_held_rows => {
                self.phase = QuitPhase::Committed;
                self.waiters.resolve(QuitOutcome::Proceed);
                QuitStep::Commit
            }
            QuitPhase::Idle => {
                self.phase = QuitPhase::Draining;
                QuitStep::Drain
            }
        }
    }

    /// Requests draining deferred playlist removals ahead of an update swap, answering `ready`
    /// with `Proceed` once the queue is empty and admission is closed, or `Cancelled` if another
    /// shutdown or swap owns the gate.
    pub(crate) fn request_update(
        &mut self,
        ready: tokio::sync::oneshot::Sender<QuitOutcome>,
        has_held_rows: bool,
    ) -> QuitStep {
        match self.phase {
            QuitPhase::Committed | QuitPhase::Swapping => {
                let _ = ready.send(QuitOutcome::Cancelled);
                QuitStep::Wait
            }
            QuitPhase::Draining => {
                if self.update.as_ref().is_some_and(|tx| !tx.is_closed()) {
                    let _ = ready.send(QuitOutcome::Cancelled);
                    return QuitStep::Wait;
                }
                self.update = Some(ready);
                QuitStep::Wait
            }
            QuitPhase::Idle if !has_held_rows => {
                if ready.send(QuitOutcome::Proceed).is_ok() {
                    self.phase = QuitPhase::Swapping;
                }
                QuitStep::Wait
            }
            QuitPhase::Idle => {
                self.update = Some(ready);
                self.phase = QuitPhase::Draining;
                QuitStep::Drain
            }
        }
    }

    /// Advances the gate once every pending removal has drained.
    pub(crate) fn on_drained(&mut self) -> QuitStep {
        if self.phase != QuitPhase::Draining {
            return QuitStep::Wait;
        }
        if let Some(ready) = self.update.take()
            && ready.send(QuitOutcome::Proceed).is_ok()
        {
            self.phase = QuitPhase::Swapping;
            return QuitStep::Disarm;
        }
        if self.quit_requested {
            self.phase = QuitPhase::Committed;
            self.waiters.resolve(QuitOutcome::Proceed);
            return QuitStep::Commit;
        }
        self.phase = QuitPhase::Idle;
        QuitStep::Disarm
    }

    /// Cancels an active drain on timeout or write failure, notifying waiting update and quit
    /// callers. Returns whether a normal quit was active so the window hook can run.
    pub(crate) fn cancel_drain(&mut self) -> bool {
        if self.phase != QuitPhase::Draining {
            return false;
        }
        self.phase = QuitPhase::Idle;
        if let Some(ready) = self.update.take() {
            let _ = ready.send(QuitOutcome::Cancelled);
        }
        let had_quit = std::mem::take(&mut self.quit_requested);
        self.waiters.resolve(QuitOutcome::Cancelled);
        had_quit
    }

    /// Commits shutdown immediately after an update swap succeeds.
    pub(crate) fn finish_update(&mut self) -> QuitStep {
        self.phase = QuitPhase::Committed;
        self.quit_requested = true;
        self.waiters.resolve(QuitOutcome::Proceed);
        QuitStep::Commit
    }

    /// Releases an update drain or failed swap, committing instead if a normal quit is waiting.
    pub(crate) fn abort_update(&mut self) -> QuitStep {
        if let Some(ready) = self.update.take() {
            let _ = ready.send(QuitOutcome::Cancelled);
        }
        match self.phase {
            QuitPhase::Draining if !self.quit_requested => {
                self.phase = QuitPhase::Idle;
                QuitStep::Disarm
            }
            QuitPhase::Swapping if self.quit_requested => {
                self.phase = QuitPhase::Committed;
                self.waiters.resolve(QuitOutcome::Proceed);
                QuitStep::Commit
            }
            QuitPhase::Swapping => {
                self.phase = QuitPhase::Idle;
                QuitStep::Disarm
            }
            _ => QuitStep::Wait,
        }
    }
}

type QuitCancelled = Rc<dyn Fn(&mut App)>;

/// Callback installed by the binary to keep or restore a window if shutdown is cancelled.
struct QuitCancelledHook(QuitCancelled);

impl Global for QuitCancelledHook {}

pub struct Musicat {
    pub session: Entity<Session>,
    /// Reads the page of the link the pointer rests on before it is pressed.
    pub ahead: Entity<Ahead>,
    /// The comments on the song playing, read only while their panel is open.
    pub comments: Entity<Comments>,
    pub control: Entity<Control>,
    pub cover: Entity<Cover>,
    pub devices: Entity<Devices>,
    pub downloads: Entity<Downloads>,
    pub equalizer: Entity<Equalizer>,
    pub library: Entity<Library>,
    /// The account connected beside the Musicat account, such as a YouTube account.
    pub linked: Entity<Linked>,
    pub links: Entity<Links>,
    pub listening: Entity<Listening>,
    pub history: Entity<History>,
    /// Playlists brought in from a pasted link, and the imports under way.
    pub imports: Entity<Imports>,
    pub lyrics: Entity<Lyrics>,
    pub network: Entity<Network>,
    pub outputs: Entity<Outputs>,
    pub pins: Entity<Pins>,
    pub playback: Entity<Playback>,
    pub portraits: Entity<Portraits>,
    pub sponsorblock: Entity<SponsorBlock>,
    /// Takes songs marked as made by AI out of the queue. Nothing reads it; it is held so that
    /// it keeps watching the queue.
    pub ai_filter: Entity<AiFilter>,
    /// Mixes recommendations into the queue while smart shuffle is on. Nothing reads it; it is
    /// held so that it keeps watching the queue.
    pub smart_shuffle: Entity<SmartShuffle>,
    /// The window that mints YouTube's proof-of-origin token. Nothing reads it; it is held so
    /// that it keeps ticking.
    pub potoken: Entity<potoken::PoToken>,
    pub queue: Entity<Queue>,
    /// The new releases of the followed artists.
    pub releases: Entity<Releases>,
    pub requirements: Entity<Requirements>,
    pub scan: Entity<Scan>,
    pub scrobbling: Entity<Scrobbling>,
    pub settings: Entity<AppSettings>,
    pub signal: Entity<Signal>,
    pub updates: Entity<Updates>,
    pub wake: Entity<Wake>,
    pub autostart: Entity<Autostart>,
}

impl Global for Musicat {}

impl Musicat {
    /// Finish deferred playlist removals before the platform shuts down.
    pub fn quit(cx: &mut App) {
        Self::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.quit(cx));
    }

    /// Finishes deferred playlist removals before quitting, reporting the final outcome to
    /// `notify` and waiting briefly on `flushed` before exiting when shutdown proceeds.
    pub fn quit_with(
        notify: impl FnOnce(QuitOutcome) + 'static,
        flushed: tokio::sync::oneshot::Receiver<()>,
        cx: &mut App,
    ) {
        let waiter = QuitWaiter {
            notify: Box::new(notify),
            flushed: Some(flushed),
        };
        Self::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.quit_with(Some(waiter), cx));
    }

    /// Whether shutting down will wait to drain deferred playlist removals before exiting.
    pub fn has_pending_quit(cx: &App) -> bool {
        Self::global(cx).library.read(cx).has_pending_quit()
    }

    /// Registers the callback that restores or activates a window when a quit request is cancelled.
    pub fn on_quit_cancelled(show: impl Fn(&mut App) + 'static, cx: &mut App) {
        cx.set_global(QuitCancelledHook(Rc::new(show)));
    }

    pub fn global(cx: &App) -> &Self {
        cx.global()
    }
}

/// Runs the quit-cancelled hook after the current entity update finishes, so reopening a window
/// never reads an entity that is still leased.
pub(crate) fn quit_cancelled(cx: &mut App) {
    if !cx.has_global::<QuitCancelledHook>() {
        return;
    }
    cx.defer(|cx| {
        let Some(hook) = cx
            .try_global::<QuitCancelledHook>()
            .map(|hook| Rc::clone(&hook.0))
        else {
            return;
        };
        hook(cx);
    });
}

pub fn init(
    cx: &mut App,
    io: Io,
    database: storage::Database,
    providers: Vec<Arc<dyn MusicProvider>>,
    local_provider: Arc<dyn MusicProvider>,
    lyrics_providers: Vec<Arc<dyn LyricsProvider>>,
    import_readers: music::import::Readers,
) {
    cx.set_global(io.clone());
    forget_retired(&io, database.clone());
    let settings = cx.new(|cx| {
        let mut settings = AppSettings::load(database.clone());
        settings.watch_files(cx);
        settings.report_broken(cx);
        settings.save_settings_on_quit(cx);
        settings
    });
    let session = cx.new(|cx| {
        Session::new(
            providers,
            local_provider,
            settings.clone(),
            database.clone(),
            io.clone(),
            cx,
        )
    });
    let network = cx.new(|cx| Network::new(session.clone(), settings.clone(), io.clone(), cx));
    // A run that started without a network never signed out, so the account it kept is tried
    // again the moment there is one.
    session.update(cx, |_, cx| {
        cx.subscribe(&network, |this, _, _: &Reconnected, cx| {
            this.restore_if_offline(cx)
        })
        .detach();
    });
    // A toast can carry an Undo that acts on the account it was shown for, so no such toast
    // outlives it. A plain one stays, since the sign-out can be what it explains.
    cx.subscribe(&session, |_, event, cx| {
        if let SessionEvent::SignedOut = event {
            Toasts::clear_account(cx);
        }
    })
    .detach();
    let cache = storage::Cache::standard();
    let library = cx.new(|cx| Library::new(session.clone(), io.clone(), cache, cx));
    let linked = cx.new(|cx| Linked::new(&session, &network, &library, &settings, io.clone(), cx));
    let queue = cx.new(|cx| Queue::new(session.clone(), settings.clone(), cx));
    // Playback starts no engine until a provider is up, so the saved device is handed over
    // before any stream opens.
    let equalizer = cx.new(|cx| Equalizer::new(settings.clone(), cx));
    let playback = cx.new(|cx| {
        Playback::new(
            session.clone(),
            queue.clone(),
            settings.clone(),
            &equalizer,
            database.clone(),
            cx,
        )
    });
    let outputs = cx.new(|cx| Outputs::new(settings.clone(), playback.clone(), cx));
    let sponsorblock = cx.new(|cx| {
        sponsorblock::SponsorBlock::new(
            playback.clone(),
            session.clone(),
            settings.clone(),
            &network,
            cx,
        )
    });
    let ai_filter = cx.new(|cx| {
        AiFilter::new(
            playback.clone(),
            queue.clone(),
            session.clone(),
            settings.clone(),
            &network,
            cx,
        )
    });
    let downloads = cx.new(|cx| {
        Downloads::new(
            session.clone(),
            playback.clone(),
            &library,
            &network,
            database.clone(),
            io.clone(),
            cx,
        )
    });
    equalizer.update(cx, |equalizer, cx| {
        equalizer.follow(&playback, &outputs, cx)
    });
    let history = cx.new(|cx| {
        History::new(
            session.clone(),
            playback.clone(),
            settings.clone(),
            &network,
            database.clone(),
            cx,
        )
    });
    let releases = cx.new(|cx| Releases::new(session.clone(), &library, io.clone(), cx));
    let scan = cx.new(|cx| Scan::new(session.clone(), cx));
    let scrobbling = cx.new(|cx| {
        Scrobbling::new(
            playback.clone(),
            session.clone(),
            settings.clone(),
            &network,
            database.clone(),
            io.clone(),
            cx,
        )
    });
    let lyrics = cx.new(|cx| {
        Lyrics::new(
            playback.clone(),
            queue.clone(),
            session.clone(),
            settings.clone(),
            lyrics_providers,
            lyrics::Upkeep {
                downloads: downloads.clone(),
                network: network.clone(),
                io: io.clone(),
            },
            cx,
        )
    });
    let comments = cx.new(|cx| {
        Comments::new(
            playback.clone(),
            session.clone(),
            network.clone(),
            io.clone(),
            cx,
        )
    });
    let cover = cx.new(|cx| Cover::new(session.clone(), playback.clone(), io.clone(), cx));
    let portraits = cx.new(|cx| Portraits::new(session.clone(), io.clone(), cx));
    let updates = cx.new(|cx| Updates::new(settings.clone(), io.clone(), cx));
    let requirements = cx.new(|cx| {
        Requirements::new(
            settings.clone(),
            session.clone(),
            outputs.clone(),
            io.clone(),
            cx,
        )
    });
    let imports = cx.new(|cx| {
        Imports::new(
            session.clone(),
            library.clone(),
            &network,
            database.clone(),
            io.clone(),
            import_readers,
            cx,
        )
    });
    let pins = cx.new(|cx| Pins::new(settings.clone(), library.clone(), session.clone(), cx));
    let potoken = potoken::attach(cx);
    let signal = cx.new(|cx| Signal::new(playback.clone(), outputs.clone(), equalizer.clone(), cx));
    let wake = cx.new(|cx| Wake::new(settings.clone(), playback.clone(), io.clone(), cx));
    let autostart = cx.new(|cx| Autostart::new(settings.clone(), io.clone(), cx));
    let devices = cx.new(|cx| {
        Devices::new(
            playback.clone(),
            queue.clone(),
            library.clone(),
            settings.clone(),
            session.clone(),
            io.clone(),
            cx,
        )
    });
    let smart_shuffle = cx.new(|cx| {
        SmartShuffle::new(
            playback.clone(),
            queue.clone(),
            session.clone(),
            settings.clone(),
            devices.clone(),
            &network,
            cx,
        )
    });
    let listening = cx.new(|cx| {
        Listening::new(
            playback.clone(),
            queue.clone(),
            session.clone(),
            io.clone(),
            cx,
        )
    });
    // The queue forgets the playlists of a connection that ended or was signed in to anew, and
    // the one a listen together session put aside does too, where the queue cannot reach it.
    cx.subscribe(&linked, {
        let listening = listening.clone();
        move |_, change: &LinkedChanged, cx| {
            if *change == LinkedChanged::Account {
                listening.update(cx, |listening, _| {
                    listening.forget_held_origins(Origin::is_linked);
                });
            }
        }
    })
    .detach();
    let links = cx.new(|cx| Links::new(session.clone(), settings.clone(), cx));
    let ahead = cx.new(|cx| Ahead::new(session.clone(), library.clone(), settings.clone(), cx));
    let control = cx.new(|cx| Control::new(session.clone(), playback.clone(), library.clone(), cx));
    discord::attach(
        playback.clone(),
        settings.clone(),
        session.clone(),
        cover.clone(),
        portraits.clone(),
        cx,
    );

    cx.set_global(Musicat {
        ahead,
        comments,
        sponsorblock,
        ai_filter,
        smart_shuffle,
        session,
        control,
        cover,
        devices,
        downloads,
        equalizer,
        library,
        linked,
        links,
        listening,
        history,
        imports,
        lyrics,
        network,
        outputs,
        pins,
        playback,
        portraits,
        potoken,
        queue,
        releases,
        requirements,
        scan,
        scrobbling,
        settings,
        signal,
        updates,
        wake,
        autostart,
    });
}

/// Removes what the providers Musicat no longer has left behind on a blocking thread, so an
/// upgrade drops their sign-ins and downloads without holding up the launch. It runs on every
/// launch and finds nothing once the first run is done. What it cannot remove stays for the next
/// launch, and Settings shows the folders among it.
fn forget_retired(io: &Io, database: storage::Database) {
    // dropping the handle leaves the sweep running, and nothing waits on its answer
    drop(io.spawn_blocking(move || {
        music::retired::sweep();
        if let Err(error) = downloads::forget_retired(&database) {
            log::warn!(
                "downloads: cannot forget the retired providers' downloads: {}",
                music::trouble::log_category(&error)
            );
        }
    }));
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[tokio::test]
    async fn work_nobody_waits_for_is_stopped() {
        let work = tokio::spawn(std::future::pending::<()>());
        let halt = Halt::of(&work);

        drop(halt);

        assert!(work.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn quit_waiters_proceed_notifies_all_and_keeps_flush_signals() {
        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let mut waiters = QuitWaiters::default();
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        for (id, flushed) in [(1usize, rx1), (2usize, rx2)] {
            let outcomes = Rc::clone(&outcomes);
            waiters.push(QuitWaiter {
                notify: Box::new(move |outcome| outcomes.borrow_mut().push((id, outcome))),
                flushed: Some(flushed),
            });
        }

        waiters.resolve(QuitOutcome::Proceed);
        assert_eq!(
            *outcomes.borrow(),
            vec![(1, QuitOutcome::Proceed), (2, QuitOutcome::Proceed)]
        );
        assert!(waiters.has_flushes());
        let flushes = waiters.take_flushes();
        assert_eq!(flushes.len(), 2);
        assert!(!waiters.has_flushes());
        assert!(tx1.send(()).is_ok());
        assert!(tx2.send(()).is_ok());
    }

    #[test]
    fn quit_waiters_cancelled_notifies_all_and_drops_flush_signals() {
        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let mut waiters = QuitWaiters::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let outcomes = Rc::clone(&outcomes);
            waiters.push(QuitWaiter {
                notify: Box::new(move |outcome| outcomes.borrow_mut().push(outcome)),
                flushed: Some(rx),
            });
        }

        waiters.resolve(QuitOutcome::Cancelled);
        assert_eq!(*outcomes.borrow(), vec![QuitOutcome::Cancelled]);
        assert!(!waiters.has_flushes());
        assert!(tx.send(()).is_err());
    }

    #[test]
    fn quit_gate_rejects_removals_after_commit_and_reopens_on_cancel() {
        let mut gate = QuitGate::default();
        assert!(gate.accepts_removals());

        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let (_, rx) = tokio::sync::oneshot::channel();
        let waiter = QuitWaiter {
            notify: {
                let outcomes = Rc::clone(&outcomes);
                Box::new(move |outcome| outcomes.borrow_mut().push(outcome))
            },
            flushed: Some(rx),
        };
        assert_eq!(gate.request_quit(Some(waiter), true), QuitStep::Drain);
        assert!(gate.accepts_removals());
        assert!(gate.is_draining());

        assert!(gate.cancel_drain());
        assert_eq!(*outcomes.borrow(), vec![QuitOutcome::Cancelled]);
        assert!(gate.accepts_removals());
        assert!(!gate.is_pending(false));

        let (_tx, rx) = tokio::sync::oneshot::channel();
        let waiter = QuitWaiter {
            notify: {
                let outcomes = Rc::clone(&outcomes);
                Box::new(move |outcome| outcomes.borrow_mut().push(outcome))
            },
            flushed: Some(rx),
        };
        assert_eq!(gate.request_quit(Some(waiter), false), QuitStep::Commit);
        assert!(!gate.accepts_removals());
        assert!(gate.has_flushes());
        assert_eq!(
            *outcomes.borrow(),
            vec![QuitOutcome::Cancelled, QuitOutcome::Proceed]
        );
    }

    #[test]
    fn quit_gate_drains_ahead_of_update_and_commits_promptly_after_swap() {
        let mut gate = QuitGate::default();
        let (tx, mut ready) = tokio::sync::oneshot::channel();
        assert_eq!(gate.request_update(tx, true), QuitStep::Drain);
        assert!(ready.try_recv().is_err());
        assert!(gate.is_pending(false));

        assert_eq!(gate.on_drained(), QuitStep::Disarm);
        assert_eq!(ready.try_recv().unwrap(), QuitOutcome::Proceed);
        assert!(!gate.accepts_removals());
        assert!(gate.is_pending(false));

        let cli_outcome = Rc::new(RefCell::new(None));
        let (_flush_tx, flush_rx) = tokio::sync::oneshot::channel();
        let waiter = QuitWaiter {
            notify: {
                let cli_outcome = Rc::clone(&cli_outcome);
                Box::new(move |outcome| *cli_outcome.borrow_mut() = Some(outcome))
            },
            flushed: Some(flush_rx),
        };
        assert_eq!(gate.request_quit(Some(waiter), false), QuitStep::Wait);
        assert_eq!(*cli_outcome.borrow(), None);

        assert_eq!(gate.finish_update(), QuitStep::Commit);
        assert_eq!(*cli_outcome.borrow(), Some(QuitOutcome::Proceed));
        assert!(!gate.accepts_removals());
        assert!(gate.has_flushes());
    }

    #[test]
    fn quit_gate_cancels_update_drain_and_reopens_on_swap_failure() {
        let mut gate = QuitGate::default();
        let (tx, mut ready) = tokio::sync::oneshot::channel();
        assert_eq!(gate.request_update(tx, true), QuitStep::Drain);
        assert!(!gate.cancel_drain());
        assert_eq!(ready.try_recv().unwrap(), QuitOutcome::Cancelled);
        assert!(gate.accepts_removals());
        assert!(!gate.is_pending(false));

        let (tx, mut ready) = tokio::sync::oneshot::channel();
        assert_eq!(gate.request_update(tx, false), QuitStep::Wait);
        assert_eq!(ready.try_recv().unwrap(), QuitOutcome::Proceed);
        assert!(!gate.accepts_removals());

        assert_eq!(gate.abort_update(), QuitStep::Disarm);
        assert!(gate.accepts_removals());
        assert!(!gate.is_pending(false));
    }

    #[test]
    fn quit_gate_aborted_update_still_honors_concurrent_normal_quit() {
        let mut gate = QuitGate::default();
        let (tx, mut ready) = tokio::sync::oneshot::channel();
        assert_eq!(gate.request_update(tx, true), QuitStep::Drain);
        assert_eq!(gate.request_quit(None, true), QuitStep::Wait);

        assert_eq!(gate.abort_update(), QuitStep::Wait);
        assert_eq!(ready.try_recv().unwrap(), QuitOutcome::Cancelled);
        assert!(gate.is_draining());
        assert_eq!(gate.on_drained(), QuitStep::Commit);
        assert!(!gate.accepts_removals());

        let mut swap_gate = QuitGate::default();
        let (tx, mut ready) = tokio::sync::oneshot::channel();
        assert_eq!(swap_gate.request_update(tx, false), QuitStep::Wait);
        assert_eq!(ready.try_recv().unwrap(), QuitOutcome::Proceed);
        assert_eq!(swap_gate.request_quit(None, false), QuitStep::Wait);
        assert_eq!(swap_gate.abort_update(), QuitStep::Commit);
        assert!(!swap_gate.accepts_removals());
    }
}
