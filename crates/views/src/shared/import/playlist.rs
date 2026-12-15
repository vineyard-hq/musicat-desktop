//! The Not added yet section of one playlist's page, wired to the import job that keeps its
//! entries and to playback for the previews.

use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Div, ElementId, Entity, FocusHandle, Pixels, StyleRefinement, Window, div,
};
use logic::matching::Candidate as Found;
use music::import::SourceRecording;
use music::{ItemId, Track, TrackId};
use state::{ImportLeft, Imports, Musicat, Playback, ReviewKey, Searched, Unresolved};

use super::doubt::Doubt;
use super::entry::{Candidate, EntryId, Reveal, ReviewEntry, ReviewHandlers, Search, Song};
use super::section::ImportReview;

/// The review section of `playlist`, drawn from what its latest import left for the listener.
/// It reads the songs from the app's database and asks the network only when the listener
/// presses a control: a preview, Accept, Use this, Find another's search or Try again. With
/// nothing to review it draws an empty box, so the page keeps its children in one order.
#[derive(IntoElement)]
pub(crate) struct PlaylistReview {
    id: ElementId,
    base: Div,
    playlist: ItemId,
    exit: Option<FocusHandle>,
    reveal: Option<Reveal>,
}

impl PlaylistReview {
    pub(crate) fn new(id: impl Into<ElementId>, playlist: ItemId) -> Self {
        Self {
            id: id.into(),
            base: div(),
            playlist,
            exit: None,
            reveal: None,
        }
    }

    /// Where Tab goes past the section's last control, such as the page's song list.
    pub(crate) fn exit(mut self, exit: FocusHandle) -> Self {
        self.exit = Some(exit);
        self
    }

    /// How the page scrolls a part of the section into view, by its bounds in the window.
    pub(crate) fn on_reveal(
        mut self,
        handler: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.reveal = Some(Rc::new(handler));
        self
    }

    /// Whether the section has anything to say for `playlist`: rows, or only the counts of songs
    /// no longer available and of songs the list repeats, which a page asks before it brings the
    /// section into view.
    pub(crate) fn shown(playlist: &ItemId, cx: &App) -> bool {
        let imports = Musicat::global(cx).imports.read(cx);
        !imports.unresolved(playlist).is_empty()
            || imports.unavailable_unnamed(playlist) > 0
            || imports.repeats(playlist) > 0
    }

    /// Ends the preview the section started, if one plays, and puts back what the listener had
    /// loaded. The page calls it as the section goes away: it emptied, the page moved to another
    /// playlist or elsewhere, or the page itself was let go.
    pub(crate) fn release(cx: &mut App) {
        let playback = Musicat::global(cx).playback.clone();
        if playback.read(cx).previewing().is_some() {
            playback.update(cx, |playback, cx| playback.stop_preview(cx));
        }
    }
}

impl Styled for PlaylistReview {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for PlaylistReview {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            mut base,
            playlist,
            exit,
            reveal,
        } = self;
        let overrides = std::mem::take(base.style());
        let musicat = Musicat::global(cx);
        let (imports, playback) = (musicat.imports.clone(), musicat.playback.clone());
        // a paused preview still shows Stop, since it is still the song the preview holds
        let previewing = playback.read(cx).previewing().cloned();
        let held = imports.read(cx);
        let unresolved = held.unresolved(&playlist);
        let unnamed = held.unavailable_unnamed(&playlist);
        let repeats = held.repeats(&playlist);
        let (retrying, choosing) = (held.retrying(), held.choosing());
        let entries: Vec<ReviewEntry> = unresolved
            .iter()
            .map(|entry| review_entry(entry, previewing.as_ref()))
            .collect();
        let keys: Rc<Vec<ReviewKey>> =
            Rc::new(unresolved.iter().map(|entry| entry.key().clone()).collect());

        let mut section = base
            .when(!entries.is_empty() || unnamed > 0 || repeats > 0, |this| {
                let mut handlers = handlers(&imports, &playback, &playlist, keys);
                handlers.reveal = reveal;
                this.child(
                    ImportReview::new(id, Rc::new(entries))
                        .unavailable(unnamed)
                        .repeats(repeats)
                        .retrying(retrying)
                        .choosing(choosing)
                        .when_some(exit, ImportReview::exit)
                        .handlers(handlers),
                )
            })
            .min_w_0();
        section.style().refine(&overrides);
        section
    }
}

/// The section's controls, each going through the import job or, for a preview, through
/// `Playback`.
fn handlers(
    imports: &Entity<Imports>,
    playback: &Entity<Playback>,
    playlist: &ItemId,
    keys: Rc<Vec<ReviewKey>>,
) -> ReviewHandlers {
    let key = move |id: EntryId| keys.iter().find(|key| key.token() == id.get()).cloned();
    let key = Rc::new(key);
    ReviewHandlers::default()
        .on_accept({
            let (imports, key) = (imports.clone(), key.clone());
            move |id, _, _, cx| {
                if let Some(key) = key(id) {
                    imports.update(cx, |imports, cx| imports.accept(&key, cx));
                }
            }
        })
        .on_use_alternative({
            let (imports, key) = (imports.clone(), key.clone());
            move |id, track, _, cx| {
                if let Some(key) = key(id) {
                    imports.update(cx, |imports, cx| imports.use_other(&key, track, cx));
                }
            }
        })
        .on_skip({
            let (imports, key) = (imports.clone(), key.clone());
            move |id, _, cx| {
                if let Some(key) = key(id) {
                    imports.update(cx, |imports, cx| imports.skip(&key, cx));
                }
            }
        })
        .on_search({
            let imports = imports.clone();
            move |id, query, _, cx| {
                if let Some(key) = key(id) {
                    imports.update(cx, |imports, cx| imports.search(&key, query, cx));
                }
            }
        })
        .on_retry({
            let (imports, playlist) = (imports.clone(), playlist.clone());
            move |_, cx| imports.update(cx, |imports, cx| imports.retry(&playlist, cx))
        })
        .on_preview({
            let (imports, playback) = (imports.clone(), playback.clone());
            move |track, _, cx| preview(&imports, &playback, track, cx)
        })
}

/// Stops the preview of `track` while it is the song previewing, and otherwise plays `track` as
/// a preview in place of whatever the listener had loaded, which comes back once it stops. The
/// queue never moves for it.
fn preview(imports: &Entity<Imports>, playback: &Entity<Playback>, track: &TrackId, cx: &mut App) {
    if playback.read(cx).previewing() == Some(track) {
        playback.update(cx, |playback, cx| playback.stop_preview(cx));
        return;
    }
    let Some(song) = imports.read(cx).review_song(track) else {
        return;
    };
    playback.update(cx, |playback, cx| playback.preview(&song, cx));
}

/// The entry as the section draws it, with the one line that says why it is not in the
/// playlist: what kept it out when that was not a doubt about the match, and otherwise the
/// matcher's doubt that says most about the proposal.
fn review_entry(entry: &Unresolved, previewing: Option<&TrackId>) -> ReviewEntry {
    let candidate = |found: &Found| candidate(&found.track, previewing);
    let original = original(entry.original());
    ReviewEntry {
        id: EntryId::new(entry.key().token()),
        source: entry.source(),
        query: entry.query().unwrap_or_else(|| original.query()).into(),
        original,
        proposal: entry.proposal().as_ref().and_then(candidate),
        doubt: doubt(entry.left(), entry.doubts()),
        alternatives: entry.others().iter().filter_map(candidate).collect(),
        search: match entry.search() {
            Searched::Idle => Search::Idle,
            Searched::Searching => Search::Searching,
            Searched::Found(found) => Search::Found(found.iter().filter_map(candidate).collect()),
        },
        busy: entry.busy(),
    }
}

/// Why a song is not in the playlist, in one line: the plain reason when it was left out for
/// something other than a doubt about the match, and otherwise the doubt that says most.
fn doubt(left: ImportLeft, doubts: &[logic::matching::Doubt]) -> Option<Doubt> {
    match left {
        ImportLeft::Unavailable => Some(Doubt::Unavailable),
        ImportLeft::Refused => Some(Doubt::Refused),
        ImportLeft::Full => Some(Doubt::Full),
        ImportLeft::Unsure | ImportLeft::NoMatch => Doubt::shown(doubts),
    }
}

/// A song the listener could pick, or `None` for one with no id, which could not be added.
fn candidate(track: &Track, previewing: Option<&TrackId>) -> Option<Candidate> {
    let id = track.id.clone()?;
    Some(Candidate {
        previewing: previewing == Some(&id),
        track: id,
        song: Song {
            title: track.name.clone().into(),
            artists: track.artists.to_string().into(),
            length: Some(track.duration).filter(|length| !length.is_zero()),
            artwork: track.cover.as_deref().map(str::to_owned),
            explicit: track.explicit,
        },
    })
}

/// The recording as its source gave it.
fn original(recording: &SourceRecording) -> Song {
    Song {
        title: recording.title.clone().into(),
        artists: recording
            .artists
            .iter()
            .map(|credit| credit.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
        length: recording.duration.filter(|length| *length > Duration::ZERO),
        artwork: recording.artwork.clone(),
        explicit: recording.explicit == music::import::Explicit::Yes,
    }
}
