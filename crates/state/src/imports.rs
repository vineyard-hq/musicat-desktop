//! Playlists brought in from a link: the card the New playlist dialog shows for a pasted link,
//! and the import jobs that read a list, decide each entry and write the songs into a new
//! playlist of the account in short steps. Every step is written to the app's database before
//! the next one starts, so after a crash, a restart or the same account's next sign-in a job
//! carries on where it was, and a playlist or a song is never made twice.

mod file;
mod read;
mod review;
mod second_look;
mod send;
mod store;
mod update;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures::StreamExt as _;
use gpui::{App, AsyncApp, Context, Entity, Task, WeakEntity};
use logic::matching::{
    Candidate, Catalog as _, Doubt, Import, Lookup, MATCHER, Outcome as Match, Policy, Verdict,
    held_back_by_length,
};
use music::features::{GuestCatalog, ListCards, Placed, PlaylistImport, SongIdentity};
use music::import::enrich::Enricher;
use music::import::{
    Availability, Completeness, FileOnly, Preview, Readers, RetrieveError, Shortfall, Source,
    SourceRecording, SourceRef, plan,
};
use music::{Gone, ItemId, RefusedWrite, SignInFailure, Track, TrackId, trouble};
use serde::{Deserialize, Serialize};
use storage::Database;

use crate::history::RETRY_BACKOFF;
use crate::match_catalog::MatchCatalog;
use crate::{
    Io, Library, LibraryEvent, Network, Outcome, Reconnected, Session, SessionEvent, Shelf, Target,
    Toast, Toasts, join,
};

pub use file::{FileFacts, FileFormat, LIST_EXTENSIONS, M3U_EXTENSIONS};
pub use read::Problem;
use read::Reach;
pub use review::{Left, ReviewKey, Searched, Stopped, Unresolved};

/// How many times in a row a job may fail for a reason other than a lost connection before it
/// gives up.
const TRIES: usize = 6;
/// How many recordings the matcher looks up at once. Their requests still queue on each host's
/// pace, so this bounds the work under way, not the rate.
const IN_FLIGHT: usize = 4;

/// How often a job waiting on its matcher checks whether Stop was pressed.
const TICK: Duration = Duration::from_millis(250);
/// How long a job's matcher may go without deciding a song before the job is put aside, its
/// undecided songs left for review, so one import can never hold the queue for good. Longer
/// than any wait a throttling service can ask for.
const STALL: Duration = Duration::from_secs(10 * 60);

/// How many waits in a row a job may make for a pacing or unreachable service while the app is
/// online, none of them getting anywhere, before it is set aside so the next import can start.
/// With the waits between runs this is about half an hour.
const WAITS: usize = 8;

/// How long typing in the link field has to pause before a whole link's card is asked for.
const PAUSE: Duration = Duration::from_millis(400);
/// The most songs a source's stated count plans playlists for before anything is read, so a card
/// stating far more than any list holds never makes a job for each of thousands of parts.
const PLANNED_SONGS: u32 = 20_000;

/// Aborts a tokio task when dropped, so a card replaced by newer text stops its request.
struct Aborting(tokio::task::AbortHandle);

/// What a card is read with once typing paused on a whole link.
struct Asked {
    named: read::Named,
    reach: Reach,
    scope: store::Admitted,
    limit: usize,
    database: Database,
    io: Io,
}

/// What the dialog shows for the link being typed or pasted.
#[derive(Clone)]
pub enum Recognition {
    /// The list is being looked up.
    Reading,
    Found(Box<Found>),
    Problem(Problem),
}

/// A list ready to import, as its card shows it.
#[derive(Clone)]
pub struct Found {
    pub source: SourceRef,
    pub preview: Preview,
    /// How many playlists the list goes into, more than one when it is too long for one.
    pub parts: usize,
    /// When this account last imported the same list into a playlist it still has, in seconds
    /// since the epoch.
    pub earlier: Option<i64>,
    /// The name the playlist an update would bring up to date has now, the first part's when
    /// the list was split, so the dialog can say which playlist Update touches even after the
    /// listener renamed it. Set with `earlier`.
    pub earlier_name: Option<String>,
    /// The playlists that earlier import made, by part, as long as they are still there.
    earlier_playlists: Vec<(u32, String)>,
    /// The first playlist of an import of the same list under way now, made yet or not, which
    /// the dialog offers to open rather than import the list a second time.
    pub running: Option<ItemId>,
    /// What the card says of a chosen file, when the list is one.
    pub file: Option<Box<FileFacts>>,
}

impl Found {
    /// A list of one playlist read from `source`, with no earlier import of it, none under way and
    /// no file behind it. The public fields fill in the rest.
    pub fn new(source: SourceRef, preview: Preview) -> Self {
        Self {
            source,
            preview,
            parts: 1,
            earlier: None,
            earlier_name: None,
            earlier_playlists: Vec::new(),
            running: None,
            file: None,
        }
    }

    /// The playlist Update would bring up to date, the first part still there when the list
    /// was split, so the dialog can tell it from other playlists of the same name by the
    /// library's own count and cover for it. Set with `earlier`.
    pub fn earlier_playlist(&self) -> Option<ItemId> {
        self.earlier_playlists
            .iter()
            .min_by_key(|(part, _)| *part)
            .map(|(_, id)| ItemId::provider(id))
    }
}

/// An earlier import of a list as the dialog offers to update it: when it started, the name
/// its first playlist has now and its playlists still there, by part.
#[derive(Default)]
struct StillThere {
    at: Option<i64>,
    name: Option<String>,
    playlists: Vec<(u32, String)>,
}

/// A file chosen in the dialog, read: its recordings and how much of it could be read.
#[derive(Clone)]
struct ChosenFile {
    entries: Arc<Vec<SourceRecording>>,
    completeness: Completeness,
}

/// Whether an import makes a new playlist or brings an earlier import's playlist up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    New,
    /// Adds what the list gained since to the playlist an earlier import of it made, leaving
    /// everything the listener kept or took out as it is.
    Update,
}

/// How far the import into one playlist has got, for its row and its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Songs of the list in the playlist so far, as the account confirmed each write.
    pub written: u32,
    /// Songs the list holds, as its read or the file gave them, `0` while the list is still
    /// being read.
    pub total: u32,
    /// Waiting for a connection, or for the import before it, which [`Imports::queued`] tells
    /// apart.
    pub waiting: bool,
    /// The listener stopped it, and it is letting the one request it had out finish before it
    /// ends, so it can be stopped no further.
    pub stopping: bool,
}

/// A playlist an import is filling that the library does not list yet, which the grid shows as
/// a tile of its own until the library does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arriving {
    /// The playlist's id, the one the library will list it under.
    pub playlist: ItemId,
    /// The name the playlist gets, the card's name with " (2)" and so on for later parts.
    pub name: String,
    /// The cover the card showed, when it had one.
    pub artwork: Option<String>,
    pub progress: Progress,
}

/// Where a job has got. Stored by [`Phase::key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Retrieving,
    /// Each entry is being decided. Songs of a service Musicat plays pass straight through.
    Matching,
    Saving,
    Done,
    /// Done, but the list was read only in part or some songs could not go in.
    NeedsAttention,
    /// The listener stopped it. What was written stays.
    Stopped,
    Failed,
}

/// Why a job ended without importing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// The list is private or does not exist.
    Unavailable,
    /// The service answered in a way Musicat cannot read.
    Changed,
    Empty,
    /// The listener deleted the playlist while it was being filled.
    Gone,
    /// The account refused the playlist or its songs.
    Refused,
    /// A service kept asking Musicat to wait, so the import was set aside.
    Busy,
}

/// What became of one entry of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum EntryOutcome {
    /// Not decided yet.
    Pending,
    /// The song goes in.
    Confident,
    /// A likely song was found, but not surely enough to go in without the listener. It keeps
    /// its place and its candidates for a later look.
    Ambiguous,
    /// The source cannot play it, so there is nothing to bring over.
    Unavailable,
    /// The same song as the entry at `of`, which a playlist holds only once.
    Repeat { of: u32 },
    /// No song was found for it yet. It keeps its place for a later look.
    Unresolved,
    /// The account would not take the song.
    Refused,
    /// The playlist was full, so the song was left out. It keeps its pick for the listener.
    Full,
    /// The listener left it out on review. An update of the same list leaves it out again.
    Skipped,
    /// An earlier import of the same list into the same playlist put the song in already, so
    /// this one leaves it as the listener kept it, or took it out.
    Earlier,
}

/// One entry of a job: the recording as the source gave it, what became of it, the song chosen
/// for it and whether that song is in the playlist.
#[derive(Clone, Debug)]
struct Entry {
    position: u32,
    original: SourceRecording,
    outcome: EntryOutcome,
    /// The song that goes in, or the likeliest one while the entry is ambiguous.
    pick: Option<Track>,
    written: bool,
    /// Why an ambiguous pick did not go in on its own.
    doubts: Vec<Doubt>,
    /// The candidates kept for the listener, best first: the proposal and up to four others
    /// for an ambiguous entry, the nearest ones for an entry nothing matched.
    alternatives: Vec<Candidate>,
    /// The matcher version that decided the entry, when the matcher did.
    matcher: Option<u32>,
    /// The matcher version under which the entry's second look last ran to its end, when one
    /// did. `original` then holds the source's fuller description, and a later match under the
    /// same version does not look again.
    looked: Option<u32>,
}

/// What a job's entries add up to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    entries: u32,
    written: u32,
    /// Songs that go in, written or not.
    wanted: u32,
    /// Songs among `wanted` and `written` that an earlier import of the same list put in.
    carried: u32,
    unavailable: u32,
    repeats: u32,
    refused: u32,
    unresolved: u32,
    /// Songs left out because the playlist was full.
    full: u32,
    skipped: u32,
}

/// One import into one playlist.
#[derive(Clone, Debug)]
struct Job {
    id: String,
    /// The import this job is a part of, the same for every playlist of a list split by
    /// position.
    batch: String,
    /// Whether the job brings an earlier import's playlist up to date rather than filling a new
    /// one.
    refresh: bool,
    source: SourceRef,
    name: String,
    artwork: Option<String>,
    expected: Option<u32>,
    completeness: Completeness,
    /// Which playlist of a list split by position this job fills, from 1.
    part: u32,
    /// The playlist's id, chosen and kept before the playlist is made.
    playlist: String,
    /// Whether the account confirmed it made the playlist.
    created: bool,
    /// Whether a create of the playlist may have gone out. Saved before the first one is sent,
    /// so a Stop reads back, and may keep as made, only a playlist the job may have made.
    create_sent: bool,
    phase: Phase,
    failure: Option<Failure>,
    started_at: i64,
    counts: Counts,
    /// Whether the job was reopened for a second look at entries the listener had left, which
    /// ends without a toast of its own.
    revisit: bool,
    /// Whether the listener pressed Stop on it. Saved the moment Stop is pressed, so a job whose
    /// run was let go of before it ended as stopped is settled as stopped when it is read back,
    /// never carried on.
    stop_asked: bool,
}

/// How a job's run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// It reached Done, NeedsAttention, Stopped or Failed.
    Over,
    /// It could not go on for now. It goes again later from where it got. `counted` is set
    /// for a failure that is not a lost connection, of which a job takes only [`TRIES`] in a
    /// row, and `progressed` once the run saved some progress, which starts the count again.
    Wait { counted: bool, progressed: bool },
    /// Like an uncounted wait, for a service that asked to be left alone for `after`, which the
    /// wait lasts at least, up to the longest wait between runs.
    Busy { after: Duration, progressed: bool },
    /// The account went away under it.
    Gone,
}

/// What follows the end of a run, as [`Retries::after`] decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Nothing: the account went away.
    Nothing,
    /// The job is over and is taken off the list.
    Finish,
    /// The listener stopped the job while the run went on, so it ends as stopped.
    Stop,
    /// The job waited too often in a row while online without getting anywhere. It runs once
    /// more without reading or looking anything up: what was decided goes in, what was not is
    /// left for review, or the job fails when its list was never read.
    SetAside,
    /// The job failed too often in a row and ends as failed.
    GiveUp,
    /// The job goes again after `delay`.
    Wait { delay: Duration },
}

/// The retries of the running job: how many in a row it waited for, how many of those were for
/// a failure other than a lost connection, and how many were waits for a pacing or unreachable
/// service while the app was online. All start again whenever a run saves progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Retries {
    attempt: usize,
    tries: usize,
    waits: usize,
}

/// The waits services asked for, until when, by account and job. They are timers rather than
/// provider data, so they last for the life of the process, through a sign-out and a reload of
/// the saved jobs, and go as they pass or as their job is taken off the list.
#[derive(Debug, Default)]
struct Holds(HashMap<(String, String), Instant>);

/// A Stop pressed whose save has not reached the disk yet: the account it was let in under, the
/// job, and the run of the job it was pressed in, which a reopening of the job ends.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnkeptStop {
    scope: store::Admitted,
    job: String,
    run: u64,
}

/// The Stops whose save has not reached the disk yet, which the app saves again as it quits,
/// with the run each reopened job is on. Shared with the reopening off the app thread, which
/// ends a job's run under the same lock as the save at quit reads it, so once a reopening
/// committed the Stops of the runs before are gone for that save.
#[derive(Debug, Default)]
struct UnkeptStops {
    stops: Vec<UnkeptStop>,
    /// The run each job reopened in this process is on; a job never reopened is on run 0.
    runs: HashMap<String, u64>,
}

/// What one run of a job needs, gathered on the app thread.
#[derive(Clone)]
struct Run {
    reach: Reach,
    feature: Arc<dyn PlaylistImport>,
    identity: Option<Arc<dyn SongIdentity>>,
    /// The catalogs the matcher searches, when the session has any.
    catalog: Option<Arc<MatchCatalog>>,
    /// The catalogs asked about an entry the matcher could not decide, in their order.
    enrichers: Arc<[Arc<dyn Enricher>]>,
    database: Database,
    io: Io,
    scope: store::Admitted,
    stop: Arc<AtomicBool>,
    /// Set once the run saved a decision, a written song or a read list.
    progressed: Arc<AtomicBool>,
    /// Whether the job was set aside after waiting too long: the run reads and looks up
    /// nothing, writes what was decided and leaves the rest for review.
    aside: bool,
}

/// The imports of the signed-in account. One runs at a time; the rest wait their turn.
pub struct Imports {
    session: Entity<Session>,
    library: Entity<Library>,
    database: Database,
    io: Io,
    sources: Arc<[Arc<dyn Source>]>,
    enrichers: Arc<[Arc<dyn Enricher>]>,
    /// Services whose links are told apart only to say their lists come in as files.
    file_only: Arc<[FileOnly]>,
    /// The account the jobs belong to, as it was let in, while one that imports is signed in.
    scope: Option<store::Admitted>,
    /// The jobs under way, oldest first. The first is the one running.
    jobs: Vec<Job>,
    recognition: Option<Recognition>,
    /// The text `recognition` was made from.
    text: String,
    /// The file `recognition` was made from, when one was chosen rather than a link pasted.
    file: Option<ChosenFile>,
    /// The stop flag of the job running now.
    stop: Arc<AtomicBool>,
    /// Set while the running job waits for a connection or a retry.
    waiting: bool,
    retries: Retries,
    /// The job set aside after waiting too long, which its next run ends.
    aside: Option<String>,
    /// The job a service asked to be left alone, and until when, capped at the longest wait
    /// between runs. No run of that job starts before it, whatever woke the queue, unless the
    /// listener stopped it.
    holds: Holds,
    preview_task: Option<Task<()>>,
    /// The saves of accepted imports, by batch, each kept until its jobs join the queue, so a
    /// second import accepted meanwhile never drops the first.
    start_tasks: Vec<(String, Task<()>)>,
    load_task: Option<Task<()>>,
    run_task: Option<Task<()>>,
    retry_task: Option<Task<()>>,
    revisit_task: Option<Task<()>>,
    /// The saves of jobs nothing waits on, one after another in the order they were asked for.
    /// It outlives a sign-out, so a stop is never lost to one.
    keep_task: Option<Task<()>>,
    /// The Stops pressed whose save has not reached the disk yet, saved again as the app quits,
    /// so an exit while one waits behind earlier saves never lets the job carry on as ordinary
    /// work at the next start.
    unkept_stops: Arc<Mutex<UnkeptStops>>,
    /// The songs a playlist's page offers for review, and the choices being applied to them.
    review: review::Review,
    /// The loading toast each import posted as it started, by batch, which the end of its last
    /// playlist settles in place.
    toasts: HashMap<String, usize>,
    /// The batches whose loading toast still says they wait for another import, which turns
    /// into the started toast as their first playlist's run begins.
    queued_toasts: HashSet<String>,
    /// The cards' covers of the playlists imports made this session, kept once their import
    /// ended, by playlist, for [`Imports::cover`].
    lent: HashMap<ItemId, String>,
    /// The jobs of an import being saved, shown to the library before they are taken on, in the
    /// order the imports were accepted.
    starting: Vec<Job>,
    /// The jobs of imports saved, by batch, as the save gave them back, until every import
    /// accepted before them is taken on too, so imports join the queue in the order they were
    /// accepted whichever save finishes first.
    saved: HashMap<String, Vec<Job>>,
}

impl Imports {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        network: &Entity<Network>,
        database: Database,
        io: Io,
        readers: Readers,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::Reconnected => this.load(cx),
            SessionEvent::SignedOut => this.close(cx),
            SessionEvent::WentOffline | SessionEvent::LocalChanged => {}
        })
        .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| this.retry_now(cx))
            .detach();
        cx.subscribe(&library, |this, _, event: &LibraryEvent, cx| {
            if let LibraryEvent::PlaylistGone(playlist) = event {
                this.gone(playlist, cx);
            }
        })
        .detach();
        cx.on_app_quit(|this, _| {
            let (database, unkept) = (this.database.clone(), this.unkept_stops.clone());
            // Each Stop is kept on its own, so one the store refuses (its account's imports were
            // forgotten) never keeps another account's Stop from being saved.
            let saved = this.io.spawn_blocking(move || {
                // held while saving, so a reopening never commits between the read and the save
                let unkept = lock(&unkept);
                for stop in &unkept.stops {
                    if let Err(error) = store::ask_stop(&database, &stop.scope, &stop.job) {
                        log::warn!("imports: cannot keep that an import was stopped: {error:#}");
                    }
                }
                Ok(())
            });
            async move {
                if let Err(error) = join(saved).await {
                    log::warn!("imports: cannot keep that an import was stopped: {error:#}");
                }
            }
        })
        .detach();
        let mut imports = Self {
            session,
            library,
            database,
            io,
            sources: readers.sources.into(),
            enrichers: readers.enrichers.into(),
            file_only: readers.file_only.into(),
            scope: None,
            jobs: Vec::new(),
            recognition: None,
            text: String::new(),
            file: None,
            stop: Arc::new(AtomicBool::new(false)),
            waiting: false,
            retries: Retries::default(),
            aside: None,
            holds: Holds::default(),
            preview_task: None,
            start_tasks: Vec::new(),
            load_task: None,
            run_task: None,
            retry_task: None,
            revisit_task: None,
            keep_task: None,
            unkept_stops: Arc::default(),
            review: review::Review::default(),
            toasts: HashMap::new(),
            queued_toasts: HashSet::new(),
            lent: HashMap::new(),
            starting: Vec::new(),
            saved: HashMap::new(),
        };
        imports.load(cx);
        imports
    }

    /// Whether the signed-in account can take an import, which is what offers the link field.
    pub fn available(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        session.authenticated() && !session.guest() && self.feature(cx).is_some()
    }

    /// What the dialog shows for the text in its link field.
    pub fn recognition(&self) -> Option<&Recognition> {
        self.recognition.as_ref()
    }

    /// Whether importing `found` may look up song titles and artists on the enrichment
    /// catalogs: a list whose songs are searched for rather than played from their own
    /// service, with catalogs to ask. The dialog says so in a line of its own.
    pub fn looks_up(&self, found: &Found) -> bool {
        !self.enrichers.is_empty() && !found.source.kind.is_played()
    }

    /// Whether an import is under way, so a new one waits for it.
    pub fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// How far the import into `playlist` has got, while one is under way, also before the
    /// playlist itself exists.
    pub fn progress(&self, playlist: &ItemId) -> Option<Progress> {
        let (index, job) = self
            .jobs
            .iter()
            .enumerate()
            .find(|(_, job)| ItemId::provider(&job.playlist) == *playlist)?;
        Some(job.progress(index > 0 || self.waiting, self.stopping(index)))
    }

    /// Whether the job at `index` was stopped and its run is still finishing the request it had
    /// out, which only the running job can be.
    fn stopping(&self, index: usize) -> bool {
        index == 0
            && ((self.run_task.is_some() && self.stop.load(Ordering::Relaxed))
                || self.jobs.first().is_some_and(|job| job.stop_asked))
    }

    /// Whether the import into `playlist` waits for another import to finish before it starts,
    /// rather than for a connection or a retry of its own.
    pub fn queued(&self, playlist: &ItemId) -> bool {
        in_line(&self.jobs, &self.starting)
            .any(|(_, job, behind)| behind && ItemId::provider(&job.playlist) == *playlist)
    }

    /// The playlists imports are filling that the library does not list yet, oldest first, for
    /// the grid to show as placeholder tiles from the moment Import is pressed. Each carries the
    /// card's name and cover, and how far it has got. A tile goes once the library lists the
    /// playlist, which happens as its first songs go in. Updates of an earlier playlist and
    /// second looks at songs left for review are left out, since their playlist is listed.
    pub fn arriving(&self, cx: &App) -> Vec<Arriving> {
        let library = self.library.read(cx);
        in_line(&self.jobs, &self.starting)
            .map(|(index, job, behind)| {
                let stopping = index < self.jobs.len() && self.stopping(index);
                (job, behind, stopping)
            })
            .filter(|(job, ..)| !job.refresh && !job.revisit)
            .filter(|(job, ..)| library.playlist(&ItemId::provider(&job.playlist)).is_none())
            .map(|(job, behind, stopping)| Arriving {
                playlist: ItemId::provider(&job.playlist),
                name: job.name.clone(),
                artwork: job.artwork.clone(),
                progress: job.progress(behind || self.waiting, stopping),
            })
            .collect()
    }

    /// The cover the card showed for the list a new playlist `playlist` was imported from, for
    /// its tile to keep while the library has no cover of its own for it, so the cover the
    /// arriving tile showed does not go when the library lists the playlist or the import ends.
    /// `None` for any playlist an import of this session did not make.
    pub fn cover(&self, playlist: &ItemId) -> Option<&str> {
        self.starting
            .iter()
            .chain(&self.jobs)
            .filter(|job| !job.refresh && !job.revisit)
            .find(|job| ItemId::provider(&job.playlist) == *playlist)
            .and_then(|job| job.artwork.as_deref())
            .or_else(|| self.lent.get(playlist).map(String::as_str))
    }

    /// Takes the text of the dialog's link field, which the view hands over on every change.
    /// Text that did not change since the last call is left alone. A card is asked for only
    /// once typing has paused for [`PAUSE`] on a whole link, and any card still being asked for
    /// stops, its request with it. Until then the dialog shows what it showed before for a
    /// whole link, as Reading, and nothing for text that is not one yet. Costs at most what
    /// [`read`] states for one card per pause.
    pub fn recognise(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.trim();
        if text == self.text {
            return;
        }
        self.text = text.to_owned();
        // a chosen file stands until a link is typed in its place
        if text.is_empty() && self.file.is_some() {
            return;
        }
        self.file = None;
        self.preview_task = None;
        if text.is_empty() {
            self.recognition = None;
            cx.notify();
            return;
        }
        let gate = read::gate(text, &self.sources, &self.file_only);
        self.recognition = match gate {
            read::Gate::Read(_) => Some(Recognition::Reading),
            read::Gate::Problem(_) | read::Gate::Partial => None,
        };
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            let asked = this
                .update(cx, |this, cx| this.ask(gate, cx))
                .ok()
                .flatten();
            let Some(Asked {
                named,
                reach,
                scope,
                limit,
                database,
                io,
            }) = asked
            else {
                return;
            };
            let reading = io.spawn(async move { read::preview(named, &reach).await });
            // dropping this task, as newer text does, stops the request too
            let _stop = Aborting(reading.abort_handle());
            let previewed = reading.await.unwrap_or(Err(Problem::Offline));
            let found = match previewed {
                Ok((source, preview)) => {
                    let (kind, id) = (source.kind, source.id.clone());
                    let (earlier, running) =
                        join(io.spawn_blocking(move || looked_back(&database, &scope, kind, &id)))
                            .await
                            .unwrap_or_default();
                    // a stated count only plans the playlists made before the read; one past
                    // this many songs gets the rest as its songs come in
                    let parts = preview.expected.map_or(1, |expected| {
                        plan::parts(expected.min(PLANNED_SONGS), limit).len()
                    });
                    Ok((source, preview, parts, earlier, running))
                }
                Err(problem) => Err(problem),
            };
            this.update(cx, |this, cx| {
                this.preview_task = None;
                this.recognition = Some(match found {
                    Ok((source, preview, parts, earlier, running)) => {
                        let earlier = this.still_there(earlier, cx);
                        Recognition::Found(Box::new(Found {
                            source,
                            preview,
                            parts,
                            earlier: earlier.at,
                            earlier_name: earlier.name,
                            earlier_playlists: earlier.playlists,
                            running: running.map(|playlist| ItemId::provider(&playlist)),
                            file: None,
                        }))
                    }
                    Err(problem) => Recognition::Problem(problem),
                });
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// What typing paused on means: a problem said at once, a link not whole yet said to be one
    /// the dialog cannot import, or a whole link, answered with what its card is read with.
    fn ask(&mut self, gate: read::Gate, cx: &mut Context<Self>) -> Option<Asked> {
        let named = match gate {
            read::Gate::Read(named) => named,
            read::Gate::Problem(problem) => {
                self.shown(Recognition::Problem(problem), cx);
                return None;
            }
            read::Gate::Partial => {
                self.shown(Recognition::Problem(Problem::Unrecognised), cx);
                return None;
            }
        };
        let (Some(reach), Some(feature), Some(scope)) =
            (self.reach(cx), self.feature(cx), self.scope.clone())
        else {
            self.shown(Recognition::Problem(Problem::Unavailable), cx);
            return None;
        };
        self.recognition = Some(Recognition::Reading);
        cx.notify();
        Some(Asked {
            named,
            reach,
            scope,
            limit: feature.limit(),
            database: self.database.clone(),
            io: self.io.clone(),
        })
    }

    /// Shows `recognition` once the card asked for has settled.
    fn shown(&mut self, recognition: Recognition, cx: &mut Context<Self>) {
        self.preview_task = None;
        self.recognition = Some(recognition);
        cx.notify();
    }

    /// Reads the playlist file at `path` for the dialog's card, in place of a pasted link.
    pub fn choose_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (Some(feature), Some(scope)) = (self.feature(cx), self.scope.clone()) else {
            self.recognition = Some(Recognition::Problem(Problem::Unavailable));
            cx.notify();
            return;
        };
        self.text.clear();
        self.file = None;
        self.recognition = Some(Recognition::Reading);
        let limit = feature.limit();
        let database = self.database.clone();
        let read = self.io.spawn_blocking(move || {
            let chosen = match file::read(&path) {
                Ok(chosen) => chosen,
                Err(problem) => return Ok(Err(problem)),
            };
            let (earlier, running) =
                looked_back(&database, &scope, chosen.source.kind, &chosen.source.id)?;
            Ok(Ok((chosen, earlier, running)))
        });
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            let read = join(read).await.unwrap_or(Err(Problem::FileUnreadable));
            this.update(cx, |this, cx| {
                this.preview_task = None;
                this.recognition = Some(match read {
                    Ok((chosen, earlier, running)) => {
                        let earlier = this.still_there(earlier, cx);
                        let rows = chosen.entries.len() as u32;
                        this.file = Some(ChosenFile {
                            entries: Arc::new(chosen.entries),
                            completeness: chosen.completeness,
                        });
                        Recognition::Found(Box::new(Found {
                            source: chosen.source,
                            preview: chosen.preview,
                            parts: plan::parts(rows, limit).len(),
                            earlier: earlier.at,
                            earlier_name: earlier.name,
                            earlier_playlists: earlier.playlists,
                            running: running.map(|playlist| ItemId::provider(&playlist)),
                            file: Some(Box::new(chosen.facts)),
                        }))
                    }
                    Err(problem) => Recognition::Problem(problem),
                });
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Whether the dialog shows a chosen file rather than a pasted link.
    pub fn file_chosen(&self) -> bool {
        self.file.is_some()
            || matches!(&self.recognition, Some(Recognition::Found(found)) if found.file.is_some())
            || (self.text.is_empty() && self.preview_task.is_some())
            // a file that could not be read stands, with its reason, until put away or replaced
            || (self.text.is_empty() && matches!(&self.recognition, Some(Recognition::Problem(_))))
    }

    /// Forgets the link or file the dialog was showing.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.text.clear();
        self.file = None;
        self.recognition = None;
        self.preview_task = None;
        cx.notify();
    }

    /// Starts importing the list the dialog shows into a playlist named `name`, or the list's
    /// own name when it is blank. Answers whether it started.
    pub fn start(&mut self, name: &str, how: Start, cx: &mut Context<Self>) -> bool {
        let Some(Recognition::Found(found)) = self.recognition.clone() else {
            return false;
        };
        let (Some(feature), Some(scope)) = (self.feature(cx), self.scope.clone()) else {
            return false;
        };
        let name = match name.trim() {
            "" => found.preview.name.trim().to_owned(),
            name => name.to_owned(),
        };
        if name.is_empty() {
            return false;
        }
        // an import accepted while another is still being saved goes after it as well
        let queued = self.busy() || !self.starting.is_empty();
        let started_at = now();
        let file = self.file.clone();
        let batch = fresh_id();
        let jobs: Vec<Job> = (1..=found.parts.max(1) as u32)
            .map(|part| {
                // an update fills every part's playlist of the import it brings up to date
                let update = match how {
                    Start::Update => earlier_playlist(&found.earlier_playlists, part),
                    Start::New => None,
                };
                Job {
                    id: fresh_id(),
                    batch: batch.clone(),
                    refresh: update.is_some(),
                    source: found.source.clone(),
                    name: part_name(&name, part),
                    artwork: found.preview.artwork.clone(),
                    expected: found.preview.expected,
                    completeness: Completeness::Unknown,
                    part,
                    created: update.is_some(),
                    create_sent: update.is_some(),
                    playlist: update.unwrap_or_else(|| feature.mint_id()),
                    // a file was read as it was chosen, so its jobs start at matching
                    phase: match file {
                        Some(_) => Phase::Matching,
                        None => Phase::Retrieving,
                    },
                    failure: None,
                    started_at: started_at + i64::from(part) - 1,
                    counts: Counts::default(),
                    revisit: false,
                    stop_asked: false,
                }
            })
            .collect();
        self.clear(cx);
        // an update names the playlist it brings up to date, which the listener may have renamed
        let name = match how {
            Start::Update => found.earlier_name.clone().unwrap_or(name),
            Start::New => name,
        };
        // the toast stays up while the import runs and turns into how it ended
        let toast = match queued {
            true => Toast::new(Outcome::Loading, "toast-import-queued").name(name),
            false => Toast::new(Outcome::Loading, "toast-import-started")
                .name(name)
                .note("toast-import-keep-listening"),
        };
        let toast = Toasts::post(toast, cx);
        self.toasts.insert(batch.clone(), toast);
        if queued {
            self.queued_toasts.insert(batch.clone());
        }
        self.starting.extend(jobs.iter().cloned());
        cx.notify();
        let database = self.database.clone();
        let limit = feature.limit();
        let write = self.io.spawn_blocking(move || {
            let parts: Vec<(Job, Vec<Entry>)> = match file {
                // the entries of every part go in with the jobs, so a job is never kept without
                // them
                Some(file) => {
                    let ranges = plan::parts(file.entries.len() as u32, limit);
                    jobs.into_iter()
                        .map(|mut job| {
                            job.completeness = file.completeness;
                            let range = ranges
                                .get(job.part as usize - 1)
                                .cloned()
                                .unwrap_or_default();
                            let entries = file_entries(
                                file.entries
                                    .iter()
                                    .filter(|recording| range.contains(&recording.position)),
                            );
                            job.counts = Counts::of(&entries);
                            (job, entries)
                        })
                        .collect()
                }
                None => jobs.into_iter().map(|job| (job, Vec::new())).collect(),
            };
            store::save_parts(&database, &scope, &parts)?;
            Ok(parts.into_iter().map(|(job, _)| job).collect::<Vec<_>>())
        });
        let task = cx.spawn({
            let batch = batch.clone();
            async move |this, cx| {
                let written = join(write).await;
                this.update(cx, |this, cx| {
                    this.start_tasks.retain(|(held, _)| *held != batch);
                    match written {
                        // it joins the queue once every import accepted before it has
                        Ok(jobs) => {
                            this.saved.insert(batch.clone(), jobs);
                            admit(&mut this.starting, &mut this.saved, &mut this.jobs);
                            this.run(cx);
                        }
                        Err(error) => {
                            log::warn!("imports: cannot keep a new import: {error:#}");
                            // the imports accepted after it no longer wait for it
                            this.starting.retain(|job| job.batch != batch);
                            admit(&mut this.starting, &mut this.saved, &mut this.jobs);
                            this.run(cx);
                            this.queued_toasts.remove(&batch);
                            let failed = Toast::new(Outcome::Failed, "toast-import-not-started");
                            match this.toasts.remove(&batch) {
                                Some(id) => {
                                    Toasts::settle_or_post(id, failed, cx);
                                }
                                None => {
                                    Toasts::post(failed, cx);
                                }
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
            }
        });
        self.start_tasks.push((batch, task));
        true
    }

    /// Stops the import into `playlist`. The songs it already put in stay.
    pub fn stop(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let Some(index) = self
            .jobs
            .iter()
            .position(|job| ItemId::provider(&job.playlist) == *playlist)
        else {
            return;
        };
        // kept before anything can let go of the run, so a sign-out never loses the stop
        self.jobs[index].stop_asked = true;
        let id = self.jobs[index].id.clone();
        self.keep_stop(id, cx);
        // the saved jobs are being read, and may hold this one as it was before Stop, so it
        // stays listed as stopped for the read to take in, and is settled once it is in
        if self.load_task.is_some() {
            cx.notify();
            return;
        }
        if index == 0 && self.run_task.is_some() {
            // the run ends itself: nothing more goes out, a request already out is let finish
            // and what it may have changed is read back, and only then does the next import
            // start, so two imports never write at once
            self.stop.store(true, Ordering::Relaxed);
            // its line says it is stopping until the run ends
            cx.notify();
            return;
        }
        // a job waiting after a create whose answer was lost may have made its playlist, so a
        // run settles it, reading back whether it did, rather than ending it without one
        if index == 0 && self.waiting && settles_on_stop(&self.jobs[0]) {
            self.retry_task = None;
            self.waiting = false;
            self.run(cx);
            cx.notify();
            return;
        }
        self.end_stopped(index, cx);
    }

    /// Ends the import into `playlist` at once as the listener deleted the playlist, with the
    /// failure that says so, and goes on with the next. A playlist not made yet is not theirs
    /// to delete, so its job goes on.
    fn gone(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        self.lent.remove(playlist);
        let Some(index) = self
            .jobs
            .iter()
            .position(|job| job.created && ItemId::provider(&job.playlist) == *playlist)
        else {
            return;
        };
        if index == 0 {
            self.stop.store(true, Ordering::Relaxed);
            self.run_task = None;
            self.retry_task = None;
            self.waiting = false;
            self.retries = Retries::default();
        }
        let mut job = self.jobs.remove(index);
        self.release(&job.id);
        log::info!("imports: the playlist of an import was deleted, so the import ends");
        job.phase = Phase::Failed;
        job.failure = Some(Failure::Gone);
        self.keep(&job, cx);
        if !job.revisit {
            self.say_ended_now(&job, ended_toast(&job), cx);
        }
        self.run(cx);
        cx.notify();
    }

    /// Ends the job at `index` as the listener stopped it, keeps it so and goes on with the next.
    fn end_stopped(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut job = self.jobs.remove(index);
        job.phase = Phase::Stopped;
        self.release(&job.id);
        if index == 0 {
            self.retry_task = None;
            self.waiting = false;
            self.retries = Retries::default();
        }
        self.keep(&job, cx);
        self.lend(&job);
        // the playlist's page, when open, shows what the stopped import left for review
        if job.created {
            self.review_again(&job.playlist, cx);
        }
        self.say_ended_now(&job, ended_toast(&job), cx);
        self.run(cx);
        cx.notify();
    }

    /// Looks again for the songs an earlier import into `playlist` left for the listener when
    /// they were decided under an older matcher, as the playlist's page opens. This is the only
    /// way an older matcher's doubts are asked again, so its requests go out for one playlist
    /// the listener is looking at, never for every import at sign-in, and never for a playlist
    /// that is gone.
    pub fn revisit(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        if self.load_task.is_some()
            || self.revisit_task.is_some()
            || self.library.read(cx).playlist(playlist).is_none()
            || self
                .jobs
                .iter()
                .any(|job| ItemId::provider(&job.playlist) == *playlist)
        {
            return;
        }
        let (database, id) = (self.database.clone(), playlist.as_str().to_owned());
        // reopened once a Stop on its way is on disk, so the reopening clears it
        let saved = self.after_saves(cx);
        let io = self.io.clone();
        let unkept = self.unkept_stops.clone();
        let read = move || reopen_jobs(&database, &scope, MATCHER, &id, &unkept);
        let scope = self.scope.clone();
        self.revisit_task = Some(cx.spawn(async move |this, cx| {
            saved.await.ok();
            let reopened = join(io.spawn_blocking(read)).await;
            this.update(cx, |this, cx| {
                this.revisit_task = None;
                this.taken_in(reopened, scope.as_deref(), true, cx)
            })
            .ok();
        }));
    }

    /// Adds the jobs a second look reopened, or Continue import carried on, unless the account
    /// changed meanwhile. `reopened` holds the ids of every job the reopening committed and
    /// those of them read back. A `second_look` ends without a toast of its own; a carried on
    /// import ends as any import does.
    fn taken_in(
        &mut self,
        reopened: Result<(Vec<String>, Vec<Job>)>,
        scope: Option<&str>,
        second_look: bool,
        cx: &mut Context<Self>,
    ) {
        match reopened.map(|(_, jobs)| jobs) {
            Ok(jobs) if self.scope.as_deref() == scope => {
                for mut job in jobs {
                    if self.jobs.iter().all(|held| held.id != job.id) {
                        job.revisit |= second_look;
                        self.jobs.push(job);
                    }
                }
                self.run(cx);
                cx.notify();
            }
            Ok(_) => {}
            Err(error) => log::warn!("imports: cannot look at an earlier import: {error:#}"),
        }
    }

    fn feature(&self, cx: &App) -> Option<Arc<dyn PlaylistImport>> {
        self.session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn PlaylistImport>()
    }

    /// The start, the first playlist's name and the playlists of an earlier import of a list,
    /// keeping only the playlists still there. It counts only while its first part's playlist
    /// is.
    fn still_there(&self, earlier: Option<store::Earlier>, cx: &App) -> StillThere {
        let Some(earlier) = earlier else {
            return StillThere::default();
        };
        let library = self.library.read(cx);
        let playlists: Vec<(u32, String)> = earlier
            .playlists
            .into_iter()
            .filter(|(_, playlist)| library.playlist(&ItemId::provider(playlist)).is_some())
            .collect();
        let Some(first) = earlier_playlist(&playlists, 1) else {
            return StillThere::default();
        };
        StillThere {
            at: Some(earlier.at),
            name: library
                .playlist(&ItemId::provider(&first))
                .map(|playlist| playlist.name.clone()),
            playlists,
        }
    }

    fn reach(&self, cx: &App) -> Option<Reach> {
        let session = self.session.read(cx);
        Some(Reach {
            client: session.client_of(Shelf::Streaming)?,
            cards: session.features_of(Shelf::Streaming).get::<dyn ListCards>(),
            guest: session
                .features_of(Shelf::Streaming)
                .get::<dyn GuestCatalog>(),
            sources: self.sources.clone(),
        })
    }

    /// The account the jobs are kept under, while one that imports is signed in.
    fn scope_of(&self, cx: &App) -> Option<String> {
        self.feature(cx)?;
        let session = self.session.read(cx);
        let account = session.saved_account()?;
        Some(format!("{}:{account}", session.provider_slug()?))
    }

    /// Reads the jobs the signed-in account left under way and carries on with them.
    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.scope_of(cx) else {
            self.close(cx);
            return;
        };
        if self.scope.as_deref() == Some(scope.as_str()) {
            self.retry_now(cx);
            return;
        }
        self.close(cx);
        let scope = store::admit(&scope);
        self.scope = Some(scope.clone());
        let (database, io) = (self.database.clone(), self.io.clone());
        // the jobs are read once every save asked for before is on disk, a Stop among them
        let (kept, saved) = futures::channel::oneshot::channel::<()>();
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |_, _| {
            if let Some(before) = before {
                before.await;
            }
            kept.send(()).ok();
        }));
        // an older matcher's doubts are asked again only as their playlist's page opens
        self.load_task = Some(cx.spawn(async move |this, cx| {
            saved.await.ok();
            let loaded = join(io.spawn_blocking(move || store::jobs(&database, &scope))).await;
            this.update(cx, |this, cx| {
                this.load_task = None;
                match loaded {
                    Ok(mut jobs) => {
                        if !jobs.is_empty() {
                            log::info!("imports: an earlier run left {} to finish", jobs.len());
                        }
                        let held = std::mem::take(&mut this.jobs);
                        merge_loaded(&mut jobs, held, &this.starting);
                        this.jobs = jobs;
                        this.run(cx);
                    }
                    Err(error) => {
                        log::warn!("imports: cannot read the saved imports: {error:#}");
                        // an import accepted while the read went on still runs
                        this.run(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Lets go of the jobs as their account signs out. Nothing is deleted: they carry on when
    /// the same account signs in again.
    fn close(&mut self, cx: &mut Context<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::new(AtomicBool::new(false));
        self.scope = None;
        self.jobs.clear();
        self.recognition = None;
        self.text.clear();
        self.waiting = false;
        self.retries = Retries::default();
        self.aside = None;
        self.preview_task = None;
        self.start_tasks.clear();
        self.load_task = None;
        self.run_task = None;
        self.retry_task = None;
        self.revisit_task = None;
        self.review = review::Review::default();
        self.toasts.clear();
        self.queued_toasts.clear();
        self.lent.clear();
        self.starting.clear();
        self.saved.clear();
        cx.notify();
    }

    /// Goes again at once with a job waiting for a connection, or for its wait to end. A job a
    /// service asked to be left alone still waits out what is left of that.
    fn retry_now(&mut self, cx: &mut Context<Self>) {
        if !self.waiting {
            return;
        }
        self.retry_task = None;
        self.waiting = false;
        self.run(cx);
        cx.notify();
    }

    /// Runs the oldest job under way, unless one is running or waiting already.
    fn run(&mut self, cx: &mut Context<Self>) {
        if self.run_task.is_some() || self.waiting || self.load_task.is_some() {
            return;
        }
        let Some(job) = self.jobs.first().cloned() else {
            return;
        };
        // a service that asked to be left alone is left alone however the queue was woken, by a
        // reconnect, a sign-in or a set-aside run alike, while Stop still settles the job at once.
        // The queue goes in order, so the jobs behind it wait too.
        let wait = match self.scope.as_deref() {
            Some(scope) => self.holds.before(scope, &job, Instant::now()),
            None => None,
        };
        if let Some(wait) = wait {
            self.waiting = true;
            log::info!("imports: the service asked to wait {wait:?} more before going on");
            self.retry_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update(cx, |this, cx| this.retry_now(cx)).ok();
            }));
            cx.notify();
            return;
        }
        // a lost connection pauses the job until the network comes back
        if Network::lost(cx) {
            self.waiting = true;
            cx.notify();
            return;
        }
        let (Some(reach), Some(feature), Some(scope)) =
            (self.reach(cx), self.feature(cx), self.scope.clone())
        else {
            return;
        };
        // a job the listener stopped before its run was let go of runs only to be settled
        self.stop = Arc::new(AtomicBool::new(job.stop_asked));
        let run = Run {
            reach,
            feature,
            identity: self
                .session
                .read(cx)
                .features_of(Shelf::Streaming)
                .get::<dyn SongIdentity>(),
            catalog: MatchCatalog::of(self.session.read(cx).features_of(Shelf::Streaming))
                .map(|catalog| Arc::new(catalog.stopping(self.stop.clone()))),
            enrichers: self.enrichers.clone(),
            database: self.database.clone(),
            io: self.io.clone(),
            scope,
            stop: self.stop.clone(),
            progressed: Arc::new(AtomicBool::new(false)),
            aside: self.aside.as_deref() == Some(job.id.as_str()),
        };
        self.announce(&job, cx);
        let id = job.id.clone();
        self.run_task = Some(cx.spawn(async move |this, cx| {
            let ended = drive(job, run, &this, cx).await;
            this.update(cx, |this, cx| this.ended(&id, ended, cx)).ok();
        }));
    }

    /// Applies how the running job's run ended and goes on with the next one. A stop the
    /// listener asked for while the run went on wins over a wait, so the import never carries
    /// on writing after Stop.
    fn ended(&mut self, id: &str, ended: Ended, cx: &mut Context<Self>) {
        self.run_task = None;
        let (stopped, online) = (self.stop.load(Ordering::Relaxed), !Network::lost(cx));
        if let Some(scope) = self.scope.as_deref() {
            match ended {
                Ended::Busy { after, .. } if !stopped => {
                    self.holds.hold(scope, id, after, Instant::now())
                }
                _ => self.holds.release(scope, id),
            }
        }
        match self.retries.after(ended, stopped, online) {
            Next::Nothing => {}
            Next::Finish => self.finish(id, None, cx),
            Next::Stop => match self.jobs.iter().position(|job| job.id == id) {
                Some(index) => self.end_stopped(index, cx),
                None => self.run(cx),
            },
            Next::GiveUp => {
                log::warn!("imports: giving up after {TRIES} failures in a row");
                self.finish(id, Some(Failure::Changed), cx);
            }
            // a job set aside already that still gets nowhere ends, so the queue moves on
            Next::SetAside if self.aside.as_deref() == Some(id) => {
                log::warn!("imports: a job set aside still waits, so it ends");
                self.finish(id, Some(Failure::Busy), cx);
            }
            Next::SetAside => {
                log::warn!(
                    "imports: waited {WAITS} times in a row without getting anywhere, so the \
                     import is set aside"
                );
                self.aside = Some(id.to_owned());
                self.run(cx);
            }
            Next::Wait { delay } => {
                self.waiting = true;
                log::info!("imports: waiting {delay:?} before going on");
                self.retry_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    this.update(cx, |this, cx| this.retry_now(cx)).ok();
                }));
            }
        }
        cx.notify();
    }

    /// Takes the job `id` off the list once it is over, failing it first with `failure`, says
    /// how it ended and starts the next.
    fn finish(&mut self, id: &str, failure: Option<Failure>, cx: &mut Context<Self>) {
        self.retries = Retries::default();
        self.release(id);
        if self.aside.as_deref() == Some(id) {
            self.aside = None;
        }
        if let Some(index) = self.jobs.iter().position(|job| job.id == id) {
            let mut job = self.jobs.remove(index);
            if let Some(failure) = failure {
                job.phase = Phase::Failed;
                job.failure = Some(failure);
                self.keep(&job, cx);
            }
            // a second look at songs left for the listener changes the playlist quietly, and
            // says nothing when it fails, since nobody asked for it
            if !job.revisit {
                let toast = self.offer_review(ended_toast(&job), &job, cx);
                self.say_ended(&job, toast, cx);
            }
            self.lend(&job);
            if job.created {
                self.changed(&job.playlist, false, cx);
                self.review_again(&job.playlist, cx);
                // the cover the library painted while the playlist was empty or short is
                // painted again from the songs that went in
                let (id, songs) = (ItemId::provider(&job.playlist), job.counts.written);
                self.library
                    .update(cx, |library, cx| library.imported(&id, songs, cx));
            }
        }
        self.run(cx);
    }

    /// Puts the job Continue import carried on into the queue the way an accepted import joins
    /// it, behind every import accepted before it and still being saved, unless it is in line
    /// already.
    fn carry_on(&mut self, job: Job, cx: &mut Context<Self>) {
        if in_line(&self.jobs, &self.starting).any(|(_, held, _)| held.id == job.id) {
            return;
        }
        self.saved.insert(job.batch.clone(), vec![job.clone()]);
        self.starting.push(job);
        admit(&mut self.starting, &mut self.saved, &mut self.jobs);
        self.run(cx);
        cx.notify();
    }

    /// Keeps the card's cover of a new playlist `job` made for [`Imports::cover`] once the job
    /// is over.
    fn lend(&mut self, job: &Job) {
        if job.created
            && !job.refresh
            && !job.revisit
            && let Some(artwork) = &job.artwork
        {
            self.lent
                .insert(ItemId::provider(&job.playlist), artwork.clone());
        }
    }

    /// Turns the loading toast of `job`'s import from waiting for another import into the
    /// started toast as its run begins, so a toast never says an import waits while it runs.
    fn announce(&mut self, job: &Job, cx: &mut Context<Self>) {
        if !self.queued_toasts.remove(&job.batch) {
            return;
        }
        let Some(&id) = self.toasts.get(&job.batch) else {
            return;
        };
        let started = Toast::new(Outcome::Loading, "toast-import-started")
            .name(base_name(&job.name, job.part).to_owned())
            .note("toast-import-keep-listening");
        Toasts::settle(id, started, cx);
    }

    /// Shows how `job` ended. The last playlist of an import turns the loading toast its start
    /// posted into `toast`; any other, or one whose start toast is gone, shows its own.
    fn say_ended(&mut self, job: &Job, toast: Toast, cx: &mut Context<Self>) {
        let last = !self.jobs.iter().any(|other| other.batch == job.batch);
        self.settle_toast(job, last, toast, cx);
    }

    /// Shows how `job` ended as [`Imports::say_ended`] does, but always in place of the loading
    /// toast of its import, for an ending the listener caused, such as Stop or a deleted
    /// playlist, so the spinner never stays beside the answer. Any later playlist of the same
    /// import shows its own toast when it ends.
    fn say_ended_now(&mut self, job: &Job, toast: Toast, cx: &mut Context<Self>) {
        self.settle_toast(job, true, toast, cx);
    }

    /// Settles the loading toast of `job`'s import into `toast` when `settle`, and otherwise,
    /// or when that toast is gone, shows `toast` on its own.
    fn settle_toast(&mut self, job: &Job, settle: bool, toast: Toast, cx: &mut Context<Self>) {
        if settle {
            self.queued_toasts.remove(&job.batch);
        }
        match settle.then(|| self.toasts.remove(&job.batch)).flatten() {
            Some(id) => {
                Toasts::settle_or_post(id, toast, cx);
            }
            None => {
                Toasts::post(toast, cx);
            }
        }
    }

    /// Takes in what the running job has got to.
    fn report(&mut self, job: &Job, cx: &mut Context<Self>) {
        if let Some(held) = self.jobs.iter_mut().find(|held| held.id == job.id) {
            *held = job.clone();
        }
        cx.notify();
    }

    /// Has the library read the playlist again after an import wrote it, and the list of
    /// playlists too once the playlist is new.
    fn changed(&mut self, playlist: &str, listed: bool, cx: &mut Context<Self>) {
        let id = ItemId::provider(playlist);
        self.library.update(cx, |library, cx| {
            library.changed_elsewhere([(id, None)].into(), false, listed, cx)
        });
    }

    /// Saves off the app thread that the listener pressed Stop on the job `id`, after every save
    /// asked for before it. It outlives a sign-out, as every such save does.
    fn keep_stop(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let (database, io) = (self.database.clone(), self.io.clone());
        let unkept = lock(&self.unkept_stops).hold(scope.clone(), id.clone());
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |this, cx| {
            if let Some(before) = before {
                before.await;
            }
            let saved = join(io.spawn_blocking(move || store::ask_stop(&database, &scope, &id)));
            match saved.await {
                Ok(()) => {
                    this.update(cx, |this, _| lock(&this.unkept_stops).kept(&unkept))
                        .ok();
                }
                Err(error) => {
                    log::warn!("imports: cannot keep that an import was stopped: {error:#}")
                }
            }
        }));
    }

    /// Answers once every save asked for before is on disk or has failed, a Stop among them, so
    /// what follows reads or changes the jobs after it.
    fn after_saves(&mut self, cx: &mut Context<Self>) -> futures::channel::oneshot::Receiver<()> {
        let (kept, saved) = futures::channel::oneshot::channel::<()>();
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |_, _| {
            if let Some(before) = before {
                before.await;
            }
            kept.send(()).ok();
        }));
        saved
    }

    /// Lets go of the wait a service asked for of the job `id`, as the job is taken off the list.
    fn release(&mut self, id: &str) {
        if let Some(scope) = self.scope.as_deref() {
            self.holds.release(scope, id);
        }
    }

    /// Saves a job off the app thread, for a change nothing waits on, after every save asked
    /// for before it.
    fn keep(&mut self, job: &Job, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let (database, io, job) = (self.database.clone(), self.io.clone(), job.clone());
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |_, _| {
            if let Some(before) = before {
                before.await;
            }
            let saved = join(io.spawn_blocking(move || store::save_job(&database, &scope, &job)));
            if let Err(error) = saved.await {
                log::warn!("imports: cannot save an import: {error:#}");
            }
        }));
    }
}

impl Job {
    /// How far the job has got, `waiting` when it waits for a connection or another import.
    /// Until its list is read it counts nothing, and after that it counts the songs of the list
    /// in the playlist out of every song the list holds.
    fn progress(&self, waiting: bool, stopping: bool) -> Progress {
        let read = self.phase != Phase::Retrieving;
        Progress {
            written: self.counts.written,
            total: match read {
                true => self.counts.entries,
                false => 0,
            },
            waiting,
            stopping,
        }
    }
}

impl Drop for Aborting {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Phase {
    /// Whether an import that ended so can be reopened for Try again or a second look, as
    /// `store::reopen` reads it: one that ended with songs left, never one the listener stopped
    /// or one under way or failed.
    fn reopens(self) -> bool {
        matches!(self, Self::Done | Self::NeedsAttention)
    }

    /// Whether an import that ended so can be carried on with Continue import, as
    /// `store::resume` reads it: only one the listener stopped. Neither Try again, a second look
    /// nor a restart carries one on.
    fn continues(self) -> bool {
        self == Self::Stopped
    }

    fn key(self) -> &'static str {
        match self {
            Self::Retrieving => "retrieving",
            Self::Matching => "matching",
            Self::Saving => "saving",
            Self::Done => "done",
            Self::NeedsAttention => "needs-attention",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    fn read(key: &str) -> Option<Self> {
        [
            Self::Retrieving,
            Self::Matching,
            Self::Saving,
            Self::Done,
            Self::NeedsAttention,
            Self::Stopped,
            Self::Failed,
        ]
        .into_iter()
        .find(|phase| phase.key() == key)
    }
}

impl Failure {
    fn key(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Changed => "changed",
            Self::Empty => "empty",
            Self::Gone => "gone",
            Self::Refused => "refused",
            Self::Busy => "busy",
        }
    }

    fn read(key: &str) -> Option<Self> {
        [
            Self::Unavailable,
            Self::Changed,
            Self::Empty,
            Self::Gone,
            Self::Refused,
            Self::Busy,
        ]
        .into_iter()
        .find(|failure| failure.key() == key)
    }

    fn of(error: RetrieveError) -> Self {
        match error {
            RetrieveError::Private | RetrieveError::NotFound | RetrieveError::LinkDead => {
                Self::Unavailable
            }
            _ => Self::Changed,
        }
    }

    /// Whether trying again later may get past it: a service that answered in a way Musicat
    /// could not read or kept asking it to wait. A list that is gone or private, an empty one,
    /// a deleted playlist or an account that refused it fail the same way again.
    fn passing(self) -> bool {
        matches!(self, Self::Changed | Self::Busy)
    }

    /// The Fluent key of the line that says why.
    fn note(self) -> &'static str {
        match self {
            Self::Unavailable => "toast-import-failed-unavailable",
            Self::Changed => "toast-import-failed-changed",
            Self::Empty => "toast-import-failed-empty",
            Self::Gone => "toast-import-failed-gone",
            Self::Refused => "toast-import-failed-refused",
            Self::Busy => "toast-import-failed-busy",
        }
    }
}

impl Retries {
    /// What follows a run that ended as `ended`, with `stopped` set when the listener pressed
    /// Stop while it went on and `online` when the app has a connection, counting the wait when
    /// one follows. A wait for a lost connection is never counted: no import can run without one.
    fn after(&mut self, ended: Ended, stopped: bool, online: bool) -> Next {
        let (counted, progressed, after) = match ended {
            Ended::Gone => return Next::Nothing,
            Ended::Over => {
                *self = Self::default();
                return Next::Finish;
            }
            Ended::Wait { .. } | Ended::Busy { .. } if stopped => {
                *self = Self::default();
                return Next::Stop;
            }
            Ended::Wait {
                counted,
                progressed,
            } => (counted, progressed, Duration::ZERO),
            Ended::Busy { after, progressed } => (false, progressed, after),
        };
        // a run that got somewhere starts the count again, so a long import outlasts hiccups
        if progressed {
            *self = Self::default();
        }
        if counted && self.tries + 1 >= TRIES {
            *self = Self::default();
            return Next::GiveUp;
        }
        self.tries += usize::from(counted);
        if !counted && online {
            self.waits += 1;
            if self.waits >= WAITS {
                *self = Self::default();
                return Next::SetAside;
            }
        }
        let longest = RETRY_BACKOFF[RETRY_BACKOFF.len() - 1];
        let delay = RETRY_BACKOFF[self.attempt.min(RETRY_BACKOFF.len() - 1)];
        self.attempt += 1;
        Next::Wait {
            delay: delay.max(after.min(longest)),
        }
    }
}

impl UnkeptStops {
    /// Holds a Stop of `scope`'s job `job`, in the run it is on now, until its save reaches the
    /// disk.
    fn hold(&mut self, scope: store::Admitted, job: String) -> UnkeptStop {
        let run = self.runs.get(&job).copied().unwrap_or_default();
        let stop = UnkeptStop { scope, job, run };
        self.stops.push(stop.clone());
        stop
    }

    /// The save of `stop` reached the disk.
    fn kept(&mut self, stop: &UnkeptStop) {
        self.stops.retain(|held| held != stop);
    }

    /// The jobs `reopened` were reopened, which cleared their Stop on disk: each starts a new
    /// run, and the Stops of its runs before are let go, while one asked in the new run stays.
    fn reopened<'a>(&mut self, reopened: impl IntoIterator<Item = &'a str>) {
        for job in reopened {
            *self.runs.entry(job.to_owned()).or_default() += 1;
        }
        let runs = &self.runs;
        self.stops
            .retain(|held| runs.get(&held.job).copied().unwrap_or_default() == held.run);
    }
}

impl Holds {
    /// Keeps that a service asked at `now` that `scope`'s job `id` come back after `after`,
    /// capped at the longest wait between runs so a service asking for hours never holds the
    /// queue for good. Waits that passed go.
    fn hold(&mut self, scope: &str, id: &str, after: Duration, now: Instant) {
        let longest = RETRY_BACKOFF[RETRY_BACKOFF.len() - 1];
        self.0.retain(|_, until| *until > now);
        self.0
            .insert((scope.to_owned(), id.to_owned()), now + after.min(longest));
    }

    /// How much longer `scope`'s job `id` has to wait at `now`, or `None` when it may go.
    fn left(&mut self, scope: &str, id: &str, now: Instant) -> Option<Duration> {
        self.0.retain(|_, until| *until > now);
        self.0
            .get(&(scope.to_owned(), id.to_owned()))
            .map(|until| until.saturating_duration_since(now))
            .filter(|left| !left.is_zero())
    }

    /// How long `job` of `scope`, at the front of the queue, has to wait at `now` before its next
    /// run may start, or `None` when it may go: a job the listener stopped goes at once to be
    /// settled.
    fn before(&mut self, scope: &str, job: &Job, now: Instant) -> Option<Duration> {
        match job.stop_asked {
            true => None,
            false => self.left(scope, &job.id, now),
        }
    }

    /// Lets go of the wait of `scope`'s job `id`.
    fn release(&mut self, scope: &str, id: &str) {
        self.0.remove(&(scope.to_owned(), id.to_owned()));
    }
}

impl Entry {
    /// An entry not decided yet for `original`, with the song it names when its service is one
    /// Musicat plays.
    fn pending(original: SourceRecording, pick: Option<Track>) -> Self {
        Self {
            position: original.position,
            original,
            outcome: EntryOutcome::Pending,
            pick,
            written: false,
            doubts: Vec::new(),
            alternatives: Vec::new(),
            matcher: None,
            looked: None,
        }
    }
}

impl Counts {
    fn of(entries: &[Entry]) -> Self {
        let mut counts = Self {
            entries: entries.len() as u32,
            ..Self::default()
        };
        for entry in entries {
            match entry.outcome {
                EntryOutcome::Confident => counts.wanted += 1,
                EntryOutcome::Earlier => {
                    counts.wanted += 1;
                    counts.carried += 1;
                }
                EntryOutcome::Unavailable => counts.unavailable += 1,
                EntryOutcome::Repeat { .. } => counts.repeats += 1,
                EntryOutcome::Refused => counts.refused += 1,
                EntryOutcome::Full => counts.full += 1,
                EntryOutcome::Ambiguous | EntryOutcome::Unresolved => counts.unresolved += 1,
                EntryOutcome::Skipped => counts.skipped += 1,
                EntryOutcome::Pending => {}
            }
            counts.written += u32::from(entry.written);
        }
        counts
    }
}

/// Takes a job from where it was as far as it goes: the list is read, each entry decided, the
/// playlist made and the songs written in growing batches. Every step is on disk before the
/// next begins.
async fn drive(mut job: Job, run: Run, this: &WeakEntity<Imports>, cx: &mut AsyncApp) -> Ended {
    let carried = carry(&mut job, &run, this, cx).await;
    let progressed = run.progressed.load(Ordering::Relaxed);
    match carried {
        Ok(()) => Ended::Over,
        Err(Halt::Wait) => Ended::Wait {
            counted: false,
            progressed,
        },
        Err(Halt::Busy(after)) => Ended::Busy { after, progressed },
        Err(Halt::Retry) => Ended::Wait {
            counted: true,
            progressed,
        },
        Err(Halt::Gone) => Ended::Gone,
        Err(Halt::Fail(failure)) => {
            job.phase = Phase::Failed;
            job.failure = Some(failure);
            match save_job(&run, &job).await {
                Ok(()) => {
                    this.update(cx, |this, cx| this.report(&job, cx)).ok();
                    Ended::Over
                }
                Err(_) => Ended::Wait {
                    counted: true,
                    progressed,
                },
            }
        }
    }
}

/// Why a run stopped short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Halt {
    /// Offline or signed out for now.
    Wait,
    /// A service asked Musicat to leave it alone this long.
    Busy(Duration),
    /// Something else went wrong that may pass.
    Retry,
    Gone,
    Fail(Failure),
}

async fn carry(
    job: &mut Job,
    run: &Run,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Halt> {
    if job.stop_asked {
        return settle_stopped(job, run, this, cx).await;
    }
    let mut entries = match job.phase {
        Phase::Retrieving if job.source.kind.is_file() => {
            // a file is read once, when it is chosen; its entries are saved before the job is
            return Err(Halt::Fail(Failure::Changed));
        }
        // a list never read has nothing to leave for review
        Phase::Retrieving if run.aside => return Err(Halt::Fail(Failure::Busy)),
        Phase::Retrieving => retrieve(job, run, this, cx).await?,
        _ => {
            let (database, id) = (run.database.clone(), job.id.clone());
            blocking(run, move || store::entries(&database, &id)).await?
        }
    };
    let mut writer = Writer::new();
    if job.phase == Phase::Matching {
        review::keep_skips(job, run, &mut entries).await?;
        if matching(job, run, &mut entries, &mut writer, this, cx).await? {
            return stopped(job, run, &entries, this, cx).await;
        }
        job.phase = Phase::Saving;
        save_job(run, job).await?;
    }
    publish(job, &entries, this, cx)?;
    if writer.flush(job, run, &mut entries, true, this, cx).await? {
        return stopped(job, run, &entries, this, cx).await;
    }
    let counts = Counts::of(&entries);
    log_left_out(job, &entries);
    job.phase = match job.completeness.is_short() || review::left_out(&counts) > 0 {
        true => Phase::NeedsAttention,
        false => Phase::Done,
    };
    save_job(run, job).await?;
    publish(job, &entries, this, cx)
}

/// Ends a job the listener stopped. What was written stays.
async fn stopped(
    job: &mut Job,
    run: &Run,
    entries: &[Entry],
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Halt> {
    job.phase = Phase::Stopped;
    log_left_out(job, entries);
    save_job(run, job).await?;
    publish(job, entries, this, cx)
}

/// Ends a job whose Stop was kept before its run was let go of, as the job is read back. Nothing
/// is written: whether its playlist was made and which of its songs are in it are read back
/// from the account, so what its last writes put in counts as written.
async fn settle_stopped(
    job: &mut Job,
    run: &Run,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Halt> {
    if job.phase == Phase::Retrieving {
        return stopped(job, run, &[], this, cx).await;
    }
    let mut entries = {
        let (database, id) = (run.database.clone(), job.id.clone());
        blocking(run, move || store::entries(&database, &id)).await?
    };
    if settles_on_stop(job) {
        let (feature, id) = (run.feature.clone(), job.playlist.clone());
        let probe = network(run, async move { feature.held(&id).await }).await;
        if made_on_stop(probe.map(|_| ())) {
            // kept before the membership read, which may fail, so a later import of the
            // same source finds this playlist rather than offering to make it again, and
            // reported so the job the app holds, which ends it if that read fails, says so too
            job.created = true;
            save_job(run, job).await?;
            this.update(cx, |this, cx| this.report(job, cx))
                .map_err(|_| Halt::Gone)?;
        }
    }
    if job.created {
        Writer::new().reconcile(job, run, &mut entries).await?;
    }
    stopped(job, run, &entries, this, cx).await
}

/// Whether Stop on `job` is settled by a run rather than ended at once: a job whose playlist is
/// not known to be made may have sent a create whose answer was lost. One that never sent a
/// create, such as one waiting on a lookup, has no playlist to read back.
fn settles_on_stop(job: &Job) -> bool {
    !job.created && job.create_sent
}

/// Whether a stopped job's playlist counts as made, from `probe`, a read-back of it: only one
/// the account does not have was never made. One it could not answer for counts as made, as
/// [`Writer::create`] keeps it once Stop was pressed, so a playlist the job may have made is
/// never left unrecorded and a later import of the list never makes a second one.
fn made_on_stop(probe: std::result::Result<(), Halt>) -> bool {
    !matches!(probe, Err(Halt::Fail(Failure::Gone)))
}

/// Writes a job's decided songs into its playlist in growing batches, making the playlist
/// first when the job has not yet.
struct Writer {
    writes: usize,
    /// When the last write went, or the writer was made.
    since: Instant,
    /// Whether what the playlist already holds was read back this run, so a write whose answer
    /// was lost counts as written.
    reconciled: bool,
    /// Whether a write found the playlist full, after which the songs still to go in are left
    /// for the listener without another write that could not take them.
    full: bool,
}

impl Writer {
    fn new() -> Self {
        Self {
            writes: 0,
            since: Instant::now(),
            reconciled: false,
            full: false,
        }
    }

    /// Writes what is due: everything decided when `settled`, else a batch once it is big or
    /// old enough. Answers whether the listener stopped the job.
    async fn flush(
        &mut self,
        job: &mut Job,
        run: &Run,
        entries: &mut [Entry],
        settled: bool,
        this: &WeakEntity<Imports>,
        cx: &mut AsyncApp,
    ) -> std::result::Result<bool, Halt> {
        if run.stop.load(Ordering::Relaxed) {
            return Ok(true);
        }
        if !job.created {
            let counts = Counts::of(entries);
            let ready = (counts.wanted - counts.written) as usize;
            if !settled && !plan::due(ready, self.writes, self.since.elapsed(), false) {
                return Ok(false);
            }
            // songs left for the listener need the playlist too: they are reviewed on its page
            if settled && counts.wanted == 0 && counts.unresolved == 0 {
                // a list read only in part may hold songs past where the read stopped, so it is
                // never reported as a list with no songs: it ends with no playlist and says so
                return match cut_short(job.completeness) {
                    true => Ok(false),
                    false => Err(Halt::Fail(Failure::Empty)),
                };
            }
            if !job.create_sent {
                // kept before the create goes out, so a Stop that finds no answer to it keeps
                // only a playlist this job may have made
                job.create_sent = true;
                save_job(run, job).await?;
                this.update(cx, |this, cx| this.report(job, cx))
                    .map_err(|_| Halt::Gone)?;
            }
            if !self.create(job, run).await? {
                return Ok(true);
            }
            job.created = true;
            save_job(run, job).await?;
            this.update(cx, |this, cx| {
                this.report(job, cx);
                this.changed(&job.playlist, true, cx);
            })
            .map_err(|_| Halt::Gone)?;
            if run.stop.load(Ordering::Relaxed) {
                return Ok(true);
            }
        }
        if !self.reconciled {
            self.reconcile(job, run, entries).await?;
        }
        loop {
            if run.stop.load(Ordering::Relaxed) {
                return Ok(true);
            }
            let ready: Vec<usize> = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.outcome == EntryOutcome::Confident && !entry.written)
                .map(|(index, _)| index)
                .take(plan::batch(self.writes))
                .collect();
            if self.full && !ready.is_empty() {
                let mut changed = Vec::with_capacity(ready.len());
                for index in ready {
                    entries[index].outcome = EntryOutcome::Full;
                    changed.push(entries[index].clone());
                }
                save_entries(run, job, &changed).await?;
                publish(job, entries, this, cx)?;
                continue;
            }
            if !plan::due(ready.len(), self.writes, self.since.elapsed(), settled) {
                return Ok(false);
            }
            if self.write(job, run, entries, ready).await? {
                return Ok(true);
            }
            self.writes += 1;
            self.since = Instant::now();
            publish(job, entries, this, cx)?;
            let id = job.playlist.clone();
            this.update(cx, |this, cx| this.changed(&id, false, cx))
                .map_err(|_| Halt::Gone)?;
        }
    }

    /// Makes the job's playlist unless Stop was pressed first. Answers whether it is made. A
    /// create whose answer was lost is read back, since it may have reached the account: a
    /// playlist that is there is kept as made, and once Stop was pressed so is one the account
    /// could not answer for, so a playlist this job may have made is never left unrecorded.
    async fn create(&self, job: &Job, run: &Run) -> std::result::Result<bool, Halt> {
        let (feature, id, name) = (run.feature.clone(), job.playlist.clone(), job.name.clone());
        let halt = match network(run, send::create(feature, id, name, run.stop.clone())).await {
            Ok(made) => return Ok(made),
            Err(halt) => halt,
        };
        let (feature, id) = (run.feature.clone(), job.playlist.clone());
        let made = run.io.spawn(send::made(feature, id)).await.ok().flatten();
        let stopped = run.stop.load(Ordering::Relaxed);
        match (made, stopped) {
            (Some(true), _) | (None, true) => Ok(true),
            (Some(false), true) => Ok(false),
            (_, false) => Err(halt),
        }
    }

    /// Marks written every entry whose song the playlist already holds, since a write whose
    /// answer was lost may have gone in.
    async fn reconcile(
        &mut self,
        job: &Job,
        run: &Run,
        entries: &mut [Entry],
    ) -> std::result::Result<(), Halt> {
        let held = {
            let (feature, id) = (run.feature.clone(), job.playlist.clone());
            network(run, async move { feature.held(&id).await }).await?
        };
        let held: Vec<TrackId> = held.iter().map(|id| key(run, id)).collect();
        let wanted = entries
            .iter()
            .filter(|entry| entry.outcome == EntryOutcome::Confident && !entry.written)
            .filter_map(|entry| {
                Some((entry.position, key(run, entry.pick.as_ref()?.id.as_ref()?)))
            });
        let found: HashSet<u32> = plan::written(wanted, &held).into_iter().collect();
        if !found.is_empty() {
            let mut changed = Vec::new();
            for entry in entries
                .iter_mut()
                .filter(|entry| found.contains(&entry.position))
            {
                entry.written = true;
                changed.push(entry.clone());
            }
            save_entries(run, job, &changed).await?;
        }
        self.reconciled = true;
        Ok(())
    }

    /// Places the entries at `ready` beside their written neighbours, and keeps which of them
    /// the account took. Answers whether Stop ended the write. A write whose answer was lost
    /// is read back, so the songs it put in count as written even when Stop ends the job now.
    /// When that read fails too and Stop ends the job, the batch stays confident and unwritten,
    /// which is safe: no review offers a confident entry ([`review`]'s `Unresolved::shown`), a
    /// stopped job is never reopened for a second look (`store::reopen_in`) nor carried on at
    /// a restart, Continue import and an update both read the playlist back before writing
    /// ([`Writer::reconcile`]), and an update carries the pick over (`update::Before::carry`).
    /// Only the stopped toast's count and the stopped notice's may fall short.
    async fn write(
        &mut self,
        job: &Job,
        run: &Run,
        entries: &mut [Entry],
        ready: Vec<usize>,
    ) -> std::result::Result<bool, Halt> {
        let mut placed_list: Vec<(u32, TrackId)> = entries
            .iter()
            .filter(|entry| entry.written)
            .filter_map(|entry| Some((entry.position, entry.pick.as_ref()?.id.clone()?)))
            .collect();
        let mut batch = Vec::with_capacity(ready.len());
        for &index in &ready {
            let entry = &entries[index];
            let Some(track) = entry.pick.clone() else {
                continue;
            };
            let Some(id) = track.id.clone() else {
                continue;
            };
            let anchors = plan::anchors(&placed_list, entry.position);
            let at = placed_list.partition_point(|(position, _)| *position < entry.position);
            placed_list.insert(at, (entry.position, id));
            batch.push(Placed {
                track,
                after: anchors.after,
                before: anchors.before,
            });
        }
        let (feature, id, stop) = (run.feature.clone(), job.playlist.clone(), run.stop.clone());
        let answered = match network(run, send::place(feature, id, batch, stop)).await {
            Ok(Some(answered)) => answered,
            Ok(None) => return Ok(true),
            Err(halt) => {
                if let Err(unread) = self.reconcile(job, run, entries).await {
                    log::warn!(
                        "imports: cannot read back a write whose answer was lost: {unread:?}"
                    );
                }
                return match run.stop.load(Ordering::Relaxed) {
                    true => Ok(true),
                    false => Err(halt),
                };
            }
        };
        let placed: HashSet<TrackId> = answered.placed.iter().map(|id| key(run, id)).collect();
        let no_room: HashSet<TrackId> = answered.no_room.iter().map(|id| key(run, id)).collect();
        self.full |= !no_room.is_empty();
        let mut changed = Vec::with_capacity(ready.len());
        for index in ready {
            let entry = &mut entries[index];
            let id = entry
                .pick
                .as_ref()
                .and_then(|track| track.id.as_ref())
                .map(|id| key(run, id));
            match id {
                Some(id) if placed.contains(&id) => entry.written = true,
                Some(id) if no_room.contains(&id) => entry.outcome = EntryOutcome::Full,
                _ => entry.outcome = EntryOutcome::Refused,
            }
            changed.push(entry.clone());
        }
        save_entries(run, job, &changed).await?;
        Ok(false)
    }
}

/// Decides every pending entry: a song of a service Musicat plays passes straight through, one
/// its source cannot play has nothing to bring over, and every other goes to the matcher, which
/// looks a few up at once and hands back their outcomes in source order. An entry it could not
/// decide from the list alone gets a second look in its place, with the source's own details of
/// the song and what the enrichment catalogs add, so of two copies of a song the first is still
/// the one kept. A recording looked at under this matcher before, in this import or an earlier
/// one, is not looked at again. Each outcome is on disk before the next is taken, and songs are
/// written as they are decided. A recording whose lookups failed stays pending and the job goes
/// again later; once a source or a catalog of the second look is unreachable or refusing, every
/// entry still wanting one waits with it. Answers whether the listener stopped the job.
async fn matching(
    job: &mut Job,
    run: &Run,
    entries: &mut [Entry],
    writer: &mut Writer,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<bool, Halt> {
    if !run.aside {
        look_up_songs(job, run, entries).await?;
    }
    // an update leaves out what an earlier import into the same playlist put in, and a row an
    // earlier import decided keeps that decision rather than being matched again
    let before = before(job, run).await?;
    let mut passed = before.carry(entries, MATCHER);
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
    {
        let held = entry.pick.as_ref().map(|track| match &track.id {
            Some(id) => before.holds(track, &key(run, id)),
            None => update::Held::No,
        });
        match (held, entry.original.availability) {
            (Some(update::Held::Same), _) => {
                entry.written = true;
                entry.outcome = EntryOutcome::Earlier;
            }
            (Some(update::Held::Lookalike), _) => {
                let Some(track) = entry.pick.clone() else {
                    continue;
                };
                lookalike(entry, Candidate::song(track));
            }
            (Some(update::Held::No), _) => entry.outcome = EntryOutcome::Confident,
            (None, Availability::Unavailable) if own_song(&entry.original) => {
                entry.outcome = EntryOutcome::Unavailable;
            }
            (None, _) => continue,
        }
        passed.push(entry.clone());
    }
    if !passed.is_empty() {
        save_entries(run, job, &passed).await?;
    }
    let wanted: Vec<SourceRecording> = entries
        .iter()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
        // the matcher's outcome goes back to the row it names, so a description another copy of
        // the song lent this row is read in this row's place
        .map(|entry| SourceRecording {
            position: entry.position,
            ..entry.original.clone()
        })
        .collect();
    publish(job, entries, this, cx)?;
    if wanted.is_empty() {
        return Ok(false);
    }
    if run.aside {
        log::warn!(
            "imports: the import was set aside, so the {} songs still waiting are left for review",
            wanted.len()
        );
        put_aside(job, run, entries).await?;
        publish(job, entries, this, cx)?;
        return Ok(false);
    }
    let catalog = run.catalog.clone().ok_or(Halt::Retry)?;
    let memory = {
        let (database, scope) = (run.database.clone(), run.scope.clone());
        blocking(run, move || store::memory(&database, &scope)).await?
    };
    // the recordings a second look under this matcher already reached, in any import, joined by
    // those this run reaches as it goes, so a song the list holds twice is looked at once
    let looked_before = {
        let (database, scope) = (run.database.clone(), run.scope.clone());
        blocking(run, move || store::looked(&database, &scope, MATCHER)).await?
    };
    let reached = second_look::Reached::new(looked_before);
    let looked: HashMap<u32, Option<u32>> = entries
        .iter()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
        .map(|entry| (entry.position, entry.looked))
        .collect();
    // the songs already going in, so a later entry landing on one is a repeat
    let mut taken = taken_by(entries, |id| key(run, id));

    // the matcher runs on tokio and hands each outcome over in order, at most a few ahead, with
    // the source's fuller description of the song when a second look read one, and whether a
    // second look ran to its end
    let (sender, mut outcomes) =
        futures::channel::mpsc::channel::<second_look::Decision>(IN_FLIGHT);
    let decider = second_look::Decider {
        looked,
        reached,
        sources: run.reach.sources.clone(),
        enrichers: run.enrichers.clone(),
        stop: run.stop.clone(),
    };
    let matcher = run.io.spawn(async move {
        let mut memory = memory;
        memory.check_playable(catalog.as_ref()).await?;
        let import = Import::new(catalog.as_ref(), memory, Policy::default());
        decider.decide(&import, wanted, IN_FLIGHT, sender).await
    });
    // dropping the run, as a sign-out does, ends the matcher with it
    let _matcher = Aborting(matcher.abort_handle());
    let mut deferred: Option<Lookup> = None;
    // when the matcher last handed a song over
    let mut heard = Instant::now();
    let mut stalled = false;
    loop {
        let tick = cx.background_executor().timer(TICK);
        let next = match futures::future::select(outcomes.next(), tick).await {
            futures::future::Either::Left((next, _)) => next,
            futures::future::Either::Right(_) => {
                // Stop ends the job now, whatever the matcher is waiting for
                if run.stop.load(Ordering::Relaxed) {
                    matcher.abort();
                    return Ok(true);
                }
                if heard.elapsed() >= STALL {
                    matcher.abort();
                    stalled = true;
                    log::warn!(
                        "imports: the matcher decided nothing for {STALL:?}, so the songs still \
                         waiting are left for review and the import ends"
                    );
                    put_aside(job, run, entries).await?;
                    break;
                }
                continue;
            }
        };
        let Some((position, verdict, described, looked)) = next else {
            break;
        };
        heard = Instant::now();
        let Some(entry) = entries.iter_mut().find(|entry| entry.position == position) else {
            continue;
        };
        // the source's own fuller word on the song is kept with it for review
        if let Some(described) = described {
            entry.original = *described;
            entry.original.artwork = read::web(entry.original.artwork.take());
        }
        if looked {
            entry.looked = Some(MATCHER);
        }
        let outcome = match verdict {
            Verdict::Decided(outcome) => *outcome,
            Verdict::Deferred(why) => {
                deferred = Some(worse(deferred, why));
                continue;
            }
        };
        settle(entry, outcome, &mut taken, &before, |id| key(run, id));
        let saved = entry.clone();
        let (database, scope, id) = (run.database.clone(), run.scope.clone(), job.id.clone());
        blocking(run, move || {
            store::save_outcome(&database, &scope, &id, &saved)
        })
        .await?;
        run.progressed.store(true, Ordering::Relaxed);
        publish(job, entries, this, cx)?;
        if writer.flush(job, run, entries, false, this, cx).await? {
            matcher.abort();
            return Ok(true);
        }
    }
    match stalled {
        true => publish(job, entries, this, cx)?,
        false => match matcher.await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => deferred = Some(worse(deferred, why)),
            Err(error) => {
                log::warn!("imports: the matcher stopped: {error}");
                return Err(Halt::Retry);
            }
        },
    }
    if run.stop.load(Ordering::Relaxed) {
        return Ok(true);
    }
    match deferred {
        None => Ok(false),
        Some(why) => {
            log::info!("imports: some songs could not be looked up ({why}), trying again later");
            // what was decided goes in before the wait
            if writer.flush(job, run, entries, false, this, cx).await? {
                return Ok(true);
            }
            Err(match why {
                Lookup::Throttled {
                    retry_after: Some(after),
                } => Halt::Busy(after),
                Lookup::Offline | Lookup::Throttled { .. } => Halt::Wait,
                Lookup::Failed => Halt::Retry,
            })
        }
    }
}

/// Leaves every entry still undecided for the listener, as a job whose matcher decided nothing
/// for [`STALL`], or that waited [`WAITS`] times, is put aside: each keeps its place for review,
/// and the job ends so the next import can start.
async fn put_aside(job: &Job, run: &Run, entries: &mut [Entry]) -> std::result::Result<(), Halt> {
    let mut changed = Vec::new();
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
    {
        entry.outcome = EntryOutcome::Unresolved;
        entry.matcher = Some(MATCHER);
        changed.push(entry.clone());
    }
    save_entries(run, job, &changed).await
}

/// Looks up by id every entry of a file that names a song of a service Musicat plays, so it goes
/// in with the title, artist, length and cover its service gives rather than the file's text,
/// which may name another song. One request for every fifty songs. A song the service no
/// longer has, or no longer plays, is unavailable, and nothing is put in its place. Saved
/// before anything else is decided; a lookup that fails leaves them pending for the next run.
async fn look_up_songs(
    job: &Job,
    run: &Run,
    entries: &mut [Entry],
) -> std::result::Result<(), Halt> {
    let wanted: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.outcome == EntryOutcome::Pending
                && entry.pick.is_none()
                && entry.original.native.is_some()
        })
        .map(|(index, _)| index)
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let catalog = run.catalog.clone().ok_or(Halt::Retry)?;
    let asked: HashSet<TrackId> = wanted
        .iter()
        .filter_map(|&index| entries[index].original.native.as_ref())
        .map(|id| match &run.identity {
            Some(identity) => identity.recording(id),
            None => id.clone(),
        })
        .collect();
    let asked: Vec<TrackId> = asked.into_iter().collect();
    let found = run
        .io
        .spawn(async move { catalog.tracks(&asked).await })
        .await
        .map_err(|_| Halt::Retry)?
        .map_err(|why| match why {
            Lookup::Throttled {
                retry_after: Some(after),
            } => Halt::Busy(after),
            Lookup::Offline | Lookup::Throttled { .. } => Halt::Wait,
            Lookup::Failed => Halt::Retry,
        })?;
    let found: HashMap<TrackId, Track> = found
        .into_iter()
        .filter_map(|track| Some((key(run, track.id.as_ref()?), track)))
        .collect();
    let mut changed = Vec::with_capacity(wanted.len());
    for index in wanted {
        let entry = &mut entries[index];
        looked_up(entry, &found, |id| key(run, id));
        changed.push(entry.clone());
    }
    save_entries(run, job, &changed).await
}

/// Takes in what a lookup by id found for `entry`, a song of a service Musicat plays: the song
/// as its service gives it becomes its pick, and one it did not find, or that no longer plays, is
/// unavailable. A song found stays pending, so an update still asks whether an earlier import
/// put it in, which keeps a song the listener took out of the playlist out of it.
fn looked_up(
    entry: &mut Entry,
    found: &HashMap<TrackId, Track>,
    key: impl Fn(&TrackId) -> TrackId,
) {
    let song = entry
        .original
        .native
        .as_ref()
        .and_then(|id| found.get(&key(id)))
        .filter(|track| track.playable);
    match song {
        Some(track) => entry.pick = Some(track.clone()),
        None => entry.outcome = EntryOutcome::Unavailable,
    }
}

/// The entries of one part of a chosen file, in its order, each still to decide, with an entry
/// naming the same song of a service Musicat plays as one before it marked as its repeat, so
/// the playlist holds it once and the toast counts it.
fn file_entries<'a>(originals: impl IntoIterator<Item = &'a SourceRecording>) -> Vec<Entry> {
    let mut entries: Vec<Entry> = originals
        .into_iter()
        .map(|original| {
            let mut original = original.clone();
            original.artwork = read::web(original.artwork);
            Entry::pending(original, None)
        })
        .collect();
    let occurrences = plan::occurrences(entries.iter().map(|entry| {
        let song = entry.original.native.as_ref();
        (
            entry.position,
            song.map(|song| song.membership_key().into_owned()),
        )
    }));
    for (entry, (_, occurrence)) in entries.iter_mut().zip(occurrences) {
        if let plan::Occurrence::Repeat { of } = occurrence {
            entry.outcome = EntryOutcome::Repeat { of };
        }
    }
    entries
}

/// Takes in the matcher's outcome for `entry`. A sure song goes in, unless an earlier entry
/// brought the same song already, or an earlier import into the same playlist wrote it. Anything
/// less keeps its place and its candidates and is never written, and so does a sure song that
/// only looks like one an earlier import put in. `key_of` reads an id as a membership key.
fn settle(
    entry: &mut Entry,
    outcome: Match,
    taken: &mut HashMap<TrackId, u32>,
    before: &update::Before,
    key_of: impl Fn(&TrackId) -> TrackId,
) {
    entry.matcher = Some(MATCHER);
    entry.doubts.clear();
    entry.alternatives.clear();
    match outcome {
        Match::Confident { pick } => {
            let id = pick.track.id.as_ref().map(&key_of);
            let held = id
                .as_ref()
                .map_or(update::Held::No, |id| before.holds(&pick.track, id));
            if held == update::Held::Lookalike {
                lookalike(entry, pick);
                return;
            }
            entry.pick = Some(pick.track);
            entry.outcome = EntryOutcome::Confident;
            let Some(id) = id else {
                return;
            };
            if held == update::Held::Same {
                entry.outcome = EntryOutcome::Earlier;
                entry.written = true;
                taken.entry(id).or_insert(entry.position);
                return;
            }
            match taken.get(&id) {
                Some(&of) if of != entry.position => entry.outcome = EntryOutcome::Repeat { of },
                _ => {
                    taken.insert(id, entry.position);
                }
            }
        }
        Match::Ambiguous {
            best,
            others,
            doubts,
        } => {
            entry.outcome = EntryOutcome::Ambiguous;
            entry.pick = Some(best.track.clone());
            entry.doubts = doubts;
            entry.alternatives = std::iter::once(best).chain(others).collect();
        }
        Match::NoMatch { nearest } => {
            // the right song held back only for its length is proposed for review, never added
            match held_back_by_length(&entry.original, &nearest, &Policy::default()) {
                Some((best, doubts)) => {
                    entry.outcome = EntryOutcome::Ambiguous;
                    entry.pick = Some(best.track.clone());
                    entry.doubts = doubts;
                    entry.alternatives = std::iter::once(best.clone())
                        .chain(nearest.into_iter().filter(|other| *other != best))
                        .collect();
                }
                None => {
                    entry.outcome = EntryOutcome::Unresolved;
                    entry.pick = None;
                    entry.alternatives = nearest;
                }
            }
        }
    }
}

/// Every job under way in the order they run, with its index and whether another goes before it:
/// the jobs taken on, oldest first, then those of an import still being saved, which join the
/// queue after them in the order they were accepted. The first of an import saved while nothing
/// else is under way goes next, so it is about to start rather than waiting. A job taken on
/// already, as a read of the saved jobs may take one whose save has not answered yet, counts
/// once, where it was taken on.
fn in_line<'a>(
    jobs: &'a [Job],
    starting: &'a [Job],
) -> impl Iterator<Item = (usize, &'a Job, bool)> {
    let saving = starting
        .iter()
        .filter(|job| jobs.iter().all(|held| held.id != job.id));
    jobs.iter()
        .chain(saving)
        .enumerate()
        .map(|(index, job)| (index, job, index > 0))
}

/// Takes the saved imports at the front of `starting` off it and on to the back of `jobs`, in
/// the order they were accepted, each with its jobs as its save in `saved` gave them back. One
/// still being saved holds every import accepted after it, so imports run in the order the
/// listener accepted them whichever save finishes first. A job a read of the saved jobs took on
/// already keeps its place.
fn admit(starting: &mut Vec<Job>, saved: &mut HashMap<String, Vec<Job>>, jobs: &mut Vec<Job>) {
    while let Some(batch) = starting.first().map(|job| job.batch.clone()) {
        let Some(admitted) = saved.remove(&batch) else {
            return;
        };
        starting.retain(|job| job.batch != batch);
        for job in admitted {
            if jobs.iter().all(|held| held.id != job.id) {
                jobs.push(job);
            }
        }
    }
}

/// Leaves `entry` for the listener with `pick`, a song that looks like one an earlier import put
/// in the playlist but is not that song, so it may be another recording with the same name.
fn lookalike(entry: &mut Entry, pick: Candidate) {
    entry.outcome = EntryOutcome::Ambiguous;
    entry.matcher = Some(MATCHER);
    entry.pick = Some(pick.track.clone());
    entry.doubts = vec![Doubt::SameSongTaken];
    entry.alternatives = vec![pick];
}

/// The first entry that took each song, by its key from `key`: a song going in, one an earlier
/// import wrote, and one a full playlist had no room for, so a later entry landing on any of
/// them is a repeat rather than a second song to place.
fn taken_by(entries: &[Entry], key: impl Fn(&TrackId) -> TrackId) -> HashMap<TrackId, u32> {
    let mut taken = HashMap::new();
    for entry in entries {
        if matches!(
            entry.outcome,
            EntryOutcome::Confident | EntryOutcome::Earlier | EntryOutcome::Full
        ) && let Some(id) = entry.pick.as_ref().and_then(|track| track.id.as_ref())
        {
            taken.entry(key(id)).or_insert(entry.position);
        }
    }
    taken
}

/// Whether the recording is one of a service Musicat plays, so its source's word that it is
/// gone settles it.
fn own_song(original: &SourceRecording) -> bool {
    original.native.is_some() || original.id.as_ref().is_some_and(|id| id.native().is_some())
}

/// The failure that waits longest of `one` and `other`: a lasting failure over a passing one.
fn worse(one: Option<Lookup>, other: Lookup) -> Lookup {
    match (one, other) {
        (Some(Lookup::Failed), _) | (_, Lookup::Failed) => Lookup::Failed,
        _ => other,
    }
}

/// Reads the job's list once for every part of its import still waiting for its entries: each
/// part keeps its own positions, with the entries that repeat an earlier one and those an
/// earlier import of the list put in marked, and every part is saved with its entries in one
/// go before any of them moves on to matching. A list found longer than the dialog thought gets
/// its further parts here, each filling the playlist an update brings up to date when there is
/// one.
async fn retrieve(
    job: &mut Job,
    run: &Run,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<Vec<Entry>, Halt> {
    let read = {
        let (named, reach, stop) = (job.source.clone(), run.reach.clone(), run.stop.clone());
        run.io
            .spawn(async move { read::retrieve(&named, &reach, &stop).await })
            .await
            .map_err(|_| Halt::Retry)?
    };
    // a read Stop cut short, however it ended, is not saved: the job ends as stopped
    if run.stop.load(Ordering::Relaxed) {
        return Err(Halt::Wait);
    }
    let read = read.map_err(read_halt)?;
    let count = read.entries.len() as u32;
    let completeness = plan::completeness(read.expected, count, read.short);
    unread(count, completeness)?;
    let ranges = plan::parts(count, run.feature.limit());
    let known = {
        let (database, scope, batch) = (run.database.clone(), run.scope.clone(), job.batch.clone());
        blocking(run, move || store::parts_in(&database, &scope, &batch)).await?
    };
    let earlier = match job.refresh {
        true => {
            let (database, scope) = (run.database.clone(), run.scope.clone());
            let (playlist, part, batch) = (job.playlist.clone(), job.part, job.batch.clone());
            blocking(run, move || {
                store::earlier_parts(&database, &scope, &playlist, part, &batch)
            })
            .await?
        }
        false => Vec::new(),
    };
    // the other parts still waiting, and an earlier import's playlists the listener still has
    let (waiting, earlier) = this
        .update(cx, |this, cx| {
            let waiting: Vec<Job> = this
                .jobs
                .iter()
                .filter(|held| held.batch == job.batch && held.id != job.id)
                .filter(|held| held.phase == Phase::Retrieving)
                .cloned()
                .collect();
            let library = this.library.read(cx);
            let earlier: Vec<(u32, String)> = earlier
                .into_iter()
                .filter(|(_, playlist)| library.playlist(&ItemId::provider(playlist)).is_some())
                .collect();
            (waiting, earlier)
        })
        .map_err(|_| Halt::Gone)?;
    let added = further_parts(job, ranges.len() as u32, &known, &earlier, || {
        run.feature.mint_id()
    });
    let found: HashSet<String> = added.iter().map(|part| part.id.clone()).collect();
    let mut entries = read.entries;
    let mut parts = Vec::with_capacity(1 + waiting.len() + added.len());
    for mut part in std::iter::once(job.clone()).chain(waiting).chain(added) {
        part.expected = read.expected;
        part.completeness = completeness;
        part.phase = Phase::Matching;
        let range = ranges
            .get(part.part as usize - 1)
            .cloned()
            .unwrap_or_default();
        let taken: Vec<(SourceRecording, Option<Track>)> = entries
            .extract_if(.., |(recording, _)| range.contains(&recording.position))
            .collect();
        let held = part_entries(&part, taken, run).await?;
        parts.push((part, held));
    }
    // a waiting part the listener stopped meanwhile is left stopped, and only the parts saved
    // go on
    let saved: HashSet<String> = {
        let (database, scope, saved) = (run.database.clone(), run.scope.clone(), parts.clone());
        blocking(run, move || store::save_parts(&database, &scope, &saved))
            .await?
            .into_iter()
            .collect()
    };
    run.progressed.store(true, Ordering::Relaxed);
    let mut parts = parts.into_iter();
    let (own, entries) = parts.next().ok_or(Halt::Retry)?;
    *job = own;
    let others: Vec<(Job, bool)> = parts
        .filter(|(part, _)| saved.contains(&part.id))
        .map(|(part, _)| {
            let fresh = found.contains(&part.id);
            (part, fresh)
        })
        .collect();
    if !others.is_empty() {
        this.update(cx, |this, cx| this.add_parts(others, cx))
            .map_err(|_| Halt::Gone)?;
    }
    if entries.is_empty() {
        return Err(Halt::Fail(Failure::Empty));
    }
    // the app's copy moves past the read with the disk's, so a run that fails before matching
    // reports anything goes again from the entries kept rather than reading the list again
    publish(job, &entries, this, cx)?;
    Ok(entries)
}

/// The entries of one part of a list read, as `taken` holds them in source order: those that
/// repeat an earlier entry of the part are marked, and so are the songs an earlier import of
/// the list put into the part's playlist.
async fn part_entries(
    part: &Job,
    taken: Vec<(SourceRecording, Option<Track>)>,
    run: &Run,
) -> std::result::Result<Vec<Entry>, Halt> {
    let mut entries: Vec<Entry> = taken
        .into_iter()
        .map(|(original, pick)| Entry::pending(original, pick))
        .collect();
    let occurrences = plan::occurrences(entries.iter().map(|entry| {
        let id = entry.pick.as_ref().and_then(|track| track.id.as_ref());
        (entry.position, id.map(|id| key(run, id)))
    }));
    for (entry, (_, occurrence)) in entries.iter_mut().zip(occurrences) {
        if let plan::Occurrence::Repeat { of } = occurrence {
            entry.outcome = EntryOutcome::Repeat { of };
        }
    }
    if !part.created {
        return Ok(entries);
    }
    // an update leaves out what an earlier import of this list put in, kept or taken out since
    let before = before(part, run).await?;
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
    {
        let Some(track) = &entry.pick else {
            continue;
        };
        // a song that only looks like one held is left for the matching that follows
        if track
            .id
            .as_ref()
            .is_some_and(|id| before.holds(track, &key(run, id)) == update::Held::Same)
        {
            entry.outcome = EntryOutcome::Earlier;
            entry.written = true;
        }
    }
    Ok(entries)
}

/// What earlier imports put into the playlist `job` fills, which only an update's playlist has.
async fn before(job: &Job, run: &Run) -> std::result::Result<update::Before, Halt> {
    if !job.created {
        return Ok(update::Before::default());
    }
    let (database, playlist, id) = (run.database.clone(), job.playlist.clone(), job.id.clone());
    let kept = blocking(run, move || store::kept_before(&database, &playlist, &id)).await?;
    Ok(update::Before::new(kept, |id| key(run, id)))
}

/// What `scope` imported of the list `kind` `id` before: the latest import that made a playlist
/// and ended, and the first playlist of one still under way. Neither when they cannot be read.
fn looked_back(
    database: &Database,
    scope: &str,
    kind: music::import::SourceKind,
    id: &str,
) -> Result<(Option<store::Earlier>, Option<String>)> {
    let looked = store::earlier(database, scope, kind, id)
        .and_then(|earlier| Ok((earlier, store::under_way(database, scope, kind, id)?)));
    Ok(looked
        .inspect_err(|error| log::warn!("imports: cannot look back: {error:#}"))
        .unwrap_or_default())
}

/// Whether the read of a list stopped before its end, as opposed to a whole read or a file some
/// of whose rows could not be brought in, which the card named before the import began.
fn cut_short(completeness: Completeness) -> bool {
    match completeness {
        Completeness::Partial { why, .. } => {
            !matches!(why, Shortfall::Rows { .. } | Shortfall::Unreadable)
        }
        Completeness::Whole | Completeness::Unknown => false,
    }
}

/// What a read that failed means for the job: a lost connection or a pacing service waits, a
/// list that is gone, private or too long fails, and anything else, a page Musicat could not
/// read or an error it does not know, is tried again a few times.
/// A read that came back partial with no rows is a read that failed, retried as one and in the
/// end reported as a list that could not be read, never as a list with no songs.
fn unread(count: u32, completeness: Completeness) -> std::result::Result<(), Halt> {
    match (count, completeness) {
        (0, Completeness::Partial { .. }) => Err(Halt::Retry),
        _ => Ok(()),
    }
}

fn read_halt(error: RetrieveError) -> Halt {
    match error {
        RetrieveError::RateLimited {
            retry_after: Some(after),
        } => Halt::Busy(after),
        RetrieveError::Offline | RetrieveError::RateLimited { .. } => Halt::Wait,
        RetrieveError::Changed => Halt::Retry,
        error => Halt::Fail(Failure::of(error)),
    }
}

/// The jobs for the parts of `first`'s import up to `total` that are not kept yet, as a read
/// found the list longer than the dialog thought. Each fills the playlist `earlier` names for
/// its part, as an update does, or a new one from `mint`.
fn further_parts(
    first: &Job,
    total: u32,
    known: &[u32],
    earlier: &[(u32, String)],
    mut mint: impl FnMut() -> String,
) -> Vec<Job> {
    let base = base_name(&first.name, first.part);
    (1..=total)
        .filter(|part| *part != first.part && !known.contains(part))
        .map(|part| {
            let update = earlier_playlist(earlier, part);
            Job {
                id: fresh_id(),
                refresh: update.is_some(),
                name: part_name(base, part),
                part,
                created: update.is_some(),
                create_sent: update.is_some(),
                playlist: update.unwrap_or_else(&mut mint),
                phase: Phase::Retrieving,
                failure: None,
                started_at: first.started_at - i64::from(first.part) + i64::from(part),
                counts: Counts::default(),
                revisit: false,
                stop_asked: false,
                ..first.clone()
            }
        })
        .collect()
}

/// Takes the jobs accepted while the saved ones were read into `loaded`: each may be in the read
/// or not yet, and one the listener stopped meanwhile stays stopped, even when the read holds it
/// as it was before. A job of an import still in `starting`, saved before the read or not, is
/// left out of it: it joins the queue through [`admit`] alone, once and in the order it was
/// accepted.
fn merge_loaded(loaded: &mut Vec<Job>, held: Vec<Job>, starting: &[Job]) {
    loaded.retain(|job| starting.iter().all(|saving| saving.batch != job.batch));
    for job in held {
        match loaded.iter_mut().find(|kept| kept.id == job.id) {
            Some(kept) => kept.stop_asked |= job.stop_asked,
            None => loaded.push(job),
        }
    }
}

/// The playlist `earlier` names for `part`.
fn earlier_playlist(earlier: &[(u32, String)], part: u32) -> Option<String> {
    earlier
        .iter()
        .find(|(held, _)| *held == part)
        .map(|(_, playlist)| playlist.clone())
}

impl Imports {
    /// Takes in the parts of an import a read gave entries to, saved already, each marked whether
    /// it was found only now: those still waiting take their place, those found only now join
    /// the queue, and a waiting part the listener stopped meanwhile stays out.
    fn add_parts(&mut self, parts: Vec<(Job, bool)>, cx: &mut Context<Self>) {
        for (part, fresh) in parts {
            match self.jobs.iter_mut().find(|held| held.id == part.id) {
                Some(held) => *held = part,
                None if fresh => self.jobs.push(part),
                None => {}
            }
        }
        cx.notify();
    }
}

/// Hands the entity the job's counts as they are now.
fn publish(
    job: &mut Job,
    entries: &[Entry],
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Halt> {
    job.counts = Counts::of(entries);
    this.update(cx, |this, cx| this.report(job, cx))
        .map_err(|_| Halt::Gone)
}

/// The id two copies of one song share in the account's playlists.
fn key(run: &Run, id: &TrackId) -> TrackId {
    let id = match &run.identity {
        Some(identity) => identity.recording(id),
        None => id.clone(),
    };
    id.membership_key().into_owned()
}

/// Runs a request on tokio and sorts its failure into what it means for the job.
async fn network<T: Send + 'static>(
    run: &Run,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> std::result::Result<T, Halt> {
    match join(run.io.spawn(work)).await {
        Ok(value) => Ok(value),
        Err(error) => {
            let text = format!("{error:#}");
            log::warn!("imports: {text}");
            if Gone::of(&error) {
                Err(Halt::Fail(Failure::Gone))
            } else if signed_out(&error) || trouble::offline(&text) {
                Err(Halt::Wait)
            } else if RefusedWrite::of(&error) {
                Err(Halt::Fail(Failure::Refused))
            } else {
                Err(Halt::Retry)
            }
        }
    }
}

/// Whether `error` is the account turning the request down until it signs in again, attached as
/// context, as a refusal of the API is, or as a cause further down.
fn signed_out(error: &anyhow::Error) -> bool {
    error.is::<SignInFailure>()
        || error
            .chain()
            .any(|cause| cause.downcast_ref::<SignInFailure>().is_some())
}

/// Runs a database step on a blocking thread and waits until it is on disk.
async fn blocking<T: Send + 'static>(
    run: &Run,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<T, Halt> {
    join(run.io.spawn_blocking(work)).await.map_err(|error| {
        log::warn!("imports: cannot save the import: {error:#}");
        Halt::Retry
    })
}

async fn save_job(run: &Run, job: &Job) -> std::result::Result<(), Halt> {
    let (database, scope, job) = (run.database.clone(), run.scope.clone(), job.clone());
    blocking(run, move || store::save_job(&database, &scope, &job)).await
}

/// Saves what changed about `entries` of `job`, which counts as progress for the run.
async fn save_entries(run: &Run, job: &Job, entries: &[Entry]) -> std::result::Result<(), Halt> {
    let (database, scope) = (run.database.clone(), run.scope.clone());
    let (id, entries) = (job.id.clone(), entries.to_vec());
    blocking(run, move || {
        store::save_entries(&database, &scope, &id, &entries)
    })
    .await?;
    run.progressed.store(true, Ordering::Relaxed);
    Ok(())
}

/// How a job's ending is reported: done only when every song it wanted went in, a plain note
/// when everything was read and some songs wait for the listener's review, and a warning when
/// rows could not be read, the read stopped short or the playlist filled.
fn ended_outcome(job: &Job) -> Outcome {
    let counts = job.counts;
    match (job.phase, job.completeness) {
        (Phase::Failed, _) => Outcome::Failed,
        (Phase::Stopped, _) => Outcome::Info,
        // a file's rows that could not be brought in are no part of the list left unread: the
        // card named them before the import began
        (
            _,
            Completeness::Partial {
                why: Shortfall::Rows { .. },
                ..
            },
        ) if counts.full == 0 => Outcome::Info,
        (_, Completeness::Partial { .. }) => Outcome::Warning,
        _ if counts.full > 0 => Outcome::Warning,
        _ if review::left_out(&counts) > 0 => Outcome::Info,
        _ => Outcome::Done,
    }
}

/// Whether `job` is an update that put in none of the list's `new` songs because there were
/// none, left nothing for the listener's review and read the whole list, so the playlist is
/// already up to date.
fn up_to_date(job: &Job, added: u32, new: u32) -> bool {
    let whole = match job.completeness {
        Completeness::Partial {
            why: Shortfall::Rows { .. },
            ..
        }
        | Completeness::Whole
        | Completeness::Unknown => true,
        Completeness::Partial { .. } => false,
    };
    job.refresh && whole && added == 0 && new == 0 && review::left_out(&job.counts) == 0
}

/// The toast that says how a job ended, counted as "N of M songs added".
fn ended_toast(job: &Job) -> Toast {
    let counts = job.counts;
    let outcome = ended_outcome(job);
    let songs = counts.entries - counts.repeats - counts.skipped;
    // an update counts only the songs it put in itself, not those carried over
    let carried = match job.refresh {
        true => counts.carried,
        false => 0,
    };
    let added = counts.written.saturating_sub(carried);
    let toast = match (job.phase, job.completeness) {
        (Phase::Failed, _) => {
            let toast = Toast::new(outcome, "toast-import-failed").name(job.name.clone());
            match job.failure {
                Some(failure) => toast.note(failure.note()),
                None => toast,
            }
        }
        (Phase::Stopped, _) => Toast::new(outcome, "toast-import-stopped")
            .count(counts.written as usize)
            .note("toast-import-stopped-note"),
        // an update with nothing to add and nothing to look at says so without counting, and
        // names only the list's repeats, which say why the playlist is shorter than the list
        _ if up_to_date(job, added, songs.saturating_sub(carried)) => {
            let toast = Toast::new(outcome, "toast-import-up-to-date");
            match counts.repeats {
                0 => toast,
                _ => toast.note("toast-import-up-to-date-repeats"),
            }
        }
        // a file read whole but for rows that could not be brought in is imported as its card
        // said: the count is of the file's songs, and its rows that could not be read and those
        // that point to a file on the computer are named apart, as the card names them
        (
            _,
            Completeness::Partial {
                why: Shortfall::Rows { unreadable, local },
                ..
            },
        ) => {
            let title = match job.refresh {
                true => "toast-import-updated",
                false => "toast-import-done",
            };
            Toast::new(outcome, title)
                .count(added as usize)
                .number("total", songs.saturating_sub(carried) as usize)
                .number("unreadable", unreadable as usize)
                .number("local", local as usize)
                .number("full", counts.full as usize)
                .note("toast-import-rows-note")
        }
        // a list read only in part whose songs read none could go in made no playlist, and says
        // so rather than that the list has no songs
        (_, completeness)
            if !job.created
                && counts.written + counts.wanted + counts.unresolved + counts.full == 0
                && cut_short(completeness) =>
        {
            Toast::new(outcome, "toast-import-partial-none")
                .name(job.name.clone())
                .number("unavailable", counts.unavailable as usize)
                .note("toast-import-partial-unavailable-note")
        }
        // a partial read is never presented as complete, even when the playlist also filled
        // rows of a file that could not be read are no songs, so the count stays the file's
        // songs, and the rows are named apart
        (
            _,
            Completeness::Partial {
                read,
                expected: Some(expected),
                why: Shortfall::Unreadable,
            },
        ) => Toast::new(outcome, "toast-import-partial")
            .count(added as usize)
            .number("total", songs.saturating_sub(carried) as usize)
            .number("unreadable", expected.saturating_sub(read) as usize)
            .number("full", counts.full as usize)
            .note("toast-import-unreadable-note"),
        (_, Completeness::Partial { expected, .. }) => {
            let full = counts.full > 0;
            let toast = Toast::new(outcome, "toast-import-partial")
                .number("full", counts.full as usize)
                .number("repeats", counts.repeats as usize);
            match expected {
                // the songs the whole list would have brought, as far as the read can tell
                Some(expected) => {
                    let total = expected
                        .saturating_sub(counts.repeats + counts.skipped)
                        .saturating_sub(carried)
                        .max(added);
                    let note = match (full, counts.repeats > 0) {
                        (true, _) => "toast-import-partial-full-note",
                        (false, true) => "toast-import-partial-repeats-note",
                        (false, false) => "toast-import-partial-note",
                    };
                    toast
                        .count(added as usize)
                        .number("total", total as usize)
                        .note(note)
                }
                // with no length to tell, the count is still of songs added, never of rows read
                None => toast.count(added as usize).note(match full {
                    true => "toast-import-partial-full-cut",
                    false => "toast-import-partial-cut",
                }),
            }
        }
        // a full playlist is said plainly, since trying again would not help
        _ if counts.full > 0 => Toast::new(outcome, "toast-import-full")
            .name(job.name.clone())
            .count(counts.full as usize)
            .note("toast-import-full-note"),
        _ if job.refresh => {
            let new = songs.saturating_sub(carried);
            let note = match added == new {
                true => "toast-import-updated-added",
                false => "toast-import-updated-some",
            };
            Toast::new(outcome, "toast-import-updated")
                .count(added as usize)
                .number("total", new as usize)
                .note(note)
        }
        _ => {
            let note = match (counts.written == songs, counts.repeats > 0) {
                (true, false) => "toast-import-added",
                (true, true) => "toast-import-added-repeats",
                (false, false) => "toast-import-some",
                (false, true) => "toast-import-some-repeats",
            };
            Toast::new(outcome, "toast-import-done")
                .count(counts.written as usize)
                .number("total", songs as usize)
                .number("repeats", counts.repeats as usize)
                .note(note)
        }
    };
    // every ending names the list's repeats, kept once, so no difference from the list's
    // length goes unexplained
    let toast = toast.number("repeats", counts.repeats as usize);
    // only an ending that leaves the listener something to do stays until dismissed
    let toast = match stays(job) {
        true => toast.lasting(),
        false => toast,
    };
    match job.created && job.phase != Phase::Failed {
        true => toast.open(
            "toast-open-playlist",
            Target::Playlist(ItemId::provider(&job.playlist).as_str().to_owned().into()),
        ),
        false => toast,
    }
}

/// Whether the toast that says how `job` ended stays until the listener dismisses it, which
/// only an ending that leaves something to do does: songs to review, a list read only in part,
/// a full playlist, or a failure that trying again later may get past. A stop, a complete
/// import and an update with nothing to review close by themselves.
fn stays(job: &Job) -> bool {
    let counts = &job.counts;
    match job.phase {
        Phase::Failed => job.failure.is_none_or(Failure::passing),
        Phase::Stopped => false,
        _ => {
            (job.created && review::left_out(counts) > 0)
                || counts.full > 0
                || !matches!(
                    job.completeness,
                    Completeness::Whole
                        | Completeness::Unknown
                        | Completeness::Partial {
                            why: Shortfall::Rows { .. },
                            ..
                        }
                )
        }
    }
}

/// Logs each row of a finished or stopped job that did not go into its playlist, with why, so a
/// playlist shorter than its list can be explained from the log alone. The row and the reason
/// are at info, which the log file keeps for `state::imports`; the song's title and artist only
/// at debug, so a log attached to a report names no songs unless asked to.
fn log_left_out(job: &Job, entries: &[Entry]) {
    for entry in entries.iter().filter(|entry| !entry.written) {
        let why = match entry.outcome {
            EntryOutcome::Repeat { of } => format!("it repeats row {}", of + 1),
            EntryOutcome::Ambiguous => "no song matched surely enough".to_owned(),
            EntryOutcome::Unresolved => "no song matched".to_owned(),
            EntryOutcome::Unavailable => "the source can no longer play it".to_owned(),
            EntryOutcome::Refused => "the account would not take it".to_owned(),
            EntryOutcome::Full => "the playlist was full".to_owned(),
            EntryOutcome::Skipped => "the listener skipped it".to_owned(),
            // a stopped import leaves the rest of the list undecided, which needs no line each
            EntryOutcome::Pending if job.phase == Phase::Stopped => continue,
            EntryOutcome::Pending => "it was never decided".to_owned(),
            EntryOutcome::Confident | EntryOutcome::Earlier => continue,
        };
        log::info!(
            "imports: {} left out row {}: {why}",
            job.id,
            entry.position + 1
        );
        log::debug!(
            "imports: {} row {} was \"{}\" by {}",
            job.id,
            entry.position + 1,
            entry.original.title,
            entry.original.primary().unwrap_or("no artist"),
        );
    }
}

/// The name of one playlist of a list split by position: the list's own for the first, and
/// "Name (2)" and so on for the rest.
fn part_name(name: &str, part: u32) -> String {
    match part {
        1 => name.to_owned(),
        part => format!("{name} ({part})"),
    }
}

/// The list's own name, given `name`, the name of its part `part`.
fn base_name(name: &str, part: u32) -> &str {
    match part {
        1 => name,
        part => name.strip_suffix(&format!(" ({part})")).unwrap_or(name),
    }
}

/// Seconds since the epoch.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// A new id for a job, unique enough for one account.
fn fresh_id() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("{stamp:x}-{:016x}", fastrand::u64(..))
}

/// Removes every import `scope` kept, for a sign-out that clears the account's data.
/// The admission of `scope` ends at once; the rows go when the returned closure runs.
pub(crate) fn forget(database: Database, scope: String) -> impl FnOnce() + Send + 'static {
    let purge = store::forget(database, scope);
    move || {
        if let Err(error) = purge.run() {
            log::warn!("imports: cannot forget an account's imports: {error:#}");
        }
    }
}

/// The pending Stops, whatever a panic elsewhere left them as.
fn lock(unkept: &Mutex<UnkeptStops>) -> std::sync::MutexGuard<'_, UnkeptStops> {
    unkept
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reopens the ended imports into `playlist` decided under a matcher older than `matcher`, ending
/// the runs of the jobs it reopened in `unkept`, and answers the ids of the jobs the reopening
/// committed with those of them read back. A read
/// that fails after the reopening committed still answers its ids, with no jobs, which the next
/// sign-in reads.
fn reopen_jobs(
    database: &storage::Database,
    scope: &store::Admitted,
    matcher: u32,
    playlist: &str,
    unkept: &Mutex<UnkeptStops>,
) -> Result<(Vec<String>, Vec<Job>)> {
    // the runs before end as the reopening commits, under the lock the save at quit holds, so
    // that save never writes a Stop of them over the run the reopening began
    let reopened = {
        let mut unkept = lock(unkept);
        let reopened = store::reopen(database, scope, matcher, playlist)?;
        unkept.reopened(reopened.iter().map(String::as_str));
        reopened
    };
    if reopened.is_empty() {
        return Ok((reopened, Vec::new()));
    }
    let jobs = match store::jobs(database, scope) {
        Ok(jobs) => jobs
            .into_iter()
            .filter(|job| reopened.contains(&job.id))
            .collect(),
        Err(error) => {
            log::warn!("imports: cannot read the reopened imports: {error:#}");
            Vec::new()
        }
    };
    Ok((reopened, jobs))
}

/// Carries on the import into `playlist` the listener stopped, as Continue import asks, ending
/// the run it was stopped in in `unkept` as the carrying on commits, and answers the job carried
/// on, read back in the same transaction, or `None` when the latest import into `playlist` is
/// not a stopped one.
fn resume_jobs(
    database: &storage::Database,
    scope: &store::Admitted,
    playlist: &str,
    unkept: &Mutex<UnkeptStops>,
) -> Result<Option<Job>> {
    // as in [`reopen_jobs`], under the lock the save at quit holds
    let mut unkept = lock(unkept);
    let resumed = store::resume(database, scope, playlist)?;
    unkept.reopened(resumed.iter().map(|job| job.id.as_str()));
    Ok(resumed)
}

#[cfg(test)]
mod tests {
    use music::import::SourceRecording;

    use super::*;

    fn song(id: &str, name: &str, seconds: u64) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            artists: "Coldplay".into(),
            duration: Duration::from_secs(seconds),
            playable: true,
            ..Track::default()
        }
    }

    #[test]
    fn an_update_leaves_a_song_that_only_looks_like_one_held_for_review() {
        let album = song("album", "Viva La Vida", 242);
        let before = update::Before::new(
            vec![update::Kept {
                original: SourceRecording::new(5, "Viva La Vida"),
                pick: album.clone(),
                written: true,
            }],
            TrackId::clone,
        );
        let mut taken = HashMap::new();
        // a new edit with the same name and nearly the same length is neither added nor dropped
        let edit = song("edit", "Viva La Vida", 240);
        let mut new = Entry::pending(SourceRecording::new(9, "Viva La Vida"), None);
        let pick = Candidate::song(edit.clone());
        settle(
            &mut new,
            Match::Confident { pick },
            &mut taken,
            &before,
            TrackId::clone,
        );
        assert_eq!(new.outcome, EntryOutcome::Ambiguous);
        assert!(!new.written);
        assert_eq!(new.pick.as_ref(), Some(&edit));
        assert_eq!(new.doubts, [Doubt::SameSongTaken]);
        assert!(taken.is_empty());
        // the very song the playlist holds is there already
        let mut again = Entry::pending(SourceRecording::new(10, "Viva La Vida"), None);
        let pick = Candidate::song(album);
        settle(
            &mut again,
            Match::Confident { pick },
            &mut taken,
            &before,
            TrackId::clone,
        );
        assert_eq!(again.outcome, EntryOutcome::Earlier);
        assert!(again.written);
        // and another song goes in
        let mut other = Entry::pending(SourceRecording::new(11, "Yellow"), None);
        let pick = Candidate::song(song("yellow", "Yellow", 269));
        settle(
            &mut other,
            Match::Confident { pick },
            &mut taken,
            &before,
            TrackId::clone,
        );
        assert_eq!(other.outcome, EntryOutcome::Confident);
    }

    fn entry(position: u32, outcome: EntryOutcome, written: bool) -> Entry {
        Entry {
            position,
            original: SourceRecording::new(position, "song"),
            outcome,
            pick: None,
            written,
            doubts: Vec::new(),
            alternatives: Vec::new(),
            matcher: None,
            looked: None,
        }
    }

    #[test]
    fn counts_keep_repeats_and_missing_songs_apart_from_what_went_in() {
        let entries = [
            entry(0, EntryOutcome::Confident, true),
            entry(1, EntryOutcome::Confident, false),
            entry(2, EntryOutcome::Repeat { of: 0 }, false),
            entry(3, EntryOutcome::Unavailable, false),
            entry(4, EntryOutcome::Refused, false),
            entry(5, EntryOutcome::Full, false),
        ];
        assert_eq!(
            Counts::of(&entries),
            Counts {
                entries: 6,
                written: 1,
                wanted: 2,
                carried: 0,
                unavailable: 1,
                repeats: 1,
                refused: 1,
                unresolved: 0,
                full: 1,
                skipped: 0,
            }
        );
    }

    #[test]
    fn a_file_names_each_song_once_and_takes_its_text_from_its_service() {
        let file = "#EXTINF:225,a-ha - Take On Me\n\
            https://music.youtube.com/watch?v=dQw4w9WgXcQ\n\
            https://youtu.be/dQw4w9WgXcQ\n\
            #EXTINF:200,Queen - Bohemian Rhapsody\n\
            C:\\Music\\Bohemian Rhapsody.mp3\n";
        let playlist = logic::import::m3u::read(file.as_bytes());
        let mut entries = file_entries(&playlist.entries);
        let outcomes: Vec<EntryOutcome> = entries.iter().map(|entry| entry.outcome).collect();
        assert_eq!(
            outcomes,
            [
                EntryOutcome::Pending,
                EntryOutcome::Repeat { of: 0 },
                EntryOutcome::Pending
            ]
        );
        let video = TrackId::outside(music::YOUTUBE, "dQw4w9WgXcQ");
        let found: HashMap<TrackId, Track> = [(
            video.clone(),
            Track {
                id: Some(video),
                name: "Never Gonna Give You Up".into(),
                artists: "Rick Astley".into(),
                playable: true,
                ..Track::default()
            },
        )]
        .into();
        looked_up(&mut entries[0], &found, TrackId::clone);
        assert_eq!(entries[0].outcome, EntryOutcome::Pending);
        let pick = entries[0].pick.clone().unwrap();
        assert_eq!(pick.name, "Never Gonna Give You Up");
        assert_eq!(pick.artists.to_string(), "Rick Astley");
        // updating from the same file after an earlier import put the song in, which the
        // listener may since have taken out, never puts it in again
        let before = update::Before::new(
            vec![update::Kept {
                original: playlist.entries[0].clone(),
                pick,
                written: true,
            }],
            TrackId::clone,
        );
        let mut again = entries[0].clone();
        before.carry(std::slice::from_mut(&mut again), MATCHER);
        assert_eq!(again.outcome, EntryOutcome::Earlier);
        assert!(again.written);
        // a song its service no longer has is unavailable, with nothing in its place
        let mut gone = file_entries(&playlist.entries[..1]).remove(0);
        looked_up(&mut gone, &HashMap::new(), TrackId::clone);
        assert_eq!(gone.outcome, EntryOutcome::Unavailable);
        assert!(gone.pick.is_none());
    }

    #[test]
    fn a_files_artwork_is_kept_only_from_a_services_cover_host() {
        let mut local = SourceRecording::new(0, "One");
        local.artwork = Some("file:///home/someone/cover.png".to_owned());
        let mut elsewhere = SourceRecording::new(1, "Two");
        elsewhere.artwork = Some("https://example.com/cover.png".to_owned());
        let mut cover = SourceRecording::new(2, "Three");
        cover.artwork = Some("https://i.scdn.co/image/ab67".to_owned());
        let entries = file_entries(&[local, elsewhere, cover]);
        let kept: Vec<bool> = entries
            .iter()
            .map(|entry| entry.original.artwork.is_some())
            .collect();
        assert_eq!(kept, [false, false, true]);
    }

    #[test]
    fn a_refusal_of_the_account_waits_for_sign_in_also_as_context() {
        let refused = anyhow::anyhow!("401")
            .context(SignInFailure(music::SignInProblem::Credentials))
            .context("cannot write the playlist");
        assert!(signed_out(&refused));
        assert!(!signed_out(&anyhow::anyhow!("500")));
    }

    #[test]
    fn a_split_list_names_every_part_after_the_first() {
        assert_eq!(part_name("Road trip", 1), "Road trip");
        assert_eq!(part_name("Road trip", 3), "Road trip (3)");
        assert_eq!(base_name("Road trip (3)", 3), "Road trip");
        assert_eq!(base_name("Road trip (3)", 1), "Road trip (3)");
    }

    fn job(part: u32, playlist: &str) -> Job {
        Job {
            id: format!("job-{part}"),
            batch: "batch".to_owned(),
            refresh: false,
            source: SourceRef {
                kind: music::import::SourceKind::YouTubeMusic,
                list: music::import::ListKind::Playlist,
                id: "PLroad".to_owned(),
                region: None,
            },
            name: part_name("Road trip", part),
            artwork: None,
            expected: None,
            completeness: Completeness::Unknown,
            part,
            playlist: playlist.to_owned(),
            created: false,
            create_sent: false,
            phase: Phase::Retrieving,
            failure: None,
            started_at: 100 + i64::from(part) - 1,
            counts: Counts::default(),
            revisit: false,
            stop_asked: false,
        }
    }

    #[test]
    fn a_stop_never_leaves_a_playlist_the_job_may_have_made_unrecorded() {
        // a list not read yet has sent no create, so Stop ends it at once
        let mut waiting = job(1, "one");
        assert!(!settles_on_stop(&waiting));
        // nor has one past the read that waits on a lookup, which a read-back while offline
        // would otherwise keep as made
        waiting.phase = Phase::Matching;
        assert!(!settles_on_stop(&waiting));
        // once a create may have gone out with its answer lost, a run settles it
        waiting.create_sent = true;
        assert!(settles_on_stop(&waiting));
        waiting.created = true;
        assert!(!settles_on_stop(&waiting));
        // and that run keeps the playlist unless the account says it does not have it
        assert!(made_on_stop(Ok(())));
        assert!(made_on_stop(Err(Halt::Wait)));
        assert!(made_on_stop(Err(Halt::Retry)));
        assert!(!made_on_stop(Err(Halt::Fail(Failure::Gone))));
    }

    #[test]
    fn an_import_being_saved_waits_only_behind_one_under_way() {
        let behind = |jobs: &[Job], starting: &[Job]| -> Vec<(String, bool)> {
            in_line(jobs, starting)
                .map(|(_, job, behind)| (job.playlist.clone(), behind))
                .collect()
        };
        // accepted with nothing under way, it is about to start, so it neither waits nor pauses
        let fresh = [job(1, "fresh")];
        assert_eq!(behind(&[], &fresh), [("fresh".to_owned(), false)]);
        let (_, first, waits) = in_line(&[], &fresh).next().unwrap();
        assert!(!first.progress(waits, false).waiting);
        // its later parts wait for the first
        let parts = [job(1, "one"), job(2, "two")];
        assert_eq!(
            behind(&[], &parts),
            [("one".to_owned(), false), ("two".to_owned(), true)]
        );
        // accepted while another runs, it waits for that one, saved or not
        let mut running = job(1, "running");
        running.id = "running".to_owned();
        let running = [running];
        assert_eq!(
            behind(&running, &fresh),
            [("running".to_owned(), false), ("fresh".to_owned(), true)]
        );
    }

    #[test]
    fn imports_join_the_queue_in_the_order_they_were_accepted_whichever_save_ends_first() {
        let accepted = |batch: &str, playlist: &str| {
            let mut job = job(1, playlist);
            job.id = format!("{batch}-1");
            job.batch = batch.to_owned();
            job
        };
        let (first, second) = (accepted("a", "first"), accepted("b", "second"));
        let mut starting = vec![first.clone(), second.clone()];
        let mut saved = HashMap::new();
        let mut jobs = Vec::new();
        let ids = |jobs: &[Job]| -> Vec<String> { jobs.iter().map(|job| job.id.clone()).collect() };
        // the later import's save ends first: it still waits, as its line said
        saved.insert("b".to_owned(), vec![second.clone()]);
        admit(&mut starting, &mut saved, &mut jobs);
        assert!(jobs.is_empty());
        assert_eq!(ids(&starting), ["a-1", "b-1"]);
        // the earlier one's save ends: both join, the earlier one first
        saved.insert("a".to_owned(), vec![first.clone()]);
        admit(&mut starting, &mut saved, &mut jobs);
        assert_eq!(ids(&jobs), ["a-1", "b-1"]);
        assert!(starting.is_empty() && saved.is_empty());

        // an earlier import whose save failed no longer holds the one after it
        let mut starting = vec![first.clone(), second.clone()];
        let mut saved = HashMap::from([("b".to_owned(), vec![second])]);
        let mut jobs = Vec::new();
        admit(&mut starting, &mut saved, &mut jobs);
        assert!(jobs.is_empty());
        starting.retain(|job| job.batch != "a");
        admit(&mut starting, &mut saved, &mut jobs);
        assert_eq!(ids(&jobs), ["b-1"]);

        // a job a read of the saved jobs took on already keeps its place and is not added twice
        let mut starting = vec![first.clone()];
        let mut saved = HashMap::from([("a".to_owned(), vec![first.clone()])]);
        let mut jobs = vec![first];
        admit(&mut starting, &mut saved, &mut jobs);
        assert_eq!(ids(&jobs), ["a-1"]);
    }

    #[test]
    fn an_import_a_sign_in_reads_back_while_it_waits_its_turn_runs_once_after_the_one_before() {
        let accepted = |batch: &str| {
            let mut job = job(1, batch);
            job.id = format!("{batch}-1");
            job.batch = batch.to_owned();
            job
        };
        let (first, second) = (accepted("a"), accepted("b"));
        let ids = |jobs: &[Job]| -> Vec<String> { jobs.iter().map(|job| job.id.clone()).collect() };
        // A then B are accepted while the sign-in's read of the saved jobs is pending, and B's
        // save ends first: it waits behind A
        let mut starting = vec![first.clone(), second.clone()];
        let mut saved = HashMap::from([("b".to_owned(), vec![second.clone()])]);
        let mut jobs = Vec::new();
        admit(&mut starting, &mut saved, &mut jobs);
        assert!(jobs.is_empty());
        // the read finds B on disk, but leaves it to its admission rather than running it now
        let mut loaded = vec![second.clone()];
        merge_loaded(&mut loaded, std::mem::take(&mut jobs), &starting);
        jobs = loaded;
        assert!(jobs.is_empty(), "B must not run before A");
        // A's save ends: A, then B, each once
        saved.insert("a".to_owned(), vec![first]);
        admit(&mut starting, &mut saved, &mut jobs);
        assert_eq!(ids(&jobs), ["a-1", "b-1"]);
        // B finishing later is never brought back by an admission still waiting
        jobs.retain(|job| job.id != "b-1");
        admit(&mut starting, &mut saved, &mut jobs);
        assert_eq!(ids(&jobs), ["a-1"]);
        // a job of an import no longer being saved is taken from the read as before
        let mut loaded = vec![second];
        merge_loaded(&mut loaded, Vec::new(), &starting);
        assert_eq!(ids(&loaded), ["b-1"]);
    }

    #[test]
    fn continue_never_overtakes_an_import_accepted_into_the_same_playlist_or_before_it() {
        let page = ItemId::provider("stopped");
        // an update into the playlist accepted and still being saved hides Continue, as one
        // queued or running does; imports into other playlists do not
        let mut update = job(1, "stopped");
        update.id = "update-1".to_owned();
        update.batch = "update".to_owned();
        assert!(!review::importing(
            &[job(1, "other")],
            &[job(2, "elsewhere")],
            &page
        ));
        assert!(review::importing(&[], std::slice::from_ref(&update), &page));
        assert!(review::importing(std::slice::from_ref(&update), &[], &page));
        // a carried on import joins through the same admission, behind an import accepted
        // before it whose save has not ended
        let mut other = job(1, "other");
        other.id = "other-1".to_owned();
        other.batch = "other".to_owned();
        let mut carried = job(1, "stopped");
        carried.id = "carried-1".to_owned();
        carried.batch = "carried".to_owned();
        let mut starting = vec![other.clone(), carried.clone()];
        let mut saved = HashMap::from([("carried".to_owned(), vec![carried])]);
        let mut jobs = Vec::new();
        admit(&mut starting, &mut saved, &mut jobs);
        assert!(jobs.is_empty());
        saved.insert("other".to_owned(), vec![other]);
        admit(&mut starting, &mut saved, &mut jobs);
        let ids: Vec<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ids, ["other-1", "carried-1"]);
    }

    #[test]
    fn a_job_read_back_before_its_save_answered_counts_once_and_never_waits_for_itself() {
        let fresh = job(1, "fresh");
        // the read of the saved jobs took it on while its save had not answered yet
        let line: Vec<(String, bool)> =
            in_line(std::slice::from_ref(&fresh), std::slice::from_ref(&fresh))
                .map(|(_, job, behind)| (job.playlist.clone(), behind))
                .collect();
        assert_eq!(line, [("fresh".to_owned(), false)]);
        // a later part still being saved waits behind it once
        let later = job(2, "later");
        let line: Vec<(usize, String, bool)> =
            in_line(std::slice::from_ref(&fresh), &[fresh.clone(), later])
                .map(|(index, job, behind)| (index, job.playlist.clone(), behind))
                .collect();
        assert_eq!(
            line,
            [
                (0, "fresh".to_owned(), false),
                (1, "later".to_owned(), true)
            ]
        );
    }

    #[test]
    fn a_job_stopped_while_the_saved_ones_are_read_stays_stopped() {
        let mut loaded = vec![job(1, "one"), job(2, "two")];
        let mut stopped = job(2, "two");
        stopped.stop_asked = true;
        merge_loaded(&mut loaded, vec![stopped, job(3, "three")], &[]);
        let asked: Vec<(u32, bool)> = loaded
            .iter()
            .map(|job| (job.part, job.stop_asked))
            .collect();
        assert_eq!(asked, [(1, false), (2, true), (3, false)]);
    }

    #[test]
    fn progress_shows_no_numbers_while_reading_then_songs_added_of_the_whole_list() {
        let mut job = job(1, "one");
        job.counts = Counts {
            entries: 12,
            written: 3,
            wanted: 9,
            ..Counts::default()
        };
        assert_eq!(job.progress(false, false).total, 0);
        job.phase = Phase::Matching;
        let progress = job.progress(true, false);
        assert_eq!((progress.written, progress.total), (3, 12));
        assert!(progress.waiting);
    }

    #[test]
    fn an_update_of_a_list_found_longer_fills_each_parts_own_playlist() {
        let mut first = job(1, "one");
        first.refresh = true;
        first.created = true;
        let earlier = [(1, "one".to_owned()), (2, "two".to_owned())];
        let mut minted = 0;
        // part 2 was kept already; parts 3 and 4 are new
        let added = further_parts(&first, 4, &[1, 2], &earlier, || {
            minted += 1;
            format!("minted-{minted}")
        });
        let parts: Vec<(u32, &str, bool)> = added
            .iter()
            .map(|job| (job.part, job.playlist.as_str(), job.created))
            .collect();
        assert_eq!(parts, [(3, "minted-1", false), (4, "minted-2", false)]);
        assert!(added.iter().all(|job| job.batch == "batch" && !job.refresh));
        assert_eq!(added[0].name, "Road trip (3)");
        assert_eq!(added[1].started_at, 103);

        // with only its first part kept, an update fills the earlier second playlist again
        let added = further_parts(&first, 2, &[1], &earlier, || unreachable!());
        assert_eq!(added[0].playlist, "two");
        assert!(added[0].created && added[0].refresh);
        // a new import mints every playlist
        let added = further_parts(&job(1, "one"), 2, &[1], &[], || "fresh".to_owned());
        assert_eq!(added[0].playlist, "fresh");
        assert!(!added[0].created);
    }

    #[test]
    fn a_service_that_asks_for_a_wait_is_left_alone_that_long() {
        let busy = |seconds| Ended::Busy {
            after: Duration::from_secs(seconds),
            progressed: false,
        };
        assert_eq!(
            read_halt(RetrieveError::RateLimited {
                retry_after: Some(Duration::from_secs(90))
            }),
            Halt::Busy(Duration::from_secs(90))
        );
        let mut retries = Retries::default();
        assert_eq!(
            retries.after(busy(90), false, true),
            Next::Wait {
                delay: Duration::from_secs(90)
            }
        );
        // a wait shorter than the backoff takes the backoff, and a longer one than any wait
        // between runs is kept to the longest
        assert_eq!(
            retries.after(busy(1), false, true),
            Next::Wait {
                delay: RETRY_BACKOFF[1]
            }
        );
        assert_eq!(
            retries.after(busy(86_400), false, true),
            Next::Wait {
                delay: RETRY_BACKOFF[RETRY_BACKOFF.len() - 1]
            }
        );
        // it counts towards setting the job aside as any other wait while online
        assert_eq!(retries.waits, 3);
        assert_eq!(retries.after(busy(90), true, true), Next::Stop);
    }

    /// The pending Stops across reopenings: a Stop of an ended run is never saved over the run
    /// a committed reopening began (R2-1), a reopening that failed or reopened nothing lets no
    /// Stop go (N5, P2), and a Stop asked in the new run stays until its own save (P1).
    #[test]
    fn a_pending_stop_belongs_to_the_run_it_was_asked_in() {
        let scope = store::admit("youtube:one");
        let jobs = |unkept: &UnkeptStops| -> Vec<(String, u64)> {
            unkept
                .stops
                .iter()
                .map(|stop| (stop.job.clone(), stop.run))
                .collect()
        };
        // R2-1: the Stop save fails, the run completes, Try again reopens it, the app quits
        let mut unkept = UnkeptStops::default();
        unkept.hold(scope.clone(), "a".to_owned());
        unkept.hold(scope.clone(), "b".to_owned());
        unkept.reopened(["a"]);
        assert_eq!(jobs(&unkept), vec![("b".to_owned(), 0)]);
        // N5 and P2: both saves failed and the job is still under way on disk, so the reopening
        // of its playlist fails or reopens nothing, and the Stop stays for the save at quit
        let mut unkept = UnkeptStops::default();
        unkept.hold(scope.clone(), "a".to_owned());
        unkept.reopened(std::iter::empty());
        unkept.reopened(["other"]);
        assert_eq!(jobs(&unkept), vec![("a".to_owned(), 0)]);
        // P1: a Stop asked in the reopened run stays until its own save, which an older run's
        // save never stands in for
        let mut unkept = UnkeptStops::default();
        let old = unkept.hold(scope.clone(), "a".to_owned());
        unkept.reopened(["a"]);
        let new = unkept.hold(scope.clone(), "a".to_owned());
        assert_eq!(new.run, 1);
        unkept.kept(&old);
        assert_eq!(jobs(&unkept), vec![("a".to_owned(), 1)]);
        // a Stop asked during the retry is saved at quit, and let go once its save succeeds
        unkept.kept(&new);
        assert!(unkept.stops.is_empty());
        // a second reopening ends the second run's Stop too
        unkept.hold(scope, "a".to_owned());
        unkept.reopened(["a"]);
        assert!(unkept.stops.is_empty());
    }

    #[test]
    fn continuing_a_stopped_import_is_a_new_run_that_an_older_stop_is_never_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let database = storage::Database::at(dir.path().join("state.sqlite"));
        let scope = store::admit("musicat:continue");
        let mut stopped = job(1, "playlist");
        stopped.id = "s".to_owned();
        stopped.created = true;
        stopped.phase = Phase::Stopped;
        store::save_job(&database, &scope, &stopped).unwrap();
        store::save_entries(
            &database,
            &scope,
            "s",
            &[entry(0, EntryOutcome::Pending, false)],
        )
        .unwrap();
        let unkept = Mutex::new(UnkeptStops::default());
        // the Stop's own save failed, so it waits for the save at quit
        lock(&unkept).hold(scope.clone(), "s".to_owned());
        // a playlist with nothing stopped carries nothing on and retires no Stop
        assert!(
            resume_jobs(&database, &scope, "elsewhere", &unkept)
                .unwrap()
                .is_none()
        );
        assert_eq!(lock(&unkept).stops.len(), 1);
        // Continue import starts a new run, which ends the Stop of the run before
        let resumed = resume_jobs(&database, &scope, "playlist", &unkept)
            .unwrap()
            .unwrap();
        assert_eq!(resumed.id, "s");
        assert_eq!(resumed.phase, Phase::Matching);
        assert!(!resumed.stop_asked && !resumed.revisit);
        assert!(
            lock(&unkept).stops.is_empty(),
            "quit must not stop the new run"
        );
        // a Stop pressed in the carried on run is kept for the save at quit
        let held = lock(&unkept).hold(scope, "s".to_owned());
        assert_eq!(held.run, 1);
        assert_eq!(lock(&unkept).stops, [held]);
    }

    #[test]
    fn only_a_stopped_import_offers_continue() {
        assert!(Phase::Stopped.continues());
        for phase in [
            Phase::Retrieving,
            Phase::Matching,
            Phase::Saving,
            Phase::Done,
            Phase::NeedsAttention,
            Phase::Failed,
        ] {
            assert!(!phase.continues(), "{phase:?}");
        }
        // and never both: Try again is for an import that ended unstopped
        assert!(!Phase::Stopped.reopens());
    }

    #[test]
    fn a_service_hold_outlasts_a_reconnect_a_sign_in_and_a_set_aside_run_for_its_job_only() {
        let now = Instant::now();
        let mut holds = Holds::default();
        holds.hold("yt:one", "a", Duration::from_secs(90), now);
        // whatever wakes the queue early, a sign-in again included, the held job waits out what
        // is left of the hold
        assert_eq!(
            holds.left("yt:one", "a", now),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            holds.left("yt:one", "a", now + Duration::from_secs(10)),
            Some(Duration::from_secs(80))
        );
        assert_eq!(
            holds.left("yt:one", "a", now + Duration::from_secs(90)),
            None
        );
        // another job, or the same job id of another account, is never held by it
        assert_eq!(holds.left("yt:one", "b", now), None);
        assert_eq!(holds.left("yt:two", "a", now), None);
        // a hold is capped at the longest wait between runs, and goes once it passed
        let longest = RETRY_BACKOFF[RETRY_BACKOFF.len() - 1];
        holds.hold("yt:one", "b", Duration::from_secs(86_400), now);
        assert_eq!(holds.left("yt:one", "b", now), Some(longest));
        holds.hold("yt:one", "c", Duration::from_secs(1), now + longest);
        assert_eq!(holds.0.len(), 1);
        // and as its job is taken off the list
        holds.release("yt:one", "c");
        assert!(holds.0.is_empty());
    }

    /// The queue goes strictly in order: a held set-aside job at the front holds every job
    /// behind it until its deadline and then runs first, Stop on it lets it go at once, and a job
    /// queued meanwhile starts only once the held job is off the list.
    #[test]
    fn a_held_job_at_the_front_holds_the_queue_until_its_deadline() {
        let now = Instant::now();
        let (held, behind) = (job(1, "one"), job(2, "two"));
        let mut holds = Holds::default();
        holds.hold("yt:one", &held.id, Duration::from_secs(90), now);
        // only the front job is ever asked about, so the one behind waits with it
        assert_eq!(
            holds.before("yt:one", &held, now + Duration::from_secs(30)),
            Some(Duration::from_secs(60))
        );
        // at its deadline the held job goes, first
        assert_eq!(
            holds.before("yt:one", &held, now + Duration::from_secs(90)),
            None
        );
        // Stop lets it go at once, to be settled
        let mut stopped = held.clone();
        stopped.stop_asked = true;
        holds.hold("yt:one", &held.id, Duration::from_secs(90), now);
        assert_eq!(holds.before("yt:one", &stopped, now), None);
        // once the held job is off the list, the job queued behind it starts
        holds.release("yt:one", &held.id);
        assert_eq!(holds.before("yt:one", &behind, now), None);
        assert_eq!(holds.before("yt:one", &held, now), None);
        // waits that passed go as soon as any is read
        holds.hold("yt:two", "old", Duration::from_secs(1), now);
        assert_eq!(
            holds.left("yt:one", "x", now + Duration::from_secs(2)),
            None
        );
        assert!(holds.0.is_empty());
    }

    #[test]
    fn only_an_import_that_ended_unstopped_offers_try_again() {
        let reopens = |phase: Phase| phase.reopens();
        assert!(reopens(Phase::Done));
        assert!(reopens(Phase::NeedsAttention));
        // a stopped import is never reopened, so its section offers no Try again
        assert!(!reopens(Phase::Stopped));
        for phase in [
            Phase::Retrieving,
            Phase::Matching,
            Phase::Saving,
            Phase::Failed,
        ] {
            assert!(!reopens(phase), "{phase:?}");
        }
    }

    #[test]
    fn a_stop_pressed_while_a_run_fails_ends_the_job_rather_than_waiting() {
        let mut retries = Retries::default();
        let failed = Ended::Wait {
            counted: true,
            progressed: false,
        };
        let offline = Ended::Wait {
            counted: false,
            progressed: false,
        };
        assert_eq!(retries.after(failed, true, true), Next::Stop);
        assert_eq!(retries.after(offline, true, true), Next::Stop);
        assert_eq!(retries, Retries::default());
        assert!(matches!(
            retries.after(failed, false, true),
            Next::Wait { .. }
        ));
        // a run that finished before it saw the stop is over as it is
        assert_eq!(retries.after(Ended::Over, true, true), Next::Finish);
        assert_eq!(retries.after(Ended::Gone, true, true), Next::Nothing);
    }

    #[test]
    fn waits_that_get_nowhere_while_online_set_the_job_aside() {
        let wait = |progressed| Ended::Wait {
            counted: false,
            progressed,
        };
        let mut retries = Retries::default();
        for _ in 0..WAITS - 1 {
            assert!(matches!(
                retries.after(wait(false), false, true),
                Next::Wait { .. }
            ));
        }
        // waits while offline never count: no import can run without a connection
        for _ in 0..WAITS * 2 {
            assert!(matches!(
                retries.after(wait(false), false, false),
                Next::Wait { .. }
            ));
        }
        assert_eq!(retries.waits, WAITS - 1);
        assert_eq!(retries.after(wait(false), false, true), Next::SetAside);
        assert_eq!(retries, Retries::default());
        // a wait after a run that got somewhere starts the count again
        for _ in 0..WAITS * 3 {
            assert!(matches!(
                retries.after(wait(true), false, true),
                Next::Wait { .. }
            ));
        }
        assert_eq!(retries.waits, 1);
        // and a failure counted on its own does not add to the waits
        assert!(matches!(
            retries.after(
                Ended::Wait {
                    counted: true,
                    progressed: false
                },
                false,
                true
            ),
            Next::Wait { .. }
        ));
        assert_eq!(retries.waits, 1);
    }

    #[test]
    fn a_run_that_saved_progress_starts_the_retry_count_again() {
        let failed = |progressed| Ended::Wait {
            counted: true,
            progressed,
        };
        let mut retries = Retries::default();
        for _ in 0..TRIES - 1 {
            assert!(matches!(
                retries.after(failed(false), false, true),
                Next::Wait { .. }
            ));
        }
        assert_eq!(retries.tries, TRIES - 1);
        // one more without progress would give up; with progress the count starts over
        assert!(matches!(
            retries.after(failed(true), false, true),
            Next::Wait { .. }
        ));
        assert_eq!(
            retries,
            Retries {
                attempt: 1,
                tries: 1,
                waits: 0,
            }
        );
        // many hiccups apart from each other never add up
        for _ in 0..TRIES * 3 {
            assert!(matches!(
                retries.after(failed(true), false, true),
                Next::Wait { .. }
            ));
        }
        for _ in 0..TRIES - 2 {
            assert!(matches!(
                retries.after(failed(false), false, true),
                Next::Wait { .. }
            ));
        }
        assert_eq!(retries.after(failed(false), false, true), Next::GiveUp);
        // a lost connection never counts toward giving up
        let mut retries = Retries::default();
        for _ in 0..TRIES * 2 {
            let offline = Ended::Wait {
                counted: false,
                progressed: false,
            };
            assert!(matches!(
                retries.after(offline, false, false),
                Next::Wait { .. }
            ));
        }
    }

    #[test]
    fn a_read_error_fails_the_import_only_when_the_list_is_gone() {
        assert_eq!(read_halt(RetrieveError::Changed), Halt::Retry);
        assert_eq!(read_halt(RetrieveError::Offline), Halt::Wait);
        assert_eq!(
            read_halt(RetrieveError::RateLimited { retry_after: None }),
            Halt::Wait
        );
        assert_eq!(
            read_halt(RetrieveError::NotFound),
            Halt::Fail(Failure::Unavailable)
        );
        assert_eq!(
            read_halt(RetrieveError::Private),
            Halt::Fail(Failure::Unavailable)
        );
    }

    #[test]
    fn a_partial_read_with_no_rows_is_a_failed_read_and_not_an_empty_list() {
        // an empty first page that names another: the reader says it stopped short
        let cut = plan::completeness(None, 0, Some(Shortfall::PageFailed));
        assert_eq!(unread(0, cut), Err(Halt::Retry));
        // a list stated to hold songs of which none came back
        let short = plan::completeness(Some(50), 0, None);
        assert_eq!(unread(0, short), Err(Halt::Retry));
        // a list that holds nothing, or a partial read with rows, goes on
        assert_eq!(unread(0, plan::completeness(Some(0), 0, None)), Ok(()));
        assert_eq!(unread(0, plan::completeness(None, 0, None)), Ok(()));
        let some = plan::completeness(Some(50), 3, Some(Shortfall::PageFailed));
        assert_eq!(unread(3, some), Ok(()));
    }

    #[test]
    fn an_update_counts_only_the_songs_it_put_in_itself() {
        let entries = [
            entry(0, EntryOutcome::Earlier, true),
            entry(1, EntryOutcome::Earlier, true),
            entry(2, EntryOutcome::Confident, true),
            entry(3, EntryOutcome::Unresolved, false),
        ];
        let mut update = job(1, "one");
        update.refresh = true;
        update.created = true;
        update.phase = Phase::NeedsAttention;
        update.counts = Counts::of(&entries);
        assert_eq!(update.counts.carried, 2);
        assert_eq!(update.counts.written, 3);
        let toast = ended_toast(&update);
        assert_eq!(toast.key.as_ref(), "toast-import-updated");
        assert_eq!(toast.count, Some(1));
        assert!(toast.numbers.contains(&("total", 2)));
        assert_eq!(
            toast.note.as_ref().map(|note| note.as_ref()),
            Some("toast-import-updated-some")
        );
        // a new import of the same songs says how many it added
        update.refresh = false;
        assert_eq!(ended_toast(&update).key.as_ref(), "toast-import-done");
    }

    #[test]
    fn an_update_with_nothing_new_says_the_playlist_is_up_to_date() {
        let entries = [
            entry(0, EntryOutcome::Earlier, true),
            entry(1, EntryOutcome::Earlier, true),
        ];
        let mut update = job(1, "one");
        update.refresh = true;
        update.created = true;
        update.phase = Phase::Done;
        update.counts = Counts::of(&entries);
        assert_eq!(ended_toast(&update).key.as_ref(), "toast-import-up-to-date");
        // a file whose unreadable rows the card named is still up to date
        update.completeness = Completeness::Partial {
            read: 2,
            expected: Some(4),
            why: Shortfall::Rows {
                unreadable: 1,
                local: 1,
            },
        };
        assert_eq!(ended_toast(&update).key.as_ref(), "toast-import-up-to-date");
        // a song left for review keeps the counts
        let mut doubt = update.clone();
        doubt.counts = Counts::of(&[
            entry(0, EntryOutcome::Earlier, true),
            entry(1, EntryOutcome::Earlier, true),
            entry(2, EntryOutcome::Unresolved, false),
        ]);
        assert_ne!(ended_toast(&doubt).key.as_ref(), "toast-import-up-to-date");
        // a new import of the same songs says how many it added
        update.refresh = false;
        assert_ne!(ended_toast(&update).key.as_ref(), "toast-import-up-to-date");
    }

    #[test]
    fn only_an_ending_with_something_to_do_stays_until_dismissed() {
        let mut ended = job(1, "one");
        ended.created = true;
        ended.phase = Phase::Done;
        ended.completeness = Completeness::Whole;
        ended.counts.entries = 3;
        ended.counts.written = 3;
        // a complete import closes by itself, a fresh one or an update alike
        assert!(!stays(&ended));
        ended.refresh = true;
        assert!(!stays(&ended));
        // an update with songs to review stays
        ended.counts.unresolved = 1;
        assert!(stays(&ended));
        ended.refresh = false;
        assert!(stays(&ended));
        // a stop closes by itself, even with songs left for the listener
        ended.phase = Phase::Stopped;
        assert!(!stays(&ended));
        ended.phase = Phase::Done;
        ended.counts.unresolved = 0;
        // a full playlist stays
        ended.counts.full = 2;
        assert!(stays(&ended));
        ended.counts.full = 0;
        // a list read only in part stays, a file whose unreadable rows the card named does not
        ended.completeness = Completeness::Partial {
            read: 3,
            expected: Some(10),
            why: Shortfall::PageFailed,
        };
        assert!(stays(&ended));
        ended.completeness = Completeness::Partial {
            read: 3,
            expected: None,
            why: Shortfall::Rows {
                unreadable: 1,
                local: 0,
            },
        };
        assert!(!stays(&ended));
        // a failure stays only while trying again later may get past it
        ended.phase = Phase::Failed;
        ended.failure = Some(Failure::Busy);
        assert!(stays(&ended));
        ended.failure = Some(Failure::Changed);
        assert!(stays(&ended));
        ended.failure = Some(Failure::Gone);
        assert!(!stays(&ended));
        ended.failure = Some(Failure::Unavailable);
        assert!(!stays(&ended));
        // and the toast follows the rule
        ended.failure = Some(Failure::Busy);
        assert!(ended_toast(&ended).is_lasting());
        ended.phase = Phase::Stopped;
        assert!(!ended_toast(&ended).is_lasting());
    }

    #[test]
    fn a_read_cut_short_with_no_stated_length_is_reported_partial() {
        let mut cut = job(1, "one");
        cut.phase = Phase::Done;
        cut.counts.written = 180;
        cut.completeness =
            plan::completeness(None, 200, Some(music::import::Shortfall::PageFailed));
        let toast = ended_toast(&cut);
        assert_eq!(toast.key.as_ref(), "toast-import-partial");
        assert_eq!(toast.count, Some(180));
        assert_eq!(
            toast.note.as_ref().map(|note| note.as_ref()),
            Some("toast-import-partial-cut")
        );
    }

    #[test]
    fn a_partial_read_whose_songs_are_all_unavailable_is_not_an_empty_list() {
        let cut = plan::completeness(Some(50), 3, Some(Shortfall::PageFailed));
        assert!(cut_short(cut));
        assert!(!cut_short(Completeness::Whole));
        assert!(!cut_short(Completeness::Unknown));
        let rows = Shortfall::Rows {
            unreadable: 2,
            local: 0,
        };
        assert!(!cut_short(plan::completeness(None, 3, Some(rows))));
        // the writer makes no playlist, and the job ends needing attention rather than failed
        let mut part = job(1, "one");
        part.created = false;
        part.phase = Phase::NeedsAttention;
        part.completeness = cut;
        part.counts = Counts {
            entries: 3,
            unavailable: 3,
            ..Counts::default()
        };
        let toast = ended_toast(&part);
        assert_eq!(toast.key.as_ref(), "toast-import-partial-none");
        assert_eq!(ended_outcome(&part), Outcome::Warning);
        assert!(toast.action.is_none());
        let note = note_text(&toast);
        assert!(note.contains("None of the 3 songs"), "{note}");
        assert!(note.contains("only part of the list"), "{note}");
        assert!(!note.contains("no songs"), "{note}");
    }

    #[test]
    fn a_partial_read_that_filled_the_playlist_says_both() {
        let mut update = job(1, "one");
        update.refresh = true;
        update.phase = Phase::Done;
        update.counts.full = 3;
        update.completeness =
            plan::completeness(Some(500), 200, Some(music::import::Shortfall::PageFailed));
        let toast = ended_toast(&update);
        assert_eq!(toast.key.as_ref(), "toast-import-partial");
        // the count is of songs added, never of rows read
        assert_eq!(toast.count, Some(0));
        assert!(toast.numbers.contains(&("total", 500)));
        assert!(toast.numbers.contains(&("full", 3)));
        assert_eq!(
            toast.note.as_ref().map(|note| note.as_ref()),
            Some("toast-import-partial-full-note")
        );
        update.completeness =
            plan::completeness(None, 200, Some(music::import::Shortfall::PageFailed));
        assert_eq!(
            ended_toast(&update).note.as_ref().map(|note| note.as_ref()),
            Some("toast-import-partial-full-cut")
        );
        // a whole read that filled the playlist still says it is full
        update.completeness = Completeness::Whole;
        assert_eq!(ended_toast(&update).key.as_ref(), "toast-import-full");
    }

    /// The note of `toast` in English, as the toast strip would draw it.
    fn note_text(toast: &Toast) -> String {
        let mut args = i18n::FluentArgs::new();
        if let Some(count) = toast.count {
            args.set("count", count);
        }
        for (name, value) in &toast.numbers {
            args.set(*name, *value);
        }
        i18n::lookup(toast.note.as_deref().unwrap_or_default(), Some(&args)).to_string()
    }

    #[test]
    fn a_file_whose_every_readable_song_went_in_is_imported_as_its_card_said() {
        let mut ended = job(1, "one");
        ended.created = true;
        ended.phase = Phase::NeedsAttention;
        ended.completeness = Completeness::Partial {
            read: 1,
            expected: Some(3),
            why: music::import::Shortfall::Rows {
                unreadable: 1,
                local: 1,
            },
        };
        ended.counts.entries = 1;
        ended.counts.wanted = 1;
        ended.counts.written = 1;
        let toast = ended_toast(&ended);
        assert_eq!(toast.outcome, Outcome::Info);
        assert_eq!(toast.key.as_ref(), "toast-import-done");
        assert_eq!(
            note_text(&toast),
            "1 of 1 song added · 1 row couldn't be read · 1 points to a file on this computer"
        );
    }

    #[test]
    fn every_ending_names_the_repeats_kept_once() {
        let mut ended = job(1, "one");
        ended.created = true;
        ended.phase = Phase::Done;
        ended.completeness = Completeness::Whole;
        ended.counts.entries = 182;
        ended.counts.repeats = 3;
        ended.counts.wanted = 179;
        ended.counts.written = 179;
        assert_eq!(
            note_text(&ended_toast(&ended)),
            "179 songs added · 3 repeats kept once"
        );
        // an update that found nothing new still says why the playlist is shorter than the list
        ended.refresh = true;
        ended.counts.carried = 179;
        assert_eq!(note_text(&ended_toast(&ended)), "3 repeats kept once");
        // and a read cut short says it too
        ended.refresh = false;
        ended.counts.carried = 0;
        ended.completeness =
            plan::completeness(None, 182, Some(music::import::Shortfall::PageFailed));
        assert_eq!(
            note_text(&ended_toast(&ended)),
            "179 songs added · 3 repeats kept once · Musicat reached only part of the list"
        );
    }

    #[test]
    fn an_ending_is_done_only_when_every_song_went_in() {
        let mut ended = job(1, "one");
        ended.created = true;
        ended.phase = Phase::Done;
        ended.completeness = Completeness::Whole;
        ended.counts.entries = 10;
        ended.counts.wanted = 10;
        ended.counts.written = 10;
        let toast = ended_toast(&ended);
        assert_eq!(toast.outcome, Outcome::Done);
        assert_eq!(toast.count, Some(10));
        assert!(toast.numbers.contains(&("total", 10)));
        assert_eq!(toast.note.as_deref(), Some("toast-import-added"));

        // everything was read and two songs wait for review: a plain note, "8 of 10 added"
        ended.counts.written = 8;
        ended.counts.unresolved = 2;
        let toast = ended_toast(&ended);
        assert_eq!(toast.outcome, Outcome::Info);
        assert_eq!(toast.key.as_ref(), "toast-import-done");
        assert_eq!(toast.count, Some(8));
        assert!(toast.numbers.contains(&("total", 10)));
        assert_eq!(toast.note.as_deref(), Some("toast-import-some"));

        // a repeat is counted once on both sides
        ended.counts.entries = 11;
        ended.counts.repeats = 1;
        let toast = ended_toast(&ended);
        assert!(toast.numbers.contains(&("total", 10)));
        assert_eq!(toast.note.as_deref(), Some("toast-import-some-repeats"));

        // a full playlist warns
        ended.counts.unresolved = 0;
        ended.counts.full = 2;
        assert_eq!(ended_outcome(&ended), Outcome::Warning);

        // so does a read that stopped short, and its count is of songs added, not rows read
        ended.counts.full = 0;
        ended.completeness =
            plan::completeness(Some(30), 11, Some(music::import::Shortfall::PageFailed));
        let toast = ended_toast(&ended);
        assert_eq!(toast.outcome, Outcome::Warning);
        assert_eq!(toast.key.as_ref(), "toast-import-partial");
        assert_eq!(toast.count, Some(8));
        assert!(toast.numbers.contains(&("total", 29)));
        assert_eq!(
            toast.note.as_deref(),
            Some("toast-import-partial-repeats-note")
        );

        // rows of a file that could not be read warn, and the count stays the file's songs
        ended.completeness = Completeness::Partial {
            read: 11,
            expected: Some(14),
            why: music::import::Shortfall::Unreadable,
        };
        let toast = ended_toast(&ended);
        assert_eq!(toast.outcome, Outcome::Warning);
        assert_eq!(toast.count, Some(8));
        assert!(toast.numbers.contains(&("total", 10)));
        assert!(toast.numbers.contains(&("unreadable", 3)));
        assert_eq!(toast.note.as_deref(), Some("toast-import-unreadable-note"));

        // a stop is told plainly, and a failure as one
        ended.completeness = Completeness::Whole;
        ended.phase = Phase::Stopped;
        assert_eq!(ended_outcome(&ended), Outcome::Info);
        ended.phase = Phase::Failed;
        assert_eq!(ended_outcome(&ended), Outcome::Failed);
    }

    #[test]
    fn a_song_a_full_playlist_left_out_stays_taken_on_resume() {
        let picked = |position, outcome, video: &str| Entry {
            pick: Some(Track {
                id: Some(TrackId::outside("youtube", video)),
                ..Track::default()
            }),
            ..entry(position, outcome, false)
        };
        let entries = [
            picked(0, EntryOutcome::Full, "one"),
            picked(1, EntryOutcome::Confident, "two"),
            picked(2, EntryOutcome::Ambiguous, "three"),
            picked(3, EntryOutcome::Full, "two"),
        ];
        let taken = taken_by(&entries, TrackId::clone);
        assert_eq!(taken.get(&TrackId::outside("youtube", "one")), Some(&0));
        assert_eq!(taken.get(&TrackId::outside("youtube", "two")), Some(&1));
        assert!(!taken.contains_key(&TrackId::outside("youtube", "three")));
    }
}
