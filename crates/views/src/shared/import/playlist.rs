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
use state::{Imports, Musicat, Playback, ReviewKey, Searched, Unresolved};

use super::doubt::Doubt;
use super::entry::{Candidate, EntryId, Reveal, ReviewEntry, ReviewHandlers, Search, Song};
use super::section::ImportReview;
use crate::shared::tracks::playback_status;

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

    /// Whether the section has songs to show for `playlist`, which a page asks before it brings
    /// the section into view.
    pub(crate) fn shown(playlist: &ItemId, cx: &App) -> bool {
        !Musicat::global(cx)
            .imports
            .read(cx)
            .unresolved(playlist)
            .is_empty()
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
        let status = playback_status(&playback, cx);
        let previewing = status.0.filter(|_| status.1 == Some(true));
        let held = imports.read(cx);
        let unresolved = held.unresolved(&playlist);
        let (retrying, choosing) = (held.retrying(), held.choosing());
        let entries: Vec<ReviewEntry> = unresolved
            .iter()
            .map(|entry| review_entry(entry, previewing.as_ref()))
            .collect();
        let keys: Rc<Vec<ReviewKey>> =
            Rc::new(unresolved.iter().map(|entry| entry.key().clone()).collect());

        let mut section = base
            .when(!entries.is_empty(), |this| {
                let mut handlers = handlers(&imports, &playback, &playlist, keys);
                handlers.reveal = reveal;
                this.child(
                    ImportReview::new(id, Rc::new(entries))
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

/// Plays `track` as a preview, or pauses or resumes it while it is the song playing. It plays
/// the song alone, the way a picked song does, so the queue stays as it was.
fn preview(imports: &Entity<Imports>, playback: &Entity<Playback>, track: &TrackId, cx: &mut App) {
    if playback_status(playback, cx).0.as_ref() == Some(track) {
        playback.update(cx, |playback, cx| playback.toggle_play(cx));
        return;
    }
    let Some(song) = imports.read(cx).review_song(track) else {
        return;
    };
    playback.update(cx, |playback, cx| playback.play(&song, cx));
}

/// The entry as the section draws it, with the one doubt that says most about the proposal.
fn review_entry(entry: &Unresolved, previewing: Option<&TrackId>) -> ReviewEntry {
    let candidate = |found: &Found| candidate(&found.track, previewing);
    ReviewEntry {
        id: EntryId::new(entry.key().token()),
        source: entry.source(),
        original: original(entry.original()),
        proposal: entry.proposal().as_ref().and_then(candidate),
        // GAP(state): a song the import matched but could not add (gone from the service,
        // refused by the playlist, or left out of a full one) shows why once `Unresolved` says
        // so, such as `entry.left_out() -> Option<LeftOut>` mapped to `Doubt::Unavailable`,
        // `Doubt::Refused` and `Doubt::Full`. Until then only the matcher's doubts show.
        doubt: Doubt::shown(entry.doubts()),
        alternatives: entry.others().iter().filter_map(candidate).collect(),
        search: match entry.search() {
            Searched::Idle => Search::Idle,
            Searched::Searching => Search::Searching,
            Searched::Found(found) => Search::Found(found.iter().filter_map(candidate).collect()),
        },
        busy: entry.busy(),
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
