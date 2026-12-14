//! Watching the music folders for files other apps add, rename, retag or delete, so the library
//! can rescan once they settle rather than at the next Refresh.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use music::watch::{FolderWatch, FolderWatcher};
use notify::event::{MetadataKind, ModifyKind};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// How long the folders must stay quiet before a burst of changes counts as settled.
const QUIET: Duration = Duration::from_secs(5);
/// The longest a burst that never settles holds its message back, so a folder that keeps
/// changing is told of now and then rather than never.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// How long a file Musicat changed itself is not taken for another app's change.
const OWN_WRITE: Duration = Duration::from_secs(10);
/// The pictures a scan reads as album or artist art beside the music.
const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

/// The files Musicat changed lately, with when it began.
static OWN_WRITES: Mutex<Vec<(PathBuf, Instant)>> = Mutex::new(Vec::new());

/// Watches music folders through the platform's own file notifications. A folder on network
/// storage may never tell of a change, so Refresh stays the way to catch those.
pub struct Watcher;

impl FolderWatcher for Watcher {
    fn watch(&self, folders: &[PathBuf]) -> FolderWatch {
        let (heard, events) = mpsc::channel();
        let (settled, changed) = tokio::sync::mpsc::channel(1);
        let watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| match result {
                Ok(event) if matters(&event) => {
                    heard.send(()).ok();
                }
                Ok(_) => {}
                Err(error) => log::warn!("local: folder watch failed: {error}"),
            },
            Config::default(),
        );
        let mut watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                log::warn!("local: cannot watch the music folders: {error}");
                return FolderWatch::new(changed, Box::new(()));
            }
        };
        for folder in folders {
            // a folder on an unplugged drive is watched again once the folder list changes or
            // Musicat starts with the drive in place
            if !folder.is_dir() {
                log::info!(
                    "local: not watching {}, which is not there",
                    folder.display()
                );
                continue;
            }
            if let Err(error) = watcher.watch(folder, RecursiveMode::Recursive) {
                log::warn!("local: cannot watch {}: {error}", folder.display());
            }
        }
        let spawned = std::thread::Builder::new()
            .name("local-watch".to_owned())
            .spawn(move || settle(&events, &settled, QUIET, LONGEST_WAIT));
        if let Err(error) = spawned {
            log::warn!("local: cannot start the folder watch: {error}");
        }
        FolderWatch::new(changed, Box::new(watcher))
    }
}

/// Notes that Musicat itself is about to change the file at `path`, so the watch does not take
/// the change for another app's and rescan for it.
pub(crate) fn own_write(path: &Path) {
    let now = Instant::now();
    let mut writes = OWN_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    writes.retain(|(_, at)| now.duration_since(*at) < OWN_WRITE);
    writes.push((path.to_path_buf(), now));
}

/// Whether Musicat itself changed the file at `path` lately.
fn is_own_write(path: &Path) -> bool {
    OWN_WRITES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|(own, at)| own == path && at.elapsed() < OWN_WRITE)
}

/// Whether `event` may change what a scan finds: a file the scan reads or a folder appeared,
/// changed, moved or went, and not because Musicat wrote it. Reading a file changes nothing.
fn matters(event: &Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    let changes = !matches!(
        event.kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
    );
    // a moved or deleted path no longer says whether it was a folder full of music
    let leaves = matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    changes
        && event.paths.iter().any(|path| {
            // a scan walks into a hidden folder too, so any folder counts
            let scanned =
                read_by_scan(path) || path.is_dir() || (!hidden(path) && leaves && !path.exists());
            scanned && !is_own_write(path)
        })
}

/// Whether `path` names a hidden file, such as a desktop's folder settings.
fn hidden(path: &Path) -> bool {
    path.file_name()
        .is_none_or(|name| name.as_encoded_bytes().starts_with(b"."))
}

/// Whether a scan reads `path`, going by its name: music, a picture that may be its art, or a name
/// with no extension, which may be a folder. Hidden files are not.
fn read_by_scan(path: &Path) -> bool {
    // a scan reads music whatever its name, a hidden file included
    if crate::scan::is_audio_file(path) {
        return true;
    }
    if hidden(path) {
        return false;
    }
    match path.extension().and_then(|extension| extension.to_str()) {
        None => true,
        Some(extension) => {
            IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
                || crate::scan::is_audio_file(path)
        }
    }
}

/// Waits for each burst of changes heard on `events` to go `quiet`, or for `longest` at most,
/// then leaves a message in `settled`, which holds at most one. Ends once the watch or its reader
/// is dropped.
fn settle(
    events: &mpsc::Receiver<()>,
    settled: &tokio::sync::mpsc::Sender<()>,
    quiet: Duration,
    longest: Duration,
) {
    while events.recv().is_ok() {
        let began = Instant::now();
        loop {
            let left = longest.saturating_sub(began.elapsed());
            if left.is_zero() {
                break;
            }
            match events.recv_timeout(quiet.min(left)) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if settled.is_closed() {
            return;
        }
        // a message still waiting already covers this burst
        settled.try_send(()).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_scan_reads_matters() {
        assert!(read_by_scan(Path::new("/music/Album/01 Song.FLAC")));
        assert!(read_by_scan(Path::new("/music/Album/cover.jpg")));
        assert!(read_by_scan(Path::new("/music/Album")));
        assert!(!read_by_scan(Path::new("/music/Album/notes.txt")));
        assert!(!read_by_scan(Path::new("/music/Album/.DS_Store")));
        assert!(!read_by_scan(Path::new("/music/Album/song.mp3.part")));
    }

    #[test]
    fn a_burst_settles_into_one_message() {
        let (heard, events) = mpsc::channel();
        let (settled, mut changed) = tokio::sync::mpsc::channel(1);
        for _ in 0..3 {
            heard.send(()).unwrap();
        }
        let quiet = Duration::from_millis(20);
        let settling =
            std::thread::spawn(move || settle(&events, &settled, quiet, Duration::from_secs(5)));
        std::thread::sleep(quiet * 10);
        // a second burst while the first message waits unread adds nothing to it
        heard.send(()).unwrap();
        std::thread::sleep(quiet * 10);
        drop(heard);
        settling.join().unwrap();
        assert!(changed.try_recv().is_ok());
        assert!(changed.try_recv().is_err());
    }

    #[test]
    fn musicat_own_writes_are_not_another_apps() {
        let path = Path::new("/music/own write test.mp3");
        own_write(path);
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.to_path_buf());
        assert!(!matters(&event));
        let other = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/music/someone else.mp3"));
        assert!(matters(&other));
    }

    #[test]
    fn a_folder_that_left_matters_whatever_its_name() {
        let gone = PathBuf::from("/music/Artist Vol. 2");
        let left = Event::new(EventKind::Remove(notify::event::RemoveKind::Any)).add_path(gone);
        assert!(matters(&left));
    }
}
