//! The adapter a network source of imports implements: recognising its links, a quick preview
//! and reading the whole list.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;

use super::enrich::Enricher;
use super::{ListKind, Retrieved, SourceKind, SourceRecording, SourceRef};

/// What a source made of a link before asking anything over the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recognised {
    /// The link names this list.
    Ref(SourceRef),
    /// A short link of the source, which has to be followed before it can be read.
    Follow,
}

/// What the import dialog shows before anything is imported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub kind: SourceKind,
    pub list: ListKind,
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    /// How many recordings the source says the list holds.
    pub expected: Option<u32>,
}

/// Why a source could not be read, in kinds the import dialog can explain in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetrieveError {
    /// The list exists but is not public.
    Private,
    /// The list does not exist, or no longer does.
    NotFound,
    /// A short link that leads nowhere.
    LinkDead,
    /// The source answered in a shape the reader does not know.
    Changed,
    /// The source is refusing for now. Try again after `retry_after` when it says.
    RateLimited { retry_after: Option<Duration> },
    /// The source could not be reached.
    Offline,
}

/// A service Musicat has no provider for, read through its public pages or API. Every answer
/// that comes back with a success status is still checked for an error shape, and a page the
/// reader does not understand gives [`RetrieveError::Changed`], never an empty list.
#[async_trait]
pub trait Source: Send + Sync {
    fn kind(&self) -> SourceKind;

    /// What `url` names, read from its text alone, or `None` when the link is not this
    /// source's.
    fn recognise(&self, url: &Url) -> Option<Recognised>;

    /// The list's name, artwork and stated length, with as few requests as the source allows.
    async fn preview(&self, source: &SourceRef) -> Result<Preview, RetrieveError>;

    /// Every recording of the list, in order, with how much of it could be read. Only the list's
    /// own pages are asked for, never a request per recording. `stop` is checked before every
    /// request, a further page or a retry included; once it is set nothing more is sent and the
    /// read ends as [`RetrieveError::Offline`] or with what came before.
    async fn retrieve(
        &self,
        source: &SourceRef,
        stop: &AtomicBool,
    ) -> Result<Retrieved, RetrieveError>;

    /// The source's route to one recording's fuller description, when it has one.
    fn details(&self) -> Option<&dyn Details> {
        None
    }
}

/// A source that can say more about one recording than its list rows do, such as its ISRC, its
/// exact length or which artists are guests. It costs a request per recording, so an import asks
/// it only for the few recordings the matcher could not decide from the list alone.
#[async_trait]
pub trait Details: Send + Sync {
    /// Adds what the source says of `recording` beyond its list row, keeping every field the
    /// source gave in `raw`. Answers whether anything the matcher reads was added. Usually one
    /// request; a source whose song lookup needs a token may first fetch one, and fetch it again
    /// once when it ran out. `stop` is checked before every request, retries included; once it
    /// is set nothing more is sent and the call ends as [`RetrieveError::Offline`].
    async fn detail(
        &self,
        recording: &mut SourceRecording,
        stop: &AtomicBool,
    ) -> Result<bool, RetrieveError>;
}

/// A service whose lists come in only as exported files: its links are told apart so the dialog
/// can say so, but nothing is read from them.
#[derive(Clone, Copy)]
pub struct FileOnly {
    pub kind: SourceKind,
    /// What a link of the service names, or `None` when the link is not the service's.
    pub recognise: fn(&Url) -> Option<Recognised>,
}

/// Everything outside the app's own providers an import reads from: the services it reads lists
/// from, the catalogs that fill in what a recording leaves out, in the order to ask them, and the
/// services whose lists come in as files.
#[derive(Clone, Default)]
pub struct Readers {
    pub sources: Vec<Arc<dyn Source>>,
    pub enrichers: Vec<Arc<dyn Enricher>>,
    pub file_only: Vec<FileOnly>,
}

impl fmt::Display for RetrieveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Private => f.write_str("the list is private"),
            Self::NotFound => f.write_str("the list does not exist"),
            Self::LinkDead => f.write_str("the link leads nowhere"),
            Self::Changed => f.write_str("the source answered in an unknown shape"),
            Self::RateLimited { .. } => f.write_str("the source is refusing for now"),
            Self::Offline => f.write_str("the source cannot be reached"),
        }
    }
}

impl std::error::Error for RetrieveError {}
