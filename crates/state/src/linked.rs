//! The account connected beside the Musicat account, such as a YouTube account: whether one is
//! connected, the sign-in that connects it, and what lets go of it or ends it. The connection
//! never replaces the session and never plays anything; songs keep streaming as they did.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Error, Result};
use gpui::{Context, Entity, EventEmitter, Task};
use i18n::t;
use music::linked::{CouldReturn, Link, LinkedLibrary, NotConnected, Stored};
use music::{Album, Playlist, PromptSink, SignIn, SignInPrompt, UserProfile};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

use crate::session::LinkedLeft;
use crate::settings::AppSettings;
use crate::sign_in_window::{self, CookieWindow, SecretInput};
use crate::{
    Failure, Io, Library, Network, Outcome, Reconnected, Session, SessionEvent, Target, Toast,
    Toasts, join,
};

/// How old the lists may grow before opening the library reads them again.
const FRESH: Duration = Duration::from_secs(10 * 60);
/// Where the lists of one Musicat account's connection are kept, under the kind of the provider
/// that offers it and that account's id, so no other account on this device reads them.
const LISTS: &str = "linked-lists-v1/";

/// The connected account's lists as they are saved between runs, so the library shows them at
/// launch before the service has answered.
#[derive(Serialize, Deserialize)]
struct Lists {
    playlists: Vec<Playlist>,
    albums: Vec<Album>,
    /// The connection the lists were read through, as [`Stored::connection`] names it. A copy
    /// saved under any other connection is never shown, so the lists of a channel cannot turn
    /// up under the one that took its place, whatever kept them from being removed in time.
    #[serde(default)]
    connection: String,
}

impl Lists {
    /// The saved lists, unless they were read through another connection than `connection`.
    fn of(self, connection: &str) -> Option<Self> {
        (!connection.is_empty() && self.connection == connection).then_some(self)
    }
}

/// Said by [`Linked`] whenever something read through the connection can no longer be taken
/// as it is. A linked id names a playlist and not the connection it was read through, so
/// whatever holds something read through one, as an open page or a collection fetched for a
/// play button, lets go of it on either of these and asks again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkedChanged {
    /// The connection came up or was let go with its Musicat account, and is still the one
    /// stored: what could not be read may be readable now, or the other way round.
    Reach,
    /// The connection ended or another sign-in took its place. Nothing that names one of its
    /// playlists names that playlist any more, so a queue started from one stops being the
    /// playlist's, whatever a later connection lists under the same id.
    Account,
}

/// Orders the saves of the lists with their removal. Both are asked for on the main thread and
/// land later on another, in any order. A removal turns away every save asked for before it,
/// and is owed from then on: whichever lands first, the removal itself or a save asked for
/// after it, carries it out, so it always comes before that save and never erases it.
#[derive(Clone, Default)]
struct Fence(Arc<Mutex<Saves>>);

/// What [`Fence`] guards, held across every save and removal.
#[derive(Default)]
struct Saves {
    /// Counts the removals asked for, so a save asked for before one can tell.
    removals: u64,
    /// The keys whose removal was asked for and has not reached the disk yet.
    owed: Vec<String>,
}

impl Fence {
    fn saves(&self) -> MutexGuard<'_, Saves> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a save asked for now carries to [`Fence::save`].
    fn now(&self) -> u64 {
        self.saves().removals
    }

    /// Asks for the removal of what is saved under `key`, and turns away every save asked for
    /// until now, at once.
    fn close(&self, key: &str) {
        let mut saves = self.saves();
        saves.removals += 1;
        if !saves.owed.iter().any(|owed| owed == key) {
            saves.owed.push(key.to_owned());
        }
    }

    /// Saves `value` under `key` for the save asked for at `asked`, unless a removal was asked
    /// for since. A removal owed for the key is carried out first. This blocks on sqlite.
    fn save(&self, cache: &storage::Cache, asked: u64, key: &str, value: &str, started: i64) {
        let mut saves = self.saves();
        if saves.removals != asked || !saves.settle(cache, key) {
            return;
        }
        if let Err(error) = cache.write_newer(key, value, started) {
            log::warn!("linked: cannot save the connected account's lists: {error:#}");
        }
    }

    /// Carries out the removal asked for `key`, unless a save asked for after it already did.
    /// This blocks on sqlite.
    fn forget(&self, cache: &storage::Cache, key: &str) {
        self.saves().settle(cache, key);
    }
}

impl Saves {
    /// Removes what is saved under `key` when its removal is owed, and answers whether none is
    /// owed any more.
    fn settle(&mut self, cache: &storage::Cache, key: &str) -> bool {
        if !self.owed.iter().any(|owed| owed == key) {
            return true;
        }
        match cache.forget_exactly(key) {
            Ok(()) => {
                self.owed.retain(|owed| owed != key);
                true
            }
            Err(error) => {
                log::warn!("linked: cannot remove the connected account's saved lists: {error:#}");
                false
            }
        }
    }
}

/// The account a provider offers to connect beside the Musicat account.
#[derive(Clone)]
pub(crate) struct Source {
    /// What the provider is called, as the card and the sign-in window name it.
    pub(crate) name: &'static str,
    /// The provider's kind, which picks its mark.
    pub(crate) kind: &'static str,
    pub(crate) library: Arc<dyn LinkedLibrary>,
}

/// Where the connection stands for the Musicat account signed in now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkedStatus {
    /// Nothing is connected.
    Off,
    /// The stored connection, made as this name, is being tried.
    Restoring(String),
    /// A sign-in is under way, and this is what it asks for now.
    Connecting(Option<SignInPrompt>),
    Connected(UserProfile),
    /// The service no longer accepts the connection made as this name, so the listener has to
    /// sign in again. What is stored stays until they do or disconnect.
    Stale(String),
    /// The connection made as this name is stored, but the service could not be reached.
    Unreachable(String),
}

/// What a newly signed-in Musicat account does with the connection it finds stored.
#[derive(Debug, PartialEq, Eq)]
enum Adopt {
    Nothing,
    /// Another Musicat account made it, so it is removed and never shown to this one.
    Discard,
    /// This account made it, as this name.
    Restore(String),
}

pub struct Linked {
    io: Io,
    source: Option<Source>,
    /// The Musicat account signed in now, which every connection is made for and kept under.
    /// `None` while the app runs as a guest, on local files or signed out.
    owner: Option<String>,
    status: LinkedStatus,
    /// Why the last sign-in did not connect, or why an ended connection could not be removed,
    /// until the next sign-in starts.
    error: Option<Failure>,
    /// The status a sign-in started from, which a cancelled or failed one goes back to.
    resume: Option<LinkedStatus>,
    /// The request a restore or sign-in runs on the runtime. Letting go of it here stops the
    /// request at once, before the task that waits for its answer is taken apart.
    request: Option<Stop>,
    task: Option<Task<()>>,
    /// Counts the removals and the sign-ins begun. A "Try again" holds the count its failed
    /// removal was made at and does nothing once that has moved on, so it never removes a
    /// connection made after it.
    generation: u64,
    /// The toast up for a removal that failed, taken down when a sign-in or removal begins.
    removal_toast: Option<usize>,
    /// Where the lists are saved between runs. `None` keeps nothing, as in a test.
    cache: Option<storage::Cache>,
    /// Keeps a save of the lists from landing after their removal.
    saves: Fence,
    /// The Musicat library, which tells which of the connected account's albums it holds too.
    library: Option<Entity<Library>>,
    /// Whether the listener wants the connected account's library among their own.
    shown: bool,
    /// The connected account's playlists, the one of its liked songs first, and its saved
    /// albums, as last read or as saved by an earlier run.
    playlists: Vec<Playlist>,
    albums: Vec<Album>,
    /// The saved albums the Musicat library does not hold itself, which are the ones a page
    /// lists after the listener's own, so that no album shows twice.
    apart: Vec<Album>,
    /// Moves on whenever what the pages list changes, so a page rebuilds only then.
    revision: u64,
    lists_request: Option<Stop>,
    lists_task: Option<Task<()>>,
    /// The read of the saved copy at sign-in.
    peek: Option<Task<()>>,
    /// When the lists were last read from the service in this run.
    read_at: Option<Instant>,
    /// Whether this run has already said that the connection needs a new sign-in.
    told_stale: bool,
    /// Whether the listener asked for the sign-in from outside Settings, as from a playlist's
    /// page or a toast. Settings alone draws what a sign-in asks for, so it takes the request
    /// and starts the sign-in itself.
    asked: bool,
    prompt_task: Option<Task<()>>,
    input: Option<UnboundedSender<String>>,
    /// The browser window a `SignInPrompt::Secret` opened, while it is up.
    window: Option<webview::Page>,
    window_task: Option<Task<()>>,
}

/// A request running on the runtime, stopped when this is dropped.
struct Stop(AbortHandle);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl EventEmitter<LinkedChanged> for Linked {}

impl CookieWindow for Linked {
    fn window(&mut self) -> &mut Option<webview::Page> {
        &mut self.window
    }

    fn window_closed(&mut self, cx: &mut Context<Self>) {
        self.cancel(cx);
    }

    fn window_cookies(&mut self, header: String, cx: &mut Context<Self>) {
        self.submit_input(header, cx);
    }
}

impl Linked {
    pub fn new(
        session: &Entity<Session>,
        network: &Entity<Network>,
        library: &Entity<Library>,
        settings: &Entity<AppSettings>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(settings, |this, settings, cx| {
            let shown = settings.read(cx).linked_library();
            this.show(shown, cx);
        })
        .detach();
        cx.observe(library, |this, _, cx| this.part(cx)).detach();
        cx.subscribe(session, |this, session, event, cx| match event {
            SessionEvent::SignedIn => {
                let owner = session.read(cx).linked_owner();
                this.attach(owner, cx);
            }
            // A sign-out event also fires on switches, restores and cancelled sign-ins, so it
            // only lets go of what is in memory. What is stored leaves with an explicit
            // disconnect or sign-out alone.
            SessionEvent::SignedOut | SessionEvent::WentOffline => this.detach(cx),
            SessionEvent::Reconnected | SessionEvent::LocalChanged => {}
        })
        .detach();
        // The account connected beside a Musicat account leaves with it when the listener asked
        // for that. The session says so after its sign-out event, so the notice of a removal
        // that failed is not cleared with the account's other toasts.
        cx.subscribe(session, |this, _, _: &LinkedLeft, cx| {
            // a failure is said in the toast, since the card went with the account
            this.remove_stored(cx).ok();
        })
        .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| this.retry(cx))
            .detach();
        let owner = session.read(cx).linked_owner();
        let mut this = Self::over(session.read(cx).linked(), io);
        this.cache = Some(storage::Cache::standard());
        this.library = Some(library.clone());
        this.shown = settings.read(cx).linked_library();
        this.attach(owner, cx);
        this
    }

    fn over(source: Option<Source>, io: Io) -> Self {
        Self {
            io,
            source,
            owner: None,
            status: LinkedStatus::Off,
            error: None,
            resume: None,
            request: None,
            task: None,
            generation: 0,
            removal_toast: None,
            cache: None,
            saves: Fence::default(),
            library: None,
            shown: true,
            playlists: Vec::new(),
            albums: Vec::new(),
            apart: Vec::new(),
            revision: 0,
            lists_request: None,
            lists_task: None,
            peek: None,
            read_at: None,
            told_stale: false,
            asked: false,
            prompt_task: None,
            input: None,
            window: None,
            window_task: None,
        }
    }

    /// Whether an account can be connected right now: a provider offers one and the app runs on
    /// a signed-in Musicat account.
    pub fn available(&self) -> bool {
        self.source.is_some() && self.owner.is_some()
    }

    /// What the service is called, as its card names it.
    pub fn name(&self) -> Option<&'static str> {
        self.source.as_ref().map(|source| source.name)
    }

    /// The kind of the provider that offers the account, which picks its mark.
    pub fn kind(&self) -> Option<&'static str> {
        self.source.as_ref().map(|source| source.kind)
    }

    pub fn status(&self) -> &LinkedStatus {
        &self.status
    }

    /// Why the last sign-in did not connect, or why a connection that was ended could not be
    /// removed from this device.
    pub fn error(&self) -> Option<&Failure> {
        self.error.as_ref()
    }

    /// The connected account's playlists as the library lists them after the listener's own:
    /// the one of its liked songs first, then the rest in the service's order. Empty while
    /// nothing is connected or the listener keeps its library out of theirs.
    pub fn playlists(&self) -> &[Playlist] {
        match self.shown {
            true => &self.playlists,
            false => &[],
        }
    }

    /// The connected account's saved albums that the Musicat library does not hold itself, in
    /// the service's order. One the listener saved in both shows once, as their own.
    pub fn albums(&self) -> &[Album] {
        match self.shown {
            true => &self.apart,
            false => &[],
        }
    }

    /// Moves on whenever [`Linked::playlists`] or [`Linked::albums`] answer something else.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The name of the connection stored for the Musicat account `owner`, live or not, or
    /// `None` when none is stored for it. What is kept on this device of a connected playlist
    /// carries it, and is shown only under the connection of that name.
    pub fn stored_connection(&self, owner: &str) -> Option<String> {
        let stored = self.source.as_ref()?.library.stored()?;
        (stored.owner == owner && !stored.connection.is_empty()).then_some(stored.connection)
    }

    /// Reads the lists again, as the listener asks for by refreshing the library.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_lists(cx);
    }

    /// Reads the lists again when the library opens on a copy older than [`FRESH`].
    pub fn refresh_if_old(&mut self, cx: &mut Context<Self>) {
        let fresh = self.read_at.is_some_and(|at| at.elapsed() < FRESH);
        if !fresh && self.lists_request.is_none() {
            self.load_lists(cx);
        }
    }

    /// Whether the sign-in can run in the app's own browser window, rather than by pasting
    /// cookies alone.
    pub fn web_sign_in(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.library.web_sign_in().is_some())
            && webview::supported()
    }

    /// Asks for the sign-in from outside Settings. Whoever calls this opens the account page of
    /// Settings too, which starts the sign-in there and draws whatever it asks for.
    pub fn ask_to_sign_in(&mut self, cx: &mut Context<Self>) {
        self.asked = true;
        cx.notify();
    }

    /// Whether the sign-in was asked for from outside Settings, which is asked this once.
    pub fn take_ask(&mut self) -> bool {
        std::mem::take(&mut self.asked)
    }

    /// Connects an account through the app's own browser window.
    pub fn connect(&mut self, cx: &mut Context<Self>) {
        self.start(SecretInput::Browser, cx);
    }

    /// Connects an account from cookies the listener pastes into the prompt.
    pub fn connect_with_cookies(&mut self, cx: &mut Context<Self>) {
        self.start(SecretInput::Manual, cx);
    }

    /// Answers what the sign-in is asking for: pasted cookies, or the id of a picked account.
    pub fn submit_input(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(input) = &self.input else {
            return;
        };
        self.window = None;
        input.send(text).ok();
        if let LinkedStatus::Connecting(Some(SignInPrompt::Secret | SignInPrompt::Accounts(..))) =
            &self.status
        {
            self.status = LinkedStatus::Connecting(None);
            cx.notify();
        }
    }

    /// Stops the sign-in under way and goes back to how things stood before it. A connection
    /// that was there stays.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, LinkedStatus::Connecting(_)) {
            return;
        }
        if let Some(source) = &self.source {
            source.library.abandon();
        }
        self.settle();
        self.status = self.resume.take().unwrap_or(LinkedStatus::Off);
        self.error = None;
        cx.notify();
    }

    /// Ends the connection and removes everything it stored on this device. Nothing changes on
    /// the service or in the Musicat account.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.source.is_none() || self.owner.is_none() {
            return;
        }
        self.settle();
        self.clear_lists();
        self.resume = None;
        self.status = LinkedStatus::Off;
        // the connection is over either way, and what could not be removed is said on the card
        // and in a toast that offers to try again
        self.error = self
            .remove_stored(cx)
            .err()
            .map(|error| Failure::new(&error));
        cx.notify();
    }

    /// Removes what the connection stored on this device. When something could not be removed
    /// the sign-in is still on disk, so a toast that stays says so and offers to try again, and
    /// says it plainly when a later run could bring the connection back. The connection is over
    /// for this run either way.
    fn remove_stored(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let Some(source) = self.source.clone() else {
            return Ok(());
        };
        // Whoever asked for it and whether or not every file goes, the connection is over, so
        // nothing that names one of its playlists names that playlist any more.
        cx.emit(LinkedChanged::Account);
        self.supersede_removal(cx);
        // What was saved of its library goes with the sign-in, for whichever account made it.
        let owners = [
            self.owner.clone(),
            source.library.stored().map(|stored| stored.owner),
        ];
        for owner in owners.into_iter().flatten() {
            self.forget_copies(&source, &owner);
        }
        let Err(error) = source.library.disconnect() else {
            return Ok(());
        };
        log::warn!("linked: {error:#}");
        let generation = self.generation;
        let linked = cx.entity().downgrade();
        let said = match CouldReturn::of(&error) {
            true => "toast-linked-may-return",
            false => "toast-linked-remove-failed",
        };
        let toast = Toast::new(Outcome::Failed, said)
            .name(source.name)
            .action("trouble-retry", move |cx| {
                linked
                    .update(cx, |linked, cx| linked.retry_removal(generation, cx))
                    .ok();
            })
            // a cleanup of this device, which no later sign-out or account switch takes down
            .device_retry()
            .lasting();
        self.removal_toast = Some(Toasts::post(toast, cx));
        Err(error)
    }

    /// Tries again the removal that failed at `generation`. A sign-in or another removal begun
    /// since has taken its place, and then this does nothing: what is stored now is not what
    /// that removal was after.
    fn retry_removal(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.generation != generation {
            return;
        }
        let name = self.source.as_ref().map(|source| source.name);
        if self.remove_stored(cx).is_ok() {
            self.error = None;
            if let Some(name) = name {
                Toasts::post(
                    Toast::new(Outcome::Done, "toast-linked-removed").name(name),
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// Ends the claim of an earlier removal's "Try again" on what is stored, as a sign-in or a
    /// new removal begins, and takes its toast down.
    fn supersede_removal(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        if let Some(toast) = self.removal_toast.take() {
            Toasts::close(toast, cx);
        }
    }

    /// Tries a stored connection again after the service could not be reached.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        if let LinkedStatus::Unreachable(name) = &self.status {
            let name = name.clone();
            self.restore(name, cx);
        }
    }

    /// Takes up the connection of the Musicat account that has just signed in, or lets go when
    /// the app no longer runs on one.
    fn attach(&mut self, owner: Option<String>, cx: &mut Context<Self>) {
        let Some(owner) = owner else {
            return self.detach(cx);
        };
        let Some(source) = self.source.clone() else {
            return;
        };
        // the same account signing in again leaves a connection that is live or on its way
        let busy = matches!(
            self.status,
            LinkedStatus::Connected(_) | LinkedStatus::Connecting(_) | LinkedStatus::Restoring(_)
        );
        if busy && self.owner.as_deref() == Some(owner.as_str()) {
            return;
        }
        // a sign-in begun for another account finds nothing kept, whatever it had found
        if matches!(self.status, LinkedStatus::Connecting(_)) {
            source.library.abandon();
        }
        self.settle();
        self.clear_lists();
        self.resume = None;
        self.error = None;
        self.status = LinkedStatus::Off;
        self.owner = Some(owner.clone());
        match adopt(source.library.stored(), &owner) {
            Adopt::Nothing => {}
            Adopt::Discard => {
                log::info!("linked: discarding the connection another account made");
                self.remove_stored(cx).ok();
            }
            Adopt::Restore(name) => {
                // the lists an earlier run saved show at once, and the service is asked behind
                self.peek_lists(&source, &owner, cx);
                self.restore(name, cx);
            }
        }
        cx.emit(LinkedChanged::Reach);
        cx.notify();
    }

    /// Lets go of the live connection and of everything held in memory. What is stored stays.
    fn detach(&mut self, cx: &mut Context<Self>) {
        if let Some(source) = &self.source {
            if matches!(self.status, LinkedStatus::Connecting(_)) {
                source.library.abandon();
            }
            source.library.release();
        }
        self.settle();
        self.clear_lists();
        self.owner = None;
        self.resume = None;
        self.error = None;
        self.asked = false;
        self.status = LinkedStatus::Off;
        cx.emit(LinkedChanged::Reach);
        cx.notify();
    }

    /// Shows or hides the connected account's library among the listener's own.
    fn show(&mut self, shown: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.shown, shown) == shown {
            return;
        }
        self.revision += 1;
        if shown {
            self.refresh_if_old(cx);
        }
        cx.notify();
    }

    /// Reads the two lists through the live connection. Nothing is read while the listener
    /// keeps the library out of theirs, or while no connection is live.
    fn load_lists(&mut self, cx: &mut Context<Self>) {
        let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) else {
            return;
        };
        if !self.shown || !matches!(self.status, LinkedStatus::Connected(_)) {
            return;
        }
        // named before the read starts, so the copy says which connection it was read through
        let Some(connection) = self.stored_connection(&owner) else {
            return;
        };
        let started = now();
        let library = source.library.clone();
        let asked = owner.clone();
        let request = self.io.spawn(async move {
            let (playlists, albums) =
                tokio::join!(library.playlists(&asked), library.albums(&asked));
            Ok(Lists {
                playlists: playlists?,
                albums: albums?,
                connection,
            })
        });
        self.lists_request = Some(Stop(request.abort_handle()));
        self.lists_task = Some(cx.spawn(async move |this, cx| {
            let lists = join(request).await;
            this.update(cx, |this, cx| {
                this.lists_request = None;
                if this.owner.as_deref() != Some(owner.as_str()) {
                    return;
                }
                this.listed(&source, &owner, lists, started, cx);
            })
            .ok();
        }));
    }

    /// Takes the answer of a read of the lists. A sign-in the service no longer accepts keeps
    /// what is listed and asks for a new one. Any other failure keeps what is listed and says
    /// nothing: the next read tries again.
    fn listed(
        &mut self,
        source: &Source,
        owner: &str,
        lists: Result<Lists>,
        started: i64,
        cx: &mut Context<Self>,
    ) {
        match lists {
            Ok(lists) => {
                self.read_at = Some(Instant::now());
                self.keep_lists(source, owner, &lists, started);
                self.set_lists(lists, cx);
            }
            Err(error) if NotConnected::of(&error) => self.went_stale(cx),
            Err(error) => log::warn!(
                "linked: cannot read the connected account's library: {}",
                music::trouble::log_category(&error)
            ),
        }
    }

    fn set_lists(&mut self, lists: Lists, cx: &mut Context<Self>) {
        self.playlists = lists.playlists;
        self.albums = lists.albums;
        self.apart = self.apart_now(cx);
        self.revision += 1;
        cx.notify();
    }

    /// The saved albums the Musicat library does not hold itself.
    fn apart_now(&self, cx: &Context<Self>) -> Vec<Album> {
        let library = self.library.as_ref().map(|library| library.read(cx));
        self.albums
            .iter()
            .filter(|album| !library.is_some_and(|library| library.saved_album(&album.id)))
            .cloned()
            .collect()
    }

    /// Works out again which saved albums the Musicat library holds too, as that library
    /// changes, and says so only when the answer did.
    fn part(&mut self, cx: &mut Context<Self>) {
        if self.albums.is_empty() {
            return;
        }
        let apart = self.apart_now(cx);
        let same = apart.len() == self.apart.len()
            && apart
                .iter()
                .zip(&self.apart)
                .all(|(now, then)| now.id == then.id);
        if same {
            return;
        }
        self.apart = apart;
        self.revision += 1;
        cx.notify();
    }

    /// Forgets the lists and stops whatever reads them.
    fn clear_lists(&mut self) {
        self.lists_request = None;
        self.lists_task = None;
        self.peek = None;
        self.read_at = None;
        let held = !self.playlists.is_empty() || !self.albums.is_empty();
        self.playlists.clear();
        self.albums.clear();
        self.apart.clear();
        if held {
            self.revision += 1;
        }
    }

    /// Shows the lists an earlier run saved for `owner`, unless the service answered first.
    fn peek_lists(&mut self, source: &Source, owner: &str, cx: &mut Context<Self>) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        let Some(connection) = self.stored_connection(owner) else {
            return;
        };
        let key = lists_key(source.kind, owner);
        let owner = owner.to_owned();
        let source = source.clone();
        let read = self.io.spawn_blocking(move || saved_lists(&cache, &key));
        self.peek = Some(cx.spawn(async move |this, cx| {
            let Some(saved) = read.await.ok().flatten() else {
                return;
            };
            this.update(cx, |this, cx| {
                // The service has answered since: whatever this read found is older than what
                // was saved from that answer, so it is neither shown nor a reason to remove.
                if this.owner.as_deref() != Some(owner.as_str()) || this.read_at.is_some() {
                    return;
                }
                // A copy read through another connection is a former channel's, left by a
                // run that ended before it could be removed. It goes now, with the playlist
                // pages kept beside it, and is never shown.
                let Some(saved) = saved.of(&connection) else {
                    log::info!("linked: dropping lists saved under an earlier connection");
                    this.forget_copies(&source, &owner);
                    return;
                };
                if this.playlists.is_empty() {
                    this.set_lists(saved, cx);
                }
            })
            .ok();
        }));
    }

    /// Saves the lists read from `started` on for `owner`, off the main thread.
    fn keep_lists(&self, source: &Source, owner: &str, lists: &Lists, started: i64) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        let key = lists_key(source.kind, owner);
        let Ok(value) = serde_json::to_string(lists) else {
            return;
        };
        let saves = self.saves.clone();
        let asked = saves.now();
        drop(
            self.io
                .spawn_blocking(move || saves.save(&cache, asked, &key, &value, started)),
        );
    }

    /// Removes what was saved of `owner`'s connected library: the lists, and the pages of its
    /// playlists, which are private and must not outlast the sign-in that showed them.
    fn forget_copies(&self, source: &Source, owner: &str) {
        // nothing is kept where there is nowhere to keep it, as in a test
        let Some(cache) = self.cache.clone() else {
            return;
        };
        let scope = format!("{}/{owner}", music::MUSICAT_ACCOUNT);
        let pages = crate::kept_pages::forget_linked(&scope);
        let key = lists_key(source.kind, owner);
        // a save asked for before this is turned away from here on, wherever it is by now
        let saves = self.saves.clone();
        saves.close(&key);
        drop(self.io.spawn_blocking(move || {
            pages();
            saves.forget(&cache, &key);
        }));
    }

    /// Marks the connection as one the service no longer accepts, after a read said so. What is
    /// listed stays, read from the copy, until the listener signs in again or disconnects.
    fn went_stale(&mut self, cx: &mut Context<Self>) {
        let LinkedStatus::Connected(profile) = &self.status else {
            return;
        };
        self.status = LinkedStatus::Stale(profile.display_name.clone());
        if let Some(source) = &self.source {
            source.library.release();
        }
        self.tell_stale(cx);
        cx.notify();
    }

    /// Says once per run that the connection needs a new sign-in, with a button that opens the
    /// account page of Settings and starts it there. The card in Settings says it too.
    fn tell_stale(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.told_stale, true) {
            return;
        }
        let Some(name) = self.source.as_ref().map(|source| source.name) else {
            return;
        };
        let linked = cx.entity().downgrade();
        let toast = Toast::new(Outcome::Warning, "toast-linked-stale")
            .name(name)
            .lead("toast-linked-reconnect", Target::Account, move |cx| {
                linked
                    .update(cx, |linked, cx| linked.ask_to_sign_in(cx))
                    .ok();
            });
        Toasts::post(toast, cx);
    }

    /// Tries the stored connection made as `name` for the account signed in now.
    fn restore(&mut self, name: String, cx: &mut Context<Self>) {
        let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) else {
            return;
        };
        self.status = LinkedStatus::Restoring(name.clone());
        cx.notify();
        let asked = owner.clone();
        // Read here, before the work is handed over: a sign-out or disconnect that lands before
        // the work first runs moves the connection on, and the work then asks nothing.
        let epoch = source.library.epoch();
        let request = self
            .io
            .spawn(async move { source.library.restore(&asked, epoch).await });
        self.request = Some(Stop(request.abort_handle()));
        self.task = Some(cx.spawn(async move |this, cx| {
            let link = join(request).await;
            this.update(cx, |this, cx| {
                let waiting = matches!(this.status, LinkedStatus::Restoring(_));
                if !waiting || this.owner.as_deref() != Some(owner.as_str()) {
                    return;
                }
                this.status = settled(name, link);
                match this.status {
                    LinkedStatus::Connected(_) => {
                        this.load_lists(cx);
                        // a page opened while the connection was on its way can be read now
                        cx.emit(LinkedChanged::Reach);
                    }
                    LinkedStatus::Stale(_) => this.tell_stale(cx),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn start(&mut self, secret_input: SecretInput, cx: &mut Context<Self>) {
        let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) else {
            return;
        };
        if matches!(
            self.status,
            LinkedStatus::Connecting(_) | LinkedStatus::Restoring(_)
        ) {
            return;
        }
        self.settle();
        // whatever an earlier removal could not take away is no longer what "Try again" means
        self.supersede_removal(cx);
        self.error = None;
        self.resume = Some(std::mem::replace(
            &mut self.status,
            LinkedStatus::Connecting(None),
        ));
        cx.notify();

        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        self.input = Some(input_tx);
        let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<SignInPrompt>();
        self.prompt_task = Some(cx.spawn(async move |this, cx| {
            while let Some(prompt) = prompt_rx.recv().await {
                this.update(cx, |this, cx| {
                    if !matches!(this.status, LinkedStatus::Connecting(_)) {
                        return;
                    }
                    let secret = matches!(prompt, SignInPrompt::Secret);
                    // the window has done its part once anything else is asked
                    this.window = None;
                    this.window_task = None;
                    this.status = LinkedStatus::Connecting(Some(prompt));
                    cx.notify();
                    if secret && matches!(secret_input, SecretInput::Browser) {
                        this.open_window(cx);
                    }
                })
                .ok();
            }
        }));
        let prompt: PromptSink = Arc::new(move |prompt| {
            prompt_tx.send(prompt).ok();
        });

        let request = self.io.spawn(async move {
            source
                .library
                .connect(&owner, SignIn::Secret, prompt, input_rx)
                .await
        });
        self.request = Some(Stop(request.abort_handle()));
        self.task = Some(cx.spawn(async move |this, cx| {
            let connected = join(request).await;
            this.update(cx, |this, cx| this.connected(connected, cx))
                .ok();
        }));
    }

    /// Takes the answer of the sign-in under way. The account it found is stored only here, in
    /// the same step that shows it as connected, so a cancel that came first leaves nothing
    /// stored and whatever was connected before as it was.
    fn connected(&mut self, connected: Result<UserProfile>, cx: &mut Context<Self>) {
        if !matches!(self.status, LinkedStatus::Connecting(_)) {
            return;
        }
        self.request = None;
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
        let kept = connected.and_then(|profile| {
            let source = self.source.as_ref().context("no account to connect")?;
            // going live starts the loop that keeps the cookies fresh, on the runtime
            let _runtime = self.io.handle().enter();
            source.library.keep()?;
            Ok(profile)
        });
        match kept {
            Ok(profile) => {
                self.resume = None;
                self.status = LinkedStatus::Connected(profile);
                // another channel may have taken the place of the one the lists were read for
                self.clear_lists();
                self.revision += 1;
                if let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) {
                    self.forget_copies(&source, &owner);
                }
                self.load_lists(cx);
                // the same channel or another: nothing here can tell, so it counts as another
                cx.emit(LinkedChanged::Account);
            }
            Err(error) => {
                log::warn!(
                    "linked: cannot connect the account: {}",
                    music::trouble::log_category(&error)
                );
                self.status = self.resume.take().unwrap_or(LinkedStatus::Off);
                self.error = Some(Failure::new(&error));
            }
        }
        cx.notify();
    }

    /// Opens the browser window for the secret prompt now showing. The window answers the prompt
    /// itself once the listener is through, and closing it cancels the sign-in.
    fn open_window(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.status,
            LinkedStatus::Connecting(Some(SignInPrompt::Secret))
        ) || self.window.is_some()
        {
            return;
        }
        let Some(source) = &self.source else {
            return;
        };
        let Some(sign_in) = source.library.web_sign_in() else {
            return;
        };
        let title = t!("login-choose-title", provider = source.name).to_string();
        match sign_in_window::open(sign_in, title) {
            Ok(page) => self.window = Some(page),
            Err(error) => {
                log::warn!("linked: cannot open the sign-in window: {error:#}");
                return self.failed(&error, cx);
            }
        }
        self.window_task = Some(sign_in_window::watch(cx));
    }

    /// Ends the sign-in under way on an error of the app's own, as when no window opens.
    fn failed(&mut self, error: &Error, cx: &mut Context<Self>) {
        if let Some(source) = &self.source {
            source.library.abandon();
        }
        // Dropping the request closes its prompt channel, which ends the prompt task on its own.
        // This runs inside that task, so it must not drop it here.
        self.request = None;
        self.task = None;
        self.input = None;
        self.status = self.resume.take().unwrap_or(LinkedStatus::Off);
        self.error = Some(Failure::new(error));
        cx.notify();
    }

    /// Drops whatever is in flight: a restore or sign-in, its prompts and its window.
    fn settle(&mut self) {
        // the request first, so it stops now and not when its waiting task is taken apart
        self.request = None;
        self.task = None;
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
    }
}

/// The key the lists of `owner`'s connection through the provider `kind` are saved under.
fn lists_key(kind: &str, owner: &str) -> String {
    format!("{LISTS}{kind}/{owner}")
}

/// The lists saved under `key`, or nothing when none were saved or they cannot be read. This
/// blocks on sqlite.
fn saved_lists(cache: &storage::Cache, key: &str) -> Option<Lists> {
    match cache.read(key, |text| serde_json::from_str::<Lists>(text).ok()) {
        Ok(saved) => saved.flatten(),
        Err(error) => {
            log::warn!("linked: cannot read the connected account's saved lists: {error:#}");
            None
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// What the account `owner` does with what is stored. A connection is bound to the Musicat
/// account that made it, so another account on the same device never sees it.
fn adopt(stored: Option<Stored>, owner: &str) -> Adopt {
    match stored {
        None => Adopt::Nothing,
        Some(stored) if stored.owner == owner => Adopt::Restore(stored.name),
        Some(_) => Adopt::Discard,
    }
}

/// Where the connection made as `name` stands once it has been tried. A service that could not
/// be reached says nothing about the connection, which stays as it is.
fn settled(name: String, link: Result<Link>) -> LinkedStatus {
    match link {
        Ok(Link::Connected(profile)) => LinkedStatus::Connected(profile),
        Ok(Link::Stale) => LinkedStatus::Stale(name),
        Ok(Link::Absent) => LinkedStatus::Off,
        Err(error) => {
            log::warn!(
                "linked: cannot reach the connected account: {}",
                music::trouble::log_category(&error)
            );
            LinkedStatus::Unreachable(name)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use gpui::{AppContext as _, TestAppContext};
    use music::InputSource;

    use super::*;

    /// A connection that never answers, counting what is asked of it.
    #[derive(Default)]
    struct Fake {
        stored: Mutex<Option<Stored>>,
        kept: AtomicUsize,
        abandoned: AtomicUsize,
        released: AtomicUsize,
        disconnected: AtomicUsize,
        /// Whether what is stored cannot be removed, as when another program holds the file.
        stuck: std::sync::atomic::AtomicBool,
    }

    impl Fake {
        fn owned_by(owner: &str) -> Arc<Self> {
            let fake = Self::default();
            *fake.stored.lock().unwrap() = Some(Stored {
                owner: owner.to_owned(),
                name: "A channel".to_owned(),
                connection: "first".to_owned(),
            });
            Arc::new(fake)
        }
    }

    #[async_trait]
    impl LinkedLibrary for Fake {
        fn sign_in_options(&self) -> Vec<SignIn> {
            vec![SignIn::Secret]
        }

        async fn connect(
            &self,
            _owner: &str,
            _method: SignIn,
            prompt: PromptSink,
            _input: InputSource,
        ) -> Result<UserProfile> {
            prompt(SignInPrompt::Secret);
            std::future::pending().await
        }

        fn keep(&self) -> Result<()> {
            self.kept.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn abandon(&self) {
            self.abandoned.fetch_add(1, Ordering::Relaxed);
        }

        fn epoch(&self) -> u64 {
            0
        }

        async fn restore(&self, _owner: &str, _epoch: u64) -> Result<Link> {
            std::future::pending().await
        }

        fn release(&self) {
            self.released.fetch_add(1, Ordering::Relaxed);
        }

        fn disconnect(&self) -> Result<()> {
            self.disconnected.fetch_add(1, Ordering::Relaxed);
            if self.stuck.load(Ordering::Relaxed) {
                anyhow::bail!("cannot remove the connection: permission denied");
            }
            *self.stored.lock().unwrap() = None;
            Ok(())
        }

        fn stored(&self) -> Option<Stored> {
            self.stored.lock().unwrap().clone()
        }

        async fn playlists(&self, _owner: &str) -> Result<Vec<music::Playlist>> {
            std::future::pending().await
        }

        async fn albums(&self, _owner: &str) -> Result<Vec<music::Album>> {
            std::future::pending().await
        }

        async fn playlist(
            &self,
            _owner: &str,
            _id: &str,
            _preview: Option<tokio::sync::mpsc::Sender<music::PlaylistPreview>>,
        ) -> Result<music::PlaylistDetail> {
            std::future::pending().await
        }
    }

    fn linked(fake: &Arc<Fake>, cx: &mut TestAppContext) -> Entity<Linked> {
        let source = Source {
            name: "YouTube Music",
            kind: "youtube",
            library: fake.clone(),
        };
        cx.new(|_| Linked::over(Some(source), Io::new().unwrap()))
    }

    #[gpui::test]
    fn signing_out_lets_go_of_the_connection_and_keeps_it_stored(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            assert!(!linked.available());
            linked.attach(Some("musicat-a".to_owned()), cx);
            assert!(linked.available());
            assert_eq!(
                linked.status(),
                &LinkedStatus::Restoring("A channel".to_owned())
            );

            linked.detach(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
            assert!(!linked.available());
        });
        assert!(fake.released.load(Ordering::Relaxed) > 0);
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 0);
        assert!(fake.stored().is_some());
    }

    #[gpui::test]
    fn another_musicat_account_discards_the_connection(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-b".to_owned()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);
        assert_eq!(fake.stored(), None);
    }

    #[gpui::test]
    fn disconnecting_removes_what_is_stored(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            // nothing is removed for an app that runs on no Musicat account
            linked.disconnect(cx);
            assert!(fake.stored().is_some());

            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);
        assert_eq!(fake.stored(), None);
    }

    #[gpui::test]
    fn a_cancelled_sign_in_goes_back_to_where_it_started(cx: &mut TestAppContext) {
        let fake = Arc::new(Fake::default());
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            // without a Musicat account there is nothing to connect for
            linked.connect_with_cookies(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);

            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.status = LinkedStatus::Stale("A channel".to_owned());
            linked.connect_with_cookies(cx);
            assert!(matches!(linked.status(), LinkedStatus::Connecting(_)));

            linked.cancel(cx);
            assert_eq!(
                linked.status(),
                &LinkedStatus::Stale("A channel".to_owned())
            );
            assert!(linked.error().is_none());
        });
        assert_eq!(fake.abandoned.load(Ordering::Relaxed), 1);
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 0);
    }

    fn profile() -> UserProfile {
        UserProfile {
            id: "@channel".to_owned(),
            display_name: "A channel".to_owned(),
            avatar: None,
        }
    }

    #[gpui::test]
    fn a_sign_in_is_stored_as_the_app_takes_its_answer(cx: &mut TestAppContext) {
        let fake = Arc::new(Fake::default());
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.connect_with_cookies(cx);
            assert_eq!(fake.kept.load(Ordering::Relaxed), 0);

            linked.connected(Ok(profile()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Connected(profile()));
            // the answer came from the test, so the requests it set off are put away here
            linked.settle();
            linked.clear_lists();
        });
        assert_eq!(fake.kept.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    fn a_cancel_that_comes_before_the_answer_stores_nothing(cx: &mut TestAppContext) {
        let fake = Arc::new(Fake::default());
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.connect_with_cookies(cx);
            // the sign-in has finished on its thread, and the cancel reaches the app first
            linked.cancel(cx);
            linked.connected(Ok(profile()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.kept.load(Ordering::Relaxed), 0);
        assert_eq!(fake.abandoned.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    fn a_failed_sign_in_goes_back_and_says_why(cx: &mut TestAppContext) {
        let fake = Arc::new(Fake::default());
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.connect_with_cookies(cx);
            let refused = Error::new(music::SignInFailure(music::SignInProblem::Cookies));
            linked.connected(Err(refused), cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
            let problem = linked.error().and_then(|failure| failure.problem);
            assert_eq!(problem, Some(music::SignInProblem::Cookies));
            linked.settle();
        });
        assert_eq!(fake.kept.load(Ordering::Relaxed), 0);
    }

    #[gpui::test]
    fn a_connection_that_cannot_be_removed_says_so(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        fake.stuck.store(true, Ordering::Relaxed);
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            // over for this run, with the failure on the card rather than a quiet "off"
            assert_eq!(linked.status(), &LinkedStatus::Off);
            assert!(linked.error().is_some());
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);

        // the same goes for the connection another account left behind
        linked.update(cx, |linked, cx| {
            linked.detach(cx);
            linked.attach(Some("musicat-b".to_owned()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 2);
    }

    #[gpui::test]
    fn an_old_try_again_leaves_a_connection_made_since(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        fake.stuck.store(true, Ordering::Relaxed);
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            let failed = linked.generation;
            assert!(linked.removal_toast.is_some());

            // the file comes free and the listener connects another account
            fake.stuck.store(false, Ordering::Relaxed);
            linked.connect_with_cookies(cx);
            assert!(linked.removal_toast.is_none());
            linked.connected(Ok(profile()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Connected(profile()));

            // the old toast's button, pressed late, removes nothing
            linked.retry_removal(failed, cx);
            assert_eq!(linked.status(), &LinkedStatus::Connected(profile()));
            linked.settle();
            linked.clear_lists();
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    fn a_try_again_that_works_clears_the_failure(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        fake.stuck.store(true, Ordering::Relaxed);
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            assert!(linked.error().is_some());

            fake.stuck.store(false, Ordering::Relaxed);
            linked.retry_removal(linked.generation, cx);
            assert!(linked.error().is_none());
            assert!(linked.removal_toast.is_none());
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 2);
        assert_eq!(fake.stored(), None);
    }

    #[gpui::test]
    fn a_removal_that_fails_at_sign_out_is_still_said(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        fake.stuck.store(true, Ordering::Relaxed);
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            // the sign-out's own event lets go first, and the removal comes after it
            linked.detach(cx);
            assert!(linked.remove_stored(cx).is_err());
            assert!(linked.removal_toast.is_some());
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);

        // What the listener is shown: a failure that names the service, stays up, offers to
        // try again, and outlives the sweep of the signed-out account's toasts.
        cx.update(|cx| {
            Toasts::clear_account(cx);
            let toasts = Toasts::entity(cx);
            let shown = toasts.read(cx).shown();
            let [toast] = shown else {
                panic!(
                    "the failed removal is not on screen: {} toasts",
                    shown.len()
                );
            };
            assert_eq!(toast.key.as_ref(), "toast-linked-remove-failed");
            assert_eq!(toast.name.as_deref(), Some("YouTube Music"));
            assert!(toast.is_lasting());
            let retry = toast.action.as_ref().map(|action| action.key.to_string());
            assert_eq!(retry.as_deref(), Some("trouble-retry"));
        });
    }

    #[gpui::test]
    fn letting_go_stops_the_request_at_once(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-a".to_owned()), cx);
            assert!(linked.request.is_some());
            linked.detach(cx);
            assert!(linked.request.is_none());

            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            assert!(linked.request.is_none());
        });
    }

    fn lists() -> Lists {
        Lists {
            playlists: vec![
                Playlist {
                    id: music::ItemId::linked("LM"),
                    name: "Liked Music".to_owned(),
                    read_only: true,
                    ..Playlist::default()
                },
                Playlist {
                    id: music::ItemId::linked("PLprivate"),
                    name: "Late nights".to_owned(),
                    read_only: true,
                    ..Playlist::default()
                },
            ],
            albums: vec![Album {
                id: music::ItemId::provider("MPREb_album"),
                name: "An album".to_owned(),
                ..Album::default()
            }],
            connection: "first".to_owned(),
        }
    }

    /// The saved lists name the connection they were read through. A run that ended between
    /// the new sign-in reaching the disk and the old copy leaving it finds the copy still
    /// there at the next launch, under the same account and service: only that name tells it
    /// is the former channel's.
    #[gpui::test]
    fn lists_saved_under_one_connection_never_show_under_another(cx: &mut TestAppContext) {
        let saved = || serde_json::to_string(&lists()).unwrap();
        let read = |text: &str| serde_json::from_str::<Lists>(text).unwrap();
        assert!(read(&saved()).of("first").is_some());
        assert!(read(&saved()).of("second").is_none());
        // a copy saved before copies were named, and a connection with no name, show nothing
        let unnamed = r#"{"playlists":[{"name":"Liked Music"}],"albums":[]}"#;
        assert!(read(unnamed).of("first").is_none());
        assert!(read(unnamed).of("").is_none());

        // the entity asks for the name of the connection stored for its own account alone
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, _| {
            assert_eq!(
                linked.stored_connection("musicat-a").as_deref(),
                Some("first")
            );
            assert_eq!(linked.stored_connection("musicat-b"), None);
        });
        *fake.stored.lock().unwrap() = None;
        linked.update(cx, |linked, _| {
            assert_eq!(linked.stored_connection("musicat-a"), None);
        });
    }

    fn connected_with_lists(linked: &mut Linked, cx: &mut Context<Linked>) {
        linked.attach(Some("musicat-a".to_owned()), cx);
        linked.settle();
        linked.status = LinkedStatus::Connected(profile());
        linked.set_lists(lists(), cx);
    }

    #[gpui::test]
    fn the_lists_show_only_while_the_listener_wants_them(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            connected_with_lists(linked, cx);
            assert_eq!(linked.playlists().len(), 2);
            // Liked Music leads, as the service lists it
            assert_eq!(linked.playlists()[0].id, music::ItemId::linked("LM"));
            assert_eq!(linked.albums().len(), 1);

            let before = linked.revision();
            linked.show(false, cx);
            assert!(linked.playlists().is_empty() && linked.albums().is_empty());
            assert_ne!(linked.revision(), before);
            // hidden, not disconnected
            assert_eq!(linked.status(), &LinkedStatus::Connected(profile()));

            linked.show(true, cx);
            assert_eq!(linked.playlists().len(), 2);
            linked.settle();
            linked.clear_lists();
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 0);
    }

    #[gpui::test]
    fn a_read_the_service_refuses_keeps_the_rows_and_asks_for_a_sign_in_once(
        cx: &mut TestAppContext,
    ) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            connected_with_lists(linked, cx);
            let source = linked.source.clone().unwrap();

            // a busy service changes nothing
            let busy = Err(anyhow::anyhow!("browse failed with status 503"));
            linked.listed(&source, "musicat-a", busy, 0, cx);
            assert_eq!(linked.status(), &LinkedStatus::Connected(profile()));
            assert_eq!(linked.playlists().len(), 2);

            let refused = || Err(Error::new(NotConnected));
            linked.listed(&source, "musicat-a", refused(), 0, cx);
            assert_eq!(
                linked.status(),
                &LinkedStatus::Stale("A channel".to_owned())
            );
            // the rows stay, read from what was already there
            assert_eq!(linked.playlists().len(), 2);

            // a second refusal in the same run says nothing more
            linked.status = LinkedStatus::Connected(profile());
            linked.listed(&source, "musicat-a", refused(), 0, cx);
        });
        cx.update(|cx| {
            let toasts = Toasts::entity(cx);
            let said = toasts
                .read(cx)
                .shown()
                .iter()
                .filter(|toast| toast.key.as_ref() == "toast-linked-stale")
                .count();
            assert_eq!(said, 1);
        });
        assert!(fake.released.load(Ordering::Relaxed) >= 2);
    }

    #[gpui::test]
    fn the_lists_leave_with_the_account_and_with_the_connection(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            connected_with_lists(linked, cx);
            linked.detach(cx);
            assert!(linked.playlists().is_empty() && linked.albums().is_empty());

            connected_with_lists(linked, cx);
            linked.disconnect(cx);
            assert!(linked.playlists().is_empty() && linked.albums().is_empty());

            // another channel connected in place of the first starts from nothing
            connected_with_lists(linked, cx);
            linked.status = LinkedStatus::Connecting(None);
            linked.connected(Ok(profile()), cx);
            assert!(linked.playlists().is_empty());
            linked.settle();
            linked.clear_lists();
        });
    }

    /// A linked id does not say which connection it was read through, so a page or a queue
    /// that holds one is told every time that connection is no longer the one it was, and
    /// whether it is still the same account's: a connection that goes stale keeps what is
    /// shown, and only one that ended or was signed in to anew stops naming its playlists.
    #[gpui::test]
    fn everything_read_through_a_connection_is_told_when_it_changes(cx: &mut TestAppContext) {
        use LinkedChanged::{Account, Reach};

        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        let told = Arc::new(Mutex::new(Vec::new()));
        let _heard = cx.update(|cx| {
            let told = told.clone();
            cx.subscribe(&linked, move |_, change: &LinkedChanged, _| {
                told.lock().unwrap().push(*change);
            })
        });
        let step = |cx: &mut TestAppContext, change: fn(&mut Linked, &mut Context<Linked>)| {
            linked.update(cx, |linked, cx| {
                change(linked, cx);
                // No request outlives the step that started it. The fake never answers, and a
                // request dropped after the scheduler has polled its waiter wakes that waiter
                // from the runtime's thread, which the test scheduler does not allow.
                linked.settle();
                linked.clear_lists();
            });
            cx.run_until_parked();
            std::mem::take(&mut *told.lock().unwrap())
        };

        // the account signs in and its stored connection is taken up
        assert_eq!(
            step(cx, |linked, cx| linked
                .attach(Some("musicat-a".to_owned()), cx)),
            [Reach]
        );
        // the same account signing in again changes nothing
        assert_eq!(
            step(cx, |linked, cx| linked
                .attach(Some("musicat-a".to_owned()), cx)),
            []
        );
        // a sign-in takes its place, as another channel or the same one again
        assert_eq!(
            step(cx, |linked, cx| {
                linked.settle();
                linked.status = LinkedStatus::Connecting(None);
                linked.connected(Ok(profile()), cx);
            }),
            [Account]
        );
        // the service refuses a read: what is shown stays, so nothing is told
        assert_eq!(
            step(cx, |linked, cx| {
                let source = linked.source.clone().unwrap();
                linked.listed(&source, "musicat-a", Err(Error::new(NotConnected)), 0, cx);
            }),
            []
        );
        // a sign-in that fails leaves the connection as it was
        assert_eq!(
            step(cx, |linked, cx| {
                linked.status = LinkedStatus::Connecting(None);
                linked.connected(Err(anyhow::anyhow!("no cookies")), cx);
            }),
            []
        );
        // the account signs out or is switched, which lets go of what stays stored
        assert_eq!(step(cx, |linked, cx| linked.detach(cx)), [Reach]);
        // and a disconnect ends it
        assert_eq!(
            step(cx, |linked, cx| {
                linked.attach(Some("musicat-a".to_owned()), cx);
                linked.disconnect(cx);
            }),
            [Reach, Account]
        );

        // Every other way the stored connection is removed says so too. It leaves with the
        // Musicat account when the listener asked for that, after the sign-out let go of it.
        *fake.stored.lock().unwrap() = Fake::owned_by("musicat-a").stored();
        assert_eq!(
            step(cx, |linked, cx| {
                linked.attach(Some("musicat-a".to_owned()), cx);
                linked.detach(cx);
                linked.remove_stored(cx).ok();
            }),
            [Reach, Reach, Account]
        );
        // another Musicat account signing in discards the one the first made
        *fake.stored.lock().unwrap() = Fake::owned_by("musicat-a").stored();
        assert_eq!(
            step(cx, |linked, cx| linked
                .attach(Some("musicat-b".to_owned()), cx)),
            [Account, Reach]
        );
        // and a removal that failed and is tried again
        *fake.stored.lock().unwrap() = Fake::owned_by("musicat-b").stored();
        assert_eq!(
            step(cx, |linked, cx| {
                let generation = linked.generation;
                linked.retry_removal(generation, cx);
            }),
            [Account]
        );
        linked.update(cx, |linked, _| {
            linked.settle();
            linked.clear_lists();
        });
    }

    #[gpui::test]
    fn a_sign_in_asked_for_elsewhere_is_handed_to_settings_once(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            assert!(!linked.take_ask());
            linked.ask_to_sign_in(cx);
            // asking starts nothing by itself: no sign-in runs where nothing draws its prompts
            assert_eq!(linked.status(), &LinkedStatus::Off);
            assert!(linked.take_ask());
            assert!(!linked.take_ask());
        });
    }

    /// A save is asked for on the main thread and lands on another, where the removal a
    /// disconnect asked for after it may already have run.
    #[test]
    fn a_save_asked_for_before_the_lists_were_removed_never_brings_them_back() {
        let folder = tempfile::tempdir().unwrap();
        let cache = storage::Cache::at(folder.path().join("cache.sqlite"));
        let saves = Fence::default();
        let key = lists_key("youtube", "musicat-a");
        let lists = r#"{"playlists":[],"albums":[]}"#;

        saves.save(&cache, saves.now(), &key, lists, 1);
        assert!(saved_lists(&cache, &key).is_some());

        // asked for, then overtaken by the removal, and only then run
        let asked = saves.now();
        saves.close(&key);
        saves.forget(&cache, &key);
        saves.save(&cache, asked, &key, lists, 2);
        assert!(saved_lists(&cache, &key).is_none());

        // the lists of the next connection are saved as before
        saves.save(&cache, saves.now(), &key, lists, 3);
        assert!(saved_lists(&cache, &key).is_some());
    }

    /// The removal a disconnect asked for can land after the next connection's first save. It
    /// was asked for before that save, so the save carries it out and the late removal finds
    /// nothing left to do.
    #[test]
    fn a_removal_that_lands_late_leaves_the_lists_saved_since() {
        let folder = tempfile::tempdir().unwrap();
        let cache = storage::Cache::at(folder.path().join("cache.sqlite"));
        let saves = Fence::default();
        let key = lists_key("youtube", "musicat-a");
        let old = r#"{"playlists":[{"name":"Of the first channel"}],"albums":[]}"#;
        let new = r#"{"playlists":[{"name":"Of the second channel"}],"albums":[]}"#;
        let named = |cache: &storage::Cache| {
            saved_lists(cache, &key).map(|lists| lists.playlists[0].name.clone())
        };

        // saved at the same second as the next one will be, so only the removal can clear it
        saves.save(&cache, saves.now(), &key, old, 5);
        assert_eq!(named(&cache).as_deref(), Some("Of the first channel"));

        // the old connection ends, the new one's lists are saved, and only then does the
        // removal asked for first get its turn
        saves.close(&key);
        saves.save(&cache, saves.now(), &key, new, 5);
        assert_eq!(named(&cache).as_deref(), Some("Of the second channel"));
        saves.forget(&cache, &key);
        assert_eq!(named(&cache).as_deref(), Some("Of the second channel"));

        // a later disconnect still removes them
        saves.close(&key);
        saves.forget(&cache, &key);
        assert_eq!(named(&cache), None);
    }

    #[test]
    fn a_stored_connection_belongs_to_the_account_that_made_it() {
        let stored = Stored {
            owner: "musicat-a".to_owned(),
            name: "A channel".to_owned(),
            connection: "first".to_owned(),
        };
        assert_eq!(adopt(None, "musicat-a"), Adopt::Nothing);
        assert_eq!(
            adopt(Some(stored.clone()), "musicat-a"),
            Adopt::Restore("A channel".to_owned())
        );
        assert_eq!(adopt(Some(stored), "musicat-b"), Adopt::Discard);
    }

    #[test]
    fn only_an_answer_from_the_service_changes_where_the_connection_stands() {
        let name = || "A channel".to_owned();
        assert_eq!(
            settled(name(), Ok(Link::Connected(profile()))),
            LinkedStatus::Connected(profile())
        );
        assert_eq!(
            settled(name(), Ok(Link::Stale)),
            LinkedStatus::Stale(name())
        );
        assert_eq!(settled(name(), Ok(Link::Absent)), LinkedStatus::Off);
        // offline keeps the connection as it is
        assert_eq!(
            settled(name(), Err(anyhow::anyhow!("no route to host"))),
            LinkedStatus::Unreachable(name())
        );
    }
}
