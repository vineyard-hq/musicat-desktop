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
use super::stopped::{StoppedImport, StoppedNotice};

/// The review section of `playlist`, drawn from what its latest import left for the listener.
/// It reads the songs from the app's database and asks the network only when the listener
/// presses a control: a preview, Accept, Use this, Find another's search or Try again. An import
/// the listener stopped adds a notice with Continue import. With nothing to review and no notice
/// it draws an empty box, so the page keeps its children in one order.
#[derive(IntoElement)]
pub(crate) struct PlaylistReview {
    id: ElementId,
    base: Div,
    playlist: ItemId,
    exit: Option<FocusHandle>,
    end: Option<FocusHandle>,
    reveal: Option<Reveal>,
}

impl PlaylistReview {
    pub(crate) fn new(id: impl Into<ElementId>, playlist: ItemId) -> Self {
        Self {
            id: id.into(),
            base: div(),
            playlist,
            exit: None,
            end: None,
            reveal: None,
        }
    }

    /// Where Tab goes past the section's last control, such as the page's song list.
    pub(crate) fn exit(mut self, exit: FocusHandle) -> Self {
        self.exit = Some(exit);
        self
    }

    /// The empty stop after the section's last control, see [`ImportReview::end`].
    pub(crate) fn end(mut self, end: FocusHandle) -> Self {
        self.end = Some(end);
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

    /// Whether the section has anything to say for `playlist`: rows, only the counts of songs
    /// no longer available and of songs the list repeats, or the notice of a stopped import,
    /// which a page asks before it brings the section into view.
    pub(crate) fn shown(playlist: &ItemId, cx: &App) -> bool {
        let imports = Musicat::global(cx).imports.read(cx);
        !imports.unresolved(playlist).is_empty()
            || imports.unavailable_unnamed(playlist) > 0
            || imports.repeats(playlist) > 0
            || imports.stopped(playlist).is_some()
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
            end,
            reveal,
        } = self;
        let overrides = std::mem::take(base.style());
        let musicat = Musicat::global(cx);
        let (imports, playback) = (musicat.imports.clone(), musicat.playback.clone());
        // a paused preview still shows Stop, since it is still the song the preview holds
        let previewing = playback.read(cx).previewing().cloned();
        // a listen together room hears everything played here, so previews are off meanwhile
        let together = playback.read(cx).together();
        let held = imports.read(cx);
        let unresolved = held.unresolved(&playlist);
        let unnamed = held.unavailable_unnamed(&playlist);
        let repeats = held.repeats(&playlist);
        let (retrying, choosing) = (held.retrying(), held.choosing());
        // a stopped import is never reopened, so its section keeps its choices but no Try again
        let retryable = held.retryable();
        let stopped = held.stopped(&playlist).map(|stopped| {
            let notice = StoppedImport {
                added: stopped.added,
                left: stopped.left,
            };
            let (resume, dismiss) = (imports.clone(), imports.clone());
            let (resumed, dismissed) = (playlist.clone(), playlist.clone());
            // continuing is said by the playlist's import line, once the import is under way
            StoppedNotice::new("import-stopped", notice)
                .continuing(held.continuing())
                .on_continue(move |_, cx| {
                    resume.update(cx, |imports, cx| imports.resume(&resumed, cx))
                })
                .on_dismiss(move |_, cx| {
                    dismiss.update(cx, |imports, cx| imports.dismiss_stopped(&dismissed, cx))
                })
        });
        let entries: Vec<ReviewEntry> = unresolved
            .iter()
            .map(|entry| review_entry(entry, previewing.as_ref()))
            .collect();
        let keys: Rc<Vec<ReviewKey>> =
            Rc::new(unresolved.iter().map(|entry| entry.key().clone()).collect());
        let shown = !entries.is_empty() || unnamed > 0 || repeats > 0 || stopped.is_some();

        let mut section = base
            .when(shown, |this| {
                let mut handlers = handlers(&imports, &playback, &playlist, keys);
                handlers.reveal = reveal;
                if !retryable {
                    handlers.retry = None;
                }
                let handlers = handlers.previews_off(together);
                this.child(
                    ImportReview::new(id, Rc::new(entries))
                        .unavailable(unnamed)
                        .repeats(repeats)
                        .retrying(retrying)
                        .choosing(choosing)
                        .when_some(exit, ImportReview::exit)
                        .when_some(end, ImportReview::end)
                        .when_some(stopped, ImportReview::stopped)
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
    let proposal = entry.proposal().as_ref().and_then(candidate);
    // the matcher's list can name one song more than once, as can a search's answer
    let shown = proposal.iter().map(|proposal| proposal.track.clone());
    ReviewEntry {
        id: EntryId::new(entry.key().token()),
        source: entry.source(),
        query: entry.query().unwrap_or_else(|| original.query()).into(),
        original,
        doubt: doubt(entry.left(), entry.doubts()),
        alternatives: distinct(entry.others().iter().filter_map(candidate), shown),
        search: match entry.search() {
            Searched::Idle => Search::Idle,
            Searched::Searching => Search::Searching,
            Searched::Found(found) => {
                Search::Found(distinct(found.iter().filter_map(candidate), None))
            }
        },
        proposal,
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

/// `candidates` with each song once, leaving out the songs in `shown` already: a later copy of a
/// track id, or of a line that reads the same (title, artists, length to the second and whether
/// it is explicit, so a clean and an explicit version both stay), gives
/// way to the first, unless the later one is the song a preview holds, or has a cover where the
/// first has none.
fn distinct(
    candidates: impl IntoIterator<Item = Candidate>,
    shown: impl IntoIterator<Item = TrackId>,
) -> Vec<Candidate> {
    let shown: Vec<TrackId> = shown.into_iter().collect();
    let mut kept: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        if shown.contains(&candidate.track) {
            continue;
        }
        let reads = |song: &Song| {
            (
                song.title.to_lowercase(),
                song.artists.to_lowercase(),
                song.length.map(|length| length.as_secs()),
                song.explicit,
            )
        };
        let twin = kept.iter_mut().find(|kept| {
            kept.track == candidate.track || reads(&kept.song) == reads(&candidate.song)
        });
        match twin {
            Some(twin) => {
                // the copy a preview holds stays, so its Stop button does
                let covered = twin.song.artwork.is_none() && candidate.song.artwork.is_some();
                if candidate.previewing || (covered && !twin.previewing) {
                    *twin = candidate;
                }
            }
            None => kept.push(candidate),
        }
    }
    kept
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

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, title: &str, secs: u64, artwork: bool) -> Candidate {
        Candidate {
            track: TrackId::from(id),
            song: Song {
                title: title.to_owned().into(),
                artists: "aimyon".into(),
                length: Some(Duration::from_secs(secs)),
                artwork: artwork.then(|| "cover".to_owned()),
                explicit: false,
            },
            previewing: false,
        }
    }

    fn ids(candidates: &[Candidate]) -> Vec<String> {
        candidates.iter().map(|it| it.track.to_string()).collect()
    }

    #[test]
    fn a_track_listed_twice_is_shown_once() {
        let kept = distinct(
            [
                song("a", "Marigold", 307, true),
                song("a", "Marigold", 307, true),
            ],
            None,
        );
        assert_eq!(ids(&kept), ["a"]);
    }

    #[test]
    fn two_tracks_that_read_the_same_are_shown_once_with_a_cover() {
        let kept = distinct(
            [
                song("bare", "Marigold", 307, false),
                song("other", "Hello", 200, true),
                song("covered", "marigold", 307, true),
            ],
            None,
        );
        assert_eq!(ids(&kept), ["covered", "other"]);
    }

    #[test]
    fn songs_that_differ_in_length_both_stay() {
        let kept = distinct(
            [
                song("a", "Marigold", 307, true),
                song("b", "Marigold", 98, true),
            ],
            None,
        );
        assert_eq!(ids(&kept), ["a", "b"]);
    }

    #[test]
    fn a_clean_and_an_explicit_version_both_stay() {
        let mut explicit = song("explicit", "Marigold", 307, false);
        explicit.song.explicit = true;
        let kept = distinct([song("clean", "Marigold", 307, true), explicit], None);
        assert_eq!(ids(&kept), ["clean", "explicit"]);
    }

    #[test]
    fn the_proposal_is_not_offered_again() {
        let kept = distinct(
            [
                song("a", "Marigold", 307, true),
                song("b", "Hello", 200, true),
            ],
            [TrackId::from("a")],
        );
        assert_eq!(ids(&kept), ["b"]);
    }
}
