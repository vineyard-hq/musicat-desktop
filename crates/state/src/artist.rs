use std::collections::HashMap;
use std::sync::Arc;

use gpui::{App, Context, Entity, EventEmitter, Task};
use music::features::{ArtistDossier, ArtistProfiles, Attributed, OutsideArtist};
use music::link::{self, Linked};
use music::{Album, Artist, ArtistCatalogue, ItemId, Playlist, Track};
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;

use crate::artist_cache::{self, Entry, FRESH_SECS, Scope};

use crate::catalog::album_release_ended;
use crate::search::outside_song;
use crate::{
    Io, Library, LibraryEvent, Musicat, Network, Outcome, Session, SessionEvent, Shelf, Toasts,
    join,
};

mod more;

/// How many artists' profiles, and pages on their own services, are kept in memory for going
/// back to them. More are kept on disk by `artist_cache`.
const DOSSIERS_KEPT: usize = 64;

/// Where the open artist's public profile stands, so the page can say why it shows none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileCheck {
    /// The profile, or the artist's page on their own service, is on its way.
    Asking,
    /// The last ask failed, as when the network dropped, so asking again may bring it.
    Failed,
    /// The artist is linked to no page on an outside service, so there is no public profile to
    /// show beyond what the library knows.
    Unlinked,
    /// Whatever there is to show is shown.
    Settled,
}

/// What an outside artist's own service says of them, read from its public catalog with no
/// account: the description and picture it shows, credited to the service, and its popular
/// songs as outside songs. Albums are left out, since their ids name pages of that service and
/// not of the account.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OutsidePage {
    pub biography: Option<Attributed>,
    pub portrait: Option<Attributed>,
    pub tracks: Vec<Track>,
}

pub enum ArtistDetailEvent {
    /// A local artist no longer has a page after the library changes.
    Gone(ItemId),
    /// The artist opened as `from` turned out to have a page of its own at `to`, which the
    /// page now goes by, keeping everything it has already shown.
    Moved { from: ItemId, to: ItemId },
}

pub struct ArtistDetail {
    id: Option<ItemId>,
    /// The id the page was opened as before it moved to the artist's own page, whose answers
    /// still belong to it.
    opened_as: Option<ItemId>,
    artist: Option<Arc<Artist>>,
    appears_on: Vec<Album>,
    /// Lists the artist made themselves, filled in behind the overview.
    playlists: Vec<Playlist>,
    /// The releases past those the overview listed, for a provider that pages them.
    more: more::More,
    loading: bool,
    error: Option<String>,
    session: Entity<Session>,
    io: Io,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
    filling: bool,
    fill: Option<Task<()>>,
    filling_request: Option<AbortHandle>,
    /// The quiet reload of the page once the countdown of its upcoming release ends.
    release: Option<Task<()>>,
    release_request: Option<AbortHandle>,
    /// What going offline cut short on a page whose overview had landed, so reconnecting asks
    /// for exactly that again.
    stopped: Stopped,
    /// The provider's own profile of the artist, for a provider that keeps one, filled in
    /// beside the overview and never holding it up.
    dossier: Option<Arc<ArtistDossier>>,
    dossier_task: Option<Task<()>>,
    dossier_request: Option<AbortHandle>,
    /// Profiles already read, by artist, and when, so going back to an artist shows its profile
    /// at once. Dropped whenever the account changes.
    dossiers: HashMap<ItemId, (i64, Arc<ArtistDossier>)>,
    /// Whether the last ask for the profile failed.
    failed: bool,
    /// Whether the last ask for the artist's own page failed.
    outside_failed: bool,
    /// The artist's own page on the outside service they are linked to, shown at once beside
    /// whatever the library and the profile add later.
    outside: Option<Arc<OutsidePage>>,
    /// Which artist of which service `outside` is, or is being asked for.
    source: Option<OutsideArtist>,
    outside_task: Option<Task<()>>,
    outside_request: Option<AbortHandle>,
    /// Pages already read on outside services, by artist there, and when, kept like `dossiers`
    /// and shown again when a later ask fails.
    outsides: HashMap<OutsideArtist, (i64, Arc<OutsidePage>)>,
    /// The owner's link of an artist to an artist of another service, while it is followed and
    /// saved. It finishes for the artist it was made on even after the page moves on, and is
    /// dropped when the account changes.
    linking: Option<Task<()>>,
}

/// The parts of a landed artist page whose asks going offline stopped.
#[derive(Default)]
struct Stopped {
    fill: bool,
    dossier: bool,
    outside: bool,
}

impl EventEmitter<ArtistDetailEvent> for ArtistDetail {}

impl ArtistDetail {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => {
                this.linking = None;
                this.dossiers.clear();
                this.outsides.clear();
                if let Some(id) = this.id.clone().filter(|id| !id.is_local()) {
                    this.clear();
                    this.open(&id, cx);
                }
            }
            SessionEvent::SignedOut => {
                this.linking = None;
                this.dossiers.clear();
                this.outsides.clear();
                if !this.id.as_ref().is_some_and(ItemId::is_local) {
                    this.clear();
                    cx.notify();
                }
            }
            SessionEvent::Reconnected => this.resume(cx),
            // Offline sends nothing, so every streaming ask still waiting stops while what is on
            // screen stays.
            SessionEvent::WentOffline => {
                this.stop_streaming();
                cx.notify();
            }
            SessionEvent::LocalChanged => {
                if let Some(id) = this.id.clone().filter(ItemId::is_local) {
                    this.clear();
                    this.open(&id, cx);
                }
            }
        })
        .detach();

        cx.subscribe(&library, |this, _, event, cx| {
            let LibraryEvent::TracksHidden(ids) = event else {
                return;
            };
            let Some(artist) = this.artist.as_mut() else {
                return;
            };
            let before = artist.top_tracks.len();
            Arc::make_mut(artist)
                .top_tracks
                .retain(|track| !track.id.as_ref().is_some_and(|id| ids.contains(id)));
            if artist.top_tracks.len() != before {
                cx.notify();
            }
        })
        .detach();

        Self {
            id: None,
            opened_as: None,
            artist: None,
            appears_on: Vec::new(),
            playlists: Vec::new(),
            more: more::More::default(),
            loading: false,
            error: None,
            session,
            io,
            task: None,
            request: None,
            filling: false,
            fill: None,
            filling_request: None,
            release_request: None,
            stopped: Stopped::default(),
            release: None,
            dossier: None,
            dossier_task: None,
            dossier_request: None,
            dossiers: HashMap::new(),
            failed: false,
            outside_failed: false,
            outside: None,
            source: None,
            outside_task: None,
            outside_request: None,
            outsides: HashMap::new(),
            linking: None,
        }
    }

    /// The provider's own profile of the open artist, once it has answered.
    pub fn dossier(&self) -> Option<&ArtistDossier> {
        self.dossier.as_deref()
    }

    /// The biography the page shows, with whom to credit for it: the profile's, unless it rests
    /// on a best guess and the artist's own service described them, since that service is sure
    /// who they are. The owner's correction is the profile's and so always wins.
    pub fn biography(&self) -> Option<&Attributed> {
        prefer(
            self.dossier
                .as_deref()
                .and_then(|dossier| dossier.biography.as_ref()),
            self.outside
                .as_deref()
                .and_then(|outside| outside.biography.as_ref()),
        )
    }

    /// The portrait the page shows, chosen as `biography` is.
    pub fn portrait(&self) -> Option<&Attributed> {
        prefer(
            self.dossier
                .as_deref()
                .and_then(|dossier| dossier.portrait.as_ref()),
            self.outside
                .as_deref()
                .and_then(|outside| outside.portrait.as_ref()),
        )
    }

    /// Where the open artist's public profile stands. A local artist, or one of a provider that
    /// keeps no profiles, is always settled.
    pub fn profile_check(&self, cx: &App) -> ProfileCheck {
        if self.dossier_request.is_some() || self.outside_request.is_some() {
            return ProfileCheck::Asking;
        }
        if self.failed || self.outside_failed {
            return ProfileCheck::Failed;
        }
        let profiled = self
            .id
            .as_ref()
            .is_some_and(|id| !id.is_local() && self.profiles(id, cx).is_some());
        match profiled && self.source.is_none() {
            true => ProfileCheck::Unlinked,
            false => ProfileCheck::Settled,
        }
    }

    /// Whether the listener may link the open artist to an artist of another service, which
    /// takes the profile the provider keeps of them and an owner's account.
    pub fn can_link(&self, cx: &App) -> bool {
        self.id.as_ref().is_some_and(|id| self.can_link_id(id, cx))
    }

    /// Whether a link the owner made is being saved.
    pub fn is_linking(&self) -> bool {
        self.linking.is_some()
    }

    pub fn artist(&self) -> Option<&Artist> {
        self.artist.as_deref()
    }

    /// The name the page goes by: the profile's, which carries the owner's correction, once it
    /// has arrived, and the name the overview opened on until then. Songs keep their own credit.
    pub fn title(&self) -> Option<&str> {
        let artist = self.artist.as_deref()?;
        Some(
            self.dossier
                .as_deref()
                .map(|dossier| dossier.name.trim())
                .filter(|name| !name.is_empty())
                .unwrap_or(&artist.name),
        )
    }

    /// The picture of the artist, however the page was opened: their portrait, chosen as
    /// `portrait` chooses it, else the cover of one of their songs.
    pub fn cover(&self) -> Option<&str> {
        let artist = self.artist.as_deref()?;
        self.portrait()
            .map(|portrait| portrait.value.as_str())
            .or(artist.cover_large.as_deref())
    }

    pub fn id(&self) -> Option<&ItemId> {
        self.id.as_ref()
    }

    /// The songs the page lists: the library's, and the artist's popular songs on their own
    /// service while the library has none of theirs to show.
    pub fn tracks(&self) -> &[Track] {
        let own = self
            .artist
            .as_ref()
            .map(|artist| artist.top_tracks.as_slice())
            .unwrap_or_default();
        match (own.is_empty(), self.outside.as_deref()) {
            (true, Some(outside)) => &outside.tracks,
            _ => own,
        }
    }

    pub fn albums(&self) -> &[Album] {
        self.artist
            .as_ref()
            .map(|artist| artist.albums.as_slice())
            .unwrap_or_default()
    }

    /// What the artist guests on, filled in behind the overview.
    pub fn appears_on(&self) -> &[Album] {
        &self.appears_on
    }

    /// Lists the artist made themselves, filled in behind the overview.
    pub fn playlists(&self) -> &[Playlist] {
        &self.playlists
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether the discography and the deeper popular tracks are still on their way, after
    /// the overview has already put the page up.
    pub fn is_filling(&self) -> bool {
        self.filling
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn open(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        if self.id.as_ref() == Some(id) && (self.loading || self.artist.is_some()) {
            return;
        }

        self.clear();
        self.id = Some(id.clone());

        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(id)) else {
            if id.is_local() {
                // No local library exists at all, so the page can never come.
                self.clear();
                cx.emit(ArtistDetailEvent::Gone(id.to_owned()));
            }
            cx.notify();
            return;
        };
        self.enrich(id, cx);
        self.ask_outside(id, false, cx);
        if let Some(artist) = catalog.peek_artist(id.as_str()) {
            self.artist = Some(artist);
            let id = id.to_owned();
            self.fill(&id, cx);
            cx.notify();
            return;
        }
        self.load(id.to_owned(), false, cx);
    }

    /// The profiles the provider of `id` keeps, when it keeps any.
    fn profiles(&self, id: &ItemId, cx: &App) -> Option<Arc<dyn ArtistProfiles>> {
        self.session
            .read(cx)
            .features_of(Shelf::of(id))
            .get::<dyn ArtistProfiles>()
    }

    /// Shows the kept profile of the artist at once and asks the provider for it when it keeps
    /// profiles and the kept one is old. The profile is asked for once: it carries the owner's
    /// corrections and the artist's links, while the public details come from the service the
    /// artist is linked to.
    fn enrich(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        let Some(profiles) = self.profiles(id, cx) else {
            return;
        };
        if self.dossier_request.is_some() {
            return;
        }
        if let Some((read, kept)) = self.dossiers.get(id) {
            self.dossier = Some(kept.clone());
            if !stale(*read) {
                return;
            }
            self.refresh_dossier(id.clone(), profiles, cx);
            return;
        }
        let Some(entry) = self.entry(cx, |scope| scope.profile(id)) else {
            self.ask_dossier(id.clone(), profiles, cx);
            return;
        };
        let read = self
            .io
            .spawn_blocking(move || entry.read::<ArtistDossier>());
        self.dossier_request = Some(read.abort_handle());
        let id = id.clone();
        self.dossier_task = Some(cx.spawn(async move |this, cx| {
            let kept = read.await.ok().flatten();
            this.update(cx, |this, cx| {
                if !this.answers(&id) {
                    return;
                }
                this.dossier_request = None;
                let Some((read, dossier)) = kept else {
                    this.ask_dossier(id, profiles, cx);
                    return;
                };
                let dossier = Arc::new(dossier);
                keep(&mut this.dossiers, id.clone(), read, dossier.clone());
                this.dossier = Some(dossier.clone());
                this.ask_outside(&id, false, cx);
                this.settle(&id, &dossier, cx);
                if stale(read) {
                    this.refresh_dossier(id, profiles, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Asks again for a kept profile that has grown old, while it stays on screen. Offline,
    /// nothing is asked until the network is back.
    fn refresh_dossier(
        &mut self,
        id: ItemId,
        profiles: Arc<dyn ArtistProfiles>,
        cx: &mut Context<Self>,
    ) {
        match Network::lost(cx) {
            true => self.stopped.dossier = true,
            false => self.ask_dossier(id, profiles, cx),
        }
    }

    /// Asks for the profile. A failed ask keeps whatever profile is already on screen.
    fn ask_dossier(
        &mut self,
        id: ItemId,
        profiles: Arc<dyn ArtistProfiles>,
        cx: &mut Context<Self>,
    ) {
        self.stop_dossier();
        self.failed = false;
        let entry = self.entry(cx, |scope| scope.profile(&id));
        let request = self.io.spawn({
            let id = id.clone();
            async move { profiles.artist_dossier(id.as_str()).await }
        });
        self.dossier_request = Some(request.abort_handle());
        self.dossier_task = Some(cx.spawn(async move |this, cx| {
            let answered = join(request).await;

            this.update(cx, |this, cx| {
                if !this.answers(&id) {
                    return;
                }
                this.dossier_request = None;
                match answered {
                    Ok(Some(dossier)) => {
                        let dossier = Arc::new(dossier);
                        let read = artist_cache::now();
                        keep(&mut this.dossiers, id.clone(), read, dossier.clone());
                        // Kept under the profile's own page too, so opening it there after a
                        // restart shows it at once.
                        let page = dossier.page.clone().filter(|page| *page != id);
                        let entries = [
                            entry,
                            page.and_then(|page| this.entry(cx, |scope| scope.profile(&page))),
                        ];
                        let kept = dossier.clone();
                        drop(this.io.spawn_blocking(move || {
                            for entry in entries.into_iter().flatten() {
                                entry.keep(read, &*kept);
                            }
                        }));
                        this.dossier = Some(dossier.clone());
                        this.ask_outside(&id, false, cx);
                        this.settle(&id, &dossier, cx);
                    }
                    // The provider says there is no profile, so a kept one is dropped rather
                    // than shown again after a restart.
                    Ok(None) => {
                        this.dossier = None;
                        this.dossiers.remove(&id);
                        if let Some(entry) = entry {
                            drop(this.io.spawn_blocking(move || entry.forget()));
                        }
                        // A source only the dropped profile named goes with it.
                        this.ask_outside(&id, false, cx);
                    }
                    Err(error) => {
                        log::warn!("artist: cannot read the artist's profile: {error:#}");
                        this.failed = true;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Asks for the open artist's profile and their page on their own service again at once,
    /// past the kept ones, after an ask failed. Nothing is asked while another ask is out or the
    /// network is gone.
    pub fn check_profile(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone().filter(|id| !id.is_local()) else {
            return;
        };
        let busy = self.dossier_request.is_some() || self.outside_request.is_some();
        if busy || self.artist.is_none() || Network::lost(cx) {
            return;
        }
        let Some(profiles) = self.profiles(&id, cx) else {
            return;
        };
        self.ask_dossier(id.clone(), profiles, cx);
        self.ask_outside(&id, true, cx);
        cx.notify();
    }

    /// Links the open artist to the artist of another service that `link` points at, as the
    /// owner decides it, and shows that service's page of them once saved. A short link is
    /// followed first. A link to no artist, or to a service without a public catalog, is turned
    /// down with a toast, and nothing is linked by name. The link is saved on the artist open
    /// when it was made, even when the page has moved on by the time a short link is followed.
    pub fn link_outside(&mut self, link: String, cx: &mut Context<Self>) {
        if self.linking.is_some() {
            return;
        }
        let Some(id) = self.id.clone().filter(|id| self.can_link_id(id, cx)) else {
            return;
        };
        let Some(dossier) = self.dossier.clone() else {
            return;
        };
        match self.session.read(cx).read_link(&link) {
            Some((service, Linked::Artist(artist))) => {
                self.save_link(id, dossier, service, artist, cx)
            }
            Some((service, Linked::Short)) => {
                let fetch = self.io.spawn(async move { link::follow(&link).await });
                self.linking = Some(cx.spawn(async move |this, cx| {
                    let followed = fetch.await.ok().flatten();
                    this.update(cx, |this, cx| {
                        this.linking = None;
                        let found = followed.and_then(|followed| {
                            let session = this.session.read(cx);
                            std::iter::once(followed.address.as_str())
                                .chain(link::addresses(&followed.page))
                                .find_map(|address| match session.read_link(address)? {
                                    (of, Linked::Artist(artist)) if of == service => Some(artist),
                                    _ => None,
                                })
                        });
                        match found {
                            Some(artist) => this.save_link(id, dossier, service, artist, cx),
                            None => {
                                Toasts::show(Outcome::Failed, "toast-artist-link-unreadable", cx)
                            }
                        }
                    })
                    .ok();
                }));
                cx.notify();
            }
            _ => Toasts::show(Outcome::Failed, "toast-artist-link-unreadable", cx),
        }
    }

    fn can_link_id(&self, id: &ItemId, cx: &App) -> bool {
        self.dossier.is_some() && self.profiles(id, cx).is_some_and(|p| p.links_outside())
    }

    /// Saves the owner's link of the artist opened as `id`, whose profile is `dossier`, to
    /// `artist` of `service`, then, while that artist is still open, asks for the profile again,
    /// which now names the link, and for that service's page of the artist.
    fn save_link(
        &mut self,
        id: ItemId,
        dossier: Arc<ArtistDossier>,
        service: &'static str,
        artist: String,
        cx: &mut Context<Self>,
    ) {
        let Some(profiles) = self.profiles(&id, cx) else {
            return;
        };
        let public = self
            .session
            .read(cx)
            .catalogs()
            .iter()
            .any(|(outside, _)| outside.kind == service);
        if !public {
            Toasts::show(Outcome::Failed, "toast-artist-link-unreadable", cx);
            return;
        }
        let source = OutsideArtist {
            service: service.to_owned(),
            id: artist,
        };
        let request = self.io.spawn({
            let profiles = profiles.clone();
            async move { profiles.link_outside(&dossier.id, &source).await }
        });
        self.linking = Some(cx.spawn(async move |this, cx| {
            let saved = join(request).await;
            this.update(cx, |this, cx| {
                this.linking = None;
                match saved {
                    Ok(()) => {
                        Toasts::show(Outcome::Done, "toast-artist-linked", cx);
                        this.dossiers.remove(&id);
                        let mut dropped = vec![this.entry(cx, |scope| scope.profile(&id))];
                        if this.answers(&id)
                            && let Some(old) = this.source.clone()
                        {
                            this.outsides.remove(&old);
                            dropped.push(this.entry(cx, |scope| scope.outside(&old)));
                        }
                        drop(this.io.spawn_blocking(move || {
                            dropped
                                .into_iter()
                                .flatten()
                                .for_each(|entry| entry.forget())
                        }));
                        if this.answers(&id) {
                            this.source = None;
                            this.outside = None;
                            this.stop_outside();
                            this.ask_dossier(id, profiles, cx);
                        }
                    }
                    Err(error) => {
                        log::warn!("artist: cannot link the artist: {error:#}");
                        Toasts::show(Outcome::Failed, "toast-artist-link-failed", cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Drops the page and fetches it again from the provider, past the catalog cache, so it
    /// shows its loading state until the new overview lands.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        self.clear();
        self.dossiers.remove(&id);
        self.id = Some(id.clone());
        if let Some(profiles) = self.profiles(&id, cx) {
            self.ask_dossier(id.clone(), profiles, cx);
        }
        self.ask_outside(&id, true, cx);
        self.load(id, true, cx);
    }

    /// Fetches the artist again once the countdown of their upcoming release has ended, so the
    /// release joins the discography. The page keeps what it shows until the new overview and
    /// discography have both landed, and never goes back to its loading state.
    pub fn reload_released(&mut self, cx: &mut Context<Self>) {
        let Some(artist) = self.artist.as_mut().filter(|artist| {
            artist
                .upcoming_release
                .as_ref()
                .is_some_and(|release| album_release_ended(Some(release.release_at)))
        }) else {
            return;
        };
        Arc::make_mut(artist).upcoming_release = None;
        cx.notify();
        let Some(id) = self.id.clone() else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&id)) else {
            return;
        };
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                catalog.invalidate_artist(id.as_str()).await;
                let artist = catalog.artist(id.as_str()).await?;
                // Nobody reads the batches, since the page swaps in only the finished discography.
                let (preview, _) = tokio::sync::mpsc::channel(1);
                let catalogue = catalog
                    .artist_catalogue(id.as_str(), &artist.top_tracks, preview)
                    .await;
                anyhow::Ok((artist, catalogue))
            }
        });
        self.release_request = Some(request.abort_handle());
        self.release = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                if !this.answers(&id) {
                    return;
                }
                match loaded {
                    Ok((artist, catalogue)) => {
                        this.artist = Some(artist);
                        match catalogue {
                            Ok(catalogue) => this.absorb(&catalogue),
                            Err(error) => log::warn!("artist: cannot fill the page: {error:#}"),
                        }
                        // The new overview replaced the releases read past the old one.
                        if let Some(id) = this.id.clone() {
                            this.open_releases(&id, cx);
                        }
                    }
                    Err(error) => log::warn!("artist: cannot reload a release: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Fetches the artist's overview and fills the rest of the page once it lands. A `fresh`
    /// load drops the cached artist first, so the provider is asked again.
    fn load(&mut self, id: ItemId, fresh: bool, cx: &mut Context<Self>) {
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(&id)) else {
            cx.notify();
            return;
        };

        self.loading = true;
        cx.notify();

        let local = id
            .is_local()
            .then(|| self.session.read(cx).local_client())
            .flatten();
        let request = self.io.spawn({
            let id = id.clone();
            async move {
                if let Some(client) = local
                    && !client
                        .all_artists()
                        .await?
                        .iter()
                        .any(|artist| artist.id == id)
                {
                    return Ok(None);
                }
                if fresh {
                    catalog.invalidate_artist(id.as_str()).await;
                }
                catalog.artist(id.as_str()).await.map(Some)
            }
        });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;

            this.update(cx, |this, cx| {
                if !this.answers(&id) {
                    return;
                }

                this.loading = false;
                this.request = None;
                match crate::settled(loaded, cx) {
                    Ok(Some(artist)) => {
                        this.artist = Some(artist);
                        this.fill(&id, cx);
                    }
                    Ok(None) => {
                        this.clear();
                        cx.emit(ArtistDetailEvent::Gone(id));
                    }
                    Err(reason) => this.error = Some(reason),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Asks the provider for the rest of the page once its overview is up: the whole
    /// discography and the popular tracks only the discography can rank. A provider that
    /// answers everything in `artist` has nothing to add here and the page stays as it is.
    fn fill(&mut self, id: &ItemId, cx: &mut Context<Self>) {
        let Some(artist) = self.artist.clone() else {
            return;
        };
        let Some(catalog) = self.session.read(cx).catalog(Shelf::of(id)) else {
            return;
        };
        if let Some(catalogue) = catalog.peek_artist_catalogue(id.as_str()) {
            self.absorb(&catalogue);
            self.open_releases(id, cx);
            return;
        }

        self.filling = true;
        let id = id.to_owned();
        let (preview, mut batches) = tokio::sync::mpsc::channel(1);
        let request = self.io.spawn({
            let id = id.clone();
            let known = artist.top_tracks.clone();
            async move { catalog.artist_catalogue(id.as_str(), &known, preview).await }
        });
        self.filling_request = Some(request.abort_handle());
        self.fill = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                if this
                    .update(cx, |this, cx| {
                        if this.id.as_ref() == Some(&id) {
                            this.absorb(&batch);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let filled = join(request).await;

            this.update(cx, |this, cx| {
                if !this.answers(&id) {
                    return;
                }

                this.filling = false;
                this.filling_request = None;
                match filled {
                    Ok(catalogue) => {
                        this.absorb(&catalogue);
                        this.open_releases(&id, cx);
                    }
                    Err(error) => {
                        log::warn!("artist: cannot fill the page: {error:#}");
                        // the releases past the overview are read apart, so they still open
                        this.open_releases(&id, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts the catalogue over the overview. Every list replaces what the overview carried,
    /// and an empty one leaves that part of the page alone.
    fn absorb(&mut self, catalogue: &ArtistCatalogue) {
        let Some(artist) = self.artist.as_mut() else {
            return;
        };
        if catalogue.is_empty() {
            return;
        }
        let artist = Arc::make_mut(artist);
        if !catalogue.albums.is_empty() {
            artist.albums = catalogue.albums.clone();
        }
        if !catalogue.top_tracks.is_empty() {
            artist.top_tracks = catalogue.top_tracks.clone();
        }
        if !catalogue.appears_on.is_empty() {
            self.appears_on = catalogue.appears_on.clone();
        }
        if !catalogue.playlists.is_empty() {
            self.playlists = catalogue.playlists.clone();
        }
    }

    /// Asks the outside service the artist is linked to for the artist's own page, through the
    /// service's public catalog with no account: by the credit's own id for an artist of a song
    /// of that service, else by a link the profile made for sure, so the page is the same
    /// however it was opened. A page read before shows at once and is asked again only once
    /// old, or when `fresh`. Nothing is asked for a credit that carried only a name, for a
    /// service without a public catalog, offline, or when the listener keeps outside catalogs
    /// off. A failed ask leaves what is shown. When the artist is now linked elsewhere, or no
    /// longer linked, the page and any ask for the old service's artist are dropped first.
    fn ask_outside(&mut self, id: &ItemId, fresh: bool, cx: &mut Context<Self>) {
        let profiles = self.profiles(id, cx);
        let source = profiles
            .as_ref()
            .and_then(|profiles| profiles.outside_source(id))
            .or_else(|| {
                self.dossier
                    .as_deref()
                    .and_then(|dossier| dossier.sources.first().cloned())
            });
        if self.source != source {
            self.stop_outside();
            self.outside = None;
            self.outside_failed = false;
            self.source = source.clone();
        } else if self.outside_request.is_some() {
            return;
        }
        let Some(source) = source else {
            return;
        };
        if !fresh && self.outside.is_some() {
            return;
        }
        {
            let session = self.session.read(cx);
            let public = session
                .catalogs()
                .iter()
                .any(|(outside, _)| outside.kind == source.service);
            if !public
                || session.local_only()
                || session.provider_kind() == Some(source.service.as_str())
            {
                return;
            }
        }
        if let Some((read, kept)) = self.outsides.get(&source) {
            self.outside = Some(kept.clone());
            if fresh || stale(*read) {
                self.fetch_outside(id.clone(), source, profiles, cx);
            }
            return;
        }
        let Some(entry) = self
            .entry(cx, |scope| scope.outside(&source))
            .filter(|_| !fresh)
        else {
            self.fetch_outside(id.clone(), source, profiles, cx);
            return;
        };
        let read = self.io.spawn_blocking(move || entry.read::<OutsidePage>());
        self.outside_request = Some(read.abort_handle());
        let id = id.clone();
        self.outside_task = Some(cx.spawn(async move |this, cx| {
            let kept = read.await.ok().flatten();
            this.update(cx, |this, cx| {
                if !this.answers(&id) || this.source.as_ref() != Some(&source) {
                    return;
                }
                this.outside_request = None;
                if let Some((read, page)) = kept {
                    let page = Arc::new(page);
                    keep(&mut this.outsides, source.clone(), read, page.clone());
                    this.outside = Some(page);
                    if !stale(read) {
                        cx.notify();
                        return;
                    }
                }
                this.fetch_outside(id, source, profiles, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Asks the outside service for the artist's own page, keeping what is shown until it
    /// answers. Nothing is asked offline or when the listener keeps outside catalogs off.
    fn fetch_outside(
        &mut self,
        id: ItemId,
        source: OutsideArtist,
        profiles: Option<Arc<dyn ArtistProfiles>>,
        cx: &mut Context<Self>,
    ) {
        let Some((outside, catalog)) = self
            .session
            .read(cx)
            .catalogs()
            .into_iter()
            .find(|(outside, _)| outside.kind == source.service)
        else {
            return;
        };
        if !Musicat::global(cx).settings.read(cx).outside_search() || Network::lost(cx) {
            self.stopped.outside = true;
            return;
        }
        self.outside_failed = false;
        let entry = self.entry(cx, |scope| scope.outside(&source));
        let request = self.io.spawn({
            let artist = source.id.clone();
            async move { catalog.artist(&artist).await }
        });
        self.outside_request = Some(request.abort_handle());
        self.outside_task = Some(cx.spawn(async move |this, cx| {
            let answered = join(request).await;

            this.update(cx, |this, cx| {
                if !this.answers(&id) || this.source.as_ref() != Some(&source) {
                    return;
                }
                this.outside_request = None;
                match answered {
                    Ok(artist) => {
                        let told = |value: Option<String>| {
                            value
                                .filter(|value| !value.trim().is_empty())
                                .map(|value| Attributed {
                                    value,
                                    source: outside.name.to_owned(),
                                    ..Attributed::default()
                                })
                        };
                        // The text keeps the credit its provider gives apart from it, such as
                        // the Wikipedia article and licence YouTube Music names.
                        let credit = artist.biography_credit;
                        let page = Arc::new(OutsidePage {
                            biography: told(artist.biography).map(|told| match credit {
                                Some(credit) => Attributed {
                                    value: told.value,
                                    ..credit
                                },
                                None => told,
                            }),
                            portrait: told(artist.cover_large),
                            tracks: artist
                                .top_tracks
                                .into_iter()
                                .filter_map(|track| {
                                    outside_song(outside.kind, track, profiles.as_deref())
                                })
                                .collect(),
                        });
                        let read = artist_cache::now();
                        keep(&mut this.outsides, source, read, page.clone());
                        if let Some(entry) = entry {
                            let page = page.clone();
                            drop(this.io.spawn_blocking(move || entry.keep(read, &*page)));
                        }
                        this.outside = Some(page);
                    }
                    Err(error) => {
                        log::warn!("artist: cannot read the artist's own page: {error:#}");
                        this.outside_failed = true;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Moves a page opened as another service's artist over to the artist's own page once the
    /// profile names it, keeping what is shown and every ask still out, so the route and what
    /// the page is pinned or followed as are the same however the artist was opened.
    fn settle(&mut self, id: &ItemId, dossier: &Arc<ArtistDossier>, cx: &mut Context<Self>) {
        let Some(page) = dossier.page.clone().filter(|page| page != id) else {
            return;
        };
        if self.id.as_ref() != Some(id) || self.opened_as.is_some() {
            return;
        }
        let read = self
            .dossiers
            .get(id)
            .map_or_else(artist_cache::now, |(read, _)| *read);
        self.dossiers.insert(page.clone(), (read, dossier.clone()));
        self.opened_as = Some(id.clone());
        self.id = Some(page.clone());
        cx.emit(ArtistDetailEvent::Moved {
            from: id.clone(),
            to: page,
        });
    }

    /// The account kept pages are filed under now, once the session knows it.
    fn current_scope(&self, cx: &App) -> Option<Scope> {
        let session = self.session.read(cx);
        Some(Scope::of(session.provider_slug()?, session.account_id()?))
    }

    /// Where `at` keeps an entry for the signed-in account. Nothing is kept before the account
    /// is known. The session drops the account's pages when it signs out.
    fn entry(&self, cx: &App, at: impl FnOnce(&Scope) -> Entry) -> Option<Entry> {
        self.current_scope(cx).map(|scope| at(&scope))
    }

    /// Whether an answer asked for as `id` is still the open page's.
    fn answers(&self, id: &ItemId) -> bool {
        self.id.as_ref() == Some(id) || self.opened_as.as_ref() == Some(id)
    }

    /// Stops an ask for the artist's own page on their outside service.
    fn stop_outside(&mut self) {
        self.outside_task = None;
        if let Some(request) = self.outside_request.take() {
            request.abort();
        }
    }

    /// Stops a profile ask that is waiting or out, along with the rounds it would ask again.
    fn stop_dossier(&mut self) {
        self.dossier_task = None;
        if let Some(request) = self.dossier_request.take() {
            request.abort();
        }
    }

    /// Stops every ask a streaming page still has out, the overview, its discography, a
    /// release reload and the profile, and keeps whatever already landed on screen. A local
    /// page reads no network and keeps loading.
    fn stop_streaming(&mut self) {
        if self.id.as_ref().is_none_or(ItemId::is_local) {
            self.stop_dossier();
            return;
        }
        self.stopped = Stopped {
            fill: self.stopped.fill || self.filling,
            dossier: self.stopped.dossier || self.dossier_task.is_some(),
            outside: self.stopped.outside || self.outside_request.is_some(),
        };
        self.stop_outside();
        self.stop_dossier();
        self.stop_releases();
        self.task = None;
        self.fill = None;
        self.release = None;
        for request in [
            self.request.take(),
            self.filling_request.take(),
            self.release_request.take(),
        ]
        .into_iter()
        .flatten()
        {
            request.abort();
        }
        self.loading = false;
        self.filling = false;
    }

    /// Asks again for what going offline cut short on a streaming page: the whole page when its
    /// overview never landed, otherwise only its discography or profile, keeping what is shown.
    fn resume(&mut self, cx: &mut Context<Self>) {
        let stopped = std::mem::take(&mut self.stopped);
        let Some(id) = self.id.clone().filter(|id| !id.is_local()) else {
            return;
        };
        if self.artist.is_none() {
            if !self.loading {
                self.open(&id, cx);
            }
            return;
        }
        if stopped.fill {
            self.fill(&id, cx);
        }
        if stopped.dossier {
            self.enrich(&id, cx);
        }
        if stopped.outside {
            self.ask_outside(&id, false, cx);
        }
        self.resume_releases(cx);
        cx.notify();
    }

    fn clear(&mut self) {
        self.task = None;
        self.fill = None;
        self.release = None;
        self.dossier_task = None;
        self.dossier = None;
        self.failed = false;
        self.outside_failed = false;
        self.outside = None;
        self.source = None;
        self.stop_outside();
        for request in [
            self.request.take(),
            self.filling_request.take(),
            self.release_request.take(),
            self.dossier_request.take(),
        ]
        .into_iter()
        .flatten()
        {
            request.abort();
        }
        self.id = None;
        self.opened_as = None;
        self.artist = None;
        self.appears_on.clear();
        self.playlists.clear();
        self.clear_releases();
        self.loading = false;
        self.filling = false;
        self.stopped = Stopped::default();
        self.error = None;
    }
}

/// The piece a page shows: the owner's correction, else what the service the artist is linked
/// to says, else what the profile kept from its earlier sources.
fn prefer<'a>(
    profile: Option<&'a Attributed>,
    told: Option<&'a Attributed>,
) -> Option<&'a Attributed> {
    match (profile, told) {
        (Some(profile), _) if profile.owner => Some(profile),
        (profile, told) => told.or(profile),
    }
}

/// Whether something read at `read`, in unix seconds, is old enough to ask for again.
fn stale(read: i64) -> bool {
    artist_cache::now().saturating_sub(read) >= FRESH_SECS
}

/// Keeps `value` under `key` with the time it was read, making room by dropping the one read
/// longest ago once `DOSSIERS_KEPT` are kept.
fn keep<K: Clone + Eq + std::hash::Hash, V>(
    kept: &mut HashMap<K, (i64, V)>,
    key: K,
    read: i64,
    value: V,
) {
    if kept.len() >= DOSSIERS_KEPT
        && !kept.contains_key(&key)
        && let Some(oldest) = kept
            .iter()
            .min_by_key(|(_, (read, _))| *read)
            .map(|(key, _)| key.clone())
    {
        kept.remove(&oldest);
    }
    kept.insert(key, (read, value));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's correction always wins, the linked service comes next, and what the profile
    /// kept from earlier sources only fills a gap the service leaves.
    #[test]
    fn the_owner_then_the_linked_service_then_kept_facts() {
        let piece = |source: &str, owner| Attributed {
            value: source.to_owned(),
            source: source.to_owned(),
            owner,
            ..Attributed::default()
        };
        let owner = piece("Musicat", true);
        let kept = piece("Wikipedia", false);
        let told = piece("YouTube Music", false);
        assert_eq!(prefer(Some(&owner), Some(&told)), Some(&owner));
        assert_eq!(prefer(Some(&kept), Some(&told)), Some(&told));
        assert_eq!(prefer(Some(&kept), None), Some(&kept));
        assert_eq!(prefer(None, Some(&told)), Some(&told));
    }
}
