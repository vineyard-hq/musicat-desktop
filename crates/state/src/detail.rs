use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Entity, EventEmitter, Task};
use music::features::{PlaylistMigrations, PlaylistOrder};
use music::{
    Album, AlbumCatalogue, AlbumDetail, ArtistRef, Contributor, ItemId, Playlist, PlaylistDetail,
    PlaylistPreview, ReleaseType, SavedArtist, Track, TrackId,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::catalog::album_release_ended;
use crate::kept_pages::Kept;
use crate::{
    Io, Library, LibraryEvent, LibraryPart, LinkedChanged, Musicat, Network, Outcome, Session,
    SessionEvent, SessionState, Shelf, Toasts, join, mosaic,
};

/// How long a released album waits before asking again while its provider still holds tracks
/// back.
const RELEASE_RETRY: Duration = Duration::from_secs(30);
/// How many times a released album is fetched again before the page settles for what it has.
const RELEASE_TRIES: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Collection {
    Album,
    Playlist,
}

enum Loaded {
    Album(Arc<AlbumDetail>),
    Playlist(Arc<PlaylistDetail>),
}

/// A playlist whose every row came from the provider, as `cache.sqlite` keeps it for the next
/// visit. `listed` says the library listed the playlist then, so a library that no longer does
/// means it was deleted, unfollowed or taken away.
#[derive(Serialize, Deserialize)]
struct KeptPlaylist {
    playlist: Playlist,
    tracks: Vec<Track>,
    listed: bool,
    /// For a playlist of the account connected beside the Musicat account, the connection it
    /// was read through, as that connection is named on this device. A copy kept under any
    /// other connection is another channel's and is dropped unread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection: Option<String>,
}

/// Whether a kept playlist of the connected account must not be shown: it was kept under
/// `kept`, and the connection stored for the account now is `stored`. Only a copy that names
/// the very connection there is now is shown. One that names none, as a copy kept before
/// copies were named, is as foreign as one that names another.
fn foreign(kept: Option<&str>, stored: Option<&str>) -> bool {
    match (kept, stored) {
        (Some(kept), Some(stored)) => kept != stored,
        _ => true,
    }
}

/// Whether the tracks on a page can be dragged into a new order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reorder {
    /// Not a playlist the listener edits, or one not fully loaded yet, so there is no order of
    /// theirs to change.
    Off,
    /// The listener's own playlist, on a provider that keeps no order Musicat can change. A
    /// move is turned away with a message rather than kept on this device alone.
    Unsupported,
    /// The listener's playlist whose provider orders it by its own rules, as a Navidrome smart
    /// playlist sorts by its rules. A move is turned away with a message naming the rules.
    Ruled,
    /// The rows can be moved, and the provider keeps the new order.
    On,
}

impl Reorder {
    /// What a playlist page allows, from the playlist, whether its provider keeps a new order and
    /// whether every page of it is loaded, since a move is counted against the whole playlist.
    pub fn of(playlist: Option<&Playlist>, ordered: bool, whole: bool) -> Self {
        let Some(playlist) = playlist else {
            return Self::Off;
        };
        if !playlist.owned && !playlist.collaborative {
            return Self::Off;
        }
        if playlist.read_only {
            return Self::Ruled;
        }
        match (ordered, whole) {
            (false, _) => Self::Unsupported,
            (true, true) => Self::On,
            (true, false) => Self::Off,
        }
    }
}

/// The rows a playlist page leaves out while their removal waits for its toast to go, each
/// paired with the index in `shown` before which it belongs. Entries stay ordered by that index
/// (and by original playlist order on ties) so holds, restores, drops and full-list snapshots
/// merge in linear time.
#[derive(Default)]
struct Withheld(Vec<(usize, Track)>);

impl Withheld {
    /// Whether no rows are currently held back on the page.
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How many rows are currently held back on the page.
    fn len(&self) -> usize {
        self.0.len()
    }

    /// Appends `rows` to `shown`, keeping back the ones whose track `hidden` names.
    fn keep_back(
        &mut self,
        shown: &mut Vec<Track>,
        rows: impl IntoIterator<Item = Track>,
        hidden: &HashSet<TrackId>,
    ) {
        if self.0.last().is_some_and(|(place, _)| *place > shown.len()) {
            for (place, _) in &mut self.0 {
                *place = (*place).min(shown.len());
            }
        }
        let keys: HashSet<_> = hidden.iter().map(TrackId::membership_key).collect();
        for row in rows {
            match has_membership_key(&keys, &row) {
                true => self.0.push((shown.len(), row)),
                false => shown.push(row),
            }
        }
    }

    /// Moves rows in `shown` whose track `hidden` names into the withheld list, shifting existing
    /// withheld positions to match the remaining rows in one linear pass.
    fn hold(&mut self, shown: &mut Vec<Track>, hidden: &HashSet<TrackId>) {
        if hidden.is_empty() {
            return;
        }
        let keys: HashSet<_> = hidden.iter().map(TrackId::membership_key).collect();
        let old_shown = std::mem::take(shown);
        let old_withheld = std::mem::take(&mut self.0);
        shown.reserve(old_shown.len());
        self.0.reserve(old_withheld.len());
        let mut held_iter = old_withheld.into_iter().peekable();
        for (index, row) in old_shown.into_iter().enumerate() {
            while let Some((_, withheld_row)) = held_iter.next_if(|(place, _)| *place <= index) {
                self.0.push((shown.len(), withheld_row));
            }
            match has_membership_key(&keys, &row) {
                true => self.0.push((shown.len(), row)),
                false => shown.push(row),
            }
        }
        for (_, withheld_row) in held_iter {
            self.0.push((shown.len(), withheld_row));
        }
    }

    /// Puts the kept-back rows of `tracks` back into `shown` in their original places via a
    /// linear merge, updating the places of any rows that remain held back.
    fn restore(&mut self, shown: &mut Vec<Track>, tracks: &HashSet<TrackId>) {
        self.settle(shown, tracks, false);
    }

    /// Restores or drops `tracks` in one linear pass over `shown` and the withheld list, keeping
    /// the relative order and updated positions of any rows that remain held back.
    fn settle(&mut self, shown: &mut Vec<Track>, tracks: &HashSet<TrackId>, dropped: bool) {
        if tracks.is_empty() {
            return;
        }
        let keys: HashSet<_> = tracks.iter().map(TrackId::membership_key).collect();
        if self.0.is_empty() {
            if dropped {
                shown.retain(|row| !has_membership_key(&keys, row));
            }
            return;
        }
        if dropped && self.0.iter().all(|(_, row)| has_membership_key(&keys, row)) {
            self.0.clear();
            shown.retain(|row| !has_membership_key(&keys, row));
            return;
        }
        let old_shown = std::mem::take(shown);
        let old_withheld = std::mem::take(&mut self.0);
        let extra = match dropped {
            true => 0,
            false => old_withheld.len(),
        };
        shown.reserve(old_shown.len() + extra);
        let mut held_iter = old_withheld.into_iter().peekable();
        let place_withheld =
            |row: Track, shown: &mut Vec<Track>, withheld: &mut Vec<(usize, Track)>| {
                let matches = has_membership_key(&keys, &row);
                match (matches, dropped) {
                    (true, true) => {}
                    (true, false) => shown.push(row),
                    (false, _) => withheld.push((shown.len(), row)),
                }
            };
        for (index, row) in old_shown.into_iter().enumerate() {
            while let Some((_, withheld_row)) = held_iter.next_if(|(place, _)| *place <= index) {
                place_withheld(withheld_row, shown, &mut self.0);
            }
            if !dropped || !has_membership_key(&keys, &row) {
                shown.push(row);
            }
        }
        for (_, withheld_row) in held_iter {
            place_withheld(withheld_row, shown, &mut self.0);
        }
    }

    /// Reconstructs the full track list as the provider listed it, interleaving every held-back
    /// row into `shown` in linear time without mutating either.
    fn complete<'a>(&self, shown: &'a [Track]) -> Cow<'a, [Track]> {
        if self.0.is_empty() {
            return Cow::Borrowed(shown);
        }
        let mut all = Vec::with_capacity(shown.len() + self.0.len());
        let mut held_iter = self.0.iter().peekable();
        for (index, row) in shown.iter().enumerate() {
            while let Some((_, withheld_row)) = held_iter.next_if(|(place, _)| *place <= index) {
                all.push(withheld_row.clone());
            }
            all.push(row.clone());
        }
        for (_, withheld_row) in held_iter {
            all.push(withheld_row.clone());
        }
        Cow::Owned(all)
    }
}

pub struct Header {
    pub kind: Collection,
    /// What kind of release an album is, `None` for a playlist.
    pub release: Option<ReleaseType>,
    pub title: String,
    /// A playlist's description when it has one; `None` for albums and undescribed playlists.
    pub description: Option<String>,
    pub artist: Option<String>,
    pub artist_refs: Vec<ArtistRef>,
    pub owner: Option<Contributor>,
    pub release_date: Option<music::ReleaseDate>,
    /// The instant the album's countdown ends, in Unix seconds.
    pub release_at: Option<i64>,
    /// The owner's name when the provider gives no id to link it to.
    pub owner_name: Option<String>,
    /// Zero when the provider does not report a count.
    pub track_count: u32,
    pub cover: Option<String>,
    /// Artwork already available while this page loads a better image.
    pub cover_preview: Option<String>,
}

/// Signals that a local album no longer has a page after the library changes
/// or that it never existed because the opened file is not in the library.
pub enum DetailEvent {
    AlbumGone(ItemId),
    /// A saved playlist on the page turned out to be gone from the library, so the page has
    /// nothing left to show.
    PlaylistGone(ItemId),
}

pub struct Detail {
    id: Option<ItemId>,
    header: Option<Header>,
    kind: Option<Collection>,
    album: Option<Album>,
    playlist: Option<Playlist>,
    /// The unadjusted track count last reported by the provider for the open playlist, kept
    /// apart from `playlist.track_count` so final continuation reconciliation preserves it
    /// without double-subtracting withheld rows.
    provider_track_count: Option<u32>,
    tracks: Vec<Track>,
    /// Rows of the playlist left out of `tracks` while an Undo can still bring them back.
    withheld: Withheld,
    continuation: Option<String>,
    /// Revision of the playlist rows currently loaded on the page. Updated only when adopting a
    /// `PlaylistDetail`, never from a library summary, so `PlaylistChangedRemotely` reloads rows
    /// whenever a summary-only update raced ahead.
    playlist_revision: Option<Vec<u8>>,
    also_like: Vec<Album>,
    more_by: bool,
    similar: Vec<SavedArtist>,
    loading: bool,
    loading_more: bool,
    loaded: bool,
    filling: bool,
    error: Option<String>,
    /// Whether the page failed to load because it is a playlist of the account connected beside
    /// the Musicat account and that account's sign-in is gone, so the page offers to sign in
    /// again rather than saying it could not be loaded.
    unlinked: bool,
    session: Entity<Session>,
    library: Entity<Library>,
    io: Io,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
    fill: Option<Task<()>>,
    filling_request: Option<AbortHandle>,
    mosaic: Option<Task<()>>,
    /// The quiet reload of an album whose countdown just ended.
    release: Option<Task<()>>,
    /// How many quiet reloads the released album has had.
    release_tries: u32,
    /// Whether the page is the one on show, a dialog over it or not, as the screen that draws
    /// it says through [`Detail::set_shown`].
    shown: bool,
    /// The page that was let go of while it was not on show and is opened again once it is, so
    /// nothing is read for a page nobody is looking at.
    asleep: Option<(Collection, ItemId)>,
    /// Whether a load of the playlist was put off while its new order waits to be written, so it
    /// runs once the order is written.
    reload_after_order: bool,
    /// Retry an ambiguous paged count once the removal settles.
    reload_after_removal: bool,
    /// Retry a local playlist read that observed a superseded scan once the scan settles.
    reload_after_scan: bool,
    /// The local scan id that produced the loaded playlist rows, for reconciling local holds.
    local_read_scan: Option<u64>,
    /// Where the open playlist is kept between visits.
    kept: Option<Kept>,
    /// Where the load under way keeps the playlist once it is whole: a handle made as the load
    /// started, so a drop while it ran turns its rows away rather than keeping them again.
    loading_kept: Option<Kept>,
    /// Reads the kept playlist while the provider's is on its way.
    restoring: Option<Task<()>>,
    /// Whether the page shows the kept playlist while the provider's is on its way. The
    /// provider's first rows then wait for the whole list rather than add to the kept ones.
    restored: bool,
    /// Whether the page shows a kept playlist the provider could not be asked again for, so its
    /// rows may be out of date and nothing edits them.
    stale: bool,
    /// Whether the kept playlist on the page was in the library when it was kept, so a full
    /// listing that no longer holds it drops the copy.
    kept_listed: bool,
}

impl EventEmitter<DetailEvent> for Detail {}

impl Detail {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => {
                // the session drops what the account kept; the handles go so nothing lands after
                this.kept = None;
                this.loading_kept = None;
                if !this.id.as_ref().is_some_and(ItemId::is_local) {
                    this.clear();
                    cx.notify();
                }
            }
            SessionEvent::SignedIn => {
                if let (Some(kind), Some(id)) =
                    (this.kind, this.id.clone().filter(|id| !id.is_local()))
                {
                    this.clear();
                    match kind {
                        Collection::Album => this.open_album(&id, cx),
                        Collection::Playlist => this.open_playlist(&id, cx),
                    }
                }
            }
            SessionEvent::Reconnected | SessionEvent::WentOffline => {}
            SessionEvent::LocalChanged => {
                if let (Some(kind), Some(id)) =
                    (this.kind, this.id.clone().filter(ItemId::is_local))
                {
                    this.clear();
                    match kind {
                        Collection::Album => this.open_album(&id, cx),
                        Collection::Playlist => this.open_playlist(&id, cx),
                    }
                }
            }
        })
        .detach();

        // A linked id names a playlist and not the connection it was read through, so the page
        // of one is read again from nothing whenever that connection changes.
        if let Some(linked) = cx
            .try_global::<Musicat>()
            .map(|musicat| musicat.linked.clone())
        {
            // either kind of change: the rows may be another account's, or readable at last
            cx.subscribe(&linked, |this, _, _: &LinkedChanged, cx| {
                this.linked_changed(cx);
            })
            .detach();
        }

        // A page that opened while the account was still signing back in waits for it. Once the
        // session settles anywhere but signed in, there is nothing coming to wait for.
        cx.observe(&session, |this, session, cx| {
            let (scanning, restoring) = {
                let session = session.read(cx);
                (
                    session.scanning(),
                    matches!(session.state(), SessionState::Restoring),
                )
            };
            if this.reload_after_scan
                && !scanning
                && let (Some(kind), Some(id)) = (this.kind, this.id.clone())
            {
                this.reload_after_scan = false;
                this.load(kind, id, true, cx);
                return;
            }
            if this.loading && this.task.is_none() && !restoring {
                this.loading = false;
                cx.notify();
            }
        })
        .detach();

        // A kept playlist that was edited, reordered or deleted is out of date, whichever page is
        // open; the open one is kept again once it has loaded whole.
        cx.subscribe(&library, |this, _, event, cx| {
            if let Some(id) = edited(event) {
                this.forget_kept(id, cx);
            }
        })
        .detach();

        cx.subscribe(&library, |this, library, event, cx| match event {
            LibraryEvent::PlaylistGone(id) if this.id.as_ref() == Some(id) => {
                this.clear();
                cx.notify();
            }
            LibraryEvent::PlaylistUpdated(detail)
                if this.id.as_ref() == Some(&detail.playlist.id) =>
            {
                this.reset_for_playlist_update();
                this.loading_kept = Kept::playlist(this.session.read(cx), &detail.playlist.id);
                this.adopt(Loaded::Playlist(detail.clone()), cx);
                this.keep_complete(cx);
                cx.notify();
            }
            LibraryEvent::TrackAdded { playlist }
            | LibraryEvent::PlaylistChanged(playlist)
            | LibraryEvent::PlaylistChangedRemotely(playlist, _)
                if this.id.as_ref() == Some(playlist) =>
            {
                if matches!(event, LibraryEvent::PlaylistChangedRemotely(_, revision)
                if playlist_revision_matches(
                    this.playlist_revision.as_deref(),
                    revision.as_deref(),
                )) {
                    return;
                }
                // a load now would show the order the provider kept over the moves still on
                // their way, so it waits for them
                match library.read(cx).reordering(playlist) {
                    true => this.reload_after_order = true,
                    false => this.load(
                        Collection::Playlist,
                        playlist.clone(),
                        matches!(event, LibraryEvent::PlaylistChangedRemotely(..)),
                        cx,
                    ),
                }
            }
            LibraryEvent::PlaylistReordered(playlist)
                if this.id.as_ref() == Some(playlist)
                    && this.reload_after_order
                    && !library.read(cx).reordering(playlist) =>
            {
                this.load(Collection::Playlist, playlist.clone(), true, cx);
            }
            LibraryEvent::ReorderFailed(playlist) if this.id.as_ref() == Some(playlist) => {
                this.load(Collection::Playlist, playlist.clone(), false, cx);
            }
            LibraryEvent::TracksHeld { playlist, tracks } if this.id.as_ref() == Some(playlist) => {
                let held: HashSet<TrackId> = tracks.iter().cloned().collect();
                this.withheld.hold(&mut this.tracks, &held);
                this.sync_unlisted_count(playlist, cx);
                cx.notify();
            }
            LibraryEvent::TracksRestored { playlist, tracks }
                if this.id.as_ref() == Some(playlist) =>
            {
                let restored: HashSet<TrackId> = tracks.iter().cloned().collect();
                this.withheld.restore(&mut this.tracks, &restored);
                this.sync_unlisted_count(playlist, cx);
                this.keep_complete(cx);
                cx.notify();
            }
            LibraryEvent::TracksDropped { playlist, tracks }
                if this.id.as_ref() == Some(playlist) =>
            {
                // `Withheld::settle` matches by `TrackId::membership_key`, so a displayed row
                // predating a change between a numeric SoundCloud id and its URN is dropped too.
                let dropped: HashSet<TrackId> = tracks.iter().cloned().collect();
                let before = this.tracks.len() + this.withheld.len();
                this.withheld.settle(&mut this.tracks, &dropped, true);
                let removed = before.saturating_sub(this.tracks.len() + this.withheld.len()) as u32;
                if let Some(raw) = this.provider_track_count.as_mut() {
                    *raw = raw.saturating_sub(removed);
                }
                // A complete fresh page can already exclude a remotely removed row.
                // Its revision still describes the rows we are about to cache.
                if removed > 0 || this.continuation.is_some() {
                    this.playlist_revision = None;
                    if let Some(page) = this.playlist.as_mut() {
                        page.revision = None;
                    }
                }
                this.sync_unlisted_count(playlist, cx);
                if this.withheld.is_empty() && this.playlist_tracks_complete() {
                    this.loading_kept = Kept::playlist(this.session.read(cx), playlist);
                    this.keep_complete(cx);
                }
                cx.notify();
            }
            LibraryEvent::TracksHidden(ids) => {
                let before_shown = this.tracks.len();
                let before_total = before_shown + this.withheld.len();
                let hidden = ids.iter().cloned().collect();
                this.withheld.settle(&mut this.tracks, &hidden, true);
                let removed =
                    before_total.saturating_sub(this.tracks.len() + this.withheld.len()) as u32;
                if let Some(raw) = this.provider_track_count.as_mut() {
                    *raw = raw.saturating_sub(removed);
                }
                if this.tracks.len() != before_shown {
                    cx.notify();
                }
            }
            _ => {}
        })
        .detach();

        cx.observe(&library, |this, library, cx| {
            let Some(id) = this.id.clone() else {
                return;
            };
            if this.reload_after_removal && !library.read(cx).defer_partial_count(&id) {
                this.load(Collection::Playlist, id, true, cx);
                return;
            }
            let Some(summary) = library.read(cx).playlist(&id).cloned() else {
                // a kept copy of a playlist a full listing no longer holds goes
                let gone = this.kept_listed
                    && (this.restored || this.stale)
                    && library
                        .read(cx)
                        .listed(Shelf::of(&id), LibraryPart::Playlists);
                if gone {
                    if let Some(kept) = this.kept.take() {
                        drop(this.io.spawn_blocking(kept.forget()));
                    }
                    this.clear();
                    cx.emit(DetailEvent::PlaylistGone(id));
                    cx.notify();
                }
                return;
            };
            let playlist = merge_playlist_summary(this.playlist.as_ref(), summary);
            if this.playlist.as_ref() == Some(&playlist) {
                return;
            }
            this.header = Some(playlist_header(&playlist));
            this.playlist = Some(playlist);
            cx.notify();
        })
        .detach();

        Self {
            id: None,
            header: None,
            kind: None,
            album: None,
            playlist: None,
            provider_track_count: None,
            tracks: Vec::new(),
            withheld: Withheld::default(),
            continuation: None,
            playlist_revision: None,
            also_like: Vec::new(),
            more_by: false,
            similar: Vec::new(),
            loading: false,
            loading_more: false,
            loaded: false,
            filling: false,
            error: None,
            unlinked: false,
            session,
            library,
            io,
            task: None,
            request: None,
            fill: None,
            filling_request: None,
            mosaic: None,
            release: None,
            release_tries: 0,
            shown: false,
            asleep: None,
            reload_after_order: false,
            reload_after_removal: false,
            reload_after_scan: false,
            local_read_scan: None,
            kept: None,
            loading_kept: None,
            restoring: None,
            restored: false,
            stale: false,
            kept_listed: false,
        }
    }

    pub fn id(&self) -> Option<&ItemId> {
        self.id.as_ref()
    }

    /// Whether the page is an album or a playlist, known from the moment it opens, before its
    /// header arrives.
    pub fn kind(&self) -> Option<Collection> {
        self.kind
    }

    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }

    pub fn album(&self) -> Option<&Album> {
        self.album.as_ref()
    }

    pub fn playlist(&self) -> Option<&Playlist> {
        self.playlist.as_ref()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// What the provider lists as related to the page's album, with more from the same
    /// artist first and similar artists' releases topping the rail up, filled in behind
    /// the tracks.
    pub fn also_like(&self) -> &[Album] {
        &self.also_like
    }

    /// True when every release in `also_like` shares an artist with the page's album, so
    /// the rail holds more by that artist rather than suggestions.
    pub fn more_by(&self) -> bool {
        self.more_by
    }

    /// The artists the provider lists as similar to the page's artist, filling the
    /// rail's artists tab.
    pub fn similar(&self) -> &[SavedArtist] {
        &self.similar
    }

    /// Whether the recommendations are still on their way, after the tracks have already
    /// put the page up.
    pub fn is_filling(&self) -> bool {
        self.filling
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether the page is fetched again after it already showed what it holds, as after a song
    /// was added to the playlist. What it showed stays up meanwhile, an empty list included.
    pub fn is_reloading(&self) -> bool {
        self.loading && self.loaded
    }

    /// Whether the page shows a playlist kept from an earlier visit that the provider could not
    /// be asked again for. Its rows are read only and may be out of date.
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// Whether the playlist is showing only the first rows of its initial load.
    pub fn previewing_playlist(&self) -> bool {
        self.kind == Some(Collection::Playlist) && self.loading && !self.tracks.is_empty()
    }

    /// Whether all playlist rows are available for edits that rely on the full list.
    pub fn playlist_tracks_complete(&self) -> bool {
        self.kind == Some(Collection::Playlist)
            && self.loaded
            && !self.loading
            && !self.loading_more
            && self.continuation.is_none()
            && self.error.is_none()
            && !self.restored
            && !self.stale
    }

    /// Appends provider pages in sequence while keeping the first page immediately usable.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.loading_more {
            return;
        }
        let Some(continuation) = self.continuation.clone() else {
            return;
        };
        let Some(id) = self.id.as_ref() else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(id)) else {
            return;
        };

        let id = id.clone();
        let generation = self.library.read(cx).removal_generation(&id);
        self.loading_more = true;
        cx.notify();

        let request = self
            .io
            .spawn(async move { catalog.playlist_continuation(&continuation).await });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                this.loading_more = false;
                this.request = None;
                // A continuation belongs to the earlier provider snapshot. Restart at page
                // one instead of appending deleted rows or publishing the old count.
                if this.library.read(cx).removal_generation(&id) != generation {
                    this.load(Collection::Playlist, id, true, cx);
                    return;
                }
                match loaded {
                    Ok((tracks, continuation)) => {
                        this.take_rows(tracks, cx);
                        this.continuation = continuation;
                        let loaded = (this.tracks.len() + this.withheld.len()) as u32;
                        if let Some(raw) = this.provider_track_count.as_mut() {
                            *raw = (*raw).max(loaded);
                        }
                        if let Some(playlist) = this.playlist.as_mut()
                            && playlist.track_count < this.tracks.len() as u32
                        {
                            playlist.track_count = this.tracks.len() as u32;
                            this.header = Some(playlist_header(playlist));
                        }
                        if this.continuation.is_none() {
                            this.reconcile_complete_playlist(cx);
                        }
                        this.load_more(cx);
                        this.keep_complete(cx);
                    }
                    Err(error) => log::warn!("detail: cannot load more playlist tracks: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Whether the page's rows can be moved into a new order.
    pub fn reorder(&self, cx: &App) -> Reorder {
        let Some(id) = self.id.as_ref() else {
            return Reorder::Off;
        };
        if self.kind != Some(Collection::Playlist) {
            return Reorder::Off;
        }
        let ordered = self
            .session
            .read(cx)
            .features_of(Shelf::of(id))
            .has::<dyn PlaylistOrder>();
        let offline = Network::lost(cx) && !id.is_local();
        let whole = self.playlist_tracks_complete() && !offline;
        Reorder::of(self.playlist.as_ref(), ordered, whole)
    }

    /// Moves the playlist's row `from` to `to`, counted after the move, at once on the page,
    /// and answers whether it moved. The library writes the new order once the listener pauses,
    /// so several moves go to the provider as one change, and the page loads again if the
    /// provider refuses it. A page with a row that has no id cannot name what it shows, so it
    /// moves nothing.
    pub fn move_track(&mut self, from: usize, to: usize, cx: &mut Context<Self>) -> bool {
        if to >= self.tracks.len() || from == to {
            return false;
        }
        let gap = match to > from {
            true => to + 1,
            false => to,
        };
        self.move_tracks(&[from], gap, cx).is_some()
    }

    /// Moves the playlist's rows `rows` together into `gap`, the place before row `gap` counted
    /// before the move, and answers where the first of them landed. The rows keep their order
    /// among themselves and the library writes the new order as one change, as it does for a
    /// single move. Nothing moves when a row is out of range or the page cannot reorder.
    pub fn move_tracks(
        &mut self,
        rows: &[usize],
        gap: usize,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if self.reorder(cx) != Reorder::On {
            return None;
        }
        if rows.is_empty() || rows.iter().any(|&row| row >= self.tracks.len()) {
            return None;
        }
        let playlist_id = self.id.clone()?;
        let seen = self
            .tracks
            .iter()
            .map(|track| track.id.clone())
            .collect::<Option<Vec<TrackId>>>()?;
        let mut wanted = seen.clone();
        let at = music::order::move_items(&mut wanted, rows, gap)?;
        self.library.update(cx, |library, cx| {
            library.reorder_playlist(playlist_id, seen, wanted, cx);
        });
        let landed = music::order::move_items(&mut self.tracks, rows, gap);
        debug_assert_eq!(landed, Some(at));
        cx.notify();
        Some(at)
    }

    pub fn remove_from_playlist(&mut self, track_id: TrackId, cx: &mut Context<Self>) {
        self.remove_tracks_from_playlist(vec![track_id], cx);
    }

    /// Takes every copy of the named tracks out of the playlist on the page. The library is
    /// told about each row the page shows of them, so its count and Undo cover every copy.
    pub fn remove_tracks_from_playlist(&mut self, track_ids: Vec<TrackId>, cx: &mut Context<Self>) {
        let Some(playlist_id) = self.id.clone() else {
            log::warn!("detail: cannot remove a track without a playlist");
            return;
        };
        if self
            .playlist
            .as_ref()
            .is_some_and(|playlist| playlist.read_only)
        {
            Toasts::show(Outcome::Info, "toast-playlist-ruled", cx);
            return;
        }
        if !self.playlist_tracks_complete() {
            Toasts::show(Outcome::Info, "toast-playlist-load-before-removing", cx);
            return;
        }
        let named: HashSet<_> = track_ids.iter().map(TrackId::membership_key).collect();
        // whole rows, so the Undo can put an outside song back as the page showed it
        let mut rows: Vec<Track> = self
            .tracks
            .iter()
            .filter(|track| has_membership_key(&named, track))
            .cloned()
            .collect();
        let mut counted: HashSet<_> = rows
            .iter()
            .filter_map(|track| track.id.as_ref().map(|id| id.membership_key().into_owned()))
            .collect();
        let unseen = track_ids
            .iter()
            .filter(|id| counted.insert(id.membership_key().into_owned()))
            .map(|id| Track {
                id: Some(id.clone()),
                ..Track::default()
            });
        rows.extend(unseen);
        self.library.update(cx, |library, cx| {
            library.remove_songs_from_playlist(playlist_id, rows, cx);
        });
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the page could not be read because it is a playlist of the connected account
    /// and that account has to sign in again.
    pub fn unlinked(&self) -> bool {
        self.unlinked
    }

    /// Lets go of the open page when it is one of the connected account's, as the connection
    /// it was read through ends, is replaced or comes up. What it held was read through the
    /// connection before: the rows of an account now disconnected, or of another channel whose
    /// playlist carries the same id, as every Liked Music does.
    ///
    /// A page on show is opened again at once, and shows the playlist of the connection there
    /// is now or offers to sign in. A page that is not on show is only let go of and opened
    /// again when it is shown, so a playlist nobody opened is never read whole through the new
    /// sign-in, with a search for each of its videos.
    fn linked_changed(&mut self, cx: &mut Context<Self>) {
        let (Some(kind), Some(id)) = (self.kind, self.id.clone().filter(ItemId::is_linked)) else {
            return;
        };
        self.clear();
        self.asleep = Some((kind, id));
        self.wake(cx);
        cx.notify();
    }

    /// Says whether the page is the one on show, a dialog over it or not. The screen that draws
    /// the page calls this as the listener moves, and never from its drawing. A page let go of
    /// while it was away is opened again here, as it comes back.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.shown = shown;
        self.wake(cx);
    }

    /// Opens again the page that was let go of while it was away, once it is on show.
    fn wake(&mut self, cx: &mut Context<Self>) {
        let Some((kind, id)) = self.asleep.take_if(|_| self.shown) else {
            return;
        };
        match kind {
            Collection::Album => self.open_album(&id, cx),
            Collection::Playlist => self.open_playlist(&id, cx),
        }
        cx.notify();
    }

    /// Loads what the page already shows again, which is how a screen retries after a failure.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let (Some(kind), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        if kind == Collection::Playlist && self.loaded && self.error.is_some() {
            self.load(kind, id, true, cx);
            return;
        }
        match kind {
            Collection::Album => self.open_album(&id, cx),
            Collection::Playlist => self.open_playlist(&id, cx),
        }
    }

    /// Drops the page and fetches it again from the provider, past the catalog cache, so it
    /// shows its loading state until the new header and rows land.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let (Some(kind), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        self.clear();
        self.id = Some(id.clone());
        self.kind = Some(kind);
        self.load(kind, id, true, cx);
    }

    /// Fetches the album again once its countdown has ended. The header and rows stay on screen
    /// and the released copy replaces them when it lands, so the page never shows its loading
    /// state. Nothing happens while the countdown still runs.
    pub fn reload_released_album(&mut self, cx: &mut Context<Self>) {
        let Some(header) = self
            .header
            .as_mut()
            .filter(|header| album_release_ended(header.release_at))
        else {
            return;
        };
        header.release_at = None;
        self.release_tries = 0;
        self.reload_released(Duration::ZERO, cx);
        cx.notify();
    }

    /// Asks the provider for the released album after `wait`, and again every
    /// [`RELEASE_RETRY`] while some of its tracks still cannot play, up to [`RELEASE_TRIES`]
    /// times. A provider often unlocks the tracks a little after the announced instant.
    fn reload_released(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let (Some(Collection::Album), Some(id)) = (self.kind, self.id.clone()) else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&id)) else {
            return;
        };
        let io = self.io.clone();
        self.release = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let request = io.spawn({
                let id = id.clone();
                async move {
                    catalog.invalidate_album(id.as_str()).await;
                    catalog.album(id.as_str()).await
                }
            });
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                if this.kind != Some(Collection::Album) || this.id.as_ref() != Some(&id) {
                    return;
                }
                match loaded {
                    Ok(detail) => this.adopt(Loaded::Album(detail), cx),
                    Err(error) => log::warn!("detail: cannot reload a released album: {error:#}"),
                }
                this.release_tries += 1;
                let held = this.tracks.iter().any(|track| !track.playable);
                if held && this.release_tries < RELEASE_TRIES {
                    this.reload_released(RELEASE_RETRY, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn open_album(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        let library = self.library.read(cx);
        let known = library.album(id).cloned();
        let header = known.as_ref().map(album_header);
        if self.open(Collection::Album, id, header, cx) && !self.loaded {
            self.album = known;
        }
    }

    pub fn open_playlist(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        let mut known = self.library.read(cx).playlist(id).cloned();
        let header = known.as_ref().map(playlist_header);
        if !self.open(Collection::Playlist, id, header, cx) {
            return;
        }
        if self.loaded
            && let Some(known) = known.as_mut()
        {
            if known.cover.is_none() {
                known.cover = self
                    .playlist
                    .as_ref()
                    .and_then(|playlist| playlist.cover.clone());
            }
            self.header = Some(playlist_header(known));
        }
        self.playlist = known.or_else(|| self.playlist.take());
    }

    fn open(
        &mut self,
        kind: Collection,
        id: &ItemId,
        known: Option<Header>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.shows(kind, id) {
            self.reload_released_album(cx);
            return false;
        }

        self.clear();
        self.id = Some(id.to_owned());
        self.kind = Some(kind);
        self.header = known;
        // a kept or cached copy holds the order from before moves still on their way
        self.reload_after_order = self.library.read(cx).reordering(id);

        // With no network, or none allowed, a downloaded page opens from its kept copy.
        let offline = Network::lost(cx) && !id.is_local();
        let catalog = self
            .session
            .read(cx)
            .catalog(Shelf::of(id))
            .filter(|_| !offline);
        let Some(catalog) = catalog else {
            if let Some(kept) = kept(kind, id, cx) {
                self.adopt(kept, cx);
            } else if id.is_local() {
                // No local library exists at all, so the page can never come.
                self.clear();
                cx.emit(DetailEvent::AlbumGone(id.clone()));
                cx.notify();
                return true;
            }
            // Signing back in reopens the page, so until then it reads as loading.
            let restoring = matches!(self.session.read(cx).state(), SessionState::Restoring);
            self.loading = restoring && !offline && self.tracks.is_empty();
            if kind == Collection::Playlist && !self.loaded {
                self.restore_unreached(id, cx);
            }
            cx.notify();
            return true;
        };
        let cached = match kind {
            Collection::Album => catalog.peek_album(id.as_str()).map(Loaded::Album),
            Collection::Playlist => None,
        };
        if let Some(cached) = cached {
            self.adopt(cached, cx);
            cx.notify();
            return true;
        }

        self.load(kind, id.to_owned(), false, cx);
        if kind == Collection::Playlist {
            self.restore(id, cx);
        }
        true
    }

    /// Puts the playlist kept from an earlier visit on the page while the provider's is on its
    /// way, or read only in its place when the provider already failed, unless the provider's
    /// rows landed first, pages were dropped since it was asked for, or the library has since let
    /// go of a playlist it listed, which drops it instead.
    fn restore(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        self.kept = Kept::playlist(self.session.read(cx), id);
        let Some(kept) = self.kept.clone() else {
            return;
        };
        let id = id.clone();
        let io = self.io.clone();
        self.restoring = Some(cx.spawn(async move |this, cx| {
            let read = {
                let kept = kept.clone();
                io.spawn_blocking(move || kept.read::<KeptPlaylist>()).await
            };
            let Ok(Some((_, page))) = read else {
                return;
            };
            this.update(cx, |this, cx| {
                // the provider's answer is still coming, or it failed with nothing to show
                let failed = !this.loading && this.error.is_some();
                let waiting = this.id.as_ref() == Some(&id) && (this.loading || failed);
                if !waiting || !this.tracks.is_empty() || !kept.current() {
                    return;
                }
                if this.let_go(&id, &page, cx) {
                    drop(this.io.spawn_blocking(kept.forget()));
                    return;
                }
                this.show_kept(page, cx);
                match failed {
                    true => {
                        this.error = None;
                        this.stale = true;
                    }
                    false => this.restored = true,
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts the kept playlist on the page when the provider cannot be asked: offline, or while
    /// the stored account signs back in. It is read only, and signing in again opens the page
    /// afresh. Nothing reaches the network, and a playlist the library let go of is dropped.
    fn restore_unreached(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        let Some(kept) = Kept::playlist(self.session.read(cx), id) else {
            return;
        };
        let id = id.clone();
        let io = self.io.clone();
        self.restoring = Some(cx.spawn(async move |this, cx| {
            let read = io
                .spawn_blocking(move || kept.read::<KeptPlaylist>().map(|(_, page)| (kept, page)))
                .await;
            let Ok(Some((kept, page))) = read else {
                return;
            };
            this.update(cx, |this, cx| {
                let waiting = this.id.as_ref() == Some(&id) && !this.loaded;
                if !waiting || this.task.is_some() || !kept.current() {
                    return;
                }
                if this.let_go(&id, &page, cx) {
                    drop(this.io.spawn_blocking(kept.forget()));
                    return;
                }
                this.show_kept(page, cx);
                this.kept = Some(kept);
                this.loading = false;
                this.stale = true;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Whether the library, listed in full this run, no longer holds a playlist it listed when
    /// the copy was kept. A listing that failed or still shows the last run's snapshot proves
    /// nothing, so the copy stays.
    fn let_go(&self, id: &ItemId, page: &KeptPlaylist, cx: &App) -> bool {
        // a playlist of the connected account kept under another connection, as a run that
        // ended in the middle of a new sign-in can leave, is not this connection's to show
        if id.is_linked() && foreign(page.connection.as_deref(), self.connection(cx).as_deref()) {
            return true;
        }
        let library = self.library.read(cx);
        page.listed
            && library.listed(Shelf::of(id), LibraryPart::Playlists)
            && library.playlist(id).is_none()
    }

    /// The name of the connection stored for the account whose pages are in use, signed in or
    /// on its way back, which a kept playlist of that connection carries.
    fn connection(&self, cx: &App) -> Option<String> {
        let owner = self.session.read(cx).saved_account()?;
        let linked = cx.try_global::<Musicat>()?.linked.read(cx);
        linked.stored_connection(&owner)
    }

    /// Puts a kept playlist on the page as it was kept: whole, with no page left to ask for.
    fn show_kept(&mut self, page: KeptPlaylist, cx: &Context<Self>) {
        self.kept_listed = page.listed;
        let mut playlist = page.playlist;
        playlist.cover = self.playlist_cover(&playlist, cx);
        self.provider_track_count = Some(playlist.track_count);
        playlist.track_count = self.library.read(cx).adjusted_playlist_count(
            &playlist.id,
            playlist.track_count,
            Some(&page.tracks),
        );
        self.header = Some(playlist_header(&playlist));
        self.playlist = Some(playlist);
        self.tracks.clear();
        self.withheld = Withheld::default();
        self.take_rows(page.tracks, cx);
        self.continuation = None;
        self.loaded = true;
    }

    /// Keeps the open playlist for the next visit once every row of it came from the provider,
    /// through the handle its load started with. A page with rows held back from the provider
    /// waits until those rows are either restored or confirmed dropped.
    fn keep_complete(&self, cx: &App) {
        if !self.playlist_tracks_complete() || !self.withheld.is_empty() {
            return;
        }
        let (Some(kept), Some(playlist)) = (self.loading_kept.clone(), self.playlist.clone())
        else {
            return;
        };
        if self.id.as_ref() != Some(&playlist.id) || self.library.read(cx).reordering(&playlist.id)
        {
            return;
        }
        // a read that could not finish the playlist never takes the place of a fuller copy
        if playlist.incomplete {
            return;
        }
        let connection = match playlist.id.is_linked() {
            // kept only under the name of the connection it was read through
            true => match self.connection(cx) {
                Some(connection) => Some(connection),
                None => return,
            },
            false => None,
        };
        let page = KeptPlaylist {
            listed: self.library.read(cx).playlist(&playlist.id).is_some(),
            playlist,
            tracks: self.tracks.clone(),
            connection,
        };
        drop(self.io.spawn_blocking(move || kept.keep(&page)));
    }

    /// Drops the kept copy of playlist `id`.
    fn forget_kept(&mut self, id: &ItemId, cx: &App) {
        let session = self.session.read(cx);
        if let Some(kept) = Kept::playlist(session, id) {
            drop(self.io.spawn_blocking(kept.forget()));
        }
        if let Some(catalog) = session.catalog(Shelf::of(id)) {
            catalog.forget_ahead(id);
        }
        // the open page is read through a handle made after the drop, and kept again once a load
        // started after it is whole
        if self.id.as_ref() == Some(id) && self.kept.is_some() {
            self.kept = Kept::playlist(session, id);
        }
    }

    /// Fetches the page from the catalog. A `fresh` load drops the cached page first, and an
    /// album's rails with it, so the provider is asked again.
    fn load(&mut self, kind: Collection, id: ItemId, fresh: bool, cx: &mut Context<Self>) {
        self.task = None;
        if let Some(request) = self.request.take() {
            request.abort();
        }
        self.loading_more = false;
        self.reload_after_removal = false;
        self.reload_after_scan = false;
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&id)) else {
            if std::mem::take(&mut self.restored) {
                self.stale = true;
            } else if !self.loaded {
                if let Some(kept) = kept(kind, &id, cx) {
                    self.adopt(kept, cx);
                } else if kind == Collection::Playlist {
                    self.restore_unreached(&id, cx);
                }
            }
            let offline = Network::lost(cx) && !id.is_local();
            let restoring =
                !id.is_local() && matches!(self.session.read(cx).state(), SessionState::Restoring);
            self.loading = restoring && !offline && self.tracks.is_empty();
            cx.notify();
            return;
        };
        self.reload_after_order = self.library.read(cx).reordering(&id);

        self.loading = true;
        self.error = None;
        self.unlinked = false;
        self.loading_kept = match kind {
            Collection::Playlist => Kept::playlist(self.session.read(cx), &id),
            Collection::Album => None,
        };
        cx.notify();

        let local = id
            .is_local()
            .then(|| self.session.read(cx).local_client())
            .flatten();
        let local_migrations = (kind == Collection::Playlist && id.is_local())
            .then(|| {
                self.session
                    .read(cx)
                    .features_of(Shelf::Local)
                    .get::<dyn PlaylistMigrations>()
            })
            .flatten();
        let local_read_scan = local_migrations
            .as_ref()
            .map(|migrations| migrations.scan_id());
        let local_scan = self.library.read(cx).local_scan();
        let generation = self.library.read(cx).removal_generation(&id);
        let (preview, mut batches) = mpsc::channel(2);
        let preview = (kind == Collection::Playlist && self.tracks.is_empty()).then_some(preview);
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                match kind {
                    Collection::Album => {
                        if let Some(client) = local
                            && !client
                                .all_albums()
                                .await?
                                .iter()
                                .any(|album| album.id == id)
                        {
                            return Ok(None);
                        }
                        if fresh {
                            catalog.invalidate_album(id.as_str()).await;
                            catalog.invalidate_album_catalogue(id.as_str()).await;
                        }
                        catalog
                            .album(id.as_str())
                            .await
                            .map(Loaded::Album)
                            .map(Some)
                    }
                    Collection::Playlist => {
                        // a read made while the pointer rested on the link stands in for this
                        // one, unless the listener asked for the playlist afresh, when one held
                        // or still on its way is let go so it cannot stand in for a later open
                        if fresh {
                            catalog.forget_ahead(&id);
                        } else if let Some(detail) = catalog.take_ahead(&id) {
                            log::debug!("ahead: opened a playlist from its read ahead");
                            return Ok(Some(Loaded::Playlist(detail)));
                        }
                        let detail = match preview {
                            Some(out) => catalog.playlist_with_preview(id.as_str(), out).await?,
                            None => catalog.playlist(id.as_str()).await?,
                        };
                        Ok(Some(Loaded::Playlist(detail)))
                    }
                }
            }
        });
        self.request = Some(request.abort_handle());

        self.task = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                if this
                    .update(cx, |this, cx| {
                        if this.library.read(cx).removal_generation(&id) == generation
                            && !this.library.read(cx).defer_partial_count(&id)
                        {
                            this.preview_playlist(batch, cx);
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                this.loading = false;
                this.request = None;
                if kind == Collection::Playlist
                    && this.library.read(cx).removal_generation(&id) != generation
                {
                    this.load(kind, id, true, cx);
                    return;
                }
                let mut sync_scan = local_read_scan;
                if kind == Collection::Playlist && id.is_local() {
                    match local_read_action(
                        local_scan,
                        this.library.read(cx).local_scan(),
                        local_read_scan,
                        local_migrations
                            .as_ref()
                            .map(|migrations| migrations.reconciled_scan_id()),
                        this.session.read(cx).scanning(),
                    ) {
                        LocalReadAction::Accept => {}
                        LocalReadAction::RetryNow => {
                            this.load(kind, id, true, cx);
                            return;
                        }
                        LocalReadAction::WaitForScan => {
                            this.reload_after_scan = true;
                            this.loading = true;
                            cx.notify();
                            return;
                        }
                        LocalReadAction::AcceptWithoutReconcile => {
                            sync_scan = None;
                        }
                    }
                }
                let restored = std::mem::take(&mut this.restored);
                // the provider answered that the account has no such playlist: the kept copy
                // goes, a read of it still on its way is dropped, and neither it nor a download
                // stands in for the playlist
                if kind == Collection::Playlist
                    && let Err(error) = &loaded
                    && music::Gone::of(error)
                {
                    this.forget_kept(&id, cx);
                    this.restoring = None;
                    // a playlist the library lists goes from it as a deletion would, shown yet
                    // or not, and the library's event leaves the page, so the page is left once
                    let shown = this.loaded || !this.tracks.is_empty();
                    let listed = this
                        .library
                        .update(cx, |library, cx| library.playlist_gone(&id, cx));
                    match (listed, shown) {
                        (true, _) => this.clear(),
                        (false, true) => {
                            this.clear();
                            cx.emit(DetailEvent::PlaylistGone(id));
                        }
                        // a link to a playlist neither shown nor listed says why it opens empty
                        (false, false) => this.error = Some(format!("{error:#}")),
                    }
                    cx.notify();
                    return;
                }
                // A playlist of the connected account whose sign-in is gone. What is kept of it
                // stays up as for any page that cannot be asked, and a page with nothing kept
                // offers to sign in again.
                this.unlinked = loaded.as_ref().is_err_and(music::linked::NotConnected::of);
                match crate::settled(loaded, cx) {
                    Ok(Some(detail)) => {
                        if matches!(&detail, Loaded::Playlist(page) if page.continuation.is_some())
                            && this.library.read(cx).defer_partial_count(&id)
                        {
                            this.restored = restored;
                            this.reload_after_removal = true;
                            this.loading = true;
                            cx.notify();
                            return;
                        }
                        this.stale = false;
                        this.local_read_scan = sync_scan;
                        let synced = match &detail {
                            Loaded::Playlist(playlist) => Some(playlist.clone()),
                            Loaded::Album(_) => None,
                        };
                        this.adopt(detail, cx);
                        if let Some(fresh) = synced {
                            let complete = fresh
                                .continuation
                                .is_none()
                                .then_some(fresh.tracks.as_slice());
                            this.library.update(cx, |library, cx| {
                                library.sync_playlist_tracks_for_scan(
                                    &fresh.playlist,
                                    complete,
                                    sync_scan,
                                    cx,
                                )
                            });
                        }
                        this.keep_complete(cx);
                    }
                    Ok(None) => {
                        this.clear();
                        cx.emit(DetailEvent::AlbumGone(id));
                    }
                    // the kept rows stay up when the provider cannot be asked, read only
                    Err(reason) if restored => {
                        log::warn!(
                            "detail: cannot load the playlist, showing the kept one: {reason}"
                        );
                        this.stale = true;
                    }
                    Err(reason) => match kept(kind, &id, cx) {
                        Some(kept) => this.adopt(kept, cx),
                        None => {
                            this.error = Some(reason);
                            this.load_more(cx);
                        }
                    },
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Adds ready rows while retaining the load in progress until the full snapshot arrives.
    fn preview_playlist(&mut self, batch: PlaylistPreview, cx: &mut Context<Self>) {
        if self.restored {
            return;
        }
        if self.tracks.is_empty() {
            let mut playlist = batch.playlist;
            playlist.cover = self.playlist_cover(&playlist, cx);
            self.provider_track_count = Some(playlist.track_count);
            playlist.track_count = self.library.read(cx).adjusted_playlist_count(
                &playlist.id,
                playlist.track_count,
                None,
            );
            self.header = Some(playlist_header(&playlist));
            self.playlist = Some(playlist);
        }
        self.take_rows(batch.tracks, cx);
        cx.notify();
    }

    /// Appends rows the provider listed for the playlist on the page, leaving out the ones
    /// whose removal waits for its toast to go.
    fn take_rows(&mut self, rows: impl IntoIterator<Item = Track>, cx: &App) {
        let hidden = match self.id.as_ref() {
            Some(id) => self.library.read(cx).withheld(id),
            None => HashSet::new(),
        };
        self.withheld.keep_back(&mut self.tracks, rows, &hidden);
    }

    /// Keeps the header count of a playlist not listed in the library in step with the
    /// provider's raw count (or loaded rows when higher) minus any rows currently withheld once
    /// the whole list is loaded.
    fn sync_unlisted_count(&mut self, id: &ItemId, cx: &App) {
        if self.continuation.is_some() || self.library.read(cx).playlist(id).is_some() {
            return;
        }
        self.sync_complete_count();
    }

    /// Cache the complete page's count before any delayed library observation.
    fn sync_complete_count(&mut self) {
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.track_count = unlisted_track_count(
                self.provider_track_count,
                self.tracks.len(),
                self.withheld.len(),
            );
            self.header = Some(playlist_header(playlist));
        }
    }

    /// Reconciles held removals and the library's track count once the final continuation page
    /// completes the playlist, using the full list including rows still withheld on the page.
    fn reconcile_complete_playlist(&mut self, cx: &mut Context<Self>) {
        let Some(playlist) = self.playlist.as_ref() else {
            return;
        };
        let (fresh, complete) = complete_playlist_snapshot(
            playlist,
            self.provider_track_count,
            &self.tracks,
            &self.withheld,
        );
        let local_scan = self.local_read_scan;
        self.library.update(cx, |library, cx| {
            library.sync_playlist_tracks_for_scan(&fresh, Some(&complete), local_scan, cx);
        });
        self.sync_complete_count();
    }

    /// Reuses a library cover or disk mosaic when the provider's playlist has no usable cover.
    /// Each cover is checked on its own, so a mosaic deleted from disk gives way to the next.
    fn playlist_cover(&self, playlist: &Playlist, cx: &Context<Self>) -> Option<String> {
        let cache = mosaic::cache();
        let known = self.library.read(cx).playlist(&playlist.id);
        [
            playlist.cover.as_ref(),
            known.and_then(|known| known.cover.as_ref()),
        ]
        .into_iter()
        .flatten()
        .find(|cover| cache.available(cover))
        .cloned()
        .or_else(|| cache.cached(&playlist.id, playlist.track_count))
    }

    fn paint_mosaic(&mut self, playlist: &Playlist, tracks: &[Track], cx: &mut Context<Self>) {
        // a mosaic is kept on disk under the playlist's id, which a connected playlist never is
        if !mosaic::kept(&playlist.id) {
            return;
        }
        let covers = music::distinct_covers(tracks, mosaic::TILES);
        if covers.len() < mosaic::TILES {
            return;
        }

        let id = playlist.id.clone();
        let stamp = playlist.track_count;
        let io = self.io.clone();
        let http = cx.http_client();
        self.mosaic = Some(cx.spawn(async move |this, cx| {
            let built =
                join(io.spawn(async move { mosaic::build(http, &id, stamp, covers).await })).await;

            this.update(cx, |this, cx| match built {
                Ok(cover) => {
                    if let Some(header) = this.header.as_mut() {
                        header.cover = Some(cover.clone());
                    }
                    if let Some(playlist) = this.playlist.as_mut() {
                        playlist.cover = Some(cover);
                    }
                    cx.notify();
                }
                Err(error) => log::warn!("detail: cannot build a mosaic: {error:#}"),
            })
            .ok();
        }));
    }

    fn shows(&self, kind: Collection, id: &ItemId) -> bool {
        let same = self.kind == Some(kind) && self.id.as_ref() == Some(id);
        same && (self.loading || self.loaded)
    }

    fn adopt(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        match loaded {
            Loaded::Album(detail) => {
                let mut header = album_header(&detail.album);
                header.release_at = detail.release_at;
                if let Some(previous) = self.header.as_ref().and_then(|header| header.cover.clone())
                {
                    if header.cover.is_none() {
                        header.cover = Some(previous);
                    } else if header.cover.as_ref() != Some(&previous) {
                        header.cover_preview = Some(previous);
                    }
                }
                self.header = Some(header);
                self.album = Some(detail.album.clone());
                self.provider_track_count = None;
                self.tracks = detail
                    .tracks
                    .iter()
                    .filter(|track| {
                        !track
                            .id
                            .as_ref()
                            .is_some_and(|id| self.library.read(cx).local_track_hidden(id))
                    })
                    .cloned()
                    .collect();
                self.continuation = None;
                self.fill(cx);
            }
            Loaded::Playlist(detail) => {
                self.mosaic = None;
                let mut playlist = detail.playlist.clone();
                playlist.cover = self.playlist_cover(&playlist, cx);
                let complete = detail
                    .continuation
                    .is_none()
                    .then_some(detail.tracks.as_slice());
                self.provider_track_count = Some(playlist.track_count);
                playlist.track_count = self.library.read(cx).adjusted_playlist_count(
                    &playlist.id,
                    playlist.track_count,
                    complete,
                );
                if playlist.cover.is_none() {
                    self.paint_mosaic(&playlist, &detail.tracks, cx);
                }
                self.header = Some(playlist_header(&playlist));
                self.playlist = Some(playlist);
                self.tracks.clear();
                self.withheld = Withheld::default();
                self.take_rows(detail.tracks.iter().cloned(), cx);
                self.continuation = detail.continuation.clone();
                self.playlist_revision.clone_from(&detail.playlist.revision);
            }
        }
        self.loaded = true;
        self.load_more(cx);
    }

    /// Clears in-flight load/mosaic work and stale paging or error state before adopting a fresh
    /// playlist snapshot pushed by `LibraryEvent::PlaylistUpdated`.
    fn reset_for_playlist_update(&mut self) {
        self.task = None;
        if let Some(request) = self.request.take() {
            request.abort();
        }
        self.mosaic = None;
        self.restoring = None;
        self.continuation = None;
        self.loading = false;
        self.loading_more = false;
        self.error = None;
        self.unlinked = false;
        self.stale = false;
        self.restored = false;
    }

    fn clear(&mut self) {
        // whatever opens next is what the page shows, not the one it was waiting to reopen
        self.asleep = None;
        self.task = None;
        self.reload_after_removal = false;
        self.reload_after_scan = false;
        self.local_read_scan = None;
        self.fill = None;
        if let Some(request) = self.request.take() {
            request.abort();
        }
        if let Some(request) = self.filling_request.take() {
            request.abort();
        }
        self.mosaic = None;
        self.release = None;
        self.release_tries = 0;
        self.id = None;
        self.header = None;
        self.kind = None;
        self.album = None;
        self.playlist = None;
        self.provider_track_count = None;
        self.tracks.clear();
        self.withheld = Withheld::default();
        self.continuation = None;
        self.playlist_revision = None;
        self.also_like.clear();
        self.more_by = false;
        self.similar.clear();
        self.loading = false;
        self.loading_more = false;
        self.loaded = false;
        self.filling = false;
        self.error = None;
        self.unlinked = false;
        self.restoring = None;
        // a page's handle names that page alone, so the next page never writes through it
        self.kept = None;
        self.loading_kept = None;
        self.restored = false;
        self.stale = false;
        self.kept_listed = false;
    }

    /// Asks the provider for the rest of an album page once its tracks are up: related
    /// releases, with more from the same artist and similar artists beside them. A provider
    /// that answers
    /// everything in `album` has nothing to add here and the page stays as it is.
    fn fill(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        let artist = self.album.as_ref().and_then(|album| {
            album
                .artist_refs
                .iter()
                .find_map(|artist| artist.id.clone())
        });
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&id)) else {
            return;
        };
        if let Some(catalogue) = catalog.peek_album_catalogue(id.as_str()) {
            self.absorb(&catalogue);
            return;
        }

        self.filling = true;
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                catalog
                    .album_catalogue(id.as_str(), artist.as_ref().map(ItemId::as_str))
                    .await
            }
        });
        self.filling_request = Some(request.abort_handle());
        self.fill = Some(cx.spawn(async move |this, cx| {
            let filled = join(request).await;

            this.update(cx, |this, cx| {
                if this.id.as_ref() != Some(&id) {
                    return;
                }

                this.filling = false;
                this.filling_request = None;
                match filled {
                    Ok(catalogue) => this.absorb(&catalogue),
                    Err(error) => log::warn!("detail: cannot fill the page: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts the catalogue over the tracks. Every list replaces what the page held, and
    /// an empty one leaves that part of the page alone.
    fn absorb(&mut self, catalogue: &AlbumCatalogue) {
        if catalogue.is_empty() {
            return;
        }
        if !catalogue.also_like.is_empty() {
            self.also_like = catalogue.also_like.clone();
            self.more_by = self
                .album
                .as_ref()
                .is_some_and(|page| self.also_like.iter().all(|album| album.shares_artist(page)));
        }
        if !catalogue.similar.is_empty() {
            self.similar = catalogue.similar.clone();
        }
    }
}

fn album_header(album: &Album) -> Header {
    Header {
        kind: Collection::Album,
        release: Some(album.release_type),
        title: album.name.clone(),
        description: None,
        artist: Some(album.artists.clone()),
        artist_refs: album.artist_refs.clone(),
        owner: None,
        release_date: album
            .release_date
            .or_else(|| music::ReleaseDate::from_parts(album.year, 0, 0)),
        release_at: None,
        owner_name: None,
        track_count: album.track_count,
        cover: album.cover_large.clone().or_else(|| album.cover.clone()),
        cover_preview: album.cover.clone().filter(|cover| {
            album
                .cover_large
                .as_ref()
                .is_some_and(|large| large != cover)
        }),
    }
}

fn playlist_header(playlist: &Playlist) -> Header {
    let owner = match playlist.owner_id.is_empty() {
        true => None,
        false => Some(Contributor {
            id: playlist.owner_id.clone(),
            name: playlist.owner.clone(),
            avatar: None,
        }),
    };
    let owner_name = match owner.is_some() {
        true => None,
        false => Some(playlist.owner.clone()).filter(|name| !name.is_empty()),
    };

    Header {
        kind: Collection::Playlist,
        release: None,
        title: playlist.name.clone(),
        description: playlist
            .description
            .clone()
            .filter(|text| !text.trim().is_empty()),
        artist: None,
        artist_refs: Vec::new(),
        owner,
        release_date: None,
        release_at: None,
        owner_name,
        track_count: playlist.track_count,
        cover: playlist.cover.clone(),
        cover_preview: None,
    }
}

/// Merges a library summary into the playlist already shown on the page, keeping fields the
/// summary omits (cover, owner, and description at the same revision).
fn merge_playlist_summary(shown: Option<&Playlist>, mut summary: Playlist) -> Playlist {
    if summary.cover.is_none() {
        summary.cover = shown.and_then(|shown| shown.cover.clone());
    }
    // Deezer's library listing names no owner, so the one the page loaded stays.
    if summary.owner.is_empty()
        && let Some(shown) = shown
    {
        summary.owner.clone_from(&shown.owner);
    }
    // A listing summary at the same revision that omits description keeps what the page
    // loaded from the full playlist endpoint.
    if summary.description.is_none()
        && let Some(shown) = shown
        && summary.revision.is_some()
        && summary.revision == shown.revision
    {
        summary.description.clone_from(&shown.description);
    }
    summary
}

/// Whether a remote playlist change names the same revision as the rows already loaded on the
/// page, so the page can skip reloading them.
fn playlist_revision_matches(loaded_rows: Option<&[u8]>, remote: Option<&[u8]>) -> bool {
    matches!((loaded_rows, remote), (Some(loaded), Some(remote)) if loaded == remote)
}

/// The playlist an event says was edited, reordered or deleted.
pub(crate) fn edited(event: &LibraryEvent) -> Option<&ItemId> {
    match event {
        LibraryEvent::PlaylistGone(id)
        | LibraryEvent::PlaylistChanged(id)
        | LibraryEvent::PlaylistChangedRemotely(id, _)
        | LibraryEvent::PlaylistReordered(id)
        | LibraryEvent::TrackAdded { playlist: id }
        | LibraryEvent::TracksDropped { playlist: id, .. } => Some(id),
        LibraryEvent::PlaylistUpdated(detail) => Some(&detail.playlist.id),
        _ => None,
    }
}

/// The unadjusted track count for a completed playlist: preserves a higher count reported by
/// the provider when the parser skipped non-song rows, while letting the count grow if
/// continuation pages delivered more rows than initially reported.
fn complete_track_count(raw_track_count: Option<u32>, complete_len: usize) -> u32 {
    raw_track_count.unwrap_or(0).max(complete_len as u32)
}

/// The displayed track count for a completed playlist not listed in the library, subtracting
/// currently withheld rows once from the unadjusted total.
fn unlisted_track_count(raw_track_count: Option<u32>, shown: usize, withheld: usize) -> u32 {
    complete_track_count(raw_track_count, shown + withheld).saturating_sub(withheld as u32)
}

/// Builds the unadjusted playlist snapshot and full track list for syncing once the final
/// continuation page arrives, including rows still held back on the page.
fn complete_playlist_snapshot<'a>(
    playlist: &Playlist,
    raw_track_count: Option<u32>,
    shown: &'a [Track],
    withheld: &Withheld,
) -> (Playlist, Cow<'a, [Track]>) {
    let complete = withheld.complete(shown);
    let mut fresh = playlist.clone();
    fresh.track_count = complete_track_count(raw_track_count, complete.len());
    (fresh, complete)
}

/// What `Detail::load` should do with a local playlist read before adopting or reconciling it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalReadAction {
    /// The read matches the active local scan and durable store reconciliation state.
    Accept,
    /// A newer local scan is already installed, so retry the read immediately.
    RetryNow,
    /// A newer scan reconciled SQLite in the background and is still finishing; wait for it.
    WaitForScan,
    /// A newer scan reconciled SQLite but no scan is still running; show the rows without
    /// reconciling local holds against the mismatched scan.
    AcceptWithoutReconcile,
}

/// Classifies a completed local playlist read against the library's installed scan counter, the
/// captured client's reconciled scan id, and whether a local scan is still running.
fn local_read_action(
    started_library_scan: u64,
    current_library_scan: u64,
    read_scan: Option<u64>,
    reconciled_scan: Option<u64>,
    scanning: bool,
) -> LocalReadAction {
    if current_library_scan != started_library_scan {
        return LocalReadAction::RetryNow;
    }
    if read_scan != reconciled_scan {
        return match scanning {
            true => LocalReadAction::WaitForScan,
            false => LocalReadAction::AcceptWithoutReconcile,
        };
    }
    LocalReadAction::Accept
}

/// Whether `row` shares a normalized membership key with any id in `keys`.
fn has_membership_key(keys: &HashSet<Cow<'_, TrackId>>, row: &Track) -> bool {
    row.id
        .as_ref()
        .is_some_and(|id| keys.contains(id.membership_key().as_ref()))
}

/// The downloaded copy of an album or playlist, which stands in for its page while the provider
/// is out of reach.
fn kept(kind: Collection, id: &ItemId, cx: &App) -> Option<Loaded> {
    let downloads = cx.try_global::<Musicat>()?.downloads.read(cx);
    match kind {
        Collection::Album => downloads
            .album_detail(id)
            .map(|detail| Loaded::Album(Arc::new(detail))),
        Collection::Playlist => downloads
            .playlist_detail(id)
            .map(|detail| Loaded::Playlist(Arc::new(detail))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A playlist of the connected account kept on this device is shown only under the
    /// connection it was read through, by that connection's name. A run that ended while a new
    /// sign-in took the place of the old one leaves the old copy behind under the same account,
    /// service and playlist id, as every Liked Music shares one.
    #[test]
    fn a_kept_connected_playlist_is_shown_only_under_its_own_connection() {
        assert!(!foreign(Some("first"), Some("first")));
        assert!(foreign(Some("first"), Some("second")));
        // nothing stored now, a copy kept before copies were named, or both
        assert!(foreign(Some("first"), None));
        assert!(foreign(None, Some("first")));
        assert!(foreign(None, None));

        // the name is kept with the page and read back, and a page of another kind has none
        let kept = |connection: Option<&str>| {
            let page = KeptPlaylist {
                playlist: playlist(false),
                tracks: Vec::new(),
                listed: false,
                connection: connection.map(str::to_owned),
            };
            serde_json::to_string(&page).unwrap()
        };
        let read = |text: &str| serde_json::from_str::<KeptPlaylist>(text).unwrap();
        assert_eq!(
            read(&kept(Some("first"))).connection.as_deref(),
            Some("first")
        );
        assert!(!kept(None).contains("connection"));
        assert_eq!(read(&kept(None)).connection, None);
    }

    fn playlist(owned: bool) -> Playlist {
        Playlist {
            revision: None,
            id: ItemId::provider("p"),
            name: "Mix".into(),
            description: None,
            owner: String::new(),
            owner_id: String::new(),
            owned,
            collaborative: false,
            blend: false,
            public: false,
            cover: None,
            cover_origin: music::CoverOrigin::Unknown,
            track_count: 3,
            modified_at: None,
            read_only: false,
            left_out: 0,
            incomplete: false,
        }
    }

    fn names(rows: &[Track]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn an_owned_playlist_moves_where_the_provider_keeps_order() {
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), true, true), Reorder::On);
    }

    #[test]
    fn a_provider_without_playlist_writes_shows_the_read_only_state() {
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), false, true), Reorder::Unsupported);
        assert_eq!(
            Reorder::of(Some(&owned), false, false),
            Reorder::Unsupported
        );
    }

    #[test]
    fn a_followed_or_half_loaded_playlist_does_not_move() {
        let followed = playlist(false);
        assert_eq!(Reorder::of(Some(&followed), true, true), Reorder::Off);
        let owned = playlist(true);
        assert_eq!(Reorder::of(Some(&owned), true, false), Reorder::Off);
        assert_eq!(Reorder::of(None, true, true), Reorder::Off);

        let mut shared = playlist(false);
        shared.collaborative = true;
        assert_eq!(Reorder::of(Some(&shared), true, true), Reorder::On);
    }

    #[test]
    fn an_undone_removal_puts_rows_back_in_their_places_with_metadata() {
        let outside = TrackId::outside("youtube", "video-1");
        let row = |id: TrackId, name: &str| Track {
            id: Some(id),
            name: name.into(),
            ..Default::default()
        };
        let set = |ids: &[TrackId]| ids.iter().cloned().collect();
        let mut withheld = Withheld::default();
        let mut shown = Vec::new();
        let listed = vec![
            row(TrackId::from("a"), "A"),
            row(TrackId::from("b"), "B"),
            row(outside.clone(), "Outside Cut"),
            row(TrackId::from("d"), "D"),
            row(TrackId::from("e"), "E"),
            row(outside.clone(), "Outside Cut"),
        ];
        withheld.keep_back(&mut shown, listed, &set(std::slice::from_ref(&outside)));
        assert_eq!(names(&shown), ["A", "B", "D", "E"]);
        assert!(!withheld.is_empty());

        // a second removal while the toast is up, counted from the rows left by the first
        withheld.hold(&mut shown, &set(&[TrackId::from("a"), TrackId::from("e")]));
        assert_eq!(names(&shown), ["B", "D"]);

        // re-adding the first removed track alone puts both copies back with their metadata
        withheld.restore(&mut shown, &set(std::slice::from_ref(&outside)));
        assert_eq!(names(&shown), ["B", "Outside Cut", "D", "Outside Cut"]);
        assert_eq!(shown[1].id.as_ref(), Some(&outside));

        withheld.restore(&mut shown, &set(&[TrackId::from("a"), TrackId::from("e")]));
        assert_eq!(
            names(&shown),
            ["A", "B", "Outside Cut", "D", "E", "Outside Cut"]
        );
        assert!(withheld.is_empty());
    }

    #[test]
    fn deleting_a_visible_file_shifts_the_withheld_row_before_undo() {
        let mut shown: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|name| Track {
                id: Some(TrackId::from(name)),
                name: name.into(),
                ..Default::default()
            })
            .collect();
        let mut withheld = Withheld::default();
        let b = [TrackId::from("b")].into_iter().collect();
        withheld.hold(&mut shown, &b);
        withheld.settle(
            &mut shown,
            &[TrackId::from("a")].into_iter().collect(),
            true,
        );
        withheld.restore(&mut shown, &b);
        assert_eq!(names(&shown), ["b", "c"]);
    }

    #[test]
    fn forgetting_confirmed_rows_drops_only_them_from_withheld() {
        let mut withheld = Withheld::default();
        let mut shown = Vec::new();
        let listed = ["a", "c", "b"].map(|id| Track {
            id: Some(TrackId::from(id)),
            name: id.into(),
            ..Default::default()
        });
        withheld.keep_back(
            &mut shown,
            listed,
            &[TrackId::from("c")].into_iter().collect(),
        );
        withheld.hold(&mut shown, &[TrackId::from("a")].into_iter().collect());
        assert_eq!(shown.len(), 1);

        withheld.settle(
            &mut shown,
            &[TrackId::from("a")].into_iter().collect(),
            true,
        );
        assert!(!withheld.is_empty());

        withheld.restore(
            &mut shown,
            &[TrackId::from("a"), TrackId::from("c")]
                .into_iter()
                .collect(),
        );
        let ids: Vec<&str> = shown.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(ids, ["c", "b"]);
        assert!(withheld.is_empty());
    }

    #[test]
    fn held_and_restored_events_do_not_drop_kept_pages() {
        let playlist = ItemId::provider("mix");
        let track = TrackId::from("a");
        assert_eq!(
            edited(&LibraryEvent::TracksHeld {
                playlist: playlist.clone(),
                tracks: vec![track.clone()],
            }),
            None
        );
        assert_eq!(
            edited(&LibraryEvent::TracksRestored {
                playlist: playlist.clone(),
                tracks: vec![track.clone()],
            }),
            None
        );
        assert_eq!(
            edited(&LibraryEvent::TracksDropped {
                playlist: playlist.clone(),
                tracks: vec![track],
            }),
            Some(&playlist)
        );
    }

    #[test]
    fn linear_merge_keeps_order_across_holds_confirmations_partial_undo_and_duplicates() {
        let row = |id: &str, label: &str| Track {
            id: Some(TrackId::from(id)),
            name: label.into(),
            ..Default::default()
        };
        let set = |ids: &[&str]| -> HashSet<TrackId> {
            ids.iter().map(|id| TrackId::from(*id)).collect()
        };

        let mut withheld = Withheld::default();
        let mut shown = vec![
            row("x", "X1"),
            row("a", "A"),
            row("x", "X2"),
            row("b", "B"),
            row("y", "Y1"),
            row("c", "C"),
            row("y", "Y2"),
            row("x", "X3"),
        ];

        // First hold takes three duplicate copies of `x` across start, middle and end.
        withheld.hold(&mut shown, &set(&["x"]));
        assert_eq!(names(&shown), ["A", "B", "Y1", "C", "Y2"]);

        // Second hold takes `b` (adjacent to `X2` and `Y1`) and both copies of `y`.
        withheld.hold(&mut shown, &set(&["b", "y"]));
        assert_eq!(names(&shown), ["A", "C"]);

        // Confirm `b` as dropped while `x` and `y` remain held.
        withheld.settle(&mut shown, &set(&["b"]), true);
        assert_eq!(names(&shown), ["A", "C"]);
        assert!(!withheld.is_empty());

        // Partial undo of `y` restores both copies around `C` while `x` stays held.
        withheld.restore(&mut shown, &set(&["y"]));
        assert_eq!(names(&shown), ["A", "Y1", "C", "Y2"]);
        assert!(!withheld.is_empty());

        // Restoring `x` puts all three copies back around `A`, `Y1` and `Y2`.
        withheld.restore(&mut shown, &set(&["x"]));
        assert_eq!(names(&shown), ["X1", "A", "X2", "Y1", "C", "Y2", "X3"]);
        assert!(withheld.is_empty());
    }

    #[test]
    fn bulk_undo_restores_every_copy_in_original_order() {
        let mut shown: Vec<Track> = (0..1_000usize)
            .map(|i| Track {
                id: Some(TrackId::from(format!("t-{}", i % 250))),
                name: format!("row-{i}"),
                ..Default::default()
            })
            .collect();
        let expected: Vec<String> = shown.iter().map(|row| row.name.clone()).collect();
        let held: HashSet<TrackId> = (0..200usize)
            .map(|i| TrackId::from(format!("t-{i}")))
            .collect();

        let mut withheld = Withheld::default();
        withheld.hold(&mut shown, &held);
        assert_eq!(shown.len(), 200);
        assert!(!withheld.is_empty());

        withheld.restore(&mut shown, &held);
        let restored: Vec<String> = shown.iter().map(|row| row.name.clone()).collect();
        assert_eq!(restored, expected);
        assert!(withheld.is_empty());
    }

    #[test]
    fn complete_playlist_snapshot_includes_withheld_rows_across_continuation_pages() {
        let row = |id: &str, label: &str| Track {
            id: Some(TrackId::from(id)),
            name: label.into(),
            ..Default::default()
        };
        let set = |ids: &[&str]| -> HashSet<TrackId> {
            ids.iter().map(|id| TrackId::from(*id)).collect()
        };

        let mut withheld = Withheld::default();
        let mut shown = Vec::new();
        // Page 1 arrives with `h1` already withheld.
        withheld.keep_back(
            &mut shown,
            vec![row("a", "A"), row("h1", "H1"), row("b", "B")],
            &set(&["h1", "h2"]),
        );
        // An interleaved hold hides `b` before page 2 lands.
        withheld.hold(&mut shown, &set(&["b"]));
        // Final continuation page arrives with another copy of `h1` and `h2`.
        withheld.keep_back(
            &mut shown,
            vec![
                row("c", "C"),
                row("h2", "H2"),
                row("d", "D"),
                row("h1", "H1-copy"),
            ],
            &set(&["h1", "h2", "b"]),
        );
        assert_eq!(names(&shown), ["A", "C", "D"]);

        // Playlist track_count on the page was already adjusted down during page 1.
        let mut page = playlist(true);
        page.track_count = 3;

        let (fresh, complete) = complete_playlist_snapshot(&page, Some(7), &shown, &withheld);
        assert_eq!(fresh.track_count, 7);
        assert_eq!(
            names(&complete),
            ["A", "H1", "B", "C", "H2", "D", "H1-copy"]
        );
        // Building the snapshot leaves `shown` and `withheld` untouched.
        assert_eq!(names(&shown), ["A", "C", "D"]);
        assert!(!withheld.is_empty());

        // Once nothing is withheld, `complete` borrows `shown` directly.
        withheld.restore(&mut shown, &set(&["h1", "h2", "b"]));
        let (fresh, complete) = complete_playlist_snapshot(&page, Some(7), &shown, &withheld);
        assert!(matches!(complete, Cow::Borrowed(_)));
        assert_eq!(fresh.track_count, 7);
        assert_eq!(
            names(&complete),
            ["A", "H1", "B", "C", "H2", "D", "H1-copy"]
        );
    }

    #[test]
    fn complete_playlist_snapshot_preserves_reported_total_when_parser_skips_a_row() {
        let row = |index: usize| Track {
            id: Some(TrackId::from(format!("t-{index}"))),
            name: format!("Song {index}"),
            ..Default::default()
        };
        let mut withheld = Withheld::default();
        let mut shown: Vec<Track> = (0..101).map(row).collect();

        // Provider reported 102 total, while the parser skipped one non-song row leaving 101.
        let mut page = playlist(true);
        page.track_count = 102;
        let (fresh, complete) = complete_playlist_snapshot(&page, Some(102), &shown, &withheld);
        assert_eq!(complete.len(), 101);
        assert_eq!(fresh.track_count, 102);

        // With two rows withheld, the page shows an adjusted count of 100 while the snapshot
        // still reports the raw 102 so `sync_playlist_tracks` does not subtract twice.
        let held: HashSet<TrackId> = [TrackId::from("t-1"), TrackId::from("t-100")]
            .into_iter()
            .collect();
        withheld.hold(&mut shown, &held);
        page.track_count = 100;
        let (fresh, complete) = complete_playlist_snapshot(&page, Some(102), &shown, &withheld);
        assert_eq!(shown.len(), 99);
        assert_eq!(withheld.len(), 2);
        assert_eq!(complete.len(), 101);
        assert_eq!(fresh.track_count, 102);
        assert_eq!(
            unlisted_track_count(Some(102), shown.len(), withheld.len()),
            100
        );
        assert_eq!(unlisted_track_count(Some(102), 101, 0), 102);
    }

    #[test]
    fn complete_playlist_snapshot_allows_count_to_grow_past_initial_report() {
        let row = |index: usize| Track {
            id: Some(TrackId::from(format!("t-{index}"))),
            name: format!("Song {index}"),
            ..Default::default()
        };
        let mut withheld = Withheld::default();
        let mut shown: Vec<Track> = (0..7).map(row).collect();
        let held: HashSet<TrackId> = [TrackId::from("t-1"), TrackId::from("t-5")]
            .into_iter()
            .collect();
        withheld.hold(&mut shown, &held);

        // Initial page reported 5 raw tracks (adjusted to 3), then continuations brought 7.
        let mut page = playlist(true);
        page.track_count = 3;
        let (fresh, complete) = complete_playlist_snapshot(&page, Some(5), &shown, &withheld);
        assert_eq!(complete.len(), 7);
        assert_eq!(fresh.track_count, 7);
        assert_eq!(
            unlisted_track_count(Some(5), shown.len(), withheld.len()),
            5
        );

        // A provider that reported 0 initially also grows to the loaded total.
        let (fresh, _) = complete_playlist_snapshot(&page, Some(0), &shown, &withheld);
        assert_eq!(fresh.track_count, 7);
        assert_eq!(
            unlisted_track_count(Some(0), shown.len(), withheld.len()),
            5
        );
        assert_eq!(unlisted_track_count(None, shown.len(), withheld.len()), 5);
    }

    #[test]
    fn local_read_action_rejects_or_retries_mismatched_scans() {
        assert_eq!(
            local_read_action(1, 1, Some(10), Some(10), false),
            LocalReadAction::Accept
        );
        assert_eq!(
            local_read_action(1, 2, Some(10), Some(10), false),
            LocalReadAction::RetryNow
        );
        assert_eq!(
            local_read_action(1, 1, Some(10), Some(11), true),
            LocalReadAction::WaitForScan
        );
        assert_eq!(
            local_read_action(1, 1, Some(10), Some(11), false),
            LocalReadAction::AcceptWithoutReconcile
        );
    }

    #[test]
    fn summary_revision_does_not_mask_remote_row_updates() {
        let mut shown = playlist(true);
        shown.revision = Some(b"rev-1".to_vec());
        shown.description = Some("Original description".into());
        shown.owner = "Owner".into();
        shown.cover = Some("cover-1".into());

        // Loaded rows are at rev-1.
        let loaded_rows_revision = shown.revision.clone();

        // A library summary arrives at rev-2 (e.g. from root-list sync) before rows reload.
        let mut summary = playlist(true);
        summary.revision = Some(b"rev-2".to_vec());
        let merged = merge_playlist_summary(Some(&shown), summary);
        assert_eq!(merged.revision.as_deref(), Some(b"rev-2".as_slice()));
        assert_eq!(merged.owner, "Owner");
        assert_eq!(merged.cover.as_deref(), Some("cover-1"));
        // Description is only carried forward at the same revision.
        assert!(merged.description.is_none());

        // Remote notification for rev-2 must NOT be skipped because loaded rows are still rev-1.
        assert!(!playlist_revision_matches(
            loaded_rows_revision.as_deref(),
            merged.revision.as_deref(),
        ));
        // Once rows are adopted at rev-2, a duplicate rev-2 notification is skipped.
        assert!(playlist_revision_matches(
            merged.revision.as_deref(),
            Some(b"rev-2".as_slice()),
        ));
        // Missing revisions never suppress a reload.
        assert!(!playlist_revision_matches(merged.revision.as_deref(), None,));
        assert!(!playlist_revision_matches(None, Some(b"rev-2".as_slice())));
        assert!(!playlist_revision_matches(None, None));
    }

    #[test]
    fn summary_at_same_revision_keeps_loaded_description() {
        let mut shown = playlist(true);
        shown.revision = Some(b"rev-1".to_vec());
        shown.description = Some("Full description".into());

        let mut summary = playlist(true);
        summary.revision = Some(b"rev-1".to_vec());
        summary.description = None;

        let merged = merge_playlist_summary(Some(&shown), summary);
        assert_eq!(merged.description.as_deref(), Some("Full description"));
    }

    #[test]
    fn withheld_matches_soundcloud_rows_across_legacy_urn_and_numeric_ids() {
        let legacy = TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42");
        let numeric = TrackId::outside(music::SOUNDCLOUD, "42");
        let row = |id: TrackId, name: &str| Track {
            id: Some(id),
            name: name.into(),
            ..Default::default()
        };
        let mut withheld = Withheld::default();
        let mut shown = vec![
            row(TrackId::from("a"), "A"),
            row(legacy.clone(), "Legacy"),
            row(numeric.clone(), "Numeric"),
        ];
        let numeric_set = HashSet::from([numeric.clone()]);

        // Holding the numeric id hides both spellings while keeping their original rows for Undo.
        withheld.hold(&mut shown, &numeric_set);
        assert_eq!(names(&shown), ["A"]);
        assert_eq!(withheld.len(), 2);

        withheld.restore(&mut shown, &numeric_set);
        assert_eq!(names(&shown), ["A", "Legacy", "Numeric"]);
        assert_eq!(shown[1].id, Some(legacy.clone()));
        assert_eq!(shown[2].id, Some(numeric));

        // Settling a drop by numeric id removes a displayed legacy URN row too.
        withheld.settle(&mut shown, &numeric_set, true);
        assert_eq!(names(&shown), ["A"]);
        assert!(withheld.is_empty());

        // Keeping back on load hides legacy URN rows when the numeric id is withheld.
        withheld.keep_back(
            &mut shown,
            vec![row(legacy, "Legacy Reload"), row(TrackId::from("b"), "B")],
            &numeric_set,
        );
        assert_eq!(names(&shown), ["A", "B"]);
        assert_eq!(withheld.len(), 1);
    }
}
