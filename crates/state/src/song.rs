use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Context, Entity, EventEmitter, Task};
use logic::station;
use music::features::{AiMarks, Radio};
use music::{AlbumDetail, ArtistProfile, Track, TrackId};
use tokio::task::AbortHandle;

use crate::catalog::SongPage;
use crate::{AppSettings, Io, LyricsState, Musicat, Network, Session, SessionEvent, join};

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
    /// The read of `similar` still out. Dropping it, as leaving the song, letting go of the
    /// account, going offline or changing the radio's choices do, stops its work on tokio too.
    similar_task: Option<Reading>,
    /// The listener's choices `similar` was read under, `None` until a read starts.
    similar_rules: Option<SimilarRules>,
    /// Whether going offline or hiding the page stopped the read of `similar`, so it is read
    /// again on the way back.
    similar_stopped: bool,
    /// Whether going offline or hiding the page stopped the page's own load before it landed,
    /// so it loads again once the page shows with the network there.
    load_stopped: bool,
    /// Whether the page is on show. A hidden page asks nothing of the network and picks up
    /// what it stopped when it shows again.
    shown: bool,
}

/// A read on tokio and the task that applies its answer. Dropping it aborts the work on tokio as
/// well, which dropping a task alone leaves running.
struct Reading {
    _apply: Task<()>,
    request: AbortHandle,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.request.abort();
    }
}

/// The listener's radio choices that decide which songs the page offers after the open one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SimilarRules {
    include_videos: bool,
    skip_ai: bool,
}

impl SimilarRules {
    fn of(settings: &AppSettings) -> Self {
        Self {
            include_videos: settings.include_music_videos(),
            skip_ai: settings.skip_ai_music(),
        }
    }
}

impl EventEmitter<SongPageChanged> for SongDetail {}

impl SongDetail {
    pub fn new(session: Entity<Session>, io: Io, cx: &mut Context<Self>) -> Self {
        // a hidden page lets go of what an account change makes stale and loads it again only
        // once it shows, as `open` does for a page with nothing loaded
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => {
                if let Some(id) = this.id.clone().filter(|id| !id.is_local()) {
                    this.clear();
                    match this.shown {
                        true => this.open(&id, cx),
                        false => Self::page_changed(cx),
                    }
                }
            }
            SessionEvent::SignedOut => {
                this.clear();
                Self::page_changed(cx);
            }
            SessionEvent::WentOffline => this.interrupt(cx),
            SessionEvent::Reconnected => {
                // the account is back, so a page that gave up loads again once it shows
                if let Some(id) = this.id.clone().filter(|id| !id.is_local() && this.shown) {
                    this.open(&id, cx);
                    this.resume_similar(cx);
                }
            }
            SessionEvent::LocalChanged => {
                if let Some(id) = this.id.clone().filter(TrackId::is_local) {
                    this.clear();
                    match this.shown {
                        true => this.open(&id, cx),
                        false => Self::page_changed(cx),
                    }
                }
            }
        })
        .detach();
        // the network's own answer stops the page's reads as it goes, offline mode included,
        // which lets go of no account and so raises no `WentOffline` without a stored one
        cx.observe(
            &Network::global(cx),
            |this: &mut Self, _, cx| match Network::lost(cx) {
                true => this.interrupt(cx),
                false => this.restore(cx),
            },
        )
        .detach();
        // a change of the radio's choices offers the songs those choices allow, and never lets
        // an answer read under the old ones land
        let settings = Musicat::global(cx).settings.clone();
        cx.observe(&settings, |this: &mut Self, settings, cx| {
            let rules = SimilarRules::of(settings.read(cx));
            if this.page.is_some() && this.similar_rules.is_some_and(|read| read != rules) {
                this.similar = Rc::default();
                match this.shown {
                    true => this.read_similar(cx),
                    false => {
                        this.stop_similar();
                        this.similar_rules = None;
                        this.similar_stopped = true;
                    }
                }
                cx.notify();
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
            similar_rules: None,
            similar_stopped: false,
            load_stopped: false,
            shown: false,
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

    /// Shows or hides the page. Hiding stops its load, its lyrics and the read of the songs like
    /// it, network work on tokio included, and `open` picks them up again when it shows.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        if shown {
            return;
        }
        self.lyrics_task = None;
        self.stop_reads(cx);
    }

    pub fn open(&mut self, id: &TrackId, cx: &mut Context<Self>) {
        self.shown = true;
        if self.id.as_ref() == Some(id) && (self.loading || self.page.is_some()) {
            self.resume_similar(cx);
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
    /// out while they skip those, and music videos unless they include them. A read still out
    /// is stopped first, and offline nothing is asked until the network is back.
    fn read_similar(&mut self, cx: &mut Context<Self>) {
        self.stop_similar();
        let Some(id) = self.id.clone() else {
            return;
        };
        let settings = Musicat::global(cx).settings.read(cx);
        let rules = SimilarRules::of(settings);
        self.similar_rules = Some(rules);
        if !self.shown || (!id.is_local() && Network::lost(cx)) {
            self.similar_stopped = true;
            return;
        }
        let Some(shelf) = self.session.read(cx).catalog_shelf(&id) else {
            return;
        };
        let features = self.session.read(cx).features_of(shelf);
        let Some(radio) = features.get::<dyn Radio>() else {
            return;
        };
        let include_videos = rules.include_videos;
        let marks = rules
            .skip_ai
            .then(|| features.get::<dyn AiMarks>())
            .flatten();
        let seed = id.clone();
        let request = self.io.spawn(async move {
            let (mut tracks, _) = radio.track_radio(&seed.to_string(), None).await?;
            tracks.retain(|track| track.playable && track.id.as_ref() != Some(&seed));
            // songs whose kind is still unknown wait on a lookup the radio makes as it
            // plays, so the page leaves them out rather than offer a video
            station::recommendations(&mut tracks, include_videos);
            crate::ai_filter::drop_marked(marks, &mut tracks).await;
            tracks.truncate(SIMILAR_LIMIT);
            anyhow::Ok(tracks)
        });
        self.similar_stopped = false;
        let abort = request.abort_handle();
        let apply = cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                let rules = SimilarRules::of(Musicat::global(cx).settings.read(cx));
                if this.id.as_ref() != Some(&id) || this.similar_rules != Some(rules) {
                    return;
                }
                this.similar_task = None;
                match loaded {
                    Ok(tracks) => this.similar = Rc::new(tracks),
                    Err(error) => {
                        let reason = format!("{error:#}");
                        log::warn!("song: cannot read songs like the song: {reason}");
                        // a lost connection reads them again once it is back, while a refusal
                        // from the provider stays as it is
                        if music::trouble::offline(&reason) {
                            this.similar_stopped = true;
                            Network::failed(&reason, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.similar_task = Some(Reading {
            _apply: apply,
            request: abort,
        });
    }

    /// Reads the songs like the open one again when going offline or hiding the page cut their
    /// read short, once the page shows and the network is back. Until a read starts again it
    /// stays marked as stopped.
    fn resume_similar(&mut self, cx: &mut Context<Self>) {
        if self.shown && self.page.is_some() && self.similar_stopped && self.similar_task.is_none()
        {
            self.read_similar(cx);
        }
    }

    /// Stops what the page asks of the network for a song that needs it, as going offline does.
    fn interrupt(&mut self, cx: &mut Context<Self>) {
        if self.id.as_ref().is_some_and(|id| !id.is_local()) {
            self.stop_reads(cx);
        }
    }

    /// Stops the page's load and the read of the songs like it, marking each to run again.
    fn stop_reads(&mut self, cx: &mut Context<Self>) {
        if self.similar_task.is_some() {
            self.stop_similar();
            self.similar_stopped = true;
            cx.notify();
        }
        if self.loading {
            self.cancel_load();
            self.load_stopped = true;
            Self::page_changed(cx);
        }
    }

    /// Picks up what going offline stopped once the network is back, while the page shows. A
    /// hidden page waits for `open`.
    fn restore(&mut self, cx: &mut Context<Self>) {
        if !self.shown || Network::lost(cx) {
            return;
        }
        let Some(id) = self.id.clone().filter(|id| !id.is_local()) else {
            return;
        };
        if self.load_stopped {
            self.open(&id, cx);
        }
        self.resume_similar(cx);
    }

    /// Stops the read of the songs like the open one, its work on tokio included.
    fn stop_similar(&mut self) {
        self.similar_task = None;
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
        self.stop_similar();
        self.similar_rules = None;
        self.similar_stopped = false;
        self.load_stopped = false;
        self.id = None;
        self.page = None;
        self.error = None;
    }
}

fn empty_portraits() -> &'static HashMap<String, String> {
    static EMPTY: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::Task;

    use super::Reading;

    /// Leaving a song, going offline or changing the radio's choices drops the read, and the
    /// request on tokio must end with it rather than run on and ask for more.
    #[tokio::test]
    async fn dropping_a_read_stops_its_work_on_tokio() {
        let (held, released) = tokio::sync::oneshot::channel::<()>();
        let request = tokio::spawn(async move {
            let _held = held;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        let reading = Reading {
            _apply: Task::ready(()),
            request: request.abort_handle(),
        };

        drop(reading);

        assert!(request.await.is_err_and(|error| error.is_cancelled()));
        assert!(
            released.await.is_err(),
            "the aborted work let go of what it held"
        );
    }
}
