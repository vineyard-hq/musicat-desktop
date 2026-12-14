//! The listener's own audio files: the folder scan and its index, tags and tag editing, M3U
//! playlists, and playback straight from disk. `README.md` beside this file says how a file's
//! metadata is read.

mod client;
mod index;
mod lyrics;
mod m3u;
mod playback;
mod remote;
mod scan;
mod store;
mod tags;
mod watch;
mod wire;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use music::features::{
    FileDeletion, PlaylistArrival, PlaylistCovers, PlaylistFiles, PlaylistMigrations,
    PlaylistOrder, TagEditing,
};
use music::{
    Arrival, Catalog, Features, InputSource, MusicProvider, PlaybackFactory, PromptSink,
    ProviderSession, ScanDepth, Shape, SignIn, Track, UserProfile,
};
use storage::{Cache, Database};

pub use lyrics::LocalLyrics;

pub struct LocalProvider {
    cache_dir: PathBuf,
    database: Database,
    index: index::Index,
    /// Older scans may still be applying playlist edits.
    clients: Mutex<Vec<Weak<client::LocalClient>>>,
}

impl LocalProvider {
    pub fn new(cache_dir: PathBuf, database: Database, cache: Cache) -> Self {
        Self {
            cache_dir,
            database,
            index: index::Index::new(cache),
            clients: Mutex::default(),
        }
    }

    async fn scan_paths(
        &self,
        paths: Vec<PathBuf>,
        ticket: music::progress::Ticket,
        depth: ScanDepth,
    ) -> Result<ProviderSession> {
        let cache_dir = self.cache_dir.clone();
        let index = self.index.clone();
        let roots = paths.clone();
        let mut scanned = tokio::task::spawn_blocking(move || {
            scan::reserved(&paths, &cache_dir, &index, ticket, depth)
        })
        .await
        .context("local scan task panicked")?
        .context("local scan was cancelled")?;
        anyhow::ensure!(ticket.live(), "local scan was cancelled");

        let active = |id: &String| {
            wire::path_from_track_id(id)
                .is_some_and(|path| roots.iter().any(|root| path.starts_with(root)))
        };
        scanned
            .report
            .moved
            .retain(|(from, to)| active(from) && active(to));
        scanned.report.moved_albums.retain(|(from, to)| {
            scanned
                .report
                .album_move_paths
                .get(from)
                .is_some_and(|paths| !paths.is_empty() && paths.iter().all(&active))
                && scanned.albums.iter().any(|album| album.id.as_str() == to)
        });
        let client = Arc::new(client::LocalClient::new(
            scanned,
            self.database.clone(),
            self.index.clone(),
        ));
        self.install_client(&client, ticket)?;
        client.check_missing(&roots);
        let playback: Arc<dyn PlaybackFactory> = playback::factory();

        Ok(ProviderSession {
            profile: UserProfile {
                id: "local".to_owned(),
                display_name: "Local Files".to_owned(),
                avatar: None,
            },
            // Files on disk: favorites are kept here, but nothing suggests a station and
            // nothing counts a play. A song's date is its file's, which says nothing about when
            // it went into a playlist, but a playlist only ever grows at its end.
            features: Features::default()
                .with::<dyn PlaylistCovers>(client.clone())
                .with::<dyn music::features::PlaylistInsert>(client.clone())
                .with::<dyn PlaylistMigrations>(client.clone())
                .with::<dyn PlaylistOrder>(client.clone())
                .with::<dyn music::features::SongIdentity>(client.clone())
                .with::<dyn TagEditing>(client.clone())
                .with::<dyn FileDeletion>(client.clone())
                .with::<dyn PlaylistFiles>(client.clone())
                .fact(PlaylistArrival(Arrival::OldestFirst)),
            api: client,
            playback,
            shape: Shape::Catalog(Catalog::Fixed),
            authenticated: false,
        })
    }

    /// Reconciles and registers `client` while holding `self.clients`, rejecting a scan whose
    /// ticket was superseded before the lock was acquired.
    fn install_client(
        &self,
        client: &Arc<client::LocalClient>,
        ticket: music::progress::Ticket,
    ) -> Result<()> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(ticket.live(), "local scan was cancelled");
        clients.retain(|old| old.strong_count() > 0);
        let previous: Vec<_> = clients.iter().filter_map(Weak::upgrade).collect();
        client.reconcile(&previous)?;
        clients.push(Arc::downgrade(client));
        Ok(())
    }
}

#[async_trait]
impl MusicProvider for LocalProvider {
    fn name(&self) -> &'static str {
        "Local Files"
    }

    fn slug(&self) -> &'static str {
        "local"
    }

    fn playback_factory(&self) -> Option<Arc<dyn PlaybackFactory>> {
        Some(playback::factory())
    }

    fn folder_watcher(&self) -> Option<Arc<dyn music::watch::FolderWatcher>> {
        Some(Arc::new(watch::Watcher))
    }

    fn track_from_path(&self, path: &Path) -> Option<Track> {
        let tagged = wire::track_from_file(path, None, None, &self.cache_dir)?;
        if !tagged.readable || !tagged.track.playable {
            return None;
        }
        let mut track = tagged.track;
        if track.cover.is_none() {
            track.cover = wire::art_beside(path).map(Into::into);
        }
        Some(track)
    }

    fn files_from_folder(&self, path: &Path) -> Option<Vec<PathBuf>> {
        if !path.is_dir() {
            return None;
        }
        let listing = match std::fs::read_dir(path) {
            Ok(listing) => listing,
            Err(error) => {
                log::warn!("local: cannot read folder {}: {error}", path.display());
                return None;
            }
        };
        let mut files: Vec<PathBuf> = listing
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                match scan::is_folder(&entry, &path) {
                    true => None,
                    false if scan::is_audio_file(&path) => Some(path),
                    false => None,
                }
            })
            .collect();
        files.sort();
        Some(files)
    }

    fn files_from_playlist(&self, path: &Path) -> Option<Vec<PathBuf>> {
        let extension = path.extension()?.to_str()?;
        if !extension.eq_ignore_ascii_case("m3u") && !extension.eq_ignore_ascii_case("m3u8") {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        let beside = path.parent().unwrap_or_else(|| Path::new(""));
        Some(m3u::read(&bytes, beside))
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        Vec::new()
    }

    fn stored(&self) -> bool {
        false
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Ok(None)
    }

    async fn sign_in(
        &self,
        method: SignIn,
        _prompt: PromptSink,
        _input: InputSource,
    ) -> Result<ProviderSession> {
        let SignIn::Path(paths) = method else {
            return Err(anyhow!(
                "local files can only be configured with a folder path"
            ));
        };
        self.scan_paths(paths, music::progress::reserve(), ScanDepth::Quick)
            .await
    }

    async fn scan(
        &self,
        paths: Vec<PathBuf>,
        ticket: music::progress::Ticket,
        depth: ScanDepth,
    ) -> Result<ProviderSession> {
        self.scan_paths(paths, ticket, depth).await
    }

    fn sign_out(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_superseded_scan_does_not_overwrite_the_installed_reconciliation_tag() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::at(dir.path().join("state.sqlite"));
        let cache = Cache::at(dir.path().join("cache.sqlite"));
        let provider = LocalProvider::new(dir.path().join("cache"), db.clone(), cache);

        let installed = Arc::new(client::LocalClient::new(
            scan::Scanned::default(),
            db.clone(),
            provider.index.clone(),
        ));
        let superseded = Arc::new(client::LocalClient::new(
            scan::Scanned::default(),
            db,
            provider.index.clone(),
        ));
        provider
            .clients
            .lock()
            .unwrap()
            .push(Arc::downgrade(&installed));

        let _scanning = scan::tests::alone();
        let stale = music::progress::reserve();
        let _newer = music::progress::reserve();
        assert!(provider.install_client(&superseded, stale).is_err());
        assert_eq!(installed.reconciled_scan_id(), installed.scan_id());
        assert_eq!(provider.clients.lock().unwrap().len(), 1);
    }
}
