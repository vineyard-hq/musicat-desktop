//! Playlists brought in from a link: the card the New playlist dialog shows for a pasted link,
//! and the import jobs that read a list, decide each entry and write the songs into a new
//! playlist of the account in short steps. Every step is written to the app's database before
//! the next one starts, so after a crash, a restart or the same account's next sign-in a job
//! carries on where it was, and a playlist or a song is never made twice.

mod file;
mod read;
mod review;
mod store;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures::{SinkExt as _, StreamExt as _};
use gpui::{App, AsyncApp, Context, Entity, Task, WeakEntity};
use logic::matching::{
    Candidate, Doubt, Import, Lookup, MATCHER, Outcome as Match, Policy, Verdict,
};
use music::features::{GuestCatalog, Placed, PlaylistImport, SongIdentity};
use music::import::{
    Availability, Completeness, Preview, RetrieveError, Source, SourceRecording, SourceRef, plan,
};
use music::{Gone, ItemId, RefusedWrite, SignInFailure, Track, TrackId, trouble};
use serde::{Deserialize, Serialize};
use storage::Database;

use crate::history::RETRY_BACKOFF;
use crate::match_catalog::MatchCatalog;
use crate::{
    Io, Library, Network, Outcome, Reconnected, Session, SessionEvent, Shelf, Target, Toast,
    Toasts, join,
};

pub use file::{FileFacts, FileFormat};
pub use read::Problem;
use read::Reach;
pub use review::{ReviewKey, Searched, Unresolved};

/// How many times in a row a job may fail for a reason other than a lost connection before it
/// gives up.
const TRIES: usize = 6;
/// How many recordings the matcher looks up at once. Their requests still queue on each host's
/// pace, so this bounds the work under way, not the rate.
const IN_FLIGHT: usize = 4;

/// What the dialog shows for the link being typed or pasted.
#[derive(Clone)]
pub enum Recognition {
    /// The list is being looked up.
    Reading,
    Found(Found),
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
    /// The playlist that earlier import made.
    earlier_playlist: Option<String>,
    /// What the card says of a chosen file, when the list is one.
    pub file: Option<Box<FileFacts>>,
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
    /// Songs in the playlist so far.
    pub written: u32,
    /// Songs the import means to put in, `0` while the list is still being read.
    pub total: u32,
    /// Waiting for a connection, or for the import before it.
    pub waiting: bool,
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
    /// The listener left it out on review. An update of the same list leaves it out again.
    Skipped,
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
}

/// What a job's entries add up to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    entries: u32,
    written: u32,
    /// Songs that go in, written or not.
    wanted: u32,
    unavailable: u32,
    repeats: u32,
    refused: u32,
    unresolved: u32,
    skipped: u32,
}

/// One import into one playlist.
#[derive(Clone, Debug)]
struct Job {
    id: String,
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
    phase: Phase,
    failure: Option<Failure>,
    started_at: i64,
    counts: Counts,
    /// Whether the job was reopened for entries an older matcher could not settle, which ends
    /// without a toast of its own.
    revisit: bool,
}

/// How a job's run ended.
enum Ended {
    /// It reached Done, NeedsAttention, Stopped or Failed.
    Over,
    /// It could not go on for now. It goes again later from where it got. `counted` is set
    /// for a failure that is not a lost connection, of which a job takes only [`TRIES`].
    Wait { counted: bool },
    /// The account went away under it.
    Gone,
}

/// What one run of a job needs, gathered on the app thread.
#[derive(Clone)]
struct Run {
    reach: Reach,
    feature: Arc<dyn PlaylistImport>,
    identity: Option<Arc<dyn SongIdentity>>,
    /// The catalogs the matcher searches, when the session has any.
    catalog: Option<Arc<MatchCatalog>>,
    database: Database,
    io: Io,
    scope: String,
    stop: Arc<AtomicBool>,
}

/// The imports of the signed-in account. One runs at a time; the rest wait their turn.
pub struct Imports {
    session: Entity<Session>,
    library: Entity<Library>,
    database: Database,
    io: Io,
    sources: Arc<[Arc<dyn Source>]>,
    /// The account the jobs belong to, while one that imports is signed in.
    scope: Option<String>,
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
    /// How many retries in a row the running job has waited for.
    attempt: usize,
    /// How many of those were for a failure other than a lost connection.
    tries: usize,
    preview_task: Option<Task<()>>,
    start_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
    run_task: Option<Task<()>>,
    retry_task: Option<Task<()>>,
    revisit_task: Option<Task<()>>,
    /// The songs a playlist's page offers for review, and the choices being applied to them.
    review: review::Review,
}

impl Imports {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        network: &Entity<Network>,
        database: Database,
        io: Io,
        sources: Vec<Arc<dyn Source>>,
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
        let mut imports = Self {
            session,
            library,
            database,
            io,
            sources: sources.into(),
            scope: None,
            jobs: Vec::new(),
            recognition: None,
            text: String::new(),
            file: None,
            stop: Arc::new(AtomicBool::new(false)),
            waiting: false,
            attempt: 0,
            tries: 0,
            preview_task: None,
            start_task: None,
            load_task: None,
            run_task: None,
            retry_task: None,
            revisit_task: None,
            review: review::Review::default(),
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

    /// Whether an import is under way, so a new one waits for it.
    pub fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// How far the import into `playlist` has got, while one is under way.
    pub fn progress(&self, playlist: &ItemId) -> Option<Progress> {
        let (index, job) = self
            .jobs
            .iter()
            .enumerate()
            .find(|(_, job)| job.created && ItemId::provider(&job.playlist) == *playlist)?;
        Some(Progress {
            written: job.counts.written,
            total: job.counts.wanted,
            waiting: index > 0 || self.waiting,
        })
    }

    /// Reads `text` for a link and looks up the list it names. Text that did not change since
    /// the last call is left alone.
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
        let named = match read::recognise(text, &self.sources) {
            Ok(named) => named,
            Err(problem) => {
                self.recognition = Some(Recognition::Problem(problem));
                cx.notify();
                return;
            }
        };
        let (Some(reach), Some(feature), Some(scope)) =
            (self.reach(cx), self.feature(cx), self.scope.clone())
        else {
            self.recognition = Some(Recognition::Problem(Problem::Unavailable));
            cx.notify();
            return;
        };
        self.recognition = Some(Recognition::Reading);
        let limit = feature.limit();
        let database = self.database.clone();
        let io = self.io.clone();
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            let previewed = io
                .spawn(async move { read::preview(named, &reach).await })
                .await
                .unwrap_or(Err(Problem::Offline));
            let found = match previewed {
                Ok((source, preview)) => {
                    let earlier = {
                        let (kind, id) = (source.kind, source.id.clone());
                        join(
                            io.spawn_blocking(move || store::earlier(&database, &scope, kind, &id)),
                        )
                        .await
                        .inspect_err(|error| log::warn!("imports: cannot look back: {error:#}"))
                        .ok()
                        .flatten()
                    };
                    let parts = preview
                        .expected
                        .map_or(1, |expected| plan::parts(expected, limit).len());
                    Ok((source, preview, parts, earlier))
                }
                Err(problem) => Err(problem),
            };
            this.update(cx, |this, cx| {
                this.preview_task = None;
                this.recognition = Some(match found {
                    Ok((source, preview, parts, earlier)) => {
                        // an earlier import counts only while its playlist is still there
                        let earlier = earlier.filter(|(playlist, _)| {
                            this.library
                                .read(cx)
                                .playlist(&ItemId::provider(playlist))
                                .is_some()
                        });
                        Recognition::Found(Found {
                            source,
                            preview,
                            parts,
                            earlier: earlier.as_ref().map(|(_, at)| *at),
                            earlier_playlist: earlier.map(|(playlist, _)| playlist),
                            file: None,
                        })
                    }
                    Err(problem) => Recognition::Problem(problem),
                });
                cx.notify();
            })
            .ok();
        }));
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
            let earlier = store::earlier(&database, &scope, chosen.source.kind, &chosen.source.id)
                .inspect_err(|error| log::warn!("imports: cannot look back: {error:#}"))
                .ok()
                .flatten();
            Ok(Ok((chosen, earlier)))
        });
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            let read = join(read).await.unwrap_or(Err(Problem::FileUnreadable));
            this.update(cx, |this, cx| {
                this.preview_task = None;
                this.recognition = Some(match read {
                    Ok((chosen, earlier)) => {
                        let earlier = earlier.filter(|(playlist, _)| {
                            this.library
                                .read(cx)
                                .playlist(&ItemId::provider(playlist))
                                .is_some()
                        });
                        let rows = chosen.entries.len() as u32;
                        this.file = Some(ChosenFile {
                            entries: Arc::new(chosen.entries),
                            completeness: chosen.completeness,
                        });
                        Recognition::Found(Found {
                            source: chosen.source,
                            preview: chosen.preview,
                            parts: plan::parts(rows, limit).len(),
                            earlier: earlier.as_ref().map(|(_, at)| *at),
                            earlier_playlist: earlier.map(|(playlist, _)| playlist),
                            file: Some(Box::new(chosen.facts)),
                        })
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
        let queued = self.busy();
        let started_at = now();
        let file = self.file.clone();
        let jobs: Vec<Job> = (1..=found.parts.max(1) as u32)
            .map(|part| {
                let update = match (how, part, &found.earlier_playlist) {
                    (Start::Update, 1, Some(playlist)) => Some(playlist.clone()),
                    _ => None,
                };
                Job {
                    id: fresh_id(),
                    source: found.source.clone(),
                    name: part_name(&name, part),
                    artwork: found.preview.artwork.clone(),
                    expected: found.preview.expected,
                    completeness: Completeness::Unknown,
                    part,
                    created: update.is_some(),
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
                }
            })
            .collect();
        self.clear(cx);
        let toast = match queued {
            true => Toast::new(Outcome::Info, "toast-import-queued").name(name),
            false => Toast::new(Outcome::Info, "toast-import-started")
                .name(name)
                .note("toast-import-keep-listening"),
        };
        Toasts::post(toast, cx);
        let database = self.database.clone();
        let mut saved = jobs;
        let limit = feature.limit();
        let write = self.io.spawn_blocking(move || {
            let parts = file
                .as_ref()
                .map(|file| plan::parts(file.entries.len() as u32, limit));
            for job in &mut saved {
                let Some((file, parts)) = file.as_ref().zip(parts.as_ref()) else {
                    store::save_job(&database, &scope, job)?;
                    continue;
                };
                job.completeness = file.completeness;
                let range = parts
                    .get(job.part as usize - 1)
                    .cloned()
                    .unwrap_or_default();
                let entries: Vec<Entry> = file
                    .entries
                    .iter()
                    .filter(|recording| range.contains(&recording.position))
                    .map(|original| Entry {
                        position: original.position,
                        original: original.clone(),
                        outcome: EntryOutcome::Pending,
                        pick: None,
                        written: false,
                        doubts: Vec::new(),
                        alternatives: Vec::new(),
                        matcher: None,
                    })
                    .collect();
                // the entries go first, so a job is never kept without them
                store::replace_entries(&database, &job.id, &entries)?;
                store::save_job(&database, &scope, job)?;
            }
            Ok(saved)
        });
        self.start_task = Some(cx.spawn(async move |this, cx| {
            let written = join(write).await;
            this.update(cx, |this, cx| {
                this.start_task = None;
                match written {
                    Ok(jobs) => {
                        this.jobs.extend(jobs);
                        this.run(cx);
                    }
                    Err(error) => {
                        log::warn!("imports: cannot keep a new import: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-import-not-started", cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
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
        if index == 0 && self.run_task.is_some() {
            self.stop.store(true, Ordering::Relaxed);
            return;
        }
        let mut job = self.jobs.remove(index);
        job.phase = Phase::Stopped;
        if index == 0 {
            self.retry_task = None;
            self.waiting = false;
            self.attempt = 0;
            self.tries = 0;
        }
        self.keep(&job);
        Toasts::post(ended_toast(&job), cx);
        self.run(cx);
        cx.notify();
    }

    /// Looks again for the songs an earlier import into `playlist` left for the listener when
    /// they were decided under an older matcher, as the playlist's page opens.
    pub fn revisit(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        if self.load_task.is_some()
            || self
                .jobs
                .iter()
                .any(|job| ItemId::provider(&job.playlist) == *playlist)
        {
            return;
        }
        let (database, id) = (self.database.clone(), playlist.as_str().to_owned());
        let read = self.io.spawn_blocking(move || {
            let reopened = store::reopen(&database, &scope, MATCHER, Some(&id))?;
            match reopened.is_empty() {
                true => Ok(Vec::new()),
                false => Ok(store::jobs(&database, &scope)?
                    .into_iter()
                    .filter(|job| reopened.contains(&job.id))
                    .collect()),
            }
        });
        let scope = self.scope.clone();
        self.revisit_task = Some(cx.spawn(async move |this, cx| {
            let reopened = join(read).await;
            this.update(cx, |this, cx| {
                this.revisit_task = None;
                this.taken_in(reopened, scope.as_deref(), cx)
            })
            .ok();
        }));
    }

    /// Adds the jobs a second look reopened, unless the account changed meanwhile.
    fn taken_in(
        &mut self,
        reopened: Result<Vec<Job>>,
        scope: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        match reopened {
            Ok(jobs) if self.scope.as_deref() == scope => {
                for mut job in jobs {
                    if self.jobs.iter().all(|held| held.id != job.id) {
                        job.revisit = true;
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

    fn reach(&self, cx: &App) -> Option<Reach> {
        let session = self.session.read(cx);
        Some(Reach {
            client: session.client_of(Shelf::Streaming)?,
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
        self.scope = Some(scope.clone());
        let database = self.database.clone();
        // songs an older matcher could not settle are looked for again as the account comes in
        let read = self.io.spawn_blocking(move || {
            let reopened = store::reopen(&database, &scope, MATCHER, None)?;
            Ok((store::jobs(&database, &scope)?, reopened))
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(read).await;
            this.update(cx, |this, cx| {
                this.load_task = None;
                match loaded {
                    Ok((mut jobs, reopened)) => {
                        if !jobs.is_empty() {
                            log::info!("imports: an earlier run left {} to finish", jobs.len());
                        }
                        for job in &mut jobs {
                            job.revisit = reopened.contains(&job.id);
                        }
                        this.jobs = jobs;
                        this.run(cx);
                    }
                    Err(error) => log::warn!("imports: cannot read the saved imports: {error:#}"),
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
        self.attempt = 0;
        self.tries = 0;
        self.preview_task = None;
        self.start_task = None;
        self.load_task = None;
        self.run_task = None;
        self.retry_task = None;
        self.revisit_task = None;
        self.review = review::Review::default();
        cx.notify();
    }

    /// Goes again at once with a job waiting for a connection.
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
        self.stop = Arc::new(AtomicBool::new(false));
        let run = Run {
            reach,
            feature,
            identity: self
                .session
                .read(cx)
                .features_of(Shelf::Streaming)
                .get::<dyn SongIdentity>(),
            catalog: MatchCatalog::of(self.session.read(cx).features_of(Shelf::Streaming))
                .map(Arc::new),
            database: self.database.clone(),
            io: self.io.clone(),
            scope,
            stop: self.stop.clone(),
        };
        let id = job.id.clone();
        self.run_task = Some(cx.spawn(async move |this, cx| {
            let ended = drive(job, run, &this, cx).await;
            this.update(cx, |this, cx| this.ended(&id, ended, cx)).ok();
        }));
    }

    /// Applies how the running job's run ended and goes on with the next one.
    fn ended(&mut self, id: &str, ended: Ended, cx: &mut Context<Self>) {
        self.run_task = None;
        match ended {
            Ended::Gone => {}
            Ended::Over => self.finish(id, None, cx),
            Ended::Wait { counted: true } if self.tries + 1 >= TRIES => {
                log::warn!("imports: giving up after {TRIES} failures in a row");
                self.finish(id, Some(Failure::Changed), cx);
            }
            Ended::Wait { counted } => {
                self.tries += usize::from(counted);
                let delay = RETRY_BACKOFF[self.attempt.min(RETRY_BACKOFF.len() - 1)];
                self.attempt += 1;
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
        self.attempt = 0;
        self.tries = 0;
        if let Some(index) = self.jobs.iter().position(|job| job.id == id) {
            let mut job = self.jobs.remove(index);
            if let Some(failure) = failure {
                job.phase = Phase::Failed;
                job.failure = Some(failure);
                self.keep(&job);
            }
            // a second look at songs left for the listener changes the playlist quietly
            if !job.revisit || job.phase == Phase::Failed {
                let toast = self.offer_review(ended_toast(&job), &job, cx);
                Toasts::post(toast, cx);
            }
            if job.created {
                self.changed(&job.playlist, false, cx);
                self.review_again(&job.playlist, cx);
            }
        }
        self.run(cx);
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

    /// Saves a job off the app thread, for a change nothing waits on.
    fn keep(&self, job: &Job) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let database = self.database.clone();
        let job = job.clone();
        drop(self.io.spawn_blocking(move || {
            store::save_job(&database, &scope, &job)
                .inspect_err(|error| log::warn!("imports: cannot save an import: {error:#}"))
        }));
    }
}

impl Phase {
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
        }
    }

    fn read(key: &str) -> Option<Self> {
        [
            Self::Unavailable,
            Self::Changed,
            Self::Empty,
            Self::Gone,
            Self::Refused,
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

    /// The Fluent key of the line that says why.
    fn note(self) -> &'static str {
        match self {
            Self::Unavailable => "toast-import-failed-unavailable",
            Self::Changed => "toast-import-failed-changed",
            Self::Empty => "toast-import-failed-empty",
            Self::Gone => "toast-import-failed-gone",
            Self::Refused => "toast-import-failed-refused",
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
                EntryOutcome::Unavailable => counts.unavailable += 1,
                EntryOutcome::Repeat { .. } => counts.repeats += 1,
                EntryOutcome::Refused => counts.refused += 1,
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
    match carry(&mut job, &run, this, cx).await {
        Ok(()) => Ended::Over,
        Err(Halt::Wait) => Ended::Wait { counted: false },
        Err(Halt::Retry) => Ended::Wait { counted: true },
        Err(Halt::Gone) => Ended::Gone,
        Err(Halt::Fail(failure)) => {
            job.phase = Phase::Failed;
            job.failure = Some(failure);
            match save_job(&run, &job).await {
                Ok(()) => {
                    this.update(cx, |this, cx| this.report(&job, cx)).ok();
                    Ended::Over
                }
                Err(_) => Ended::Wait { counted: true },
            }
        }
    }
}

/// Why a run stopped short.
enum Halt {
    /// Offline or signed out for now.
    Wait,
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
    let mut entries = match job.phase {
        Phase::Retrieving if job.source.kind.is_file() => {
            // a file is read once, when it is chosen; its entries are saved before the job is
            return Err(Halt::Fail(Failure::Changed));
        }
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
    job.phase = match job.completeness.is_short() || counts.refused + counts.unresolved > 0 {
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
    save_job(run, job).await?;
    publish(job, entries, this, cx)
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
}

impl Writer {
    fn new() -> Self {
        Self {
            writes: 0,
            since: Instant::now(),
            reconciled: false,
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
                return Err(Halt::Fail(Failure::Empty));
            }
            let (feature, id, name) = (run.feature.clone(), job.playlist.clone(), job.name.clone());
            network(run, async move { feature.create_with_id(&id, &name).await }).await?;
            job.created = true;
            save_job(run, job).await?;
            this.update(cx, |this, cx| {
                this.report(job, cx);
                this.changed(&job.playlist, true, cx);
            })
            .map_err(|_| Halt::Gone)?;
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
            if !plan::due(ready.len(), self.writes, self.since.elapsed(), settled) {
                return Ok(false);
            }
            self.write(job, run, entries, ready).await?;
            self.writes += 1;
            self.since = Instant::now();
            publish(job, entries, this, cx)?;
            let id = job.playlist.clone();
            this.update(cx, |this, cx| this.changed(&id, false, cx))
                .map_err(|_| Halt::Gone)?;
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
    /// the account took.
    async fn write(
        &self,
        job: &Job,
        run: &Run,
        entries: &mut [Entry],
        ready: Vec<usize>,
    ) -> std::result::Result<(), Halt> {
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
        let answered = {
            let (feature, id) = (run.feature.clone(), job.playlist.clone());
            network(run, async move {
                let _held = crate::gate::hold(&[ItemId::provider(&id)]).await;
                feature.place(&id, &batch).await
            })
            .await?
        };
        let answered: HashSet<TrackId> = answered.iter().map(|id| key(run, id)).collect();
        let mut changed = Vec::with_capacity(ready.len());
        for index in ready {
            let entry = &mut entries[index];
            let taken = entry
                .pick
                .as_ref()
                .and_then(|track| track.id.as_ref())
                .is_some_and(|id| answered.contains(&key(run, id)));
            match taken {
                true => entry.written = true,
                false => entry.outcome = EntryOutcome::Refused,
            }
            changed.push(entry.clone());
        }
        save_entries(run, job, &changed).await
    }
}

/// Decides every pending entry: a song of a service Musicat plays passes straight through, one
/// its source cannot play has nothing to bring over, and every other goes to the matcher, which
/// looks a few up at once and hands back their outcomes in source order. Each outcome is on
/// disk before the next is taken, and songs are written as they are decided. A recording whose
/// lookups failed stays pending and the job goes again later. Answers whether the listener
/// stopped the job.
async fn matching(
    job: &mut Job,
    run: &Run,
    entries: &mut [Entry],
    writer: &mut Writer,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<bool, Halt> {
    let mut passed = Vec::new();
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
    {
        let outcome = match (&entry.pick, entry.original.availability) {
            (Some(_), _) => EntryOutcome::Confident,
            (None, Availability::Unavailable) if own_song(&entry.original) => {
                EntryOutcome::Unavailable
            }
            (None, _) => continue,
        };
        entry.outcome = outcome;
        passed.push(entry.clone());
    }
    if !passed.is_empty() {
        save_entries(run, job, &passed).await?;
    }
    let wanted: Vec<SourceRecording> = entries
        .iter()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
        .map(|entry| entry.original.clone())
        .collect();
    publish(job, entries, this, cx)?;
    if wanted.is_empty() {
        return Ok(false);
    }
    let catalog = run.catalog.clone().ok_or(Halt::Retry)?;
    // an update leaves out what an earlier import into the same playlist wrote
    let before: HashSet<TrackId> = {
        let (database, playlist, id) = (run.database.clone(), job.playlist.clone(), job.id.clone());
        blocking(run, move || {
            store::written_before(&database, &playlist, &id)
        })
        .await?
        .iter()
        .map(|id| key(run, id))
        .collect()
    };
    let memory = {
        let (database, scope) = (run.database.clone(), run.scope.clone());
        blocking(run, move || store::memory(&database, &scope)).await?
    };
    // the songs already going in, so a later entry landing on one is a repeat
    let mut taken: HashMap<TrackId, u32> = HashMap::new();
    for entry in entries.iter() {
        if entry.outcome == EntryOutcome::Confident
            && let Some(id) = entry.pick.as_ref().and_then(|track| track.id.as_ref())
        {
            taken.entry(key(run, id)).or_insert(entry.position);
        }
    }

    // the matcher runs on tokio and hands each outcome over in order, at most a few ahead
    let (mut sender, mut outcomes) = futures::channel::mpsc::channel::<(u32, Verdict)>(IN_FLIGHT);
    let stop = run.stop.clone();
    let matcher = run.io.spawn(async move {
        let mut memory = memory;
        memory.check_playable(catalog.as_ref()).await?;
        let import = Import::new(catalog.as_ref(), memory, Policy::default());
        let mut matches = std::pin::pin!(import.matches(wanted, IN_FLIGHT));
        while let Some((source, matched)) = matches.next().await {
            if stop.load(Ordering::Relaxed)
                || sender
                    .send((source.position, matched.verdict))
                    .await
                    .is_err()
            {
                break;
            }
        }
        Ok::<(), Lookup>(())
    });
    let mut deferred: Option<Lookup> = None;
    while let Some((position, verdict)) = outcomes.next().await {
        let Some(entry) = entries.iter_mut().find(|entry| entry.position == position) else {
            continue;
        };
        let outcome = match verdict {
            Verdict::Decided(outcome) => *outcome,
            Verdict::Deferred(why) => {
                deferred = Some(worse(deferred, why));
                continue;
            }
        };
        settle(entry, outcome, &mut taken, &before, run);
        let saved = entry.clone();
        let (database, id) = (run.database.clone(), job.id.clone());
        blocking(run, move || store::save_outcome(&database, &id, &saved)).await?;
        publish(job, entries, this, cx)?;
        if writer.flush(job, run, entries, false, this, cx).await? {
            matcher.abort();
            return Ok(true);
        }
    }
    match matcher.await {
        Ok(Ok(())) => {}
        Ok(Err(why)) => deferred = Some(worse(deferred, why)),
        Err(error) => {
            log::warn!("imports: the matcher stopped: {error}");
            return Err(Halt::Retry);
        }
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
                Lookup::Offline | Lookup::Throttled { .. } => Halt::Wait,
                Lookup::Failed => Halt::Retry,
            })
        }
    }
}

/// Takes in the matcher's outcome for `entry`. A sure song goes in, unless an earlier entry
/// brought the same song already, or an earlier import into the same playlist wrote it. Anything
/// less keeps its place and its candidates and is never written.
fn settle(
    entry: &mut Entry,
    outcome: Match,
    taken: &mut HashMap<TrackId, u32>,
    before: &HashSet<TrackId>,
    run: &Run,
) {
    entry.matcher = Some(MATCHER);
    entry.doubts.clear();
    entry.alternatives.clear();
    match outcome {
        Match::Confident { pick } => {
            let id = pick.track.id.as_ref().map(|id| key(run, id));
            entry.pick = Some(pick.track);
            entry.outcome = EntryOutcome::Confident;
            let Some(id) = id else {
                return;
            };
            if before.contains(&id) {
                entry.written = true;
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
            entry.outcome = EntryOutcome::Unresolved;
            entry.pick = None;
            entry.alternatives = nearest;
        }
    }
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

/// Reads the job's list, keeps the part this job fills and decides which entries repeat an
/// earlier one, then saves the entries and moves the job on to matching.
async fn retrieve(
    job: &mut Job,
    run: &Run,
    this: &WeakEntity<Imports>,
    cx: &mut AsyncApp,
) -> std::result::Result<Vec<Entry>, Halt> {
    let read = {
        let (named, reach) = (job.source.clone(), run.reach.clone());
        run.io
            .spawn(async move { read::retrieve(&named, &reach).await })
            .await
            .map_err(|_| Halt::Retry)?
    };
    let read = match read {
        Ok(read) => read,
        Err(RetrieveError::Offline | RetrieveError::RateLimited { .. }) => {
            return Err(Halt::Wait);
        }
        Err(error) => return Err(Halt::Fail(Failure::of(error))),
    };
    let count = read.entries.len() as u32;
    job.expected = read.expected;
    job.completeness = plan::completeness(read.expected, count);
    let parts = plan::parts(count, run.feature.limit());
    let range = parts
        .get(job.part as usize - 1)
        .cloned()
        .ok_or(Halt::Fail(Failure::Empty))?;
    if job.part == 1 && parts.len() > 1 {
        let (total, base) = (parts.len() as u32, job.clone());
        this.update(cx, |this, cx| this.add_parts(&base, total, cx))
            .map_err(|_| Halt::Gone)?;
    }
    let mut entries: Vec<Entry> = read
        .entries
        .into_iter()
        .filter(|(recording, _)| range.contains(&recording.position))
        .map(|(original, pick)| Entry {
            position: original.position,
            original,
            outcome: EntryOutcome::Pending,
            pick,
            written: false,
            doubts: Vec::new(),
            alternatives: Vec::new(),
            matcher: None,
        })
        .collect();
    if entries.is_empty() {
        return Err(Halt::Fail(Failure::Empty));
    }
    let occurrences = plan::occurrences(entries.iter().map(|entry| {
        let id = entry.pick.as_ref().and_then(|track| track.id.as_ref());
        (entry.position, id.map(|id| key(run, id)))
    }));
    for (entry, (_, occurrence)) in entries.iter_mut().zip(occurrences) {
        if let plan::Occurrence::Repeat { of } = occurrence {
            entry.outcome = EntryOutcome::Repeat { of };
        }
    }
    // an update leaves out what an earlier import of this list put in, kept or taken out since
    let before: HashSet<TrackId> = {
        let (database, playlist, id) = (run.database.clone(), job.playlist.clone(), job.id.clone());
        blocking(run, move || {
            store::written_before(&database, &playlist, &id)
        })
        .await?
        .iter()
        .map(|id| key(run, id))
        .collect()
    };
    if !before.is_empty() {
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.outcome == EntryOutcome::Pending)
        {
            let id = entry.pick.as_ref().and_then(|track| track.id.as_ref());
            if id.is_some_and(|id| before.contains(&key(run, id))) {
                entry.outcome = EntryOutcome::Confident;
                entry.written = true;
            }
        }
    }
    {
        let (database, id, saved) = (run.database.clone(), job.id.clone(), entries.clone());
        blocking(run, move || store::replace_entries(&database, &id, &saved)).await?;
    }
    job.phase = Phase::Matching;
    save_job(run, job).await?;
    Ok(entries)
}

impl Imports {
    /// Queues the jobs for the further parts of a list found too long for one playlist once it
    /// was read, unless they are queued already.
    fn add_parts(&mut self, first: &Job, total: u32, cx: &mut Context<Self>) {
        let Some(feature) = self.feature(cx) else {
            return;
        };
        let base = first.name.clone();
        for part in 2..=total {
            if self
                .jobs
                .iter()
                .any(|job| job.source == first.source && job.part == part)
            {
                continue;
            }
            let job = Job {
                id: fresh_id(),
                name: part_name(&base, part),
                part,
                playlist: feature.mint_id(),
                created: false,
                phase: Phase::Retrieving,
                failure: None,
                started_at: first.started_at + i64::from(part) - 1,
                counts: Counts::default(),
                revisit: false,
                ..first.clone()
            };
            self.keep(&job);
            self.jobs.push(job);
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
            } else if error
                .chain()
                .any(|cause| cause.downcast_ref::<SignInFailure>().is_some())
                || trouble::offline(&text)
            {
                Err(Halt::Wait)
            } else if RefusedWrite::of(&error) {
                Err(Halt::Fail(Failure::Refused))
            } else {
                Err(Halt::Retry)
            }
        }
    }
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

async fn save_entries(run: &Run, job: &Job, entries: &[Entry]) -> std::result::Result<(), Halt> {
    let (database, id, entries) = (run.database.clone(), job.id.clone(), entries.to_vec());
    blocking(run, move || store::save_entries(&database, &id, &entries)).await
}

/// The toast that says how a job ended.
fn ended_toast(job: &Job) -> Toast {
    let counts = job.counts;
    let songs = counts.entries - counts.repeats - counts.skipped;
    let toast = match (job.phase, job.completeness) {
        (Phase::Failed, _) => {
            let toast = Toast::new(Outcome::Failed, "toast-import-failed").name(job.name.clone());
            match job.failure {
                Some(failure) => toast.note(failure.note()),
                None => toast,
            }
        }
        (Phase::Stopped, _) => Toast::new(Outcome::Info, "toast-import-stopped")
            .count(counts.written as usize)
            .note("toast-import-stopped-note"),
        (_, Completeness::Partial { read, expected, .. }) => {
            Toast::new(Outcome::Warning, "toast-import-partial")
                .count(read as usize)
                .number("total", expected as usize)
                .note("toast-import-partial-note")
                .lasting()
        }
        _ => {
            let note = match (counts.written == songs, counts.repeats > 0) {
                (true, false) => "toast-import-added",
                (true, true) => "toast-import-added-repeats",
                (false, false) => "toast-import-some",
                (false, true) => "toast-import-some-repeats",
            };
            let toast = Toast::new(Outcome::Done, "toast-import-done")
                .count(counts.written as usize)
                .number("total", songs as usize)
                .number("repeats", counts.repeats as usize)
                .note(note);
            // songs left out stay on screen until the listener has seen them
            match counts.written == songs {
                true => toast,
                false => toast.lasting(),
            }
        }
    };
    match job.created && job.phase != Phase::Failed {
        true => toast.open(
            "toast-open-playlist",
            Target::Playlist(ItemId::provider(&job.playlist).as_str().to_owned().into()),
        ),
        false => toast,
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
pub(crate) fn forget(database: Database, scope: String) -> impl FnOnce() + Send + 'static {
    move || {
        if let Err(error) = store::forget(&database, &scope) {
            log::warn!("imports: cannot forget an account's imports: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use music::import::SourceRecording;

    use super::*;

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
        ];
        assert_eq!(
            Counts::of(&entries),
            Counts {
                entries: 5,
                written: 1,
                wanted: 2,
                unavailable: 1,
                repeats: 1,
                refused: 1,
                unresolved: 0,
                skipped: 0,
            }
        );
    }

    #[test]
    fn a_split_list_names_every_part_after_the_first() {
        assert_eq!(part_name("Road trip", 1), "Road trip");
        assert_eq!(part_name("Road trip", 3), "Road trip (3)");
    }
}
