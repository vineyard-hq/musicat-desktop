use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Context, Entity, EventEmitter, Task};
use logic::station;
use music::features::{AiMarks, Radio};
use music::{AlbumDetail, ArtistProfile, Track, TrackId};
use tokio::task::AbortHandle;

use crate::catalog::SongPage;
use crate::{Io, LyricsState, Musicat, Session, SessionEvent, join};

/// How many songs the page offers to play after the open one.
const SIMILAR_LIMIT: usize = 15;

/// Signals a change to the song page itself.
pub struct SongPageChanged;

pub struct SongDetail {
    id: Option<TrackId>,
    page: Option<Arc<SongPage>>,
    loading: bool,
    error: Option<String>,
    session: Entity<Session>,
    io: Io,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
    lyrics_task: Option<Task<()>>,
    /// The songs the provider's radio plays after the open one.
    similar: Rc<Vec<Track>>,
    similar_task: Option<Task<()>>,
}

impl EventEmitter<SongPageChanged> for SongDetail {}

impl SongDetail {
    pub fn new(session: Entity<Session>, io: Io, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => {
                if let Some(id) = this.id.clone().filter(|id| !id.is_local()) {
                    this.clear();
                    this.open(&id, cx);
                }
            }
            SessionEvent::SignedOut => {
                this.clear();
                Self::page_changed(cx);
            }
            SessionEvent::WentOffline => {
                if this.loading && this.id.as_ref().is_some_and(|id| !id.is_local()) {
                    this.cancel_load();
                    Self::page_changed(cx);
                }
            }
            SessionEvent::Reconnected => {
                if let Some(id) = this.id.clone().filter(|id| !id.is_local()) {
                    this.open(&id, cx);
                }
            }
            SessionEvent::LocalChanged => {
                if let Some(id) = this.id.clone().filter(TrackId::is_local) {
                    this.clear();
                    this.open(&id, cx);
                }
            }
        })
        .detach();
        Self {
            id: None,
            page: None,
            loading: false,
            error: None,
            session,
            io,
            task: None,
            request: None,
            lyrics_task: None,
            similar: Rc::default(),
            similar_task: None,
        }
    }

    pub fn id(&self) -> Option<&TrackId> {
        self.id.as_ref()
    }

    pub fn track(&self) -> Option<&Track> {
        self.page.as_ref().map(|page| &page.track)
    }
    /// Everyone the provider credits on the open song. Empty while it loads and when the
    /// provider credits nobody beyond the track's artists.
    pub fn credits(&self) -> &[music::Credit] {
        self.page
            .as_ref()
            .map(|page| page.credits.as_slice())
            .unwrap_or_default()
    }
    pub fn album(&self) -> Option<&AlbumDetail> {
        self.page.as_ref()?.album.as_deref()
    }
    pub fn artist(&self) -> Option<&ArtistProfile> {
        self.page.as_ref()?.artist.as_deref()
    }
    pub fn portraits(&self) -> &HashMap<String, String> {
        self.page
            .as_ref()
            .map(|page| &page.portraits)
            .unwrap_or_else(|| empty_portraits())
    }
    pub fn playcount(&self) -> Option<u64> {
        self.page.as_ref().and_then(|page| page.playcount)
    }
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// The songs the provider's radio plays after the open one, the start of its station. Empty
    /// until they are read and where the provider seeds no radio.
    pub fn similar(&self) -> &Rc<Vec<Track>> {
        &self.similar
    }

    /// Whether the songs like the open one are still being read.
    pub fn similar_loading(&self) -> bool {
        self.similar_task.is_some()
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn lyrics_loading(&self) -> bool {
        self.lyrics_task.is_some()
    }

    /// Finds the open song's lyrics on demand. Leaving or clearing the page cancels the request.
    pub fn load_lyrics(
        &mut self,
        done: impl FnOnce(Result<music::Lyrics, LyricsState>, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
        let musicat = Musicat::global(cx);
        if self.lyrics_loading() || !musicat.settings.read(cx).lyrics_enabled() {
            return;
        }
        let (Some(id), Some(track)) = (self.id(), self.track()) else {
            return;
        };
        let lookup = musicat.lyrics.read(cx).for_song(id, track, cx);
        self.lyrics_task = Some(cx.spawn(async move |this, cx| {
            let result = lookup.await;
            this.update(cx, |this, cx| {
                this.lyrics_task = None;
                if Musicat::global(cx).settings.read(cx).lyrics_enabled() {
                    done(result, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub fn cancel_lyrics(&mut self, cx: &mut Context<Self>) {
        if self.lyrics_task.take().is_some() {
            cx.notify();
        }
    }

    pub fn open(&mut self, id: &TrackId, cx: &mut Context<Self>) {
        if self.id.as_ref() == Some(id) && (self.loading || self.page.is_some()) {
            return;
        }
        self.clear();
        self.id = Some(id.clone());
        let Some(catalog) = self
            .session
            .read(cx)
            .catalog_shelf(id)
            .and_then(|shelf| self.session.read(cx).catalog(shelf))
        else {
            Self::page_changed(cx);
            return;
        };
        if let Some(page) = catalog.peek_song(&id.to_string()) {
            self.page = Some(page);
            self.read_similar(cx);
            Self::page_changed(cx);
            return;
        }
        self.load(id.clone(), false, cx);
    }

    /// Drops the page and fetches it again from the provider, past the catalog cache, so it
    /// shows its loading state until the new one lands.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        self.clear();
        self.id = Some(id.clone());
        self.load(id, true, cx);
    }

    /// Fetches the song page. A `fresh` load drops the cached page first, so the provider is
    /// asked again.
    fn load(&mut self, id: TrackId, fresh: bool, cx: &mut Context<Self>) {
        let Some(catalog) = self
            .session
            .read(cx)
            .catalog_shelf(&id)
            .and_then(|shelf| self.session.read(cx).catalog(shelf))
        else {
            Self::page_changed(cx);
            return;
        };

        self.loading = true;
        Self::page_changed(cx);
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                if fresh {
                    catalog.invalidate_song(&id.to_string()).await;
                }
                catalog.song(&id.to_string()).await
            }
        });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                if this.id.as_ref() != Some(&id) {
                    return;
                }
                this.loading = false;
                this.request = None;
                match crate::settled(loaded, cx) {
                    Ok(page) => {
                        this.page = Some(page);
                        this.read_similar(cx);
                    }
                    Err(reason) => this.error = Some(reason),
                }
                Self::page_changed(cx);
            })
            .ok();
        }));
    }

    /// Reads the start of the open song's station, which is what the page offers to play after
    /// it. The station changes from one asking to the next, so it stays out of the catalog. The
    /// songs follow the listener's choices for the radio: songs marked as made by AI are left
    /// out while they skip those, and music videos unless they include them.
    fn read_similar(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        let Some(shelf) = self.session.read(cx).catalog_shelf(&id) else {
            return;
        };
        let features = self.session.read(cx).features_of(shelf);
        let Some(radio) = features.get::<dyn Radio>() else {
            return;
        };
        let settings = Musicat::global(cx).settings.read(cx);
        let include_videos = settings.include_music_videos();
        let marks = settings
            .skip_ai_music()
            .then(|| features.get::<dyn AiMarks>())
            .flatten();
        let seed = id.clone();
        self.similar_task = Some(self.io.load(
            async move {
                let (mut tracks, _) = radio.track_radio(&seed.to_string(), None).await?;
                tracks.retain(|track| track.playable && track.id.as_ref() != Some(&seed));
                // songs whose kind is still unknown wait on a lookup the radio makes as it
                // plays, so the page leaves them out rather than offer a video
                station::recommendations(&mut tracks, include_videos);
                crate::ai_filter::drop_marked(marks, &mut tracks).await;
                tracks.truncate(SIMILAR_LIMIT);
                anyhow::Ok(tracks)
            },
            move |this: &mut Self, loaded, cx| {
                if this.id.as_ref() != Some(&id) {
                    return;
                }
                this.similar_task = None;
                match loaded {
                    Ok(tracks) => this.similar = Rc::new(tracks),
                    Err(error) => log::warn!("song: cannot read songs like the song: {error:#}"),
                }
                cx.notify();
            },
            cx,
        ));
    }

    fn page_changed(cx: &mut Context<Self>) {
        cx.emit(SongPageChanged);
        cx.notify();
    }

    fn cancel_load(&mut self) {
        self.task = None;
        self.loading = false;
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }

    fn clear(&mut self) {
        self.cancel_load();
        self.lyrics_task = None;
        self.similar = Rc::default();
        self.similar_task = None;
        self.id = None;
        self.page = None;
        self.error = None;
    }
}

fn empty_portraits() -> &'static HashMap<String, String> {
    static EMPTY: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}
