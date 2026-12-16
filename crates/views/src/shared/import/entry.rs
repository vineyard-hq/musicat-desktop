//! What the review section draws, as plain display data, and what its controls call back. The
//! import job maps its own entries onto these, so nothing here knows how a job keeps them.

use std::rc::Rc;
use std::time::Duration;

use gpui::{App, Bounds, Pixels, SharedString, Window};
use i18n::t;
use music::TrackId;
use music::import::SourceKind;

use super::doubt::Doubt;

/// What Accept and Use this call: the entry being resolved and the song chosen for it.
type Choose = Rc<dyn Fn(EntryId, &TrackId, &mut Window, &mut App)>;
/// What Find another and Skip call with the entry they act on.
type Act = Rc<dyn Fn(EntryId, &mut Window, &mut App)>;
/// What submitting the search field calls with the entry and the words typed.
type Ask = Rc<dyn Fn(EntryId, &str, &mut Window, &mut App)>;
/// What a preview button calls with the song to preview or stop.
type Listen = Rc<dyn Fn(&TrackId, &mut Window, &mut App)>;
/// What Try again calls for the whole section.
type Again = Rc<dyn Fn(&mut Window, &mut App)>;
/// What a part of the section calls with its bounds in the window, so the page scrolls them into
/// view. It is called while the part is laid out, with the bounds of that layout, so the page
/// moves itself on the next frame and counts any scroll made in between.
pub(super) type Reveal = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App)>;

/// Which entry of an import a row stands for. It stays the same across frames and while other
/// entries come and go, so the row keeps its open search and its place for screen readers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryId(u64);

/// A song as one side of a row draws it: the words and picture the source or the catalog gave.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Song {
    pub title: SharedString,
    /// The artists as one line, as the source wrote them. Empty when it named none.
    pub artists: SharedString,
    pub length: Option<Duration>,
    pub artwork: Option<String>,
    pub explicit: bool,
}

/// A song the listener could pick for an entry: the most likely match or one of the others.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub track: TrackId,
    pub song: Song,
    /// Whether this song is the one the preview holds now, playing or paused, which turns its
    /// play button into a stop button.
    pub previewing: bool,
}

/// Where a manual search for an entry stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Search {
    /// Nothing has been asked yet.
    #[default]
    Idle,
    /// The words were sent and no answer has come back.
    Searching,
    /// The answer, best first. Empty when nothing was found.
    Found(Vec<Candidate>),
}

/// One recording of an import that was not added to the playlist, with what the matcher found
/// for it.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewEntry {
    pub id: EntryId,
    /// Where the playlist came from, which the original side names.
    pub source: SourceKind,
    /// The recording as the source gave it.
    pub original: Song,
    /// What Find another's search field starts from: the title and main artist the source gave.
    pub query: SharedString,
    /// The most likely match, or `None` when nothing came close.
    pub proposal: Option<Candidate>,
    /// Why the proposal was not added on its own, in at most one line. A proposal with several
    /// doubts passes the one that matters most.
    pub doubt: Option<Doubt>,
    /// Other songs the matcher considered, best first. A row shows at most five of them.
    pub alternatives: Vec<Candidate>,
    pub search: Search,
    /// Whether a choice for this entry is being applied, which holds its controls still.
    pub busy: bool,
}

/// What the controls of the review section call. A control whose handler is missing does
/// nothing, so a caller wires only what it has.
#[derive(Clone, Default)]
pub struct ReviewHandlers {
    pub(super) accept: Option<Choose>,
    pub(super) find_another: Option<Act>,
    pub(super) search: Option<Ask>,
    pub(super) use_alternative: Option<Choose>,
    pub(super) skip: Option<Act>,
    pub(super) preview: Option<Listen>,
    pub(super) previews_off: bool,
    pub(super) retry: Option<Again>,
    pub(super) reveal: Option<Reveal>,
}

impl EntryId {
    pub fn new(id: u64) -> Self {
        Self(id)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl Song {
    /// The song as screen readers and labels name it, such as "Hello by Adele", or its title
    /// alone when no artist is known.
    pub(super) fn spoken(&self) -> SharedString {
        match self.artists.trim().is_empty() {
            true => self.title.clone(),
            false => t!(
                "import-review-song",
                title = self.title.as_ref(),
                artists = self.artists.as_ref()
            ),
        }
    }

    /// The words a manual search starts from when the import names none: the title and then
    /// the artists.
    pub(super) fn query(&self) -> String {
        [self.title.trim(), self.artists.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl ReviewHandlers {
    /// Accept: add the proposal to the playlist in the entry's place.
    pub fn on_accept(
        mut self,
        handler: impl Fn(EntryId, &TrackId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.accept = Some(Rc::new(handler));
        self
    }

    /// Find another, as it opens the row's alternatives, so the caller can fetch more of them.
    pub fn on_find_another(
        mut self,
        handler: impl Fn(EntryId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.find_another = Some(Rc::new(handler));
        self
    }

    /// The search field's submit, with its words trimmed and never empty. The answer comes back
    /// as the entry's `search`.
    pub fn on_search(
        mut self,
        handler: impl Fn(EntryId, &str, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.search = Some(Rc::new(handler));
        self
    }

    /// Use this, on an alternative or a search result.
    pub fn on_use_alternative(
        mut self,
        handler: impl Fn(EntryId, &TrackId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.use_alternative = Some(Rc::new(handler));
        self
    }

    /// Skip: leave the entry out of the playlist.
    pub fn on_skip(mut self, handler: impl Fn(EntryId, &mut Window, &mut App) + 'static) -> Self {
        self.skip = Some(Rc::new(handler));
        self
    }

    /// Try again, under the section's heading: look for every song of the section once more.
    pub fn on_retry(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.retry = Some(Rc::new(handler));
        self
    }

    /// Scrolls the page so the bounds a part of the section gives, in window coordinates, are
    /// in view: the part the keyboard focus moved into, Find another as it opens, and the row
    /// whose Find another closed, which also settles a page that got shorter.
    pub fn on_reveal(
        mut self,
        handler: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.reveal = Some(Rc::new(handler));
        self
    }

    /// A preview button, which plays the song as a preview or stops it while it is the one
    /// previewing. The caller goes through `state::Playback`, never a player of its own.
    pub fn on_preview(
        mut self,
        handler: impl Fn(&TrackId, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.preview = Some(Rc::new(handler));
        self
    }

    /// Keeps the preview buttons in place but off, with the reason on hover and for screen
    /// readers, while a listen together session drives playback and previews are not offered.
    pub fn previews_off(mut self, off: bool) -> Self {
        self.previews_off = off;
        self
    }
}
