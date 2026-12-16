//! The optional review of the songs an import left out of a playlist: the entries the matcher
//! was unsure of or found nothing for, read back from the app's database for the playlist's
//! page, and what the listener chooses for each. A choice is on disk before the page hears of
//! it, and a failure leaves the entry where it was.
//!
//! Request budget: reading the section never asks the network. A request goes out only when the
//! listener presses Accept or Use this (one read and one write of the playlist), searches in
//! Find another (one song search), or presses Try again (the matcher's own paced lookups).
//! Previews play through `Playback::preview`, which leaves the queue alone, counts as no listen
//! and puts back whatever the listener had loaded once the preview is over.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher as _};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui::{Context, Task, WeakEntity};
use logic::matching::{Candidate, Catalog as _, Doubt};
use music::features::{Placed, SongIdentity};
use music::import::{SourceKey, SourceKind, SourceRecording, plan};
use music::{ItemId, Track, TrackId};

use super::{Entry, Phase};
use super::{EntryOutcome, Halt, Imports, Job, Run, blocking, save_entries, store};
use crate::match_catalog::MatchCatalog;
use crate::{Outcome, Shelf, Target, Toast, Toasts, join};

/// How many times a chosen song's choice is saved once the song is in the playlist, and how long
/// apart, before the entry is kept to that song alone.
const RESOLVE_ATTEMPTS: u32 = 3;
const RESOLVE_WAIT: Duration = Duration::from_millis(500);

/// Which entry of which import a review row stands for. It stays the same while the page is
/// open and across reads of the section, so a row keeps its open search and its place.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewKey {
    job: Arc<str>,
    position: u32,
}

/// Where a manual search for an entry stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Searched {
    #[default]
    Idle,
    Searching,
    /// The songs found, best first. Empty when nothing was found.
    Found(Vec<Candidate>),
}

/// One song an import left out of a playlist, as the review section shows it: the recording as
/// its source gave it, the likeliest song and the others the matcher kept, and any search the
/// listener ran for it.
#[derive(Clone, Debug)]
pub struct Unresolved {
    key: ReviewKey,
    /// The playlist's id as its import keeps it.
    playlist: String,
    source: SourceKind,
    entry: Entry,
    search: Searched,
    /// Set while a choice for it is being applied.
    busy: bool,
}

/// Why a song is not in the playlist, which the review row says in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Left {
    /// A likely song was found but not surely enough: it is the proposal.
    Unsure,
    /// Nothing close enough was found.
    NoMatch,
    /// The service it came from cannot play it anymore ("This song isn't available anymore").
    /// Nothing is proposed for it; Find another searches by its own title and artist.
    Unavailable,
    /// The account would not take the song ("This song couldn't be added to the playlist").
    Refused,
    /// The playlist was full: the proposal is the song that did not fit.
    Full,
}

/// How far an import the listener stopped got, which the playlist's page says in a notice that
/// offers to carry it on: the songs of its list that went in, and those it never reached or
/// decided on and did not put in yet, which Continue import picks up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped {
    pub added: u32,
    pub left: u32,
}

/// How a song left out of a playlist reaches the review: as a row of its own, as one of the
/// songs no longer available that the source named in no way a search could use, which the
/// section only counts, or not at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Row,
    Counted,
    Hidden,
}

/// How putting a chosen song into the playlist went.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Chosen {
    Added,
    /// The song went into the playlist, or may have when the write's answer was lost, but the
    /// choice could not be saved, so the entry still reads as left out. Only the same song may
    /// be chosen for it again, which a second write keeps in its place, until the choice is
    /// saved.
    Unsaved(TrackId),
    /// The playlist would not take the song.
    Refused,
    /// The playlist was full.
    Full,
}

/// What a choice teaches the matcher about one song for the entry's recording.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Decision {
    pub candidate: Candidate,
    /// The song is the recording; otherwise it is not and is never proposed for it again.
    pub confirmed: bool,
}

/// The review state of the playlist page that is open: its entries, read once from the database
/// and kept while the page shows that playlist, and the choices and searches under way.
#[derive(Default)]
pub(super) struct Review {
    /// The playlist whose page asked for its section.
    playlist: Option<ItemId>,
    entries: Vec<Unresolved>,
    /// The songs of the playlist no longer available whose source gave no artist to look for.
    nameless: usize,
    /// The list's rows that repeat a song an earlier row named, which the playlist holds once.
    repeats: usize,
    /// The import the section was read from, so an undone skip of another one stays out of it.
    job: Option<Arc<str>>,
    /// Whether Try again can reopen the import the section was read from, which it cannot for
    /// one the listener stopped.
    retryable: bool,
    /// How far the import the section was read from got, when the listener stopped it and did
    /// not dismiss its notice.
    stopped: Option<Stopped>,
    load_task: Option<Task<()>>,
    /// Whether the last read of the section failed, so the listener coming back to the page
    /// reads it again rather than finding it empty.
    failed: bool,
    /// Accepts, choices and skips being saved, by entry, one at most for each. Dropping one
    /// stops it.
    writes: Vec<(ReviewKey, Task<()>)>,
    /// The songs that went into the playlist for an entry whose choice could not be saved:
    /// only the same song may be chosen for it again, never a second one.
    placed: HashMap<ReviewKey, TrackId>,
    /// Manual searches under way, by entry.
    searches: Vec<(ReviewKey, Task<()>)>,
    retry_task: Option<Task<()>>,
    /// Continue import carrying on the stopped import of the page's playlist, until its job
    /// joins the queue.
    resume_task: Option<Task<()>>,
    /// The stopped imports whose notice the listener dismissed in this run of the app, so a read
    /// of the section that lands before the dismissal is on disk never shows it again. One goes
    /// when its dismissal fails to save or the import is carried on.
    dismissed: HashSet<Arc<str>>,
    /// The playlist whose page should bring its section into view, as Review on a toast asks.
    reveal: Option<ItemId>,
}

/// What one read of a playlist's section found in the latest import into it.
#[derive(Default)]
struct Section {
    job: Option<Arc<str>>,
    retryable: bool,
    stopped: Option<Stopped>,
    rows: Vec<Unresolved>,
    nameless: usize,
    repeats: usize,
}

impl ReviewKey {
    /// A number for the key, the same for the same entry for as long as the app runs, which a
    /// row's element id is made from.
    pub fn token(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

impl Stopped {
    /// The notice of an import that ended as `phase` with `entries`, unless the listener
    /// `dismissed` it: one only for an import the listener stopped, and only while some song of
    /// its list is still to go in, since one stopped after its last write left nothing to carry
    /// on.
    fn of(phase: Phase, dismissed: bool, entries: &[Entry]) -> Option<Self> {
        if !phase.continues() || dismissed {
            return None;
        }
        let added = entries.iter().filter(|entry| entry.written).count() as u32;
        let left = entries
            .iter()
            .filter(|entry| !entry.written)
            .filter(|entry| {
                matches!(
                    entry.outcome,
                    EntryOutcome::Pending | EntryOutcome::Confident
                )
            })
            .count() as u32;
        (left > 0).then_some(Self { added, left })
    }
}

impl Unresolved {
    pub fn key(&self) -> &ReviewKey {
        &self.key
    }

    /// The service or file the playlist came from.
    pub fn source(&self) -> SourceKind {
        self.source
    }

    /// The recording as its source gave it.
    pub fn original(&self) -> &SourceRecording {
        &self.entry.original
    }

    /// Why the song is not in the playlist.
    pub fn left(&self) -> Left {
        match self.entry.outcome {
            EntryOutcome::Ambiguous => Left::Unsure,
            EntryOutcome::Unavailable => Left::Unavailable,
            EntryOutcome::Refused => Left::Refused,
            EntryOutcome::Full => Left::Full,
            _ => Left::NoMatch,
        }
    }

    /// What Find another searches for first: the title and main artist the source gave, or
    /// `None` when it gave no title. No request is made until the listener searches.
    pub fn query(&self) -> Option<String> {
        let original = &self.entry.original;
        let title = original.title.trim();
        if title.is_empty() {
            return None;
        }
        Some(match original.primary().map(str::trim) {
            Some(artist) if !artist.is_empty() => format!("{title} {artist}"),
            _ => title.to_owned(),
        })
    }

    /// The likeliest song, or `None` when nothing came close, or when the song is no longer
    /// available or the account refused it. A song a full playlist left out is proposed again
    /// as it was matched.
    pub fn proposal(&self) -> Option<Candidate> {
        if !matches!(
            self.entry.outcome,
            EntryOutcome::Ambiguous | EntryOutcome::Full
        ) {
            return None;
        }
        self.entry
            .alternatives
            .first()
            .cloned()
            .or_else(|| self.entry.pick.clone().map(Candidate::song))
    }

    /// The other songs the matcher kept, best first: the runners-up of an uncertain entry, or
    /// the nearest misses of one nothing matched.
    pub fn others(&self) -> &[Candidate] {
        match self.entry.outcome {
            EntryOutcome::Ambiguous => self.entry.alternatives.get(1..).unwrap_or_default(),
            _ => &self.entry.alternatives,
        }
    }

    /// Why the likeliest song was not added on its own.
    pub fn doubts(&self) -> &[Doubt] {
        &self.entry.doubts
    }

    pub fn search(&self) -> &Searched {
        &self.search
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    /// A song this entry offers, kept by the matcher or found by a search.
    pub fn candidate(&self, id: &TrackId) -> Option<Candidate> {
        let found = match &self.search {
            Searched::Found(found) => found.as_slice(),
            _ => &[],
        };
        self.entry
            .alternatives
            .iter()
            .chain(found)
            .find(|candidate| candidate.track.id.as_ref() == Some(id))
            .cloned()
            .or_else(|| {
                self.proposal()
                    .filter(|proposal| proposal.track.id.as_ref() == Some(id))
            })
    }

    /// Whether an entry is one the listener still has to look at, and how. Every song that
    /// did not land in the playlist is explained: an uncertain or unmatched one, one a full
    /// playlist or the account turned away, and one no longer available. A song no longer
    /// available whose source named no artist cannot be searched for, so it is only counted.
    fn shown(entry: &Entry) -> Shown {
        if entry.written {
            return Shown::Hidden;
        }
        match entry.outcome {
            EntryOutcome::Ambiguous
            | EntryOutcome::Unresolved
            | EntryOutcome::Full
            | EntryOutcome::Refused => Shown::Row,
            EntryOutcome::Unavailable if entry.original.primary().is_some() => Shown::Row,
            EntryOutcome::Unavailable => Shown::Counted,
            _ => Shown::Hidden,
        }
    }

    /// The song's title, for a toast about it.
    fn name(&self) -> String {
        self.entry.original.title.clone()
    }
}

impl Imports {
    /// Opens the review of `playlist` for its page: reads the songs the latest import into it
    /// left for the listener from the app's database. No request is made. Nothing happens when
    /// the page's playlist is the one already read, or while no account that imports is in.
    pub fn review(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        if self.scope.is_none() || self.review.playlist.as_ref() == Some(playlist) {
            return;
        }
        // choices on their way finish even as the page moves on, so none stops between the
        // playlist's write and the database's
        self.review.playlist = Some(playlist.clone());
        self.review.job = None;
        self.review.retryable = false;
        self.review.stopped = None;
        self.review.failed = false;
        self.review.entries.clear();
        self.review.nameless = 0;
        self.review.repeats = 0;
        self.review.searches.clear();
        self.read_review(cx);
        cx.notify();
    }

    /// Like [`Imports::review`], for the listener opening the page of `playlist`: a section whose
    /// last read failed is read again. Notifications of progress go through `review`, which never
    /// reads the same playlist twice, so a read that keeps failing is not tried in a loop.
    pub fn open_review(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        if self.review.failed
            && self.review.load_task.is_none()
            && self.review.playlist.as_ref() == Some(playlist)
        {
            self.review.failed = false;
            self.read_review(cx);
            return cx.notify();
        }
        self.review(playlist, cx);
    }

    /// The songs of `playlist` not added yet, in source order. Empty while an import into it
    /// runs, since its entries are still changing, and for any playlist but the page's.
    pub fn unresolved(&self, playlist: &ItemId) -> &[Unresolved] {
        let running = self
            .jobs
            .iter()
            .any(|job| ItemId::provider(&job.playlist) == *playlist);
        match running || self.review.playlist.as_ref() != Some(playlist) {
            true => &[],
            false => &self.review.entries,
        }
    }

    /// How many songs of `playlist` are no longer available and were named in no way a search
    /// could use, which the section says in one line rather than a row each. `0` whenever
    /// [`Imports::unresolved`] is empty for the same reason.
    pub fn unavailable_unnamed(&self, playlist: &ItemId) -> usize {
        let running = self
            .jobs
            .iter()
            .any(|job| ItemId::provider(&job.playlist) == *playlist);
        match running || self.review.playlist.as_ref() != Some(playlist) {
            true => 0,
            false => self.review.nameless,
        }
    }

    /// How many rows of the list `playlist` was imported from repeat a song an earlier row
    /// named, which the playlist holds once and the section says in one line, so the playlist
    /// being shorter than the list is never left unexplained. `0` whenever
    /// [`Imports::unresolved`] is empty for the same reason.
    pub fn repeats(&self, playlist: &ItemId) -> usize {
        let running = self
            .jobs
            .iter()
            .any(|job| ItemId::provider(&job.playlist) == *playlist);
        match running || self.review.playlist.as_ref() != Some(playlist) {
            true => 0,
            false => self.review.repeats,
        }
    }

    /// A song the review of the page's playlist offers, for its preview.
    pub fn review_song(&self, id: &TrackId) -> Option<Track> {
        self.review
            .entries
            .iter()
            .find_map(|held| held.candidate(id))
            .map(|candidate| candidate.track)
    }

    /// Whether the page of `playlist` should bring its Not added yet section into view.
    pub fn revealing(&self, playlist: &ItemId) -> bool {
        self.review.reveal.as_ref() == Some(playlist)
    }

    /// Says the page brought the section into view.
    pub fn revealed(&mut self) {
        self.review.reveal = None;
    }

    /// Accept: puts the likeliest song into the playlist near the entry's original place and
    /// remembers it for the recording. One read and one write of the playlist.
    pub fn accept(&mut self, key: &ReviewKey, cx: &mut Context<Self>) {
        let Some(proposal) = self.held(key).and_then(Unresolved::proposal) else {
            return;
        };
        self.choose(key, proposal, cx);
    }

    /// Use this: puts `track`, one of the other songs or a search result, into the playlist
    /// near the entry's original place, remembers it for the recording and remembers that the
    /// likeliest song passed over is not it. One read and one write of the playlist.
    pub fn use_other(&mut self, key: &ReviewKey, track: &TrackId, cx: &mut Context<Self>) {
        let Some(chosen) = self.held(key).and_then(|held| held.candidate(track)) else {
            return;
        };
        self.choose(key, chosen, cx);
    }

    /// Skip: leaves the entry out of the playlist for good, also when the same list is imported
    /// again, and remembers nothing about its songs. No request is made. The toast offers Undo.
    pub fn skip(&mut self, key: &ReviewKey, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        // a song already in the playlist for this entry is not skipped past
        let Some(playlist) = self.held(key).map(|held| held.playlist.clone()) else {
            return;
        };
        if !self.may_write(key, &playlist) || self.review.placed.contains_key(key) {
            return;
        }
        let Some(held) = self.held_mut(key).filter(|held| !held.busy) else {
            return;
        };
        held.busy = true;
        let kept = held.clone();
        let mut entry = held.entry.clone();
        entry.outcome = EntryOutcome::Skipped;
        let (database, job) = (self.database.clone(), kept.key.job.to_string());
        let write = self
            .io
            .spawn_blocking(move || store::save_entries(&database, &scope, &job, &[entry]));
        let task = cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let saved = join(write).await;
                this.update(cx, |this, cx| this.skipped(&key, kept, saved, cx))
                    .ok();
            }
        });
        self.review.writes.push((key.clone(), task));
        cx.notify();
    }

    /// Find another's search: asks the streaming shelf's song search for `query`, one request
    /// that waits its turn on the same pace as the matcher's, tried again only when it fails for
    /// a passing reason. The songs come back as the entry's search.
    pub fn search(&mut self, key: &ReviewKey, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        let Some(catalog) = MatchCatalog::of(self.session.read(cx).features_of(Shelf::Streaming))
        else {
            return;
        };
        let Some(held) = self.held_mut(key) else {
            return;
        };
        held.search = Searched::Searching;
        let asked = self.io.spawn(async move { catalog.songs(&query).await });
        let task = cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let found = asked.await.ok().and_then(Result::ok);
                this.update(cx, |this, cx| {
                    this.review.searches.retain(|(held, _)| *held != key);
                    let Some(held) = this.held_mut(&key) else {
                        return;
                    };
                    held.search = match found {
                        Some(found) => Searched::Found(
                            found
                                .into_iter()
                                .filter(|candidate| {
                                    candidate.track.playable && candidate.track.id.is_some()
                                })
                                .collect(),
                        ),
                        None => {
                            Toasts::show(Outcome::Failed, "toast-import-review-search-failed", cx);
                            Searched::Idle
                        }
                    };
                    cx.notify();
                })
                .ok();
            }
        });
        self.review.searches.retain(|(held, _)| held != key);
        self.review.searches.push((key.clone(), task));
        cx.notify();
    }

    /// Try again: sends every entry of `playlist` still left for the listener back to the
    /// matcher, which looks each up again with an import's own paced requests. The section stays
    /// away while it runs and is read again once it ends. Refused while a choice is being
    /// applied, which it would otherwise undo.
    pub fn retry(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        if self.review.retry_task.is_some()
            || self.choosing()
            || self
                .jobs
                .iter()
                .any(|job| ItemId::provider(&job.playlist) == *playlist)
        {
            return;
        }
        let (database, id) = (self.database.clone(), playlist.as_str().to_owned());
        // a Stop on its way is let reach the disk first, so the reopening clears it
        let saved = self.after_saves(cx);
        let io = self.io.clone();
        // every entry counts as decided by an older matcher, so all of them go again
        let unkept = self.unkept_stops.clone();
        let read = move || super::reopen_jobs(&database, &scope, u32::MAX, &id, &unkept);
        let scope = self.scope.clone();
        self.review.retry_task = Some(cx.spawn(async move |this, cx| {
            saved.await.ok();
            let reopened = join(io.spawn_blocking(read)).await;
            this.update(cx, |this, cx| {
                this.review.retry_task = None;
                this.taken_in(reopened, scope.as_deref(), true, cx);
                // a Try again that could not reopen the import offers itself again
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Whether a choice, a skip or an undo for the entry `key` may begin: not while Try again
    /// reopens the import or Continue import carries it on, which the matcher would then decide
    /// over, nor while another write for the same entry is on its way, even one begun before the
    /// listener left the page and came back, nor while an import into its playlist runs.
    fn may_write(&self, key: &ReviewKey, playlist: &str) -> bool {
        self.review.retry_task.is_none()
            && self.review.resume_task.is_none()
            && !self.review.writes.iter().any(|(held, _)| held == key)
            && !self.jobs.iter().any(|job| job.playlist == playlist)
    }

    /// Whether the section of the page's playlist offers Try again: the import it was read from
    /// ended with songs left and was not stopped, since a stopped import is never reopened.
    pub fn retryable(&self) -> bool {
        self.review.retryable
    }

    /// Whether Try again is on its way for the page's playlist.
    pub fn retrying(&self) -> bool {
        self.review.retry_task.is_some()
    }

    /// How far the stopped import of `playlist` got, for the notice on its page that offers to
    /// carry it on. `None` while an import into it is accepted, waits its turn or runs, for any
    /// playlist but the page's, and once the listener dismissed the notice.
    pub fn stopped(&self, playlist: &ItemId) -> Option<Stopped> {
        let running = importing(&self.jobs, &self.starting, playlist);
        match running || self.review.playlist.as_ref() != Some(playlist) {
            true => None,
            false => self.review.stopped,
        }
    }

    /// Whether Continue import is on its way for the page's playlist.
    pub fn continuing(&self) -> bool {
        self.review.resume_task.is_some()
    }

    /// Continue import: carries on the import into `playlist` the listener stopped, from where
    /// it stopped, as a new run of the same job that waits its turn behind any import under way.
    /// What went in stays, and the run reads the playlist back before it writes, so no song goes
    /// in twice; the rows never reached are matched as any import matches them. It joins the
    /// queue as an accepted import does, behind those accepted before it. Refused while a choice
    /// is being applied, which the run would otherwise decide over. A carrying on that fails
    /// keeps the notice and says so.
    pub fn resume(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        if self.review.resume_task.is_some()
            || self.review.retry_task.is_some()
            || self.choosing()
            || self.stopped(playlist).is_none()
        {
            return;
        }
        let (database, id) = (self.database.clone(), playlist.as_str().to_owned());
        // a Stop on its way is let reach the disk first, so carrying on clears it
        let saved = self.after_saves(cx);
        let io = self.io.clone();
        let unkept = self.unkept_stops.clone();
        let read = move || super::resume_jobs(&database, &scope, &id, &unkept);
        // what the page showed as Continue was pressed, which only that page's notice answers to
        let (asked, shown) = (playlist.clone(), self.review.job.clone());
        let scope = self.scope.clone();
        self.review.resume_task = Some(cx.spawn(async move |this, cx| {
            saved.await.ok();
            let resumed = join(io.spawn_blocking(read)).await;
            this.update(cx, |this, cx| {
                this.review.resume_task = None;
                let showing =
                    this.review.playlist.as_ref() == Some(&asked) && this.review.job == shown;
                match resumed {
                    Ok(Some(job)) if this.scope.as_deref() == scope.as_deref() => {
                        this.review.dismissed.remove(job.id.as_str());
                        // its notice goes, and the read once the run ends says how it ended
                        if showing {
                            this.review.stopped = None;
                        }
                        this.carry_on(job, cx);
                    }
                    // the account changed meanwhile, and its next sign-in reads the job back
                    Ok(Some(_)) => {}
                    // nothing was carried on, as for an import carried on already: the section
                    // is read again rather than offering it once more
                    Ok(None) => {
                        if showing {
                            this.read_review(cx);
                        }
                    }
                    Err(error) => {
                        log::warn!("imports: cannot carry on a stopped import: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-import-continue-failed", cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Dismisses the notice that the import into `playlist` was stopped. It stays away, also
    /// after a restart, until the import is carried on and stopped again. No request is made.
    pub fn dismiss_stopped(&mut self, playlist: &ItemId, cx: &mut Context<Self>) {
        let (Some(scope), Some(job)) = (self.scope.clone(), self.review.job.clone()) else {
            return;
        };
        if self.review.resume_task.is_some() || self.stopped(playlist).is_none() {
            return;
        }
        self.review.stopped = None;
        self.review.dismissed.insert(job.clone());
        let (database, io) = (self.database.clone(), self.io.clone());
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |this, cx| {
            if let Some(before) = before {
                before.await;
            }
            let id = job.to_string();
            let saved = io.spawn_blocking(move || store::dismiss_stop(&database, &scope, &id));
            let Err(error) = join(saved).await else {
                return;
            };
            log::warn!("imports: cannot keep that a stopped import was dismissed: {error:#}");
            // the notice comes back, as the disk still holds it, on the page showing it
            this.update(cx, |this, cx| {
                this.review.dismissed.remove(&job);
                if this.review.job.as_ref() == Some(&job) {
                    this.read_review(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Whether an Accept, a choice, a skip or an undo is being applied, while which Try again
    /// is refused.
    pub fn choosing(&self) -> bool {
        !self.review.writes.is_empty() || self.review.entries.iter().any(|held| held.busy)
    }

    /// Adds Review to the toast that says how `job` ended when some of its songs were left for
    /// the listener: it opens the playlist and brings its Not added yet section into view, while
    /// the quieter button beside it just opens the playlist. The toast still closes by itself,
    /// since the section stays on the playlist's page.
    pub(super) fn offer_review(&self, toast: Toast, job: &Job, cx: &mut Context<Self>) -> Toast {
        let this: WeakEntity<Self> = cx.weak_entity();
        let id = ItemId::provider(&job.playlist);
        with_review(toast, job, move |cx| {
            this.update(cx, |this, cx| {
                this.review.reveal = Some(id.clone());
                cx.notify();
            })
            .ok();
        })
    }

    /// Reads the section again once an import into `playlist` ended, when its page is open by
    /// the time every save asked for before is done, so the job's end is on disk and the section
    /// never reads the import as still under way, also for a page opened while the end was
    /// being saved. A save that failed leaves the import under way on disk and the section
    /// empty, until the next sign-in or start reads the job back, settles it by its Stop kept on
    /// disk and reads the section again.
    pub(super) fn review_again(&mut self, playlist: &str, cx: &mut Context<Self>) {
        let playlist = ItemId::provider(playlist);
        let before = self.keep_task.take();
        self.keep_task = Some(cx.spawn(async move |this, cx| {
            if let Some(before) = before {
                before.await;
            }
            this.update(cx, |this, cx| {
                if this.review.playlist.as_ref() == Some(&playlist) {
                    this.read_review(cx);
                }
            })
            .ok();
        }));
    }

    fn read_review(&mut self, cx: &mut Context<Self>) {
        let (Some(scope), Some(playlist)) = (self.scope.clone(), self.review.playlist.clone())
        else {
            return;
        };
        let database = self.database.clone();
        let id = playlist.as_str().to_owned();
        let read = self.io.spawn_blocking(move || {
            let Some(latest) = store::latest(&database, &scope, &id)? else {
                return Ok(Section::default());
            };
            let entries = store::entries(&database, &latest.id)?;
            let job: Arc<str> = latest.id.into();
            let stopped = Stopped::of(latest.phase, latest.dismissed, &entries);
            let nameless = entries
                .iter()
                .filter(|entry| Unresolved::shown(entry) == Shown::Counted)
                .count();
            let repeats = entries
                .iter()
                .filter(|entry| matches!(entry.outcome, EntryOutcome::Repeat { .. }))
                .count();
            let rows = entries
                .into_iter()
                .filter(|entry| Unresolved::shown(entry) == Shown::Row)
                .map(|entry| Unresolved {
                    key: ReviewKey {
                        job: job.clone(),
                        position: entry.position,
                    },
                    playlist: id.clone(),
                    source: latest.source.kind,
                    entry,
                    search: Searched::Idle,
                    busy: false,
                })
                .collect::<Vec<_>>();
            Ok(Section {
                job: Some(job),
                retryable: latest.phase.reopens(),
                stopped,
                rows,
                nameless,
                repeats,
            })
        });
        self.review.load_task = Some(cx.spawn(async move |this, cx| {
            let read: Result<Section> = join(read).await;
            this.update(cx, |this, cx| {
                this.review.load_task = None;
                if this.review.playlist.as_ref() != Some(&playlist) {
                    return;
                }
                match read {
                    Ok(Section {
                        job,
                        retryable,
                        stopped,
                        rows: mut entries,
                        nameless,
                        repeats,
                    }) => {
                        // a dismissal on its way to the disk holds over what the read found
                        let dismissed = job
                            .as_ref()
                            .is_some_and(|job| this.review.dismissed.contains(job));
                        this.review.failed = false;
                        this.review.job = job;
                        this.review.retryable = retryable;
                        this.review.stopped = stopped.filter(|_| !dismissed);
                        this.review.nameless = nameless;
                        this.review.repeats = repeats;
                        // a search the listener ran, and a choice on its way, stay with
                        // their entry, also one begun before the listener left the page
                        for entry in &mut entries {
                            if let Some(held) = this.held(&entry.key) {
                                entry.search = held.search.clone();
                                entry.busy = held.busy;
                            }
                            let key = &entry.key;
                            entry.busy |= this.review.writes.iter().any(|(held, _)| held == key);
                        }
                        this.review.entries = entries;
                    }
                    Err(error) => {
                        this.review.failed = true;
                        log::warn!("imports: cannot read the songs to review: {error:#}");
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn held(&self, key: &ReviewKey) -> Option<&Unresolved> {
        self.review.entries.iter().find(|held| held.key == *key)
    }

    fn held_mut(&mut self, key: &ReviewKey) -> Option<&mut Unresolved> {
        self.review.entries.iter_mut().find(|held| held.key == *key)
    }

    /// Puts `chosen` into the playlist for the entry `key`, then marks the entry written and
    /// keeps what the choice teaches the matcher, both before the page hears of it.
    fn choose(&mut self, key: &ReviewKey, chosen: Candidate, cx: &mut Context<Self>) {
        let (Some(feature), Some(scope)) = (self.feature(cx), self.scope.clone()) else {
            return;
        };
        let identity = self
            .session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn SongIdentity>();
        let Some(playlist) = self.held(key).map(|held| held.playlist.clone()) else {
            return;
        };
        if !self.may_write(key, &playlist) {
            return;
        }
        // a song already went in for this entry, so only that song may be chosen again
        if let Some(placed) = self.review.placed.get(key)
            && chosen.track.id.as_ref() != Some(placed)
        {
            return;
        }
        let Some(held) = self.held_mut(key).filter(|held| !held.busy) else {
            return;
        };
        held.busy = true;
        let decisions = decisions(held.proposal().as_ref(), &chosen);
        let mut entry = held.entry.clone();
        entry.outcome = EntryOutcome::Confident;
        entry.pick = Some(chosen.track.clone());
        entry.written = true;
        entry.doubts.clear();
        // the toast names the song that went in, as the catalog titles it
        let name = Some(chosen.track.name.to_string())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| held.name());
        let (job, playlist) = (held.key.job.to_string(), held.playlist.clone());
        let shown = playlist.clone();
        let (database, io) = (self.database.clone(), self.io.clone());
        // the gate, the anchors, the placement and the saved choice live in one tokio task, so
        // the gate stays held until the request is over even when a sign-out drops this side
        let session = scope.clone();
        let placing = io.clone().spawn(async move {
            let id = chosen
                .track
                .id
                .clone()
                .context("cannot add a song with no id")?;
            // the playlist's gate is held from reading the anchors until the choice is saved, so
            // a second choice made at once sees this one as an anchor
            let _held = crate::gate::hold(&[ItemId::provider(&playlist)]).await;
            // the anchors are the songs this import wrote, read as they are now
            let written = {
                let (database, job) = (database.clone(), job.clone());
                join(io.spawn_blocking(move || store::entries(&database, &job))).await?
            };
            let song = placement(&anchors(&written), entry.position, chosen.track.clone());
            // a listener's own choice has no Stop
            let never = std::sync::atomic::AtomicBool::new(false);
            let wanted = song_key(identity.as_ref(), &id);
            let named = |songs: &[TrackId]| {
                songs
                    .iter()
                    .any(|got| song_key(identity.as_ref(), got) == wanted)
            };
            match feature.place(&playlist, &[song], &never).await {
                Ok(answered) => {
                    if named(&answered.no_room) {
                        return Ok(Chosen::Full);
                    }
                    if !named(&answered.placed) {
                        return Ok(Chosen::Refused);
                    }
                }
                // a write whose answer was lost may have put the song in, so the playlist is
                // read back, and until it shows the song the entry keeps to it alone
                Err(error) if error.is::<music::UnconfirmedPlaylistWrite>() => {
                    log::warn!("imports: a reviewed song's write went unconfirmed: {error:#}");
                    let landed = feature
                        .held(&playlist)
                        .await
                        .is_ok_and(|songs| named(&songs));
                    if !landed {
                        return Ok(Chosen::Unsaved(id));
                    }
                }
                Err(error) => return Err(error),
            }
            // the song is in the playlist now, so saving the choice is tried a few times, and a
            // choice still unsaved says so rather than leaving the entry open to a second song
            for attempt in 1..=RESOLVE_ATTEMPTS {
                let saved = {
                    let (database, scope, job) = (database.clone(), scope.clone(), job.clone());
                    let (entry, decisions) = (entry.clone(), decisions.clone());
                    join(io.spawn_blocking(move || {
                        store::resolve(&database, &scope, &job, &entry, &decisions)
                    }))
                    .await
                };
                match saved {
                    Ok(()) => return anyhow::Ok(Chosen::Added),
                    Err(error) => {
                        log::warn!("imports: cannot save a reviewed song ({attempt}): {error:#}");
                    }
                }
                if attempt < RESOLVE_ATTEMPTS {
                    tokio::time::sleep(RESOLVE_WAIT).await;
                }
            }
            anyhow::Ok(Chosen::Unsaved(id))
        });
        let task = cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let placed = join(placing).await;
                this.update(cx, |this, cx| {
                    // a choice made for an account that has since gone stays with it
                    if this.scope.as_ref() != Some(&session) {
                        return;
                    }
                    this.chosen(&key, &shown, name, placed, cx)
                })
                .ok();
            }
        });
        self.review.writes.push((key.clone(), task));
        cx.notify();
    }

    /// Takes in how a choice for the entry `key` went: the row leaves the section once the song
    /// is in, and stays as it was otherwise.
    fn chosen(
        &mut self,
        key: &ReviewKey,
        playlist: &str,
        name: String,
        placed: Result<Chosen>,
        cx: &mut Context<Self>,
    ) {
        self.review.writes.retain(|(held, _)| held != key);
        match placed {
            Ok(Chosen::Added) => {
                self.review.placed.remove(key);
                self.review.entries.retain(|held| held.key != *key);
                // a read begun before the choice was saved may still hold the entry, so the
                // section is read again after it
                if self.review.load_task.is_some() {
                    self.read_review(cx);
                }
                Toasts::about(Outcome::Done, "toast-import-review-added", name, cx);
                self.changed(playlist, false, cx);
            }
            Ok(Chosen::Unsaved(song)) => {
                self.review.placed.insert(key.clone(), song);
                if let Some(held) = self.held_mut(key) {
                    held.busy = false;
                }
                Toasts::about(Outcome::Failed, "toast-import-review-failed", name, cx);
                self.changed(playlist, false, cx);
            }
            Ok(refused) => {
                if let Some(held) = self.held_mut(key) {
                    held.busy = false;
                }
                let message = match refused {
                    Chosen::Full => "toast-import-review-full",
                    _ => "toast-import-review-refused",
                };
                Toasts::about(Outcome::Failed, message, name, cx);
            }
            Err(error) => {
                log::warn!("imports: cannot add a reviewed song: {error:#}");
                if let Some(held) = self.held_mut(key) {
                    held.busy = false;
                }
                Toasts::about(Outcome::Failed, "toast-import-review-failed", name, cx);
            }
        }
        cx.notify();
    }

    /// Takes in how a skip went, and offers to undo it.
    fn skipped(
        &mut self,
        key: &ReviewKey,
        kept: Unresolved,
        saved: Result<()>,
        cx: &mut Context<Self>,
    ) {
        self.review.writes.retain(|(held, _)| held != key);
        if let Err(error) = saved {
            log::warn!("imports: cannot skip a song: {error:#}");
            if let Some(held) = self.held_mut(key) {
                held.busy = false;
            }
            Toasts::about(
                Outcome::Failed,
                "toast-import-review-skip-failed",
                kept.name(),
                cx,
            );
            cx.notify();
            return;
        }
        self.review.entries.retain(|held| held.key != *key);
        self.offer_unskip(kept, Outcome::Info, "toast-import-review-skipped", cx);
        cx.notify();
    }

    /// Posts the toast with the Fluent `key` about the skip of `kept`, offering Undo.
    fn offer_unskip(
        &self,
        kept: Unresolved,
        outcome: Outcome,
        key: &'static str,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let toast = Toast::new(outcome, key).name(kept.name()).undo(move |cx| {
            let kept = kept.clone();
            this.update(cx, |this, cx| this.unskip(kept, cx)).ok();
        });
        // posted once the toast whose Undo led here is gone: a failure merges into the same
        // failure still shown, which the view dismisses as its Undo returns, so a second
        // blocked Undo would otherwise take the offer with it
        cx.defer(move |cx| {
            Toasts::post(toast, cx);
        });
    }

    /// Undo of a skip: puts the entry back as it was, on disk first and then in the section.
    fn unskip(&mut self, kept: Unresolved, cx: &mut Context<Self>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        // another write holds the entry or its playlist for now, so Undo is offered again
        // rather than lost
        if !self.may_write(&kept.key, &kept.playlist) {
            let key = "toast-import-review-unskip-failed";
            self.offer_unskip(kept, Outcome::Failed, key, cx);
            return;
        }
        let (database, job, entry) = (
            self.database.clone(),
            kept.key.job.to_string(),
            kept.entry.clone(),
        );
        let write = self
            .io
            .spawn_blocking(move || store::save_entries(&database, &scope, &job, &[entry]));
        let key = kept.key.clone();
        let task = cx.spawn(async move |this, cx| {
            let saved = join(write).await;
            this.update(cx, |this, cx| {
                this.review.writes.retain(|(held, _)| *held != kept.key);
                match saved {
                    Ok(()) => {
                        let same = this.review.entries.iter().any(|held| held.key == kept.key);
                        // the section shows the latest import into the playlist, and a row of an
                        // earlier one stays on disk without joining it
                        let shown = this.review.playlist.as_ref()
                            == Some(&ItemId::provider(&kept.playlist))
                            && this.review.job.as_ref() == Some(&kept.key.job);
                        if shown && !same {
                            let at = this
                                .review
                                .entries
                                .partition_point(|held| held.entry.position < kept.entry.position);
                            this.review.entries.insert(
                                at,
                                Unresolved {
                                    busy: false,
                                    ..kept
                                },
                            );
                        }
                    }
                    Err(error) => {
                        log::warn!("imports: cannot undo a skip: {error:#}");
                        // the skip stands, so Undo is offered again rather than lost
                        let key = "toast-import-review-unskip-failed";
                        this.offer_unskip(kept, Outcome::Failed, key, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.review.writes.push((key, task));
    }
}

/// Adds Review and Open playlist to the toast that says how `job` ended when it made a playlist
/// and left songs for the listener, with `reveal` bringing the playlist's Not added yet section
/// into view. Any other ending's toast comes back as it was.
pub(super) fn with_review(
    toast: Toast,
    job: &Job,
    reveal: impl Fn(&mut gpui::App) + 'static,
) -> Toast {
    let unresolved = left_out(&job.counts);
    if !job.created || unresolved == 0 || matches!(job.phase, Phase::Failed | Phase::Stopped) {
        return toast;
    }
    let target = Target::Playlist(ItemId::provider(&job.playlist).as_str().to_owned().into());
    toast
        .number("review", unresolved as usize)
        .open_beside("toast-open-playlist", target.clone())
        .lead("toast-import-review", target, reveal)
}

/// How many songs of a job did not land in its playlist and are the listener's to look at:
/// uncertain or unmatched ones, ones a full playlist or the account turned away, and ones no
/// longer available. Review is offered whenever this is more than none.
pub(super) fn left_out(counts: &super::Counts) -> u32 {
    counts.unresolved + counts.full + counts.refused + counts.unavailable
}

/// Marks skipped every pending entry of `job` whose recording the listener skipped in an earlier
/// import into the same playlist, so an update of a list leaves it out again.
pub(super) async fn keep_skips(
    job: &Job,
    run: &Run,
    entries: &mut [Entry],
) -> std::result::Result<(), Halt> {
    let skipped = {
        let (database, playlist, id) = (run.database.clone(), job.playlist.clone(), job.id.clone());
        blocking(run, move || {
            store::skipped_before(&database, &playlist, &id)
        })
        .await?
    };
    let keys: HashSet<SourceKey> = skipped.iter().flat_map(SourceRecording::keys).collect();
    let changed = skip_again(entries, &keys);
    if !changed.is_empty() {
        save_entries(run, job, &changed).await?;
    }
    Ok(())
}

/// Marks skipped every pending entry that shares a key with `keys`, and answers those changed.
fn skip_again(entries: &mut [Entry], keys: &HashSet<SourceKey>) -> Vec<Entry> {
    if keys.is_empty() {
        return Vec::new();
    }
    let mut changed = Vec::new();
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.outcome == EntryOutcome::Pending)
    {
        if entry.original.keys().iter().any(|key| keys.contains(key)) {
            entry.outcome = EntryOutcome::Skipped;
            changed.push(entry.clone());
        }
    }
    changed
}

/// What choosing `chosen` for an entry teaches the matcher: the choice is the recording, and a
/// likeliest song the listener passed over for another is not.
pub(super) fn decisions(proposal: Option<&Candidate>, chosen: &Candidate) -> Vec<Decision> {
    let mut decisions = vec![Decision {
        candidate: chosen.clone(),
        confirmed: true,
    }];
    if let Some(proposal) = proposal
        && proposal.track.id.is_some()
        && proposal.track.id != chosen.track.id
    {
        decisions.push(Decision {
            candidate: proposal.clone(),
            confirmed: false,
        });
    }
    decisions
}

/// The song at source `position` with the songs it goes beside: `written` are the songs the
/// import put in, with their source positions in source order. Several anchors on each side let
/// the playlist place the song beside the nearest one the listener has not taken out since.
fn placement(written: &[(u32, TrackId)], position: u32, track: Track) -> Placed {
    let anchors = plan::anchors(written, position);
    Placed {
        track,
        after: anchors.after,
        before: anchors.before,
    }
}

/// The songs among `entries` the import wrote, with their source positions in source order, which
/// a reviewed song is placed beside.
fn anchors(entries: &[Entry]) -> Vec<(u32, TrackId)> {
    entries
        .iter()
        .filter(|entry| entry.written)
        .filter_map(|entry| Some((entry.position, entry.pick.as_ref()?.id.clone()?)))
        .collect()
}

/// The id two copies of one song share in the account's playlists.
fn song_key(identity: Option<&Arc<dyn SongIdentity>>, id: &TrackId) -> TrackId {
    let id = match identity {
        Some(identity) => identity.recording(id),
        None => id.clone(),
    };
    id.membership_key().into_owned()
}

/// Whether an import into `playlist` is under way among `jobs`, or accepted and still being
/// saved among `starting`, so a stopped import of it offers no Continue that could overtake it.
pub(super) fn importing(jobs: &[Job], starting: &[Job], playlist: &ItemId) -> bool {
    jobs.iter()
        .chain(starting)
        .any(|job| ItemId::provider(&job.playlist) == *playlist)
}

#[cfg(test)]
mod tests {
    use logic::matching::Upload;
    use music::import::{RecordingId, SourceKind};

    use super::*;

    fn song(id: &str) -> Candidate {
        Candidate::new(
            Track {
                id: Some(TrackId::Provider(id.to_owned())),
                name: id.to_owned(),
                playable: true,
                ..Track::default()
            },
            Upload::Song,
        )
    }

    fn entry(position: u32, outcome: EntryOutcome, spotify: &str) -> Entry {
        let mut original = SourceRecording::new(position, spotify);
        original.id = Some(RecordingId::new(SourceKind::Spotify, spotify));
        Entry {
            position,
            original,
            outcome,
            pick: None,
            written: false,
            doubts: Vec::new(),
            alternatives: Vec::new(),
            matcher: None,
            looked: None,
        }
    }

    fn left_with(outcome: EntryOutcome, artist: Option<&str>) -> Entry {
        let mut held = entry(0, outcome, "s0");
        held.original.title = "Yesterday".to_owned();
        held.original.artists = artist
            .map(music::import::Credit::primary)
            .into_iter()
            .collect();
        held
    }

    fn unresolved(entry: Entry) -> Unresolved {
        Unresolved {
            key: ReviewKey {
                job: "a".into(),
                position: entry.position,
            },
            playlist: "playlist".to_owned(),
            source: SourceKind::Spotify,
            entry,
            search: Searched::Idle,
            busy: false,
        }
    }

    #[test]
    fn every_song_left_out_of_the_playlist_reaches_review_with_its_reason() {
        let cases = [
            (EntryOutcome::Ambiguous, Shown::Row, Left::Unsure),
            (EntryOutcome::Unresolved, Shown::Row, Left::NoMatch),
            (EntryOutcome::Full, Shown::Row, Left::Full),
            (EntryOutcome::Refused, Shown::Row, Left::Refused),
            (EntryOutcome::Unavailable, Shown::Row, Left::Unavailable),
        ];
        for (outcome, shown, left) in cases {
            let held = left_with(outcome, Some("The Beatles"));
            assert_eq!(Unresolved::shown(&held), shown, "{outcome:?}");
            assert_eq!(unresolved(held).left(), left, "{outcome:?}");
        }
        // an unavailable song its source named no artist for is only counted
        let nameless = left_with(EntryOutcome::Unavailable, None);
        assert_eq!(Unresolved::shown(&nameless), Shown::Counted);
        // what went in, repeats, skips and earlier songs are not the listener's to look at
        for outcome in [
            EntryOutcome::Confident,
            EntryOutcome::Repeat { of: 0 },
            EntryOutcome::Skipped,
            EntryOutcome::Earlier,
            EntryOutcome::Pending,
        ] {
            assert_eq!(
                Unresolved::shown(&left_with(outcome, Some("A"))),
                Shown::Hidden
            );
        }
        let mut written = left_with(EntryOutcome::Refused, Some("A"));
        written.written = true;
        assert_eq!(Unresolved::shown(&written), Shown::Hidden);
    }

    #[test]
    fn find_another_starts_from_the_songs_own_title_and_artist() {
        let unavailable = unresolved(left_with(EntryOutcome::Unavailable, Some("The Beatles")));
        assert_eq!(
            unavailable.query().as_deref(),
            Some("Yesterday The Beatles")
        );
        assert!(unavailable.proposal().is_none());
        let untitled = unresolved(left_with(EntryOutcome::Unresolved, None));
        assert_eq!(untitled.query().as_deref(), Some("Yesterday"));
        let counts = super::super::Counts {
            unresolved: 1,
            full: 1,
            refused: 1,
            unavailable: 1,
            repeats: 5,
            ..Default::default()
        };
        assert_eq!(left_out(&counts), 4);
    }

    #[test]
    fn accepting_the_proposal_only_confirms_it() {
        let best = song("best");
        assert_eq!(
            decisions(Some(&best), &best),
            [Decision {
                candidate: best.clone(),
                confirmed: true
            }]
        );
    }

    #[test]
    fn using_another_song_also_rejects_the_proposal_passed_over() {
        let (best, other) = (song("best"), song("other"));
        assert_eq!(
            decisions(Some(&best), &other),
            [
                Decision {
                    candidate: other.clone(),
                    confirmed: true
                },
                Decision {
                    candidate: best.clone(),
                    confirmed: false
                }
            ]
        );
        // nothing was proposed for an entry nothing matched, so nothing is rejected
        assert_eq!(decisions(None, &other).len(), 1);
    }

    #[test]
    fn a_second_choice_made_at_once_lands_after_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let database = storage::Database::at(dir.path().join("state.sqlite"));
        let scope = store::admit("musicat:reviewer");
        let job = Job {
            id: "a".to_owned(),
            batch: "a".to_owned(),
            refresh: false,
            source: music::import::SourceRef {
                kind: SourceKind::Spotify,
                list: music::import::ListKind::Playlist,
                id: "list".to_owned(),
                region: None,
            },
            name: "Road trip".to_owned(),
            artwork: None,
            expected: Some(3),
            completeness: music::import::Completeness::Whole,
            part: 1,
            playlist: "playlist".to_owned(),
            created: true,
            create_sent: true,
            phase: Phase::NeedsAttention,
            failure: None,
            started_at: 1,
            counts: Default::default(),
            revisit: false,
            stop_asked: false,
        };
        store::save_job(&database, &scope, &job).unwrap();
        let mut first = entry(0, EntryOutcome::Confident, "s0");
        first.pick = Some(song("zero").track);
        first.written = true;
        let neighbours = [
            first,
            entry(1, EntryOutcome::Ambiguous, "s1"),
            entry(2, EntryOutcome::Ambiguous, "s2"),
        ];
        store::save_entries(&database, &scope, "a", &neighbours).unwrap();

        // the first choice is saved while it holds the gate
        let mut chosen = neighbours[1].clone();
        chosen.outcome = EntryOutcome::Confident;
        chosen.pick = Some(song("one").track);
        chosen.written = true;
        store::resolve(
            &database,
            &scope,
            "a",
            &chosen,
            &decisions(None, &song("one")),
        )
        .unwrap();

        // the second, waiting on the gate, reads its anchors only then and goes after the first
        let read = store::entries(&database, "a").unwrap();
        let placed = placement(&anchors(&read), 2, song("two").track);
        let id = |id: &str| TrackId::Provider(id.to_owned());
        assert_eq!(placed.after, [id("one"), id("zero")]);
        assert!(placed.before.is_empty());
    }

    #[test]
    fn a_song_goes_between_its_nearest_written_neighbours_with_more_to_fall_back_on() {
        let id = |id: &str| TrackId::Provider(id.to_owned());
        // positions 2, 3 and 5 were left out, so they are no anchors
        let written = [(0, id("a")), (1, id("b")), (4, id("e")), (6, id("g"))];
        let placed = placement(&written, 3, song("d").track);
        assert_eq!(placed.after, [id("b"), id("a")]);
        assert_eq!(placed.before, [id("e"), id("g")]);
        // with nothing written before it, it goes before the first written song
        let first = placement(&written[2..], 0, song("x").track);
        assert!(first.after.is_empty());
        assert_eq!(first.before, [id("e"), id("g")]);
    }

    #[test]
    fn a_skipped_recording_stays_skipped_when_the_list_is_imported_again() {
        let skipped = entry(7, EntryOutcome::Skipped, "s-skipped");
        let keys: HashSet<SourceKey> = skipped.original.keys().into_iter().collect();
        let mut entries = [
            entry(0, EntryOutcome::Pending, "s-kept"),
            entry(1, EntryOutcome::Pending, "s-skipped"),
            entry(2, EntryOutcome::Confident, "s-skipped"),
        ];
        let changed = skip_again(&mut entries, &keys);
        assert_eq!(changed.len(), 1);
        assert_eq!(entries[0].outcome, EntryOutcome::Pending);
        assert_eq!(entries[1].outcome, EntryOutcome::Skipped);
        // a song already decided is left as it is
        assert_eq!(entries[2].outcome, EntryOutcome::Confident);
    }

    #[test]
    fn a_stopped_import_says_what_went_in_and_what_is_left_until_dismissed() {
        let mut added = entry(0, EntryOutcome::Confident, "s0");
        added.written = true;
        let mut carried = entry(1, EntryOutcome::Earlier, "s1");
        carried.written = true;
        let entries = [
            added,
            carried,
            // decided but not written when Stop came: still to go in
            entry(2, EntryOutcome::Confident, "s2"),
            // left for review, which the section lists, not the notice
            entry(3, EntryOutcome::Ambiguous, "s3"),
            entry(4, EntryOutcome::Unavailable, "s4"),
            // never reached
            entry(5, EntryOutcome::Pending, "s5"),
            entry(6, EntryOutcome::Pending, "s6"),
        ];
        assert_eq!(
            Stopped::of(Phase::Stopped, false, &entries),
            Some(Stopped { added: 2, left: 3 })
        );
        // a dismissed notice stays away
        assert_eq!(Stopped::of(Phase::Stopped, true, &entries), None);
        // an import that ended any other way has no notice
        for phase in [
            Phase::Retrieving,
            Phase::Matching,
            Phase::Saving,
            Phase::Done,
            Phase::NeedsAttention,
            Phase::Failed,
        ] {
            assert_eq!(Stopped::of(phase, false, &entries), None, "{phase:?}");
        }
        // one stopped after its last write has nothing to carry on
        assert_eq!(Stopped::of(Phase::Stopped, false, &entries[..2]), None);
    }
}
