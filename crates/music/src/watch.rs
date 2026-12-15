//! Watching a provider's folders on disk for changes other apps make in them.

use std::path::PathBuf;

/// A provider whose library is folders on disk, which can say when files in them change.
pub trait FolderWatcher: Send + Sync {
    /// Starts watching `folders`. It may walk every folder to set the watch up, so call it off
    /// the UI thread. A folder that is missing or cannot be watched is left out and logged.
    fn watch(&self, folders: &[PathBuf]) -> FolderWatch;
}

/// A watch under way over some folders. `changed` gets one message once a burst of changes has
/// settled, and holds at most one, so changes made while nobody reads it fold into the one
/// already waiting. Dropping the watch stops it.
pub struct FolderWatch {
    pub changed: tokio::sync::mpsc::Receiver<()>,
    /// Whatever keeps the watching going, dropped with the watch.
    _held: Box<dyn Send>,
}

impl FolderWatch {
    /// A watch kept alive by `held`, telling of changes through `changed`.
    pub fn new(changed: tokio::sync::mpsc::Receiver<()>, held: Box<dyn Send>) -> Self {
        Self {
            changed,
            _held: held,
        }
    }
}
