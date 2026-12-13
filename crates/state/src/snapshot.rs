use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use music::{Album, Playlist, SavedArtist, Shape, Track};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::library::LibraryPart;

/// Which of a shelf's two lists a snapshot holds. `Listed` is what the page shows; `Starred` is
/// the favorites a catalog shelf keeps beside it, which the hearts and the favorites filter
/// read. A `Saved` shelf writes only `Listed`, since there the two are one list.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Listed,
    Starred,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Listed => "",
            Self::Starred => "starred-",
        }
    }
}

/// One list of one part as its last load left it. `total` is how many rows there were, which is
/// what the page header shows until this run's own rows arrive. `owner` is the account the rows
/// belong to, so another account of the same provider never starts from them. A snapshot written
/// before snapshots named their account has no owner, fails to parse and counts as absent.
#[derive(Deserialize)]
struct Snapshot<T> {
    owner: String,
    shape: Shape,
    total: usize,
    rows: Vec<T>,
}

/// The same thing on the way out, borrowing the rows it is about to write.
#[derive(Serialize)]
struct Keeping<'a, T> {
    owner: &'a str,
    shape: Shape,
    total: usize,
    rows: &'a [T],
}

/// What a shelf looked like at the end of its last successful load. `parts` names the parts a
/// snapshot was found for, which are the ones the next load replaces rather than appends to.
pub(crate) struct Remembered {
    /// The account every part read back belongs to.
    pub owner: String,
    pub shape: Shape,
    pub totals: HashMap<LibraryPart, usize>,
    pub parts: Vec<LibraryPart>,
    pub tracks: Vec<Track>,
    pub playlists: Vec<Playlist>,
    pub albums: Vec<Album>,
    pub artists: Vec<SavedArtist>,
    pub starred_tracks: Vec<Track>,
    pub starred_albums: Vec<Album>,
    pub starred_artists: Vec<SavedArtist>,
}

/// Where one queued write files its rows, taken on the main thread as it is queued.
pub(crate) struct Filed {
    provider: &'static str,
    owner: String,
    generation: u64,
}

/// The library snapshots, filed under the provider's slug and the part: `apple/songs`,
/// `apple/starred-albums`, `local/artists`. A provider owns one shelf, so its slug is the whole
/// prefix and dropping it forgets that provider. Every method blocks on sqlite and json, so a
/// caller runs it off the main thread.
#[derive(Clone)]
pub(crate) struct Snapshots {
    cache: storage::Cache,
    /// Counts the sign-ins and sign-outs that retired the writes queued before them. A write
    /// queued earlier finds the count moved on and is dropped, so rows of an account let go of
    /// never land after its snapshots went, nor under the account that came after.
    retired: Arc<AtomicU64>,
    /// Keeps a write's check of `retired` and the write itself together, apart from a forget.
    writing: Arc<Mutex<()>>,
    /// The providers signed out of whose snapshots are still to be dropped. The drop runs off
    /// the main thread, so whichever comes first of it, a later write or a later read for the
    /// provider carries it out, and it never removes what the next account kept.
    doomed: Arc<Mutex<HashSet<String>>>,
}

impl Snapshots {
    pub fn new(cache: storage::Cache) -> Self {
        Self {
            cache,
            retired: Arc::default(),
            writing: Arc::default(),
            doomed: Arc::default(),
        }
    }

    /// Where a write queued now files its rows: under `provider`, as `owner`'s, and only while
    /// no sign-in or sign-out has retired it since.
    pub fn filed(&self, provider: &'static str, owner: String) -> Filed {
        Filed {
            provider,
            owner,
            generation: self.generation(),
        }
    }

    fn generation(&self) -> u64 {
        self.retired.load(Ordering::SeqCst)
    }

    /// Reads back what `owner` kept for a provider. `None` means that account kept nothing,
    /// whatever another account of the provider may have kept.
    pub fn restore(&self, provider: &str, owner: &str) -> Option<Remembered> {
        {
            let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
            self.settle(provider);
        }
        let listed = Kind::Listed;
        let tracks: Option<Snapshot<Track>> = self.read(provider, listed, LibraryPart::Tracks);
        let playlists: Option<Snapshot<Playlist>> =
            self.read(provider, listed, LibraryPart::Playlists);
        let albums: Option<Snapshot<Album>> = self.read(provider, listed, LibraryPart::Albums);
        let artists: Option<Snapshot<SavedArtist>> =
            self.read(provider, listed, LibraryPart::Artists);

        let tracks = tracks.filter(|kept| kept.owner == owner);
        let playlists = playlists.filter(|kept| kept.owner == owner);
        let albums = albums.filter(|kept| kept.owner == owner);
        let artists = artists.filter(|kept| kept.owner == owner);

        let shape = [
            tracks.as_ref().map(|kept| kept.shape),
            playlists.as_ref().map(|kept| kept.shape),
            albums.as_ref().map(|kept| kept.shape),
            artists.as_ref().map(|kept| kept.shape),
        ]
        .into_iter()
        .flatten()
        .next()?;

        let starred = Kind::Starred;
        let mut remembered = Remembered {
            owner: owner.to_owned(),
            shape,
            totals: HashMap::new(),
            parts: Vec::new(),
            tracks: Vec::new(),
            playlists: Vec::new(),
            albums: Vec::new(),
            artists: Vec::new(),
            starred_tracks: self.rows(provider, owner, starred, LibraryPart::Tracks),
            starred_albums: self.rows(provider, owner, starred, LibraryPart::Albums),
            starred_artists: self.rows(provider, owner, starred, LibraryPart::Artists),
        };
        if let Some(kept) = tracks {
            remembered.note(LibraryPart::Tracks, kept.total);
            remembered.tracks = kept.rows;
        }
        if let Some(kept) = playlists {
            remembered.note(LibraryPart::Playlists, kept.total);
            remembered.playlists = kept.rows;
        }
        if let Some(kept) = albums {
            remembered.note(LibraryPart::Albums, kept.total);
            remembered.albums = kept.rows;
        }
        if let Some(kept) = artists {
            remembered.note(LibraryPart::Artists, kept.total);
            remembered.artists = kept.rows;
        }
        music::share_text(
            remembered
                .tracks
                .iter_mut()
                .chain(&mut remembered.starred_tracks),
        );
        Some(remembered)
    }

    /// Remembers a list whole for the account `filed` names. A track costs about 600 bytes
    /// here, so a library of tens of thousands is a cache file of tens of megabytes, written off
    /// the main thread. A sign-in or sign-out since the write was queued drops it.
    pub fn keep<T: Serialize>(
        &self,
        filed: &Filed,
        kind: Kind,
        part: LibraryPart,
        shape: Shape,
        rows: &[T],
    ) {
        let Filed {
            provider,
            owner,
            generation,
        } = filed;
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if self.generation() != *generation {
            log::debug!(
                "library: the {} snapshot was signed out of before it was written",
                part.key()
            );
            return;
        }
        self.settle(provider);
        let kept = Keeping {
            owner,
            shape,
            total: rows.len(),
            rows,
        };
        let recorded = serde_json::to_string(&kept)
            .map_err(anyhow::Error::from)
            .and_then(|value| {
                self.cache
                    .write(&key(provider, kind, part), &value, stamp())
            });
        if let Err(error) = recorded {
            log::warn!(
                "library: cannot record the {} snapshot: {}",
                part.key(),
                failure_kind(&error)
            );
        }
    }

    /// Drops every write queued so far, as one of an account being let go of. The main thread
    /// calls it as an account signs in or out, before a [`Self::forget`] it asks for runs.
    pub fn retire(&self) {
        self.retired.fetch_add(1, Ordering::SeqCst);
    }

    /// Marks everything kept for a provider to be dropped, which is what signing out of it
    /// means. The main thread calls it as it lets the account go, so the drop is ordered before
    /// any write or read queued after it, then runs [`Self::forget`] off the main thread.
    pub fn doom(&self, provider: &str) {
        self.doomed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(provider.to_owned());
    }

    /// Drops a provider's snapshots if [`Self::doom`] asked for it and nothing has yet.
    pub fn forget(&self, provider: &str) {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        self.settle(provider);
    }

    /// Carries out a drop still owed for a provider. The caller holds `writing`.
    fn settle(&self, provider: &str) {
        let owed = self
            .doomed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(provider);
        if !owed {
            return;
        }
        if let Err(error) = self.cache.forget(&format!("{provider}/")) {
            log::warn!("library: cannot drop snapshots: {}", failure_kind(&error));
        }
    }

    /// The rows `owner` kept of a list, empty when they kept none.
    fn rows<T: DeserializeOwned>(
        &self,
        provider: &str,
        owner: &str,
        kind: Kind,
        part: LibraryPart,
    ) -> Vec<T> {
        self.read(provider, kind, part)
            .filter(|kept: &Snapshot<T>| kept.owner == owner)
            .map(|kept| kept.rows)
            .unwrap_or_default()
    }

    /// A list as it was kept. A payload that no longer parses, because the models moved on,
    /// counts as absent and the next load overwrites it.
    fn read<T: DeserializeOwned>(
        &self,
        provider: &str,
        kind: Kind,
        part: LibraryPart,
    ) -> Option<Snapshot<T>> {
        self.cache
            .read(&key(provider, kind, part), |value| {
                serde_json::from_str::<Snapshot<T>>(value)
            })
            .inspect_err(|error| {
                log::warn!("library: cannot read a snapshot: {}", failure_kind(error))
            })
            .ok()??
            .inspect_err(|error| {
                log::debug!(
                    "library: the {} snapshot no longer parses: {:?}",
                    part.key(),
                    error.classify()
                );
            })
            .ok()
    }
}

impl Remembered {
    fn note(&mut self, part: LibraryPart, total: usize) {
        self.totals.insert(part, total);
        self.parts.push(part);
    }
}

fn key(provider: &str, kind: Kind, part: LibraryPart) -> String {
    format!("{provider}/{}{}", kind.prefix(), part.key())
}

fn stamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// SQLite can include the database path in its message. Only log typed error categories.
fn failure_kind(error: &anyhow::Error) -> String {
    if let Some(code) = error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
    {
        return format!("SQLite {code:?}");
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return format!("I/O {:?}", io.kind());
    }
    "snapshot error".to_owned()
}

#[cfg(test)]
mod tests {
    use super::failure_kind;

    #[test]
    fn snapshot_diagnostics_hide_paths_and_account_context() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("private-user").join("cache.sqlite");
        let error = rusqlite::Connection::open(missing).unwrap_err();
        let error = anyhow::Error::new(error).context("dropping snapshots for private-account");
        assert_eq!(failure_kind(&error), "SQLite CannotOpen");
        let unknown = anyhow::anyhow!("private-user/private-account");
        assert_eq!(failure_kind(&unknown), "snapshot error");
    }
}
