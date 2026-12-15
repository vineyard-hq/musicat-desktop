//! The adapter a network source of imports implements: recognising its links, a quick preview
//! and reading the whole list.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;

use super::{ListKind, Retrieved, SourceKind, SourceRef};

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
    /// The list holds more recordings than one import takes.
    TooLarge { songs: u32 },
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

    /// Every recording of the list, in order, with how much of it could be read.
    async fn retrieve(&self, source: &SourceRef) -> Result<Retrieved, RetrieveError>;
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
            Self::TooLarge { songs } => write!(f, "the list holds {songs} songs, too many"),
        }
    }
}

impl std::error::Error for RetrieveError {}
