//! A YouTube account connected beside the account the app runs on. It has a cookie sign-in of
//! its own, kept apart from the provider's, and a client that only ever reads: no cast remote, no
//! playback and no write feature, and the client itself never leaves this module.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use music::linked::{Link, LinkedLibrary, Stored};
use music::{
    InputSource, PromptSink, SignIn, SignInFailure, SignInProblem, SignInPrompt, UserProfile,
    WebSignIn, credentials,
};
use serde::{Deserialize, Serialize};
use ytmusic::YtMusic;

use crate::{accounts, auth, wire};

/// The accounts folder every connected account is kept under, apart from the providers' own
/// sign-ins, so a full YouTube sign-in an older build left is neither reused nor overwritten.
const FOLDER: &str = "linked";
/// The folder of the YouTube connection inside it.
const SERVICE: &str = "youtube";
/// What the file name of a connection's cookie store starts and ends with. Each connection gets
/// a store of its own, named in its record, so a late write of an ended connection can only
/// bring back a file nothing reads.
const STORE_PREFIX: &str = "cookies-";
const STORE_SUFFIX: &str = ".json";

/// Writes one of the connection's files, as [`credentials::write`] does.
type Write = fn(&Path, &[u8]) -> Result<()>;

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
    /// Counts what ends or replaces a connection, so a connect or restore overtaken by one of
    /// those keeps nothing.
    serial: u64,
    live: Option<Arc<Live>>,
    /// Every client opened in this run that something may still hold.
    opened: Vec<Weak<Live>>,
}

impl State {
    /// Ends every client opened so far, the live one included.
    fn retire(&mut self) {
        for live in self.opened.drain(..).filter_map(|live| live.upgrade()) {
            live.left.store(true, Ordering::Release);
        }
        self.live = None;
    }
}

/// The YouTube account connected beside the Musicat account, as `YouTubeProvider::linked` hands
/// it out.
pub(crate) struct Linked {
    folder: PathBuf,
    write: Write,
    state: Mutex<State>,
}

impl Linked {
    pub(crate) fn new() -> Self {
        Self::at(credentials::dir(FOLDER).join(SERVICE), credentials::write)
    }

    fn at(folder: PathBuf, write: Write) -> Self {
        Self {
            folder,
            write,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record_file(&self) -> PathBuf {
        self.folder.join(credentials::FILE)
    }

    /// The stored record, or nothing when there is none or it cannot be trusted.
    fn record(&self) -> Option<Record> {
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
            cookies,
            left: AtomicBool::new(false),
        });
        state.opened.retain(|opened| opened.strong_count() > 0);
        state.opened.push(Arc::downgrade(&live));
        live
    }

    /// Starts a connect and answers the serial it has to finish under.
    fn begin(&self) -> u64 {
        let mut state = self.state();
        state.serial += 1;
        state.serial
    }

    /// Keeps `record` and goes live on it, in place of whatever was connected, unless the connect
    /// that began at `serial` has been overtaken. Must run on the tokio runtime.
    fn install(&self, serial: u64, record: &Record) -> Result<()> {
        let mut state = self.state();
        if state.serial != serial {
            bail!("the connection was cancelled");
        }
        let body =
            serde_json::to_vec_pretty(record).context("cannot encode the youtube connection")?;
        // written before the old connection ends, so a failure leaves that one as it was
        (self.write)(&self.record_file(), &body).context("cannot store the youtube connection")?;
        state.retire();
        self.sweep(Some(&record.store));
        let live = self.open(&mut state, record);
        keep_fresh(Arc::downgrade(&live), SystemTime::now());
        state.live = Some(live);
        Ok(())
    }

    /// Removes every cookie store in the folder but `keep`, the one the record names.
    fn sweep(&self, keep: Option<&str>) {
        let Ok(entries) = std::fs::read_dir(&self.folder) else {
            return;
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_store(name) && Some(name.as_str()) != keep)
            .for_each(|name| credentials::remove(&self.folder.join(name)));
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
        let cookies = input.recv().await.context("sign-in was cancelled")?;
        let cookies = auth::header(&cookies)?;

        let found = accounts::list(&cookies).await;
        let account = match found.len() {
            0 => bail!("cookies were not accepted; sign in to the browser first"),
            1 => &found[0],
            _ => crate::pick(&found, &prompt, &mut input).await?,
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
        self.install(serial, &record)?;
        log::debug!("youtube: connected an account beside the app's own");
        Ok(profile)
    }

    fn abandon(&self) {
        self.state().serial += 1;
    }

    async fn restore(&self, owner: &str) -> Result<Link> {
        let (live, serial, rotated) = {
            let mut state = self.state();
            let Some(record) = self.record() else {
                self.sweep(None);
                return Ok(Link::Absent);
            };
            if record.owner != owner {
                return Ok(Link::Absent);
            }
            self.sweep(Some(&record.store));
            let rotated = std::fs::metadata(self.folder.join(&record.store))
                .and_then(|meta| meta.modified())
                .ok()
                .filter(|at| at.elapsed().is_ok_and(|elapsed| elapsed < crate::ROTATION));
            (self.open(&mut state, &record), state.serial, rotated)
        };
        if rotated.is_none()
            && let Err(error) = live.api.rotate_cookies().await
        {
            log::warn!(
                "youtube: cannot rotate the connected account's cookies: {}",
                music::trouble::log_category(error)
            );
        }
        match live.api.profile().await {
            Ok(profile) => {
                let mut state = self.state();
                if state.serial != serial || live.left() {
                    return Ok(Link::Absent);
                }
                keep_fresh(
                    Arc::downgrade(&live),
                    rotated.unwrap_or_else(SystemTime::now),
                );
                state.live = Some(live);
                log::debug!("youtube: restored the connected account");
                Ok(Link::Connected(wire::profile(profile)))
            }
            Err(error) if music::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) if error.is::<ytmusic::NetworkBlocked>() => {
                Err(error.context(SignInFailure(SignInProblem::Blocked)))
            }
            Err(error) => {
                log::warn!(
                    "youtube: the connected account no longer answers: {}",
                    music::trouble::log_category(error)
                );
                Ok(Link::Stale)
            }
        }
    }

    fn release(&self) {
        let mut state = self.state();
        state.serial += 1;
        state.live = None;
    }

    fn disconnect(&self) {
        let mut state = self.state();
        state.serial += 1;
        state.retire();
        credentials::remove(&self.record_file());
        self.sweep(None);
    }

    fn stored(&self) -> Option<Stored> {
        self.record().map(|record| Stored {
            owner: record.owner,
            name: record.name,
        })
    }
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
            !stamp.is_empty() && stamp.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Rotates the connection's cookies every `ROTATION` of wall-clock time, counted from `since`,
/// the way an open YouTube tab does. The loop ends once the connection is let go of or ended.
fn keep_fresh(live: Weak<Live>, since: SystemTime) {
    tokio::spawn(async move {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(path: &Path, body: &[u8]) -> Result<()> {
        std::fs::create_dir_all(path.parent().context("no folder")?)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    fn linked(root: &tempfile::TempDir) -> Linked {
        Linked::at(root.path().join(SERVICE), plain)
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

    fn stores(linked: &Linked) -> Vec<String> {
        std::fs::read_dir(&linked.folder)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_store(name))
            .collect()
    }

    #[tokio::test]
    async fn a_connection_is_kept_for_its_owner_alone() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        assert_eq!(linked.stored(), None);

        linked.install(linked.begin(), &record("first")).unwrap();
        let stored = Stored {
            owner: "first".to_owned(),
            name: "A channel".to_owned(),
        };
        assert_eq!(linked.stored(), Some(stored.clone()));

        // another Musicat account neither sees the connection nor disturbs it
        assert_eq!(linked.restore("second").await.unwrap(), Link::Absent);
        assert_eq!(linked.stored(), Some(stored));
        assert!(linked.state().live.is_some());
    }

    #[tokio::test]
    async fn disconnecting_removes_everything_and_outlasts_a_late_cookie_write() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let record = record("owner");
        linked.install(linked.begin(), &record).unwrap();
        let store = linked.folder.join(&record.store);
        std::fs::write(&store, b"{}").unwrap();
        // a request that is still running when the user disconnects
        let in_flight = linked.state().live.clone().unwrap();

        linked.disconnect();
        assert_eq!(linked.stored(), None);
        assert!(!linked.record_file().exists());
        assert!(stores(&linked).is_empty());

        // Google answers it with fresh cookies, which the client writes back
        std::fs::write(&store, b"{}").unwrap();
        drop(in_flight);
        assert!(stores(&linked).is_empty());
    }

    #[tokio::test]
    async fn letting_go_keeps_what_is_stored() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let record = record("owner");
        linked.install(linked.begin(), &record).unwrap();
        let store = linked.folder.join(&record.store);
        std::fs::write(&store, b"{}").unwrap();

        linked.release();
        assert!(linked.state().live.is_none());
        assert!(linked.stored().is_some());
        assert!(store.exists());
    }

    #[tokio::test]
    async fn an_abandoned_connect_keeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let serial = linked.begin();
        linked.abandon();
        assert!(linked.install(serial, &record("owner")).is_err());
        assert_eq!(linked.stored(), None);
        assert!(linked.state().live.is_none());
    }

    #[tokio::test]
    async fn a_new_connection_takes_the_place_of_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let old = record("owner");
        linked.install(linked.begin(), &old).unwrap();
        std::fs::write(linked.folder.join(&old.store), b"{}").unwrap();

        let new = Record {
            name: "Another channel".to_owned(),
            ..record("owner")
        };
        linked.install(linked.begin(), &new).unwrap();
        assert_eq!(linked.stored().unwrap().name, "Another channel");
        assert!(!linked.folder.join(&old.store).exists());
    }

    #[tokio::test]
    async fn signed_out_cookies_connect_nothing() {
        let root = tempfile::tempdir().unwrap();
        let linked = linked(&root);
        let (sender, input) = tokio::sync::mpsc::unbounded_channel();
        sender
            .send("PREF=f1; VISITOR_INFO1_LIVE=abc".to_owned())
            .unwrap();
        let connected = linked
            .connect("owner", SignIn::Secret, Arc::new(|_| {}), input)
            .await;
        assert!(connected.is_err());
        assert_eq!(linked.stored(), None);

        let (_sender, input) = tokio::sync::mpsc::unbounded_channel();
        let guest = linked
            .connect("owner", SignIn::Anonymous, Arc::new(|_| {}), input)
            .await;
        assert!(guest.is_err());
    }

    #[test]
    fn a_record_names_its_store_by_file_name_alone() {
        assert!(is_store(&fresh_store()));
        assert!(!is_store("cookies-.json"));
        assert!(!is_store("cookies-../../credentials.json"));
        assert!(!is_store("credentials.json"));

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
