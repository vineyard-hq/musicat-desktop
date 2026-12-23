//! A YouTube account connected beside the account the app runs on. It has a cookie sign-in of
//! its own, kept apart from the provider's, and a client that only ever reads: no cast remote, no
//! playback and no write feature, and the client itself never leaves this module.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::SystemTime;

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use music::linked::{CouldReturn, Link, LinkedLibrary, NotConnected, Stored};
use music::{
    Album, InputSource, ItemId, Playlist, PlaylistDetail, PlaylistPreview, PromptSink, SignIn,
    SignInFailure, SignInProblem, SignInPrompt, Track, UserProfile, WebSignIn, credentials,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;
use tokio::task::AbortHandle;
use ytmusic::YtMusic;
use ytmusic::library::LIKED_SONGS;

use crate::client::{EPISODES, FIRST_BATCH, MAX_CONTINUATIONS, Pages};
use crate::{accounts, auth, wire};

/// The accounts folder every connected account is kept under, apart from the providers' own
/// sign-ins, so a full YouTube sign-in an older build left is neither reused nor overwritten.
const FOLDER: &str = "linked";
/// The folder of the YouTube connection inside it.
const SERVICE: &str = "youtube";
/// What the service is called, a name and not a phrase, so it reads the same in every language.
const SERVICE_NAME: &str = "YouTube Music";
/// What the file name of a connection's cookie store starts and ends with. Each connection gets
/// a store of its own, named in its record, so a late write of an ended connection can only
/// bring back a file nothing reads.
const STORE_PREFIX: &str = "cookies-";
const STORE_SUFFIX: &str = ".json";
/// How many hex digits name a cookie store, the width [`fresh_store`] writes.
const STORE_STAMP: usize = 32;
/// How many random characters end the name of a staged file.
const STAGING: usize = 6;
/// What the name of a file starts with while [`credentials::write`] stages it, before the rename.
const STAGED: &str = ".tmp";
/// What the name of a cookie store starts with while the pinned `ytmusic` stages it.
const STAGED_STORE: &str = ".cookies-";
/// The most rows of a connected playlist looked at before they go out to the page, so a long
/// playlist fills in as it is read.
const MATCH_BATCH: usize = 24;
/// How many videos are looked up at a time, the number the pinned `ytmusic` itself keeps to.
const LOOKUPS: usize = 6;
/// The file that marks a connection as ended while something of it could not be removed. With
/// it in the folder nothing there is read, and the next launch tries the removal again.
const ENDING: &str = "ending";

/// Writes one of the connection's files, as [`credentials::write`] does.
type Write = fn(&Path, &[u8]) -> Result<()>;
/// Removes one of the connection's files, as [`credentials::try_remove`] does.
type Remove = fn(&Path) -> Result<()>;

/// What a connection keeps on disk. It is never printed, since it holds the cookies.
#[derive(Serialize, Deserialize)]
struct Record {
    /// The id of the Musicat account that connected, which alone may use the connection.
    owner: String,
    /// The `Cookie` header the connection was made with, which seeds the store when it is gone.
    cookies: String,
    authuser: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page_id: Option<String>,
    /// The channel's name when it was connected, shown while YouTube cannot be asked.
    name: String,
    /// The file name of the cookie store Google's rotations are written back to.
    store: String,
}

/// The connected account's client and the cookie store it writes to. Everything that asks
/// YouTube holds one of these for as long as the request runs.
struct Live {
    api: YtMusic,
    /// A guest over the public catalogue, which finds the song a video of a playlist plays as.
    /// Nothing is searched for under the connected account's name. The guest is this
    /// connection's own, so it and whatever it holds go when the connection does.
    guest: YtMusic,
    /// What the guest has answered while this connection lasted.
    matches: Matches,
    /// The Musicat account the connection is live for, which alone reads through it.
    owner: String,
    cookies: PathBuf,
    /// Whether the connection has ended. A request still in flight may write the store once
    /// more, so the store is removed again when the last holder lets go.
    left: AtomicBool,
}

impl Live {
    fn left(&self) -> bool {
        self.left.load(Ordering::Acquire)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if self.left() {
            credentials::remove(&self.cookies);
        }
    }
}

#[derive(Default)]
struct State {
    /// Counts what ends or replaces a connection, so a sign-in or restore overtaken by one of
    /// those keeps nothing and asks YouTube nothing more.
    serial: u64,
    /// What the last sign-in found, held in memory until the app takes it with `keep`.
    staged: Option<(u64, Record)>,
    live: Option<Arc<Live>>,
    /// Every client opened in this run that something may still hold.
    opened: Vec<Weak<Live>>,
    /// The loop that rotates the live connection's cookies, stopped with the connection.
    rotation: Option<AbortHandle>,
    /// Whether the connection was ended in this run. Whatever could not be removed then is
    /// never read again.
    ended: bool,
}

impl State {
    /// Ends every client opened so far, the live one included.
    fn retire(&mut self) {
        self.stop_rotation();
        for live in self.opened.drain(..).filter_map(|live| live.upgrade()) {
            live.left.store(true, Ordering::Release);
        }
        self.live = None;
    }

    /// Stops the rotation loop, in the middle of a request when it is in one.
    fn stop_rotation(&mut self) {
        if let Some(rotation) = self.rotation.take() {
            rotation.abort();
        }
    }
}

/// The YouTube account connected beside the Musicat account, as `YouTubeProvider::linked` hands
/// it out.
pub(crate) struct Linked {
    folder: PathBuf,
    write: Write,
    remove: Remove,
    state: Mutex<State>,
}

impl Linked {
    pub(crate) fn new() -> Self {
        Self::at(
            credentials::dir(FOLDER).join(SERVICE),
            credentials::write,
            credentials::try_remove,
        )
    }

    /// The connection kept in `folder`. One an earlier run ended but could not remove is removed
    /// now, before anything can read it.
    fn at(folder: PathBuf, write: Write, remove: Remove) -> Self {
        let linked = Self {
            folder,
            write,
            remove,
            state: Mutex::default(),
        };
        linked.tidy();
        linked
    }

    /// Finishes at launch what an ended connection or a crash left, before anything can read
    /// it, and only on what the folder plainly says: a mark of an ended connection or a record
    /// emptied in its place ends the removal, and with no record at all the files left beside
    /// one go. A record that is there and cannot be read or understood right now, as while
    /// another program holds it, is left exactly as it is, with everything beside it.
    fn tidy(&self) {
        if self.elsewhere() {
            return;
        }
        let marked = matches!(self.ending_file().try_exists(), Ok(true));
        let emptied = std::fs::symlink_metadata(self.record_file())
            .is_ok_and(|record| record.is_file() && record.len() == 0);
        let tidied = match marked || emptied {
            true => self.purge(),
            false if matches!(self.record_file().try_exists(), Ok(false)) => self.sweep(None),
            false => Ok(()),
        };
        if let Err(error) = tidied {
            log::warn!("youtube: {error:#}");
        }
    }

    /// Whether something stands in the folder's place that is not a folder of the connection's
    /// own: a link or a junction, which lead somewhere else. Nothing is read, written or
    /// removed through one, since what lies behind it is not the connection's.
    fn elsewhere(&self) -> bool {
        std::fs::symlink_metadata(&self.folder).is_ok_and(|folder| !folder.is_dir())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record_file(&self) -> PathBuf {
        self.folder.join(credentials::FILE)
    }

    fn ending_file(&self) -> PathBuf {
        self.folder.join(ENDING)
    }

    /// Whether the folder carries the mark of an ended connection. When that cannot be told,
    /// as when the folder cannot be looked into, it counts as marked: nothing is read from a
    /// folder that may hold a sign-in the listener ended.
    fn marked(&self) -> bool {
        !matches!(self.ending_file().try_exists(), Ok(false))
    }

    /// The stored record, or nothing when there is none, it cannot be trusted, or the connection
    /// was ended and is only still on disk because it could not be removed.
    fn record(&self) -> Option<Record> {
        if self.elsewhere() || self.marked() {
            return None;
        }
        let body = std::fs::read(self.record_file()).ok()?;
        match serde_json::from_slice::<Record>(&body) {
            Ok(record) if is_store(&record.store) => Some(record),
            Ok(_) => {
                log::warn!("youtube: the stored connection names no cookie store of its own");
                None
            }
            Err(error) => {
                log::warn!(
                    "youtube: cannot read the stored connection: {:?} at line {} column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                );
                None
            }
        }
    }

    /// A client over `record`'s cookies that writes Google's rotations to the record's store.
    fn open(&self, state: &mut State, record: &Record) -> Arc<Live> {
        let cookies = self.folder.join(&record.store);
        let api = YtMusic::with_cookies(record.cookies.as_str()).as_user(record.authuser);
        let api = match &record.page_id {
            Some(page) => api.as_page(page),
            None => api,
        };
        let live = Arc::new(Live {
            api: api.persist_cookies(cookies.clone()),
            guest: YtMusic::anonymous(),
            matches: Matches::default(),
            owner: record.owner.clone(),
            cookies,
            left: AtomicBool::new(false),
        });
        state.opened.retain(|opened| opened.strong_count() > 0);
        state.opened.push(Arc::downgrade(&live));
        live
    }

    /// Starts a sign-in and answers the serial it has to finish under. What an earlier one
    /// found and nobody took is dropped.
    fn begin(&self) -> u64 {
        let mut state = self.state();
        state.serial += 1;
        state.staged = None;
        state.serial
    }

    /// Holds what the sign-in that began at `serial` found, for `keep` to store, unless it has
    /// been overtaken.
    fn stage(&self, serial: u64, record: Record) -> Result<()> {
        let mut state = self.state();
        if state.serial != serial {
            return Err(failure(SignInProblem::Cancelled));
        }
        state.staged = Some((serial, record));
        Ok(())
    }

    /// Stores `record` and goes live on it, in place of whatever was connected. The record is
    /// written before the old connection ends, so a failure leaves that one as it was. Must run
    /// inside the tokio runtime.
    fn install(&self, state: &mut State, record: &Record) -> Result<()> {
        if self.elsewhere() {
            bail!("cannot store the youtube connection: its folder leads somewhere else");
        }
        let body =
            serde_json::to_vec_pretty(record).context("cannot encode the youtube connection")?;
        (self.write)(&self.record_file(), &body).context("cannot store the youtube connection")?;
        // The mark of a connection ended earlier hides whatever lies in the folder, so it goes
        // only once this record has taken the old one's place. A crash in between leaves the
        // mark, and the next launch removes the new record rather than read the old one. A
        // mark that will not go would do the same, so the record is taken back and nothing
        // connects.
        if let Err(error) = (self.remove)(&self.ending_file()) {
            if let Err(left) = (self.remove)(&self.record_file()) {
                log::warn!("youtube: {left:#}");
            }
            return Err(error.context("cannot store the youtube connection"));
        }
        state.ended = false;
        state.retire();
        if let Err(error) = self.sweep(Some(&record.store)) {
            log::warn!("youtube: an earlier connection's cookies are still on disk: {error:#}");
        }
        let live = self.open(state, record);
        state.rotation = Some(keep_fresh(Arc::downgrade(&live), SystemTime::now()));
        state.live = Some(live);
        Ok(())
    }

    /// Whether the work that began at `serial` over `live` may still ask YouTube anything: no
    /// sign-out, disconnect or newer sign-in has overtaken it.
    fn current(&self, serial: u64, live: &Live) -> bool {
        self.state().serial == serial && !live.left()
    }

    /// A read through the connection live for `owner`, or [`NotConnected`] when there is none
    /// or it is live for another account.
    fn reading(&self, owner: &str) -> Result<Reading<'_>> {
        let live = self
            .state()
            .live
            .clone()
            .filter(|live| live.owner == owner)
            .ok_or_else(|| anyhow::Error::new(NotConnected))?;
        Ok(Reading { linked: self, live })
    }

    /// Whether `live` is still the connection in use: not ended, not let go at a sign-out and
    /// not replaced by another sign-in.
    fn holds(&self, live: &Arc<Live>) -> bool {
        !live.left()
            && self
                .state()
                .live
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, live))
    }

    /// Tells a read that failed because the sign-in is over from one that only failed: a refusal
    /// of the cookies carries [`NotConnected`], and a busy, broken or missing answer stays what
    /// it was, to be tried again.
    fn judged<T>(read: Result<T>) -> Result<T> {
        read.map_err(|error| match auth::rejected(&error) {
            true => error.context(NotConnected),
            false => error,
        })
    }

    /// Removes the credential files in the folder that nothing reads any more, and answers
    /// whether all of them are gone: the cookie stores of earlier connections, every one but
    /// `keep`, which the record names, and the half-written files a crash left behind. Only
    /// files with one of the connection's own names go, whatever else lies there.
    fn sweep(&self, keep: Option<&str>) -> Result<()> {
        if self.elsewhere() {
            return Ok(());
        }
        let entries = match std::fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => bail!("cannot list the connection's folder: {}", error.kind()),
        };
        let mut swept = Ok(());
        for entry in entries {
            let name = match entry.map(|entry| entry.file_name().into_string()) {
                Ok(Ok(name)) => name,
                Ok(Err(_)) => continue,
                Err(error) => {
                    swept = Err(anyhow!(
                        "cannot list the connection's folder: {}",
                        error.kind()
                    ));
                    continue;
                }
            };
            if artefact(&name)
                && Some(name.as_str()) != keep
                && let Err(error) = (self.remove)(&self.folder.join(&name))
            {
                swept = Err(error);
            }
        }
        swept
    }

    /// Removes everything the connection stored and answers whether it is all gone. The folder
    /// is marked first, so that whatever cannot be removed now is never read again, by this run
    /// or a later one, and the next launch tries the removal again. When the record can be
    /// neither removed nor marked nor emptied where it lies, the error carries [`CouldReturn`].
    fn purge(&self) -> Result<()> {
        // only a folder known to be absent has nothing in it to remove, and one that leads
        // somewhere else holds nothing of the connection's
        if self.elsewhere() || matches!(self.folder.try_exists(), Ok(false)) {
            return Ok(());
        }
        let marked = (self.write)(&self.ending_file(), b"");
        // both are tried, so one that is stuck does not leave the other behind
        let record = (self.remove)(&self.record_file());
        let rest = self.sweep(None);
        let Err(error) = record.and(rest) else {
            if let Err(error) = (self.remove)(&self.ending_file()) {
                log::debug!("youtube: the ended connection's mark stays: {error:#}");
            }
            return Ok(());
        };
        let error = error.context("cannot remove the youtube connection");
        let gone = matches!(self.record_file().try_exists(), Ok(false));
        if gone || marked.is_ok() {
            return Err(error);
        }
        // Neither removed nor hidden behind a mark. Emptying the record where it lies needs no
        // room in the folder, and an empty record connects nothing. A link in the record's
        // place is not emptied, since what it leads to is not the connection's.
        let own =
            std::fs::symlink_metadata(self.record_file()).is_ok_and(|record| record.is_file());
        let emptied = match own {
            true => std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(self.record_file())
                .map(drop),
            false => Err(std::io::ErrorKind::Unsupported.into()),
        };
        match emptied {
            Ok(()) => Err(error),
            Err(_) => {
                log::warn!("youtube: the ended connection's sign-in is still readable on disk");
                Err(error.context(CouldReturn))
            }
        }
    }
}

#[async_trait]
impl LinkedLibrary for Linked {
    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Secret]
    }

    fn web_sign_in(&self) -> Option<WebSignIn> {
        Some(crate::web_sign_in())
    }

    async fn connect(
        &self,
        owner: &str,
        method: SignIn,
        prompt: PromptSink,
        mut input: InputSource,
    ) -> Result<UserProfile> {
        if method != SignIn::Secret {
            bail!("youtube connects with browser cookies alone");
        }
        let serial = self.begin();
        prompt(SignInPrompt::Secret);
        let Some(cookies) = input.recv().await else {
            return Err(failure(SignInProblem::Cancelled));
        };
        let cookies = auth::header(&cookies)
            .map_err(|error| error.context(SignInFailure(SignInProblem::Cookies)))?;

        // Only a refusal says the cookies are no good. Anything else YouTube answers with, or
        // no answer at all, leaves them untried.
        let proceed = || self.state().serial == serial;
        let found = match accounts::discover(&cookies, &proceed).await {
            Ok(found) => found,
            // given up while an account was being asked: nothing more is sent or kept
            Err(_) if !proceed() => return Err(failure(SignInProblem::Cancelled)),
            Err(error) if auth::rejected(&error) => Vec::new(),
            Err(error) => return Err(out_of_reach(error)),
        };
        let account = match found.len() {
            0 => return Err(failure(SignInProblem::Cookies)),
            1 => &found[0],
            _ => crate::pick(&found, &prompt, &mut input)
                .await
                .map_err(|error| error.context(SignInFailure(SignInProblem::Cancelled)))?,
        };
        let profile = wire::profile(account.identity.profile.clone());
        let record = Record {
            owner: owner.to_owned(),
            cookies,
            authuser: account.index,
            page_id: account.identity.page_id.clone(),
            name: profile.display_name.clone(),
            store: fresh_store(),
        };
        self.stage(serial, record)?;
        Ok(profile)
    }

    fn keep(&self) -> Result<()> {
        let mut state = self.state();
        let Some((serial, record)) = state.staged.take() else {
            return Err(failure(SignInProblem::Cancelled));
        };
        if state.serial != serial {
            return Err(failure(SignInProblem::Cancelled));
        }
        self.install(&mut state, &record)?;
        log::debug!("youtube: connected an account beside the app's own");
        Ok(())
    }

    fn abandon(&self) {
        let mut state = self.state();
        state.serial += 1;
        state.staged = None;
    }

    fn epoch(&self) -> u64 {
        self.state().serial
    }

    async fn restore(&self, owner: &str, epoch: u64) -> Result<Link> {
        let (live, serial, rotated) = {
            let mut state = self.state();
            // a sign-out or disconnect that came before this first ran leaves nothing to try
            if state.ended || state.serial != epoch {
                return Ok(Link::Absent);
            }
            let Some(record) = self.record() else {
                return Ok(Link::Absent);
            };
            if record.owner != owner {
                return Ok(Link::Absent);
            }
            if let Err(error) = self.sweep(Some(&record.store)) {
                log::warn!("youtube: an earlier connection's cookies are still on disk: {error:#}");
            }
            let rotated = std::fs::metadata(self.folder.join(&record.store))
                .and_then(|meta| meta.modified())
                .ok()
                .filter(|at| at.elapsed().is_ok_and(|elapsed| elapsed < crate::ROTATION));
            (self.open(&mut state, &record), state.serial, rotated)
        };
        // A sign-out or disconnect may land while a request is out. Nothing more is asked of
        // YouTube with these cookies once it has.
        if rotated.is_none() {
            if !self.current(serial, &live) {
                return Ok(Link::Absent);
            }
            if let Err(error) = live.api.rotate_cookies().await {
                log::warn!(
                    "youtube: cannot rotate the connected account's cookies: {}",
                    music::trouble::log_category(error)
                );
            }
        }
        if !self.current(serial, &live) {
            return Ok(Link::Absent);
        }
        match live.api.profile().await {
            Ok(profile) => {
                let mut state = self.state();
                if state.serial != serial || live.left() {
                    return Ok(Link::Absent);
                }
                state.stop_rotation();
                state.rotation = Some(keep_fresh(
                    Arc::downgrade(&live),
                    rotated.unwrap_or_else(SystemTime::now),
                ));
                state.live = Some(live);
                log::debug!("youtube: restored the connected account");
                Ok(Link::Connected(wire::profile(profile)))
            }
            // Only a refusal of the cookies means the sign-in is over. A busy or broken
            // answer, like no answer, says nothing about it.
            Err(error) if auth::rejected(&error) => {
                log::warn!("youtube: the connected account's sign-in is no longer accepted");
                Ok(Link::Stale)
            }
            Err(error) => Err(out_of_reach(error)),
        }
    }

    fn release(&self) {
        let mut state = self.state();
        state.serial += 1;
        state.staged = None;
        state.stop_rotation();
        state.live = None;
    }

    fn disconnect(&self) -> Result<()> {
        let mut state = self.state();
        state.serial += 1;
        state.staged = None;
        state.retire();
        state.ended = true;
        self.purge()
    }

    fn stored(&self) -> Option<Stored> {
        if self.state().ended {
            return None;
        }
        self.record().map(|record| Stored {
            connection: connection(&record.store),
            owner: record.owner,
            name: record.name,
        })
    }

    async fn playlists(&self, owner: &str) -> Result<Vec<Playlist>> {
        let reading = self.reading(owner)?;
        let playlists = Self::judged(reading.api()?.library_playlists().await)?;
        // The library grid leaves Liked Music out, so its page is read for its name, cover and
        // count. A list without it would take the place of a fuller one read earlier, so a read
        // that cannot get it fails whole and the next one tries again.
        let liked = Self::judged(reading.api()?.playlist_page(LIKED_SONGS).await)?;
        let liked = read_only(wire::playlist(liked.playlist, false, false));
        reading.done(
            std::iter::once(liked)
                .chain(playlists.into_iter().filter_map(listed))
                .collect(),
        )
    }

    async fn albums(&self, owner: &str) -> Result<Vec<Album>> {
        let reading = self.reading(owner)?;
        let albums = Self::judged(reading.api()?.library_albums().await)?;
        reading.done(albums.into_iter().map(wire::album).collect())
    }

    async fn playlist(
        &self,
        owner: &str,
        id: &str,
        preview: Option<Sender<PlaylistPreview>>,
    ) -> Result<PlaylistDetail> {
        let reading = self.reading(owner)?;
        let detail = public_playlist(&reading.pages(), &reading, id, preview).await?;
        reading.done(detail)
    }
}

/// One read through the connection, holding its client for as long as the read runs. The
/// connection can end, be let go or be replaced while it does, so every request of the read
/// first checks that it has not, and so does the answer before it is handed back: a read
/// overtaken that way asks nothing more and answers [`NotConnected`].
struct Reading<'a> {
    linked: &'a Linked,
    live: Arc<Live>,
}

impl Reading<'_> {
    /// Fails once the connection this read began under is no longer the one in use.
    fn holds(&self) -> Result<()> {
        match self.linked.holds(&self.live) {
            true => Ok(()),
            false => Err(anyhow::Error::new(NotConnected)),
        }
    }

    /// The client, for the one request that follows.
    fn api(&self) -> Result<&YtMusic> {
        self.holds()?;
        Ok(&self.live.api)
    }

    /// The pages of a playlist, each asked of the client only while the connection holds.
    fn pages(&self) -> Fenced<'_, YtMusic> {
        Fenced {
            reading: self,
            pages: &self.live.api,
        }
    }

    /// `answer`, unless the connection went while it was read.
    fn done<T>(&self, answer: T) -> Result<T> {
        self.holds()?;
        Ok(answer)
    }
}

/// Finds the public song a video of a playlist plays as. `Ok(None)` says the catalogue was asked
/// and has none. An error says it could not be asked, which is no answer at all: the video may
/// well have a song.
#[async_trait]
trait Matching: Sync {
    /// Fails once nothing more may be made of the rows, as when the connection they were read
    /// through is gone.
    fn holds(&self) -> Result<()> {
        Ok(())
    }

    /// The catalogue's own song for `video`, whole: nothing of it comes from `video`.
    async fn song_of(&self, video: &ytmusic::Track) -> Result<Option<ytmusic::Track>>;
}

/// The guest's lookup for one read. It carries no cookies, but it asks the public catalogue
/// about the title and artists of the connected account's row, so it stops with the connection
/// too, and what it learnt is kept only for as long as the connection is.
#[async_trait]
impl Matching for Reading<'_> {
    fn holds(&self) -> Result<()> {
        Reading::holds(self)
    }

    async fn song_of(&self, video: &ytmusic::Track) -> Result<Option<ytmusic::Track>> {
        Reading::holds(self)?;
        let live = &self.live;
        // an answer that comes back after the connection went is handed on and not kept
        live.matches
            .through(video, live.guest.resolve_song(video), || {
                Reading::holds(self).is_ok()
            })
            .await
    }
}

/// What a connection's guest has answered so far, by the video asked about, so a playlist
/// opened again is not searched for again. Only an answer is kept: a lookup that failed is
/// asked again the next time.
#[derive(Default)]
struct Matches(Mutex<HashMap<String, Option<ytmusic::Track>>>);

impl Matches {
    fn answers(&self) -> MutexGuard<'_, HashMap<String, Option<ytmusic::Track>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The answer kept for `video`, or the one `lookup` gives, which is kept when it is one and
    /// `keep` still says so once it has come.
    async fn through(
        &self,
        video: &ytmusic::Track,
        lookup: impl Future<Output = Result<Option<ytmusic::Track>>> + Send,
        keep: impl Fn() -> bool + Send,
    ) -> Result<Option<ytmusic::Track>> {
        let Some(id) = video.video_id.as_ref() else {
            return lookup.await;
        };
        if let Some(known) = self.answers().get(id) {
            return Ok(known.clone());
        }
        let answer = lookup.await?;
        if keep() {
            self.answers().insert(id.clone(), answer.clone());
        }
        Ok(answer)
    }
}

/// A playlist's pages as `pages` answers them, asked for only while `reading` holds.
struct Fenced<'a, P> {
    reading: &'a Reading<'a>,
    pages: &'a P,
}

#[async_trait]
impl<P: Pages> Pages for Fenced<'_, P> {
    async fn first(&self, playlist_id: &str) -> Result<ytmusic::PlaylistDetail> {
        self.reading.holds()?;
        Linked::judged(self.pages.first(playlist_id).await)
    }

    async fn more(&self, token: &str) -> Result<ytmusic::PlaylistPage> {
        self.reading.holds()?;
        Linked::judged(self.pages.more(token).await)
    }
}

/// Reads the whole playlist `id` from `pages` and answers what of it is public: the rows
/// [`named`] admits, in order, under a header that counts the rows it left out. The rows are
/// looked at a batch at a time, the first one small so the page has something to show early
/// and each later one twice the last up to [`MATCH_BATCH`], and every batch goes out through
/// `preview` as it is done, under a header with no count yet, since only the whole read knows
/// it. Once nobody listens to `preview` the read stops.
///
/// The answer is marked incomplete when the read stopped after [`MAX_CONTINUATIONS`] pages
/// past the first, or when it could not find out what some video is.
async fn public_playlist(
    pages: &impl Pages,
    matching: &impl Matching,
    id: &str,
    preview: Option<Sender<PlaylistPreview>>,
) -> Result<PlaylistDetail> {
    let first = pages.first(id).await?;
    let header = read_only(wire::playlist(first.playlist, false, first.public));
    let mut tracks = Vec::new();
    let mut left_out = 0;
    let mut incomplete = false;
    let mut waiting = first.tracks;
    let mut next = first.continuation;
    let mut batch = FIRST_BATCH;
    let mut read = 0;
    loop {
        while !waiting.is_empty() {
            let rest = waiting.split_off(batch.min(waiting.len()));
            let rows = std::mem::replace(&mut waiting, rest);
            let named = named(matching, rows).await?;
            left_out += named.left_out;
            incomplete |= named.unknown > 0;
            if let Some(preview) = &preview {
                let early = PlaylistPreview {
                    playlist: header.clone(),
                    tracks: named.tracks.clone(),
                };
                if preview.send(early).await.is_err() {
                    bail!("the page that asked for the playlist no longer waits for it");
                }
            }
            tracks.extend(named.tracks);
            batch = batch.saturating_mul(2).min(MATCH_BATCH);
        }
        let Some(token) = next.take() else {
            break;
        };
        if read == MAX_CONTINUATIONS {
            log::warn!(
                "youtube: stopped reading a connected playlist after {} songs, it is cut short",
                tracks.len()
            );
            incomplete = true;
            break;
        }
        read += 1;
        let more = pages.more(&token).await?;
        waiting = more.tracks;
        next = more.continuation;
    }
    Ok(PlaylistDetail {
        playlist: Playlist {
            left_out,
            incomplete,
            ..header
        },
        tracks,
        continuation: None,
    })
}

/// What [`named`] made of a batch of rows.
struct Named {
    /// The songs of the public catalogue among them, in order.
    tracks: Vec<Track>,
    /// How many rows the catalogue was found to have no song for, the account's uploads with
    /// them.
    left_out: u32,
    /// How many videos could not be looked up, so nobody knows whether they have a song.
    unknown: u32,
}

/// The rows among `rows` that are songs of the public catalogue, as the tracks a guest's search
/// would answer. A row that already is such a song is admitted as the catalogue lists it. A
/// video is admitted as the song the matching found for it, and then every field of the track
/// is that song's: nothing of the account's row is carried over but its place in the list.
///
/// Everything else never becomes a track. A file the account uploaded is not even asked about,
/// and a video the catalogue has no song for may be private: both are counted as left out. A
/// video whose lookup failed is not counted as that, since it may have a song: it is counted
/// as unknown. Nothing of any of those rows leaves this function but the two numbers.
///
/// It fails only when the connection is gone, which ends the read before any of the rows is
/// admitted, a song that needs no lookup included.
async fn named(matching: &impl Matching, rows: Vec<ytmusic::Track>) -> Result<Named> {
    matching.holds()?;
    let lookups = rows.into_iter().map(|row| async move {
        if wire::uploaded(&row) {
            return Ok(None);
        }
        match row.is_video() {
            true => matching.song_of(&row).await,
            false => Ok(Some(row)),
        }
    });
    let mut answers = stream::iter(lookups).buffered(LOOKUPS);
    let mut named = Named {
        tracks: Vec::new(),
        left_out: 0,
        unknown: 0,
    };
    while let Some(answer) = answers.next().await {
        match answer {
            // a video handed back in place of a song is no song
            Ok(Some(song)) if !song.is_video() => named.tracks.push(wire::track(song)),
            Ok(_) => named.left_out += 1,
            Err(error) if NotConnected::of(&error) => return Err(error),
            Err(error) => {
                log::warn!(
                    "youtube: cannot look up the song of a connected playlist's video: {}",
                    music::trouble::log_category(error)
                );
                named.unknown += 1;
            }
        }
    }
    Ok(named)
}

/// A playlist of the connected account as the library lists it: under a linked id, owned by
/// nobody the app can edit as and read-only, whoever made it, so no screen offers to change it.
/// The saved-episodes list YouTube keeps for podcasts is left out.
fn listed(source: ytmusic::Playlist) -> Option<Playlist> {
    if source.id == EPISODES {
        return None;
    }
    Some(read_only(wire::playlist(source, false, false)))
}

/// Marks a playlist read through the connection as something to look at and play only.
fn read_only(mut playlist: Playlist) -> Playlist {
    playlist.id = ItemId::linked(playlist.id.as_str());
    // YouTube names no author on a playlist the account made itself, and the line under the
    // playlist's name then says where it is from
    if playlist.owner.is_empty() {
        playlist.owner = SERVICE_NAME.to_owned();
    }
    playlist.owned = false;
    playlist.collaborative = false;
    playlist.read_only = true;
    playlist
}

/// A sign-in that ended for the reason `problem` names.
fn failure(problem: SignInProblem) -> anyhow::Error {
    anyhow::Error::new(SignInFailure(problem))
}

/// A request YouTube did not answer in a way that says anything about the cookies: no network,
/// a network Google refuses, or a busy or broken answer. Whoever asked can try again.
fn out_of_reach(error: anyhow::Error) -> anyhow::Error {
    let problem = match error.is::<ytmusic::NetworkBlocked>() {
        true => SignInProblem::Blocked,
        false => SignInProblem::Network,
    };
    error.context(SignInFailure(problem))
}

/// The name a connection is known by on this device, which is the stamp of its cookie store: no
/// other connection has used it, and it says nothing about the account.
fn connection(store: &str) -> String {
    store
        .strip_prefix(STORE_PREFIX)
        .and_then(|rest| rest.strip_suffix(STORE_SUFFIX))
        .unwrap_or_default()
        .to_owned()
}

/// A file name for the cookie store of a new connection, which no other connection has used.
fn fresh_store() -> String {
    format!("{STORE_PREFIX}{:032x}{STORE_SUFFIX}", fastrand::u128(..))
}

/// Whether `name` is a cookie store's file name, as [`fresh_store`] makes them. A record names
/// its store by this alone, so nothing it says can point outside the connection's folder.
fn is_store(name: &str) -> bool {
    name.strip_prefix(STORE_PREFIX)
        .and_then(|rest| rest.strip_suffix(STORE_SUFFIX))
        .is_some_and(|stamp| {
            stamp.len() == STORE_STAMP && stamp.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Whether `name` is one of the credential files a connection leaves beside its record: a
/// cookie store, the file a record or a mark is staged in before it is renamed into place, or
/// the one the pinned `ytmusic` stages a cookie store in.
fn artefact(name: &str) -> bool {
    is_store(name) || staged(name, STAGED) || staged(name, STAGED_STORE)
}

/// Whether `name` is a file staged under `prefix`, which both writers follow with exactly
/// [`STAGING`] letters or digits picked at random and nothing else.
fn staged(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|random| {
        random.len() == STAGING && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// Rotates the connection's cookies every `ROTATION` of wall-clock time, counted from `since`,
/// the way an open YouTube tab does. The loop ends once the connection is let go of or ended,
/// and the handle stops it in the middle of a request.
fn keep_fresh(live: Weak<Live>, since: SystemTime) -> AbortHandle {
    let rotation = tokio::spawn(async move {
        let mut rotated = since;
        loop {
            tokio::time::sleep(crate::ROTATION_CHECK).await;
            let Some(live) = live.upgrade() else {
                return;
            };
            if live.left() {
                return;
            }
            if rotated
                .elapsed()
                .is_ok_and(|elapsed| elapsed < crate::ROTATION)
            {
                continue;
            }
            match live.api.rotate_cookies().await {
                Ok(()) => log::debug!("youtube: rotated the connected account's cookies"),
                Err(error) => log::warn!(
                    "youtube: cannot rotate the connected account's cookies: {}",
                    music::trouble::log_category(error)
                ),
            }
            rotated = SystemTime::now();
        }
    });
    rotation.abort_handle()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn plain(path: &Path, body: &[u8]) -> Result<()> {
        std::fs::create_dir_all(path.parent().context("no folder")?)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    /// A removal that cannot take the record away, as when another program holds it open.
    fn stuck_record(path: &Path) -> Result<()> {
        if path
            .file_name()
            .is_some_and(|name| name == credentials::FILE)
            && path.exists()
        {
            bail!("cannot remove credential storage: permission denied");
        }
        credentials::try_remove(path)
    }

    /// A removal that cannot take a cookie store away.
    fn stuck_store(path: &Path) -> Result<()> {
        let store = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_store);
        if store && path.exists() {
            bail!("cannot remove credential storage: permission denied");
        }
        credentials::try_remove(path)
    }

    fn linked(root: &tempfile::TempDir) -> Linked {
        Linked::at(root.path().join(SERVICE), plain, credentials::try_remove)
    }

    fn record(owner: &str) -> Record {
        Record {
            owner: owner.to_owned(),
            cookies: "SAPISID=test".to_owned(),
            authuser: 0,
            page_id: None,
            name: "A channel".to_owned(),
            store: fresh_store(),
        }
    }

    /// Finds `record` the way a sign-in does and takes it the way the app does.
    fn connect(linked: &Linked, record: Record) -> Result<()> {
        linked.stage(linked.begin(), record)?;
        linked.keep()
    }

    fn stores(linked: &Linked) -> Vec<String> {
        std::fs::read_dir(&linked.folder)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_store(name))
            .collect()
    }

    fn problem(error: &anyhow::Error) -> Option<SignInProblem> {
        error
            .downcast_ref::<SignInFailure>()
            .map(|failure| failure.0)
    }

    #[tokio::test]
    async fn a_connection_is_kept_for_its_owner_alone() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        assert_eq!(linked.stored(), None);

        let made = record("first");
        let stored = Stored {
            owner: "first".to_owned(),
            name: "A channel".to_owned(),
            connection: connection(&made.store),
        };
        // a connection is known by the stamp of its own cookie store, which says nothing else
        assert_eq!(stored.connection.len(), STORE_STAMP);
        connect(&linked, made).unwrap();
        assert_eq!(linked.stored(), Some(stored.clone()));

        // another Musicat account neither sees the connection nor disturbs it
        let asked = linked.epoch();
        assert_eq!(linked.restore("second", asked).await.unwrap(), Link::Absent);
        assert_eq!(linked.stored(), Some(stored));
        assert!(linked.state().live.is_some());
    }

    #[tokio::test]
    async fn a_sign_in_is_stored_only_once_the_app_takes_it() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        linked.stage(linked.begin(), record("owner")).unwrap();
        assert_eq!(linked.stored(), None);
        assert!(!linked.record_file().exists());
        assert!(linked.state().live.is_none());

        linked.keep().unwrap();
        assert!(linked.stored().is_some());
        assert!(linked.state().live.is_some());
        // there is nothing left to take a second time
        assert_eq!(
            problem(&linked.keep().unwrap_err()),
            Some(SignInProblem::Cancelled)
        );
    }

    #[tokio::test]
    async fn a_cancel_before_the_app_takes_the_sign_in_keeps_what_was_there() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let earlier = record("owner");
        connect(
            &linked,
            Record {
                store: earlier.store.clone(),
                ..record("owner")
            },
        )
        .unwrap();
        std::fs::write(linked.folder.join(&earlier.store), b"{}").unwrap();

        // the sign-in has finished and found another channel, and then the user cancels
        let replacement = Record {
            name: "Another channel".to_owned(),
            ..record("owner")
        };
        linked.stage(linked.begin(), replacement).unwrap();
        linked.abandon();
        assert_eq!(
            problem(&linked.keep().unwrap_err()),
            Some(SignInProblem::Cancelled)
        );

        // the earlier connection is neither overwritten nor signed out
        assert_eq!(linked.stored().unwrap().name, "A channel");
        assert!(linked.folder.join(&earlier.store).exists());
        let live = linked.state().live.clone().unwrap();
        assert!(!live.left());
    }

    #[tokio::test]
    async fn a_cancel_while_the_sign_in_runs_stores_nothing() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let serial = linked.begin();
        linked.abandon();
        assert_eq!(
            problem(&linked.stage(serial, record("owner")).unwrap_err()),
            Some(SignInProblem::Cancelled)
        );
        assert!(linked.keep().is_err());
        assert_eq!(linked.stored(), None);
        assert!(linked.state().live.is_none());
    }

    #[tokio::test]
    async fn disconnecting_removes_everything_and_outlasts_a_late_cookie_write() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let record = record("owner");
        let store = linked.folder.join(&record.store);
        connect(&linked, record).unwrap();
        std::fs::write(&store, b"{}").unwrap();
        // a request that is still running when the user disconnects
        let in_flight = linked.state().live.clone().unwrap();

        linked.disconnect().unwrap();
        assert_eq!(linked.stored(), None);
        assert!(!linked.record_file().exists());
        assert!(!linked.ending_file().exists());
        assert!(stores(&linked).is_empty());
        // nothing more is asked of YouTube for it
        let serial = linked.state().serial;
        assert!(!linked.current(serial, &in_flight));

        // Google answers it with fresh cookies, which the client writes back
        std::fs::write(&store, b"{}").unwrap();
        drop(in_flight);
        assert!(stores(&linked).is_empty());
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_removed_is_reported_and_never_read_again() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        let linked = Linked::at(folder.clone(), plain, stuck_record);
        connect(&linked, record("owner")).unwrap();

        assert!(linked.disconnect().is_err());
        // the cookies are still on disk, and nothing reads them: not this run
        assert!(linked.record_file().exists());
        assert_eq!(linked.stored(), None);
        let asked = linked.epoch();
        assert_eq!(linked.restore("owner", asked).await.unwrap(), Link::Absent);
        assert!(linked.state().live.is_none());
        // trying again fails the same way while the file is held
        assert!(linked.disconnect().is_err());

        // nor the next one, while the file is still held
        let relaunched = Linked::at(folder.clone(), plain, stuck_record);
        assert!(relaunched.record_file().exists());
        assert_eq!(relaunched.stored(), None);
        let asked = relaunched.epoch();
        assert_eq!(
            relaunched.restore("owner", asked).await.unwrap(),
            Link::Absent
        );

        // and a launch that can remove it does, before anything asks
        let relaunched = Linked::at(folder, plain, credentials::try_remove);
        assert!(!relaunched.record_file().exists());
        assert!(!relaunched.ending_file().exists());
        assert_eq!(relaunched.stored(), None);
    }

    /// A write that cannot put the mark of an ended connection down, as in a folder that can be
    /// read and not written.
    fn no_mark(path: &Path, body: &[u8]) -> Result<()> {
        if path.file_name().is_some_and(|name| name == ENDING) {
            bail!("cannot write credentials: permission denied");
        }
        plain(path, body)
    }

    /// A write that cannot store a record.
    fn no_record(path: &Path, body: &[u8]) -> Result<()> {
        if path
            .file_name()
            .is_some_and(|name| name == credentials::FILE)
        {
            bail!("cannot write credentials: permission denied");
        }
        plain(path, body)
    }

    fn read_only(path: &Path, locked: bool) {
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(locked);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[tokio::test]
    async fn a_record_that_can_be_neither_removed_nor_hidden_is_emptied_or_said_to_return() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        let linked = Linked::at(folder.clone(), no_mark, stuck_record);
        connect(&linked, record("owner")).unwrap();

        // with no mark to hide it, the record is emptied where it lies
        let error = linked.disconnect().unwrap_err();
        assert!(!CouldReturn::of(&error));
        assert!(!linked.ending_file().exists());
        let relaunched = Linked::at(folder.clone(), no_mark, stuck_record);
        assert_eq!(relaunched.stored(), None);
        let asked = relaunched.epoch();
        assert_eq!(
            relaunched.restore("owner", asked).await.unwrap(),
            Link::Absent
        );

        // when even that fails the sign-in is still readable, and the error says so
        let linked = Linked::at(folder.clone(), plain, credentials::try_remove);
        connect(&linked, record("owner")).unwrap();
        let linked = Linked::at(folder.clone(), no_mark, stuck_record);
        read_only(&linked.record_file(), true);
        let error = linked.disconnect().unwrap_err();
        read_only(&linked.record_file(), false);
        // a run that may write anything anywhere, as root does, empties it after all
        let readable = std::fs::metadata(linked.record_file()).unwrap().len() > 0;
        assert_eq!(CouldReturn::of(&error), readable);
        // this run still reads nothing of it
        assert_eq!(linked.stored(), None);
    }

    #[tokio::test]
    async fn a_replacement_that_cannot_be_stored_leaves_the_ended_connection_hidden() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        let linked = Linked::at(folder.clone(), plain, stuck_record);
        connect(&linked, record("owner")).unwrap();
        assert!(linked.disconnect().is_err());
        assert!(linked.ending_file().exists());

        // the listener connects again, and the new record cannot be written
        let linked = Linked::at(folder.clone(), no_record, stuck_record);
        assert!(connect(&linked, record("owner")).is_err());
        // the mark is still there, so the old record stays out of reach, now and after a restart
        assert!(linked.ending_file().exists());
        assert_eq!(linked.stored(), None);
        let relaunched = Linked::at(folder, plain, stuck_record);
        assert_eq!(relaunched.stored(), None);
    }

    #[tokio::test]
    async fn disconnecting_takes_the_half_written_files_a_crash_left() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        connect(&linked, record("owner")).unwrap();
        let staged = linked.folder.join(".tmpAb12Cd");
        let rotating = linked.folder.join(".cookies-9f8e7d");
        std::fs::write(&staged, b"{}").unwrap();
        std::fs::write(&rotating, b"{}").unwrap();

        linked.disconnect().unwrap();
        assert!(!staged.exists() && !rotating.exists());
        assert!(!linked.record_file().exists());
    }

    /// A link, or on Windows a junction, at `link` that leads to the folder `target`.
    fn link_folder(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(made.status.success(), "cannot make a junction");
        }
    }

    #[tokio::test]
    async fn a_folder_that_leads_elsewhere_is_never_touched() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("someone-elses");
        std::fs::create_dir_all(&elsewhere).unwrap();
        // files that are not the connection's, some of them named as its own would be
        let bystanders = [
            elsewhere.join("notes.txt"),
            elsewhere.join(fresh_store()),
            elsewhere.join(".tmpAb12Cd"),
            elsewhere.join(ENDING),
        ];
        for bystander in &bystanders {
            std::fs::write(bystander, b"keep me").unwrap();
        }
        let folder = root.path().join(SERVICE);
        link_folder(&elsewhere, &folder);

        // launching sweeps nothing, connecting stores nothing, disconnecting removes nothing
        let linked = Linked::at(folder.clone(), plain, credentials::try_remove);
        assert_eq!(linked.stored(), None);
        assert!(connect(&linked, record("owner")).is_err());
        assert!(!elsewhere.join(credentials::FILE).exists());
        linked.disconnect().unwrap();
        for bystander in &bystanders {
            assert_eq!(std::fs::read(bystander).unwrap(), b"keep me");
        }

        // a record that lies behind the link is not the connection's either
        plain(
            &elsewhere.join(credentials::FILE),
            &serde_json::to_vec(&record("owner")).unwrap(),
        )
        .unwrap();
        let linked = Linked::at(folder, plain, credentials::try_remove);
        assert_eq!(linked.stored(), None);
        assert!(elsewhere.join(credentials::FILE).exists());
    }

    #[tokio::test]
    async fn only_the_connections_own_files_are_swept() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        connect(&linked, record("owner")).unwrap();
        let bystander = linked.folder.join("notes.txt");
        std::fs::write(&bystander, b"keep me").unwrap();

        linked.disconnect().unwrap();
        assert!(!linked.record_file().exists());
        assert_eq!(std::fs::read(&bystander).unwrap(), b"keep me");
    }

    #[tokio::test]
    async fn a_launch_leaves_a_record_it_cannot_understand_and_everything_beside_it() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        std::fs::create_dir_all(&folder).unwrap();
        // a record that is not this connection's, as another provider's would be, or one that
        // another program keeps from being read whole at this moment
        let record = folder.join(credentials::FILE);
        std::fs::write(&record, br#"{"kind":"guest"}"#).unwrap();
        let beside = [
            folder.join("cookies.json"),
            folder.join(fresh_store()),
            folder.join(".tmpAb12Cd"),
        ];
        for file in &beside {
            std::fs::write(file, b"keep me").unwrap();
        }

        let linked = Linked::at(folder.clone(), plain, credentials::try_remove);
        assert_eq!(linked.stored(), None);
        assert_eq!(std::fs::read(&record).unwrap(), br#"{"kind":"guest"}"#);
        assert!(!linked.ending_file().exists());
        for file in &beside {
            assert_eq!(std::fs::read(file).unwrap(), b"keep me");
        }

        // and a healthy connection is as it was after a launch, and after another
        let linked = self::linked(&root);
        std::fs::remove_file(&record).unwrap();
        connect(&linked, self::record("owner")).unwrap();
        for _ in 0..2 {
            let relaunched = Linked::at(folder.clone(), plain, credentials::try_remove);
            assert!(relaunched.stored().is_some());
            assert!(!relaunched.ending_file().exists());
        }
    }

    #[tokio::test]
    async fn a_launch_finishes_the_removal_of_an_emptied_record() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        std::fs::create_dir_all(&folder).unwrap();
        // what a disconnect leaves when it could only empty the record where it lay
        std::fs::write(folder.join(credentials::FILE), b"").unwrap();
        let store = folder.join(fresh_store());
        std::fs::write(&store, b"{}").unwrap();

        let linked = Linked::at(folder, plain, credentials::try_remove);
        assert!(!store.exists());
        assert!(!linked.record_file().exists());
        assert!(!linked.ending_file().exists());
        assert_eq!(linked.stored(), None);
    }

    #[tokio::test]
    async fn a_launch_with_no_connection_takes_what_an_earlier_one_left() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        std::fs::create_dir_all(&folder).unwrap();
        let orphan = folder.join(fresh_store());
        let staged = folder.join(".cookies-9f8e7d");
        std::fs::write(&orphan, b"{}").unwrap();
        std::fs::write(&staged, b"{}").unwrap();

        let linked = Linked::at(folder, plain, credentials::try_remove);
        assert!(!orphan.exists() && !staged.exists());
        assert_eq!(linked.stored(), None);
    }

    #[tokio::test]
    async fn a_restore_overtaken_before_it_runs_asks_nothing() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        connect(&linked, record("owner")).unwrap();
        // asked for, then the account signs out before the work first runs
        let asked = linked.epoch();
        linked.release();
        assert_eq!(linked.restore("owner", asked).await.unwrap(), Link::Absent);
        assert!(linked.state().live.is_none());
        assert!(
            linked
                .state()
                .opened
                .iter()
                .all(|live| live.strong_count() == 0)
        );

        // a sign-in given up while its accounts are being asked sends nothing more
        assert!(accounts::discover("SAPISID=test", &|| false).await.is_err());
    }

    #[tokio::test]
    async fn a_cookie_store_that_cannot_be_removed_fails_the_disconnect() {
        let root = tempfile::tempdir().unwrap();
        let linked = Linked::at(root.path().join(SERVICE), plain, stuck_store);
        let record = record("owner");
        let store = linked.folder.join(&record.store);
        connect(&linked, record).unwrap();
        std::fs::write(&store, b"{}").unwrap();
        // a request still out keeps the store from going with its client
        let in_flight = linked.state().live.clone().unwrap();

        assert!(linked.disconnect().is_err());
        assert!(!linked.record_file().exists());
        assert!(linked.ending_file().exists());
        assert_eq!(linked.stored(), None);
        drop(in_flight);
    }

    #[tokio::test]
    async fn connecting_again_after_a_failed_removal_stores_the_new_connection() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(SERVICE);
        let linked = Linked::at(folder.clone(), plain, stuck_record);
        connect(&linked, record("owner")).unwrap();
        assert!(linked.disconnect().is_err());

        let linked = Linked::at(folder, plain, stuck_record);
        let again = Record {
            name: "Another channel".to_owned(),
            ..record("owner")
        };
        connect(&linked, again).unwrap();
        assert_eq!(linked.stored().unwrap().name, "Another channel");
        assert!(!linked.ending_file().exists());
    }

    #[tokio::test]
    async fn letting_go_keeps_what_is_stored_and_stops_asking() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let record = record("owner");
        let store = linked.folder.join(&record.store);
        connect(&linked, record).unwrap();
        std::fs::write(&store, b"{}").unwrap();
        let (serial, in_flight) = {
            let state = linked.state();
            (state.serial, state.live.clone().unwrap())
        };
        assert!(linked.current(serial, &in_flight));

        linked.release();
        assert!(linked.state().live.is_none());
        assert!(linked.state().rotation.is_none());
        assert!(!linked.current(serial, &in_flight));
        assert!(linked.stored().is_some());
        assert!(store.exists());
    }

    #[tokio::test]
    async fn a_new_connection_takes_the_place_of_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let old = record("owner");
        let old_store = linked.folder.join(&old.store);
        connect(&linked, old).unwrap();
        std::fs::write(&old_store, b"{}").unwrap();

        let new = Record {
            name: "Another channel".to_owned(),
            ..record("owner")
        };
        connect(&linked, new).unwrap();
        assert_eq!(linked.stored().unwrap().name, "Another channel");
        assert!(!old_store.exists());
    }

    #[tokio::test]
    async fn a_sign_in_that_ends_early_says_why() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let (sender, input) = tokio::sync::mpsc::unbounded_channel();
        sender
            .send("PREF=f1; VISITOR_INFO1_LIVE=abc".to_owned())
            .unwrap();
        let signed_out = linked
            .connect("owner", SignIn::Secret, Arc::new(|_| {}), input)
            .await
            .unwrap_err();
        assert_eq!(problem(&signed_out), Some(SignInProblem::Cookies));
        assert_eq!(linked.stored(), None);

        // the window was closed, or the dialog dismissed, before any cookies came
        let (sender, input) = tokio::sync::mpsc::unbounded_channel::<String>();
        drop(sender);
        let closed = linked
            .connect("owner", SignIn::Secret, Arc::new(|_| {}), input)
            .await
            .unwrap_err();
        assert_eq!(problem(&closed), Some(SignInProblem::Cancelled));

        let (_sender, input) = tokio::sync::mpsc::unbounded_channel();
        let guest = linked
            .connect("owner", SignIn::Anonymous, Arc::new(|_| {}), input)
            .await;
        assert!(guest.is_err());
        assert_eq!(linked.stored(), None);
    }

    #[test]
    fn only_a_refusal_of_the_cookies_ends_the_sign_in() {
        let offline = out_of_reach(anyhow!("cannot reach account/account_menu"));
        assert_eq!(problem(&offline), Some(SignInProblem::Network));
        let blocked = out_of_reach(anyhow::Error::new(ytmusic::NetworkBlocked));
        assert_eq!(problem(&blocked), Some(SignInProblem::Blocked));
        // a busy or broken answer is something to try again, never a sign-out
        for answer in [
            "account/account_menu failed (429 Too Many Requests): Resource has been exhausted",
            "account/account_menu failed with status 503 Service Unavailable",
            "account/account_menu returned non-json response with status 500 Internal Server Error",
            "account menu has no active account",
        ] {
            let error = anyhow!(answer);
            assert!(!auth::rejected(&error), "{answer}");
            assert_eq!(problem(&out_of_reach(error)), Some(SignInProblem::Network));
        }
    }

    #[test]
    fn a_connected_playlist_lists_read_only_under_a_linked_id() {
        let source = |id: &str| ytmusic::Playlist {
            id: id.to_owned(),
            title: "Late nights".to_owned(),
            author: None,
            owned: true,
            public: Some(false),
            track_count: Some(12),
            thumbnails: Vec::new(),
        };
        // even one the account made itself is only looked at and played from here
        let playlist = listed(source("PLprivate")).unwrap();
        assert_eq!(playlist.id, ItemId::linked("PLprivate"));
        assert_eq!(playlist.id.linked_id(), Some("PLprivate"));
        assert!(!playlist.owned && playlist.read_only && !playlist.takes_tracks());
        assert_eq!(playlist.name, "Late nights");
        assert_eq!(playlist.track_count, 12);

        assert!(listed(source(EPISODES)).is_none());
        assert_eq!(
            listed(source(LIKED_SONGS)).unwrap().id,
            ItemId::linked(LIKED_SONGS)
        );
    }

    #[tokio::test]
    async fn a_read_answers_only_the_account_the_connection_is_live_for() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        for error in [
            linked.playlists("owner").await.err(),
            linked.albums("owner").await.map(|_| ()).err(),
            linked
                .playlist("owner", "PLprivate", None)
                .await
                .map(|_| ())
                .err(),
        ] {
            assert!(NotConnected::of(&error.unwrap()));
        }

        connect(&linked, record("owner")).unwrap();
        assert!(linked.reading("owner").is_ok());
        let stranger = linked.playlists("another").await.unwrap_err();
        assert!(NotConnected::of(&stranger));
    }

    /// A playlist of several pages, counting the requests made of it. Something can be run as
    /// the first page is asked for, as a disconnect that lands while a read is under way.
    struct Paged<'a> {
        pages: Vec<Vec<ytmusic::Track>>,
        asked: std::sync::atomic::AtomicUsize,
        meanwhile: &'a (dyn Fn() + Sync),
    }

    impl<'a> Paged<'a> {
        fn new(pages: Vec<Vec<ytmusic::Track>>, meanwhile: &'a (dyn Fn() + Sync)) -> Self {
            Self {
                pages,
                asked: std::sync::atomic::AtomicUsize::new(0),
                meanwhile,
            }
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::Relaxed)
        }

        /// The token of the page after `page`, which is that page's place.
        fn after(&self, page: usize) -> Option<String> {
            (page + 1 < self.pages.len()).then(|| (page + 1).to_string())
        }
    }

    #[async_trait]
    impl Pages for Paged<'_> {
        async fn first(&self, _playlist_id: &str) -> Result<ytmusic::PlaylistDetail> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            (self.meanwhile)();
            Ok(ytmusic::PlaylistDetail {
                playlist: ytmusic::Playlist {
                    id: "PLprivate".to_owned(),
                    title: "Late nights".to_owned(),
                    author: None,
                    owned: true,
                    public: Some(false),
                    track_count: Some(9),
                    thumbnails: Vec::new(),
                },
                public: false,
                tracks: self.pages[0].clone(),
                continuation: self.after(0),
            })
        }

        async fn more(&self, token: &str) -> Result<ytmusic::PlaylistPage> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            let page: usize = token.parse()?;
            Ok(ytmusic::PlaylistPage {
                tracks: self.pages[page].clone(),
                continuation: self.after(page),
            })
        }
    }

    /// A guest that knows the song of every video whose id starts with `match`, cannot be
    /// reached about one whose id starts with `fail`, and notes every row it was asked about.
    #[derive(Default)]
    struct Matcher {
        asked: Mutex<Vec<String>>,
    }

    /// The catalogue's song for the video `id`, which shares no field with the video's row.
    fn catalogue_song(id: &str) -> ytmusic::Track {
        ytmusic::Track {
            video_id: Some(format!("song-of-{id}")),
            title: format!("Catalogue title of {id}"),
            artists: vec![ytmusic::ArtistRef {
                name: "Catalogue artist".to_owned(),
                id: Some("UCcatalogue".to_owned()),
                channel: false,
            }],
            album: Some(ytmusic::AlbumRef {
                name: "Catalogue album".to_owned(),
                id: Some("MPREb_catalogue".to_owned()),
            }),
            duration: Some(Duration::from_secs(200)),
            thumbnails: vec![ytmusic::Thumbnail {
                url: format!("https://covers.example/song-of-{id}.jpg"),
                width: 544,
                height: 544,
            }],
            explicit: true,
            available: true,
            kind: ytmusic::TrackKind::Song,
            ..ytmusic::Track::default()
        }
    }

    #[async_trait]
    impl Matching for Matcher {
        async fn song_of(&self, video: &ytmusic::Track) -> Result<Option<ytmusic::Track>> {
            let id = video.video_id.clone().unwrap_or_default();
            self.asked.lock().unwrap().push(id.clone());
            if id.starts_with("fail") {
                bail!("search failed with status 503 Service Unavailable");
            }
            Ok(id.starts_with("match").then(|| catalogue_song(&id)))
        }
    }

    fn song(id: &str) -> ytmusic::Track {
        ytmusic::Track {
            video_id: Some(id.to_owned()),
            title: format!("Title of {id}"),
            ..ytmusic::Track::default()
        }
    }

    /// A video as the account's playlist lists it, with a title, artist, album, picture and
    /// length of its own.
    fn video(id: &str) -> ytmusic::Track {
        ytmusic::Track {
            artists: vec![ytmusic::ArtistRef {
                name: "Row uploader".to_owned(),
                id: Some("UCrow".to_owned()),
                channel: true,
            }],
            album: Some(ytmusic::AlbumRef {
                name: "Row album".to_owned(),
                id: Some("MPREb_row".to_owned()),
            }),
            duration: Some(Duration::from_secs(301)),
            thumbnails: vec![ytmusic::Thumbnail {
                url: format!("https://i.ytimg.com/vi/{id}/hq720.jpg"),
                width: 720,
                height: 404,
            }],
            kind: ytmusic::TrackKind::Video,
            ..song(id)
        }
    }

    /// A file the account uploaded, which YouTube lists under an artist of its uploads.
    fn upload(id: &str) -> ytmusic::Track {
        ytmusic::Track {
            artists: vec![ytmusic::ArtistRef {
                name: "Me".to_owned(),
                id: Some("FEmusic_library_privately_owned_artist_detailb_abc".to_owned()),
                channel: false,
            }],
            ..video(id)
        }
    }

    /// One page holding one row of each kind: a public song, a video with a public song, a
    /// video with none and an upload.
    fn mixed(page: usize) -> Vec<ytmusic::Track> {
        vec![
            song(&format!("song{page}")),
            video(&format!("match{page}")),
            video(&format!("alone{page}")),
            upload(&format!("upload{page}")),
        ]
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().filter_map(Track::provider_id).collect()
    }

    /// Whatever the public catalogue cannot name never becomes a track, on the first page, on
    /// a later one and in what goes out early: only its number is known to the app.
    #[tokio::test]
    async fn only_the_public_songs_of_a_connected_playlist_become_tracks() {
        let pages = Paged::new(vec![mixed(0), mixed(1), mixed(2)], &|| {});
        let matcher = Matcher::default();
        let (preview, mut batches) = tokio::sync::mpsc::channel(64);
        let detail = public_playlist(&pages, &matcher, "PLprivate", Some(preview))
            .await
            .unwrap();

        let public = [
            "song0",
            "song-of-match0",
            "song1",
            "song-of-match1",
            "song2",
            "song-of-match2",
        ];
        assert_eq!(ids(&detail.tracks), public);
        assert_eq!(detail.playlist.left_out, 6);
        assert!(!detail.playlist.incomplete);
        assert_eq!(detail.continuation, None);
        assert_eq!(detail.playlist.id, ItemId::linked("PLprivate"));
        assert!(detail.playlist.read_only);
        assert_eq!(pages.asked(), 3);

        // an upload is not even asked about, and neither is a row that is a song already
        let asked = matcher.asked.lock().unwrap().clone();
        assert!(
            asked.iter().all(|id| !id.starts_with("upload")),
            "{asked:?}"
        );
        assert!(asked.iter().all(|id| !id.starts_with("song")), "{asked:?}");

        // what went out early is the same rows and nothing else, under a header that counts
        // nothing yet: only the whole read knows how many rows it left out
        let mut early = Vec::new();
        while let Ok(batch) = batches.try_recv() {
            assert_eq!(batch.playlist.left_out, 0);
            assert!(!batch.playlist.incomplete);
            early.extend(batch.tracks);
        }
        assert_eq!(early, detail.tracks);

        // nothing of a left-out row, and nothing of a matched video's own row, is anywhere in
        // what the app holds
        let held = format!("{detail:?}{early:?}");
        for gone in [
            "alone",
            "upload",
            "Title of match",
            "Row uploader",
            "UCrow",
            "Row album",
            "MPREb_row",
            "ytimg",
        ] {
            assert!(!held.contains(gone), "{gone}");
        }
    }

    /// A video is admitted as the catalogue's song and as nothing else: its id, title, artists
    /// and their ids, album, picture, length and explicit mark are all the song's.
    #[tokio::test]
    async fn a_matched_video_is_the_catalogue_song_in_every_field() {
        let row = video("match0");
        let named = named(&Matcher::default(), vec![row]).await.unwrap();
        let [admitted] = named.tracks.as_slice() else {
            panic!("one song is admitted");
        };
        assert_eq!(*admitted, wire::track(catalogue_song("match0")));
        assert_eq!(admitted.provider_id(), Some("song-of-match0"));
        assert_eq!(admitted.name, "Catalogue title of match0");
        assert_eq!(&*admitted.artists, "Catalogue artist");
        let credits: Vec<_> = admitted
            .artist_refs
            .iter()
            .map(|credit| (credit.name.as_str(), credit.id.clone(), credit.channel))
            .collect();
        assert_eq!(
            credits,
            [(
                "Catalogue artist",
                Some(ItemId::provider("UCcatalogue")),
                false
            )]
        );
        assert_eq!(&*admitted.album, "Catalogue album");
        assert_eq!(admitted.album_id, Some(ItemId::provider("MPREb_catalogue")));
        let cover = admitted.cover.as_deref().unwrap_or_default();
        assert!(
            cover.contains("song-of-match0") && !cover.contains("ytimg"),
            "{cover}"
        );
        assert_eq!(admitted.duration, Duration::from_secs(200));
        assert!(admitted.explicit && admitted.playable);
        assert_eq!((named.left_out, named.unknown), (0, 0));
    }

    #[tokio::test]
    async fn a_playlist_of_nothing_public_lists_nothing_and_counts_it() {
        let rows = vec![video("alone0"), upload("upload0")];
        let named = named(&Matcher::default(), rows).await.unwrap();
        assert!(named.tracks.is_empty());
        assert_eq!((named.left_out, named.unknown), (2, 0));

        // a video handed back where a song was asked for is no song
        struct Sloppy;
        #[async_trait]
        impl Matching for Sloppy {
            async fn song_of(&self, video: &ytmusic::Track) -> Result<Option<ytmusic::Track>> {
                Ok(Some(video.clone()))
            }
        }
        let named = super::named(&Sloppy, vec![video("alone0")]).await.unwrap();
        assert!(named.tracks.is_empty());
        assert_eq!((named.left_out, named.unknown), (1, 0));
    }

    /// A search that failed says nothing about the video. Its row is neither listed nor counted
    /// as having no song, and the playlist is answered as incomplete, so a fuller copy kept
    /// earlier is not replaced by it.
    #[tokio::test]
    async fn a_lookup_that_failed_is_not_taken_as_no_song() {
        let rows = vec![
            song("song0"),
            video("fail0"),
            video("alone0"),
            video("match0"),
        ];
        let pages = Paged::new(vec![rows], &|| {});
        let detail = public_playlist(&pages, &Matcher::default(), "PLprivate", None)
            .await
            .unwrap();
        assert_eq!(ids(&detail.tracks), ["song0", "song-of-match0"]);
        assert_eq!(detail.playlist.left_out, 1);
        assert!(detail.playlist.incomplete);
    }

    /// What the guest answered is kept for the connection, an absence included, and a failure
    /// never is: the video is asked about again the next time.
    #[tokio::test]
    async fn only_an_answer_is_kept_of_a_lookup() {
        let matches = Matches::default();
        let row = video("match0");
        let failed = matches
            .through(
                &row,
                async { bail!("search failed with status 503") },
                || true,
            )
            .await;
        assert!(failed.is_err());
        assert!(matches.answers().is_empty());

        let found = matches
            .through(&row, async { Ok(Some(catalogue_song("match0"))) }, || true)
            .await
            .unwrap();
        assert_eq!(found, Some(catalogue_song("match0")));
        // answered from what is kept: this lookup is never run
        let again = matches
            .through(&row, async { panic!("asked again") }, || true)
            .await
            .unwrap();
        assert_eq!(again, found);

        let alone = video("alone0");
        let none = matches
            .through(&alone, async { Ok(None) }, || true)
            .await
            .unwrap();
        assert_eq!(none, None);
        let still = matches
            .through(&alone, async { panic!("asked again") }, || true)
            .await
            .unwrap();
        assert_eq!(still, None);

        // an answer that comes back once the connection is gone is handed on and not kept, so
        // nothing is added to what a retired connection holds
        let late = video("match1");
        let answer = matches
            .through(&late, async { Ok(Some(catalogue_song("match1"))) }, || {
                false
            })
            .await
            .unwrap();
        assert_eq!(answer, Some(catalogue_song("match1")));
        assert_eq!(matches.answers().len(), 2);
        assert!(!matches.answers().contains_key("match1"));
    }

    /// The guest and what it learnt belong to one connection: a connection that takes its
    /// place starts with a guest of its own that knows nothing.
    #[tokio::test]
    async fn what_the_guest_learnt_goes_with_its_connection() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        connect(&linked, record("owner")).unwrap();
        let first = linked.reading("owner").unwrap();
        let row = video("alone0");
        first
            .live
            .matches
            .through(&row, async { Ok(None) }, || true)
            .await
            .unwrap();
        assert_eq!(first.live.matches.answers().len(), 1);

        connect(&linked, record("owner")).unwrap();
        let second = linked.reading("owner").unwrap();
        assert!(!Arc::ptr_eq(&first.live, &second.live));
        assert!(second.live.matches.answers().is_empty());
        // and the first is asked nothing more
        assert!(first.song_of(&row).await.is_err());

        // once nothing reads through the first any more, it is gone with what it held
        let held = Arc::downgrade(&first.live);
        drop(first);
        assert!(held.upgrade().is_none());

        // a disconnect or a sign-out leaves no connection, and so no guest, at all
        linked.release();
        assert!(linked.state().live.is_none());
    }

    /// A page that went away no longer waits for the playlist, so no more of it is read.
    #[tokio::test]
    async fn a_read_nobody_waits_for_stops() {
        let rows = |page: usize| vec![song(&format!("song{page}"))];
        let pages = Paged::new(vec![rows(0), rows(1), rows(2)], &|| {});
        let (preview, batches) = tokio::sync::mpsc::channel(8);
        drop(batches);
        let stopped =
            public_playlist(&pages, &Matcher::default(), "PLprivate", Some(preview)).await;
        assert!(stopped.is_err());
        assert_eq!(pages.asked(), 1);
    }

    /// A playlist longer than the read goes is answered as incomplete, never as the whole of
    /// it.
    #[tokio::test]
    async fn a_playlist_cut_short_at_the_page_limit_says_so() {
        let rows = |page: usize| vec![song(&format!("song{page}"))];
        let within = Paged::new((0..=MAX_CONTINUATIONS).map(rows).collect(), &|| {});
        let whole = public_playlist(&within, &Matcher::default(), "PLprivate", None)
            .await
            .unwrap();
        assert_eq!(whole.tracks.len(), MAX_CONTINUATIONS + 1);
        assert!(!whole.playlist.incomplete);

        let beyond = Paged::new((0..=MAX_CONTINUATIONS + 1).map(rows).collect(), &|| {});
        let cut = public_playlist(&beyond, &Matcher::default(), "PLprivate", None)
            .await
            .unwrap();
        assert_eq!(cut.tracks.len(), MAX_CONTINUATIONS + 1);
        assert!(cut.playlist.incomplete);
        assert_eq!(cut.continuation, None);
    }

    #[tokio::test]
    async fn a_read_asks_every_page_of_the_connection_it_began_under() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        connect(&linked, record("owner")).unwrap();
        let reading = linked.reading("owner").unwrap();
        // songs, which the guest hands back without asking anyone
        let rows = |page: usize| vec![song(&format!("song{page}"))];
        let paged = Paged::new(vec![rows(0), rows(1), rows(2)], &|| {});
        let fenced = Fenced {
            reading: &reading,
            pages: &paged,
        };
        let detail = public_playlist(&fenced, &reading, "PLprivate", None)
            .await
            .unwrap();
        assert_eq!(ids(&detail.tracks), ["song0", "song1", "song2"]);
        assert_eq!(detail.playlist.left_out, 0);
        assert_eq!(paged.asked(), 3);
        assert!(reading.done(()).is_ok());
    }

    #[tokio::test]
    async fn a_read_overtaken_by_the_end_of_its_connection_asks_nothing_more() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let rows = |page: usize| vec![song(&format!("song{page}"))];
        // a disconnect, a sign-out that lets go and another sign-in taking its place
        let ends: [&(dyn Fn() + Sync); 3] = [
            &|| linked.disconnect().unwrap(),
            &|| linked.release(),
            &|| connect(&linked, record("owner")).unwrap(),
        ];
        for end in ends {
            connect(&linked, record("owner")).unwrap();
            let reading = linked.reading("owner").unwrap();
            let paged = Paged::new(vec![rows(0), rows(1), rows(2)], end);
            let fenced = Fenced {
                reading: &reading,
                pages: &paged,
            };
            let (preview, mut batches) = tokio::sync::mpsc::channel(8);
            let overtaken = public_playlist(&fenced, &reading, "PLprivate", Some(preview))
                .await
                .unwrap_err();
            assert!(NotConnected::of(&overtaken));
            // the page that was on its way came back, and no other was asked for
            assert_eq!(paged.asked(), 1);
            // none of its rows was matched or shown
            assert!(batches.try_recv().is_err());

            // nothing more is asked of the client or the guest, and nothing is handed back
            assert!(reading.api().is_err());
            assert!(reading.song_of(&video("match0")).await.is_err());
            assert!(NotConnected::of(&reading.done(()).unwrap_err()));
        }
    }

    #[test]
    fn a_read_the_cookies_were_refused_for_says_the_sign_in_is_over() {
        let refused: Result<()> = Err(anyhow!(
            "browse failed (401 Unauthorized): Request is missing required authentication credential."
        ));
        assert!(NotConnected::of(&Linked::judged(refused).unwrap_err()));
        let busy: Result<()> = Err(anyhow!("browse failed with status 503 Service Unavailable"));
        assert!(!NotConnected::of(&Linked::judged(busy).unwrap_err()));
    }

    #[test]
    fn a_record_names_its_store_by_file_name_alone() {
        assert!(is_store(&fresh_store()));
        assert!(!is_store("cookies-.json"));
        // only the forms the writers produce are the connection's
        assert!(!is_store("cookies-a.json"));
        assert!(artefact(".tmpAb12Cd") && artefact(".cookies-9f8e7d"));
        assert!(!artefact(".tmp-backup") && !artefact(".tmp") && !artefact(".cookies-backup.json"));
        assert!(!artefact("cookies.json") && !artefact(credentials::FILE));
        assert!(!is_store("cookies-../../credentials.json"));
        assert!(!is_store("credentials.json"));
        assert!(!is_store(ENDING));

        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let tampered = Record {
            store: "../cookies-00.json".to_owned(),
            ..record("owner")
        };
        plain(
            &linked.record_file(),
            &serde_json::to_vec(&tampered).unwrap(),
        )
        .unwrap();
        assert_eq!(linked.stored(), None);
    }
}
