mod beside;

use std::collections::HashMap;
use std::future::Future;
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
    /// Whether the page is on show, and whether its own load waits for the page to show or
    /// the network to come back.
    gate: LoadGate,
    /// What the song's own page on its service shows beside it, where it has one.
    beside: beside::Beside,
}

/// When the page's own load may go out. A hidden page and a lost network hold it back, and the
/// gate remembers a load they held back or cut short, so showing the page again or the network
/// coming back runs it once and a page that never stopped asks nothing again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LoadGate {
    /// Whether the page is on show. A hidden page asks nothing of the network.
    shown: bool,
    /// Whether a load was held back or cut short and has not run again since.
    stopped: bool,
}

/// A read on tokio and the task that applies its answer. Dropping it aborts the work on tokio as
/// well, which dropping a task alone leaves running.
struct Reading {
    _apply: Task<()>,
    request: AbortHandle,
}

impl Reading {
    /// Runs `work` on tokio and hands its answer to `apply` on the page's thread, unless the
    /// read is dropped first.
    fn start<T: Send + 'static>(
        io: &Io,
        work: impl Future<Output = T> + Send + 'static,
        apply: impl FnOnce(&mut SongDetail, T, &mut Context<SongDetail>) + 'static,
        cx: &mut Context<SongDetail>,
    ) -> Self {
        let request = io.spawn(work);
        let abort = request.abort_handle();
        let apply = cx.spawn(async move |this, cx| {
            let Ok(done) = request.await else {
                return;
            };
            this.update(cx, |this, cx| apply(this, done, cx)).ok();
        });
        Self {
            _apply: apply,
            request: abort,
        }
    }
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

impl LoadGate {
    /// Whether a load of a song may ask for its page now. Offline one that needs the network is
    /// held back until it returns, while a local file always loads.
    fn admit(&mut self, local: bool, lost: bool) -> bool {
        let admitted = local || !lost;
        self.stopped = !admitted;
        admitted
    }

    /// Whether a refresh may drop what the page shows and ask again. Offline it keeps the page,
    /// and a page with nothing loaded or loading loads once the network is back.
    fn refresh(&mut self, local: bool, lost: bool, empty: bool) -> bool {
        if local || !lost {
            return true;
        }
        if empty {
            self.stopped = true;
        }
        false
    }

    /// Notes a load that hiding the page or going offline cut short, so it runs again later.
    fn cut(&mut self) {
        self.stopped = true;
    }

    /// Shows or hides the page and answers whether a load it held back runs now. Showing a page
    /// already on show runs nothing, so closing settings over it asks nothing twice.
    fn show(&mut self, shown: bool) -> bool {
        let resumed = shown && !self.shown && self.stopped;
        self.shown = shown;
        resumed
    }

    /// Whether a load held back for the network runs now that it is back, which waits for the
    /// page to show.
    fn reconnected(&self) -> bool {
        self.shown && self.stopped
    }

    /// Notes that the page went stale, as an account or library change makes it, and answers
    /// whether it loads again now. A hidden page holds the load until it shows, so it asks
    /// nothing unseen.
    fn stale(&mut self) -> bool {
        self.stopped = !self.shown;
        self.shown
    }

    /// Forgets a held load, as leaving the song or starting a new load does.
    fn reset(&mut self) {
        self.stopped = false;
    }
}

impl EventEmitter<SongPageChanged> for SongDetail {}

impl SongDetail {
    pub fn new(session: Entity<Session>, io: Io, cx: &mut Context<Self>) -> Self {
        // an account or library change makes the page stale, and a hidden page loads it again
        // only once it shows
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => {
                if let Some(id) = this.id.clone().filter(|id| !id.is_local()) {
                    this.reload(id, cx);
                }
            }
            SessionEvent::SignedOut => {
                this.clear();
                Self::page_changed(cx);
            }
            SessionEvent::WentOffline => this.interrupt(cx),
            SessionEvent::Reconnected => {
                // the account is back, so a page that gave up loads again once it shows
                if let Some(id) = this
                    .id
                    .clone()
                    .filter(|id| !id.is_local() && this.gate.shown)
                {
                    this.open(&id, cx);
                    this.resume_similar(cx);
                    this.resume_beside(cx);
                }
            }
            SessionEvent::LocalChanged => {
                if let Some(id) = this.id.clone().filter(TrackId::is_local) {
                    this.reload(id, cx);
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
        let mut local_online = settings.read(cx).lyrics_for_local_files();
        let mut offline = settings.read(cx).offline_mode();
        cx.observe(&settings, move |this: &mut Self, settings, cx| {
            let settings = settings.read(cx);
            let rules = SimilarRules::of(settings);
            // An on-demand lookup owns a separate task from playback. Drop it too if
            // permission is withdrawn while it is reading the cache or streaming.
            let local = this.id.as_ref().is_some_and(TrackId::is_local);
            let was_online = !offline && (!local || local_online);
            local_online = settings.lyrics_for_local_files();
            offline = settings.offline_mode();
            if !settings.lyrics_enabled() || (was_online && (offline || (local && !local_online))) {
                this.cancel_lyrics(cx);
            }
            if this.page.is_some() && this.similar_rules.is_some_and(|read| read != rules) {
                this.similar = Rc::default();
                match this.gate.shown {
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
            gate: LoadGate::default(),
            beside: beside::Beside::default(),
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
        let lookup = musicat
            .lyrics
            .clone()
            .update(cx, |lyrics, cx| lyrics.for_song(id, track, cx));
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
    /// it, network work on tokio included. Showing it again, by this or by `open`, picks up what
    /// hiding stopped and asks nothing again of a page that was never stopped.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.gate.shown == shown {
            return;
        }
        let resumed = self.gate.show(shown);
        if shown {
            if let Some(id) = self.id.clone().filter(|_| resumed) {
                self.open(&id, cx);
            }
            self.resume_similar(cx);
            self.resume_beside(cx);
            return;
        }
        self.lyrics_task = None;
        self.stop_reads(cx);
    }

    pub fn open(&mut self, id: &TrackId, cx: &mut Context<Self>) {
        self.gate.shown = true;
        if self.id.as_ref() == Some(id) && (self.loading || self.page.is_some()) {
            self.resume_similar(cx);
            self.resume_beside(cx);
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
            self.read_beside(cx);
            Self::page_changed(cx);
            return;
        }
        self.load(id.clone(), false, cx);
    }

    /// Drops the page and fetches it again from the provider, past the catalog cache, so it
    /// shows its loading state until the new one lands. Offline it keeps what it shows.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        let empty = self.page.is_none() && !self.loading;
        if !self.gate.refresh(id.is_local(), Network::lost(cx), empty) {
            return;
        }
        self.clear();
        self.id = Some(id.clone());
        self.load(id, true, cx);
    }

    /// Lets go of what the page shows for `id` and loads it again, at once while the page shows.
    /// A hidden page keeps the song and loads it once it shows again, through `set_shown` as
    /// well as `open`, so settings closed over it from fullscreen still find it.
    fn reload(&mut self, id: TrackId, cx: &mut Context<Self>) {
        self.clear();
        match self.gate.stale() {
            true => self.open(&id, cx),
            false => {
                self.id = Some(id);
                Self::page_changed(cx);
            }
        }
    }

    /// Fetches the song page. A `fresh` load drops the cached page first, so the provider is
    /// asked again. Offline nothing is asked, and the load runs once the network is back while
    /// the page shows.
    fn load(&mut self, id: TrackId, fresh: bool, cx: &mut Context<Self>) {
        if !self.gate.admit(id.is_local(), Network::lost(cx)) {
            Self::page_changed(cx);
            return;
        }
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
                        this.read_beside(cx);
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
        if !self.gate.shown || (!id.is_local() && Network::lost(cx)) {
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
        if self.gate.shown
            && self.page.is_some()
            && self.similar_stopped
            && self.similar_task.is_none()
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

    /// Stops the page's load and the reads of the songs like it and of what its service shows
    /// beside it, marking each to run again.
    fn stop_reads(&mut self, cx: &mut Context<Self>) {
        self.stop_beside(cx);
        if self.similar_task.is_some() {
            self.stop_similar();
            self.similar_stopped = true;
            cx.notify();
        }
        if self.loading {
            self.cancel_load();
            self.gate.cut();
            Self::page_changed(cx);
        }
    }

    /// Picks up what going offline stopped once the network is back, while the page shows. A
    /// hidden page waits until it shows again.
    fn restore(&mut self, cx: &mut Context<Self>) {
        if !self.gate.shown || Network::lost(cx) {
            return;
        }
        let Some(id) = self.id.clone().filter(|id| !id.is_local()) else {
            return;
        };
        if self.gate.reconnected() {
            self.open(&id, cx);
        }
        self.resume_similar(cx);
        self.resume_beside(cx);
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
        self.clear_beside();
        self.gate.reset();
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

    use super::{LoadGate, Reading};

    /// A song page opened offline asks nothing, even with a guest catalog to ask, and loads
    /// once the network is back while it shows.
    #[test]
    fn an_offline_open_waits_for_the_network() {
        let mut gate = LoadGate::default();
        gate.show(true);

        assert!(!gate.admit(false, true), "nothing is asked offline");
        assert!(gate.reconnected(), "the network's return loads the page");
        assert!(
            gate.admit(false, false),
            "the load goes out once it is back"
        );
        assert!(
            !gate.reconnected(),
            "a load that went out is not asked twice"
        );
    }

    /// A local file needs no network, so it loads offline and leaves nothing to run later.
    #[test]
    fn a_local_song_loads_offline() {
        let mut gate = LoadGate::default();
        gate.show(true);

        assert!(gate.admit(true, true));
        assert!(!gate.reconnected());
    }

    /// A page held back offline while hidden waits for it to show rather than load unseen.
    #[test]
    fn a_hidden_page_waits_to_show_before_it_loads() {
        let mut gate = LoadGate::default();
        gate.show(true);
        assert!(!gate.admit(false, true));
        gate.show(false);

        assert!(!gate.reconnected(), "a hidden page asks nothing");
        assert!(gate.show(true), "showing it loads the page held back");
    }

    /// Offline a refresh keeps the page it shows rather than drop it for nothing, and a page
    /// with nothing to show loads once the network is back.
    #[test]
    fn an_offline_refresh_keeps_the_page() {
        let mut gate = LoadGate::default();
        gate.show(true);

        assert!(!gate.refresh(false, true, false), "the cached page stays");
        assert!(
            !gate.reconnected(),
            "a page with something to show is not reloaded"
        );
        assert!(!gate.refresh(false, true, true));
        assert!(
            gate.reconnected(),
            "an empty page loads once the network is back"
        );
        assert!(
            gate.refresh(true, true, false),
            "a local song refreshes offline"
        );
        assert!(
            gate.refresh(false, false, false),
            "online a refresh asks again"
        );
    }

    /// Fullscreen hides the song page and cuts its load short. Settings opened from there and
    /// closed again keep the page without opening it, so showing it must run the load again
    /// rather than leave the page blank.
    #[test]
    fn settings_over_fullscreen_resume_a_load_cut_short() {
        let mut gate = LoadGate::default();
        gate.show(true);
        assert!(gate.admit(false, false));
        gate.show(false);
        gate.cut();

        assert!(gate.show(true), "the page under settings loads again");
        assert!(gate.admit(false, false));
        assert!(
            !gate.show(true),
            "closing settings over it asks nothing again"
        );
    }

    /// Ordinary settings opened and closed over a song page on show ask nothing again.
    #[test]
    fn settings_over_a_shown_page_ask_nothing_again() {
        let mut gate = LoadGate::default();
        gate.show(true);
        assert!(gate.admit(false, false));

        assert!(!gate.show(true));
        assert!(!gate.reconnected());
    }

    /// Signing in or a library change while fullscreen hides the page holds its load, so
    /// settings opened from there and closed again load it when the page shows, never unseen.
    #[test]
    fn a_hidden_page_gone_stale_loads_once_it_shows() {
        let mut gate = LoadGate::default();
        gate.show(true);
        assert!(gate.admit(false, false));
        gate.show(false);
        gate.reset();

        assert!(!gate.stale(), "a hidden page asks nothing");
        assert!(!gate.reconnected(), "the network's return waits for it too");
        assert!(gate.show(true), "showing it loads the page");
        assert!(!gate.admit(false, true), "offline nothing is asked");
        assert!(gate.reconnected(), "the network's return loads it");
        assert!(!gate.show(true), "showing it again asks nothing twice");
    }

    /// A page on show that goes stale loads again at once and holds nothing back.
    #[test]
    fn a_shown_page_gone_stale_loads_at_once() {
        let mut gate = LoadGate::default();
        gate.show(true);

        assert!(gate.stale());
        assert!(!gate.reconnected());
    }

    /// Leaving the song forgets a load held back for it.
    #[test]
    fn leaving_the_song_forgets_a_held_load() {
        let mut gate = LoadGate::default();
        gate.show(false);
        gate.cut();
        gate.reset();

        assert!(!gate.show(true));
    }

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
