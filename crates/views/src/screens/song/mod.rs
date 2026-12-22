mod chips;
mod comments;
mod credits;
mod description;
mod fans;
mod fine_print;
mod place;
mod rail;
mod waveform;
mod yours;

use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, MouseDownEvent, Pixels,
    Point, Render, SharedString, WeakEntity, Window, div, relative, rems,
};
use i18n::t;
use input::ShowComments;
use music::features::{ArtistBios, Radio};
use music::{ArtistProfile, Lyrics, Track, TrackId};
use router::Destination;
use state::{
    LyricsState, Musicat, Origin, Outcome, Peek, Playback, Shelf, SongDetail, SongPageChanged,
    Spot, Toasts,
};
use ui::{
    ActiveTheme as _, Button, Card, InlineLink, InlineLinks, Menu, MenuItem, Picker, Popovers,
    Popup, Room, Scrollbar, clock,
};

use self::chips::Chips;
use self::comments::CommentsPreview;
use self::credits::Credits;
use self::description::Description;
use self::fans::FansBoard;
use self::fine_print::FinePrint;
use self::place::Place;
use self::rail::Rail;
use self::waveform::Waveform;
use self::yours::Yours;
use crate::chrome::{Chrome, SidebarRight};
use crate::shared::about::{AboutArtist, about_modal};
use crate::shared::ahead::rest;
use crate::shared::artist_links::ArtistLinks as _;
use crate::shared::cover_viewer::CoverViewer;
use crate::shared::format;
use crate::shared::hero::{
    ACTION_GAP, HeroMetaStrip, HeroPlayButton, PageHero, copyright_notice, release_date_label,
};
use crate::shared::menus::ItemMenu;
use crate::shared::page::Page;
use crate::shared::picks::{Picks, Shape};
use crate::shared::pins::Pinned as _;
use crate::shared::shelved::{Shelved, routed};
use crate::shared::stage::Stage;
use crate::shared::tracks::{PlaybackStatus, playback_status};
use crate::shared::trouble;

/// How much of the page's width the narrower column takes, beside the one that leads.
const SIDE: f32 = 0.36;
/// The gap between the page's two columns and between its sections, in rems.
const GUTTER: f32 = 2.5;
/// How many rows stand in for the page's lists while it loads.
const PENDING_ROWS: usize = 5;
/// How many rows a column of the songs like this one holds, fewer than a deck's usual five so
/// the section does not outweigh the page.
const SIMILAR_ROWS: usize = 3;
/// The icon of showing a local song's file in its folder.
const REVEAL_ICON: &str = "icons/folder-open.svg";
/// The icon of copying a song's lyrics.
const COPY_ICON: &str = "icons/copy.svg";

/// A song's own page. Under the hero one column leads with the album the song is on and the
/// songs like it, and a narrower one beside it names who made it and what the listener has to
/// do with it. A section shows only when the provider gave something for it, and the facts few
/// listeners look for close the page as small print.
pub(crate) struct SongView {
    /// Redraw the page only for playback changes that its controls can show.
    playback_status: PlaybackStatus,
    detail: Entity<SongDetail>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    about_bar: Entity<Scrollbar>,
    about_open: bool,
    track_menu: ItemMenu,
    /// The song whose menu is open, and where the pointer asked for it.
    context_menu: Option<(Menued, Point<Pixels>)>,
    /// Which page of the songs like this one shows.
    similar_page: usize,
    /// How often the history holds the open song and when last, kept so the history is not
    /// searched every frame.
    plays: Option<(usize, i64)>,
    popovers: Popovers,
    cover_viewer: Entity<CoverViewer>,
    /// The songs of the open song's album, kept so the list of them is not copied every frame.
    album: Rc<Vec<Track>>,
    /// How loud the song is along its length, where its provider draws that, under the hero.
    waveform: Entity<Waveform>,
    me: WeakEntity<Self>,
}

impl SongView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    fn language_label(code: &str) -> SharedString {
        match code {
            "ar" => t!("language-ar"),
            "de" => t!("language-de"),
            "en" => t!("language-en"),
            "es" => t!("language-es"),
            "fr" => t!("language-fr"),
            "hi" => t!("language-hi"),
            "it" => t!("language-it"),
            "ja" => t!("language-ja"),
            "ko" => t!("language-ko"),
            "pt" => t!("language-pt"),
            "ru" => t!("language-ru"),
            "tr" => t!("language-tr"),
            "uk" => t!("language-uk"),
            "zh" => t!("language-zh"),
            "zxx" => t!("language-zxx"),
            _ => SharedString::from(code.to_owned()),
        }
    }

    pub(crate) fn new(
        detail: Entity<SongDetail>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&detail, |this, detail, _: &SongPageChanged, cx| {
            this.scrollbar
                .read(cx)
                .scroll()
                .set_offset(gpui::Point::default());
            this.about_open = false;
            this.context_menu = None;
            // the More menu is drawn from whichever song the page shows, so one left open would
            // offer the next song's actions under the last one's
            this.popovers.close();
            this.similar_page = 0;
            this.count_plays(cx);
            this.album = Rc::new(
                detail
                    .read(cx)
                    .album()
                    .map(|album| album.tracks.clone())
                    .unwrap_or_default(),
            );
        })
        .detach();
        cx.observe(&detail, |this, _, cx| {
            // a menu whose song left its place, as when the songs like this one are read again
            // under new choices, closes rather than open on the song that took that place
            if this.context_menu.is_some() && this.menu_track(cx).is_none() {
                this.context_menu = None;
            }
            cx.notify();
        })
        .detach();
        let current_playback = playback_status(&playback, cx);
        cx.observe(&playback, |this, playback, cx| {
            if this.playback_status.changed(&playback, cx) {
                cx.notify();
            }
        })
        .detach();
        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        let downloads = Musicat::global(cx).downloads.clone();
        cx.observe(&downloads, |_, _, cx| cx.notify()).detach();
        let history = Musicat::global(cx).history.clone();
        cx.observe(&history, |this, _, cx| {
            this.count_plays(cx);
            cx.notify();
        })
        .detach();
        let settings = Musicat::global(cx).settings.clone();
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        // the button that opens every comment shows only while their panel is closed
        let comments = Musicat::global(cx).comments.clone();
        cx.observe(&comments, |_, _, cx| cx.notify()).detach();
        let waveform = cx.new(|cx| Waveform::new(detail.clone(), playback.clone(), cx));
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let me = cx.entity_id();
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(me));
        let cover_viewer = cx.new(CoverViewer::new);
        // The hero cover hides while the viewer shows it, until the cover lands back on it.
        cx.observe(&cover_viewer, |_, _, cx| cx.notify()).detach();

        Self {
            playback_status: current_playback,
            detail,
            playback,
            scrollbar: cx.new(|_| Scrollbar::new(gpui::ScrollHandle::new()).watching(me)),
            about_bar: cx.new(|_| Scrollbar::new(gpui::ScrollHandle::new()).watching(me)),
            about_open: false,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            context_menu: None,
            similar_page: 0,
            plays: None,
            popovers: Popovers::default(),
            cover_viewer,
            album: Rc::default(),
            waveform,
            me: cx.weak_entity(),
        }
    }

    /// Counts the open song's plays in the history again.
    fn count_plays(&mut self, cx: &mut Context<Self>) {
        self.plays = self
            .detail
            .read(cx)
            .id()
            .and_then(|id| Musicat::global(cx).history.read(cx).plays_of(id));
    }

    /// The cover the hero shows for `track`: its album's large cover, or for a local track its
    /// own embedded art first.
    fn cover(&self, track: &Track, cx: &App) -> Option<String> {
        let album_cover = self
            .detail
            .read(cx)
            .album()
            .and_then(|album| album.album.cover_large.clone());
        // A local track's own embedded art is already full size and can differ from its album's,
        // which is only the first track's art, so it wins over the album's.
        let local = track.id.as_ref().is_some_and(music::TrackId::is_local)
            || track
                .cover
                .as_ref()
                .is_some_and(|url| url.starts_with("file://"));
        match local {
            true => track.cover.as_deref().map(str::to_owned).or(album_cover),
            false => album_cover.or_else(|| track.cover.as_deref().map(str::to_owned)),
        }
    }

    /// Opens the song's `large` cover in the viewer.
    fn open_cover_viewer(
        &mut self,
        owner: Option<Shelved>,
        title: SharedString,
        large: String,
        cx: &mut Context<Self>,
    ) {
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.open(owner, title, large, false, cx);
        });
    }

    /// The song's hero: who it is by, the album it is on, when it came out, how long it runs
    /// and how often it was streamed, over `actions`, its row of buttons.
    fn hero(&self, track: &Track, actions: Div, cx: &Context<Self>) -> PageHero {
        let theme = *cx.theme();
        let cover = self.cover(track, cx);

        // the header's links are stops for Tab, as the player bar's are
        let mut meta = HeroMetaStrip::new().item(
            InlineLinks::artists(
                "song-artists",
                &track.artist_refs,
                track.artists.clone(),
                theme.muted_foreground,
            )
            .reachable(cx),
        );
        if let Some(album) = self.album_link(track, cx) {
            meta = meta.item(album);
        }
        if let Some(release) = self.release_label(track, cx) {
            meta = meta.text(release);
        }
        meta = meta.text(clock(track.duration));
        if let Some(streams) = self.detail.read(cx).playcount() {
            let shown = format::count(streams);
            meta = meta.text(t!(
                "song-streams-count",
                count = streams,
                shown = shown.as_ref()
            ));
        }

        let pin = track.pin().map(|pin| pin.cover(cover.clone()));
        let view = self.me.clone();
        let view_cover = cover.clone().map(|cover| {
            let view = self.me.clone();
            let owner = track.id.as_ref().and_then(Shelved::track);
            let title = SharedString::from(track.name.clone());
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    this.open_cover_viewer(owner.clone(), title.clone(), cover.clone(), cx);
                })
                .ok();
            }
        });

        PageHero::new("song-hero", track.name.clone())
            .pin(pin)
            .when(cover.is_some() && Stage::shown(cx), PageHero::shadowed)
            .cover(cover)
            .cover_away(self.cover_viewer.read(cx).is_open())
            .when_some(view_cover, |hero, on_cover| hero.on_cover_click(on_cover))
            .eyebrow(t!("song-eyebrow"))
            .meta(meta)
            .action(actions)
            .explicit(track.explicit)
            .drag_start(move |event, window, cx| {
                window.prevent_default();
                view.update(cx, |this, cx| this.open_menu(Menued::Song, event, cx))
                    .ok();
            })
    }

    /// The hero's row of buttons, which play the song, start its station, show a local song's
    /// file and copy its lyrics, then More, which opens the song's menu. The buttons the row has
    /// no room for leave it for that menu, the station first since the menu offers it already.
    /// Play and More always show.
    fn actions(&self, track: &Track, window: &Window, cx: &Context<Self>) -> Div {
        let gap = ACTION_GAP.to_pixels(window.rem_size());
        let play = HeroPlayButton::new("play-song", vec![track.clone()], self.playback.clone());

        let taken = play.width(window, cx)
            + gap
            + Button::width(std::iter::empty::<SharedString>(), window, cx);
        let width = Page::content_width(window, cx.theme().metrics.inset * 2., cx);
        let mut spare = PageHero::room(width, window, cx) - taken;
        let mut fits = |button: Option<Button>| {
            let button = button?;
            let wide = button.measure(window, cx) + gap;
            (wide <= spare).then(|| {
                spare -= wide;
                button
            })
        };
        let lyrics = Musicat::global(cx).settings.read(cx).lyrics_enabled();
        let radio = fits(self.radio_button(track, cx));
        let reveal = fits(Self::reveal_button(track));
        let copy = fits(lyrics.then(|| self.copy_lyrics_button(cx)));
        let overflow = Picker::icon("song-overflow", &self.popovers, "icons/ellipsis.svg")
            .tooltip("common-more")
            .large()
            .left()
            .menu(self.overflow(track, reveal.is_none(), lyrics && copy.is_none(), cx));

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(ACTION_GAP)
            .child(play)
            .children(radio)
            .children(reveal)
            .children(copy)
            .child(overflow)
    }

    /// The song's album on the hero's meta line, linked to its page when the provider names one.
    /// `None` for a song on no album.
    fn album_link(&self, track: &Track, cx: &Context<Self>) -> Option<InlineLinks> {
        let album_name = self
            .detail
            .read(cx)
            .album()
            .map(|detail| detail.album.name.as_str());
        let (name, id) = album_link_info(album_name, track).or_else(|| {
            let id = track.album_id.as_ref()?;
            Some((t!("song-view-album").to_string(), Some(id.text().into())))
        })?;
        let link = InlineLink::new(name.clone(), id);
        Some(
            InlineLinks::new("song-album", [link], name, cx.theme().muted_foreground)
                .on_click(|id, cx| router::navigate(Destination::Album(id), cx))
                .on_rest(|id, resting, cx| rest(Peek::Album(routed(&id)), Spot::Link, resting, cx))
                .reachable(cx),
        )
    }

    /// What the song's album is called, as the album itself says once it has been read.
    fn album_name(&self, track: &Track, cx: &Context<Self>) -> Option<SharedString> {
        let name = match self.detail.read(cx).album() {
            Some(detail) => detail.album.name.trim(),
            None => track.album.trim(),
        };
        (!name.is_empty()).then(|| SharedString::from(name.to_owned()))
    }

    /// The menu behind the hero's More button: the song's own, then what only its page offers.
    /// `revealing` adds showing a local song's file and `copying` copying its lyrics, for when
    /// their buttons left the row.
    fn overflow(&self, track: &Track, revealing: bool, copying: bool, cx: &Context<Self>) -> Menu {
        let menu = self.track_menu.for_track(track, cx);
        let reveal = local_reveal_path(track).filter(|_| revealing).map(|path| {
            let path = path.to_owned();
            MenuItem::new("song-reveal", t!("song-show-in-folder"))
                .icon(REVEAL_ICON)
                .on_click(move |_, _, cx| cx.reveal_path(&path))
        });
        let copy = copying.then(|| self.copy_lyrics_item(cx));
        if reveal.is_none() && copy.is_none() {
            return menu;
        }
        menu.item(MenuItem::separator("song-page-actions"))
            .items(reveal)
            .items(copy)
    }

    /// The button that copies the song's lyrics, greyed while they are still being found.
    fn copy_lyrics_button(&self, cx: &Context<Self>) -> Button {
        let detail = self.detail.clone();
        let loading = detail.read(cx).lyrics_loading();
        Button::new("copy-song-lyrics")
            .reachable()
            .icon(COPY_ICON)
            .label(match loading {
                true => t!("lyrics-loading"),
                false => t!("lyrics-copy"),
            })
            .outline()
            .disabled(loading)
            .on_click(move |_, _, cx| find_and_copy_lyrics(&detail, cx))
    }

    /// The menu's line that copies the song's lyrics, for when its button left the row.
    fn copy_lyrics_item(&self, cx: &Context<Self>) -> MenuItem {
        let detail = self.detail.clone();
        let loading = detail.read(cx).lyrics_loading();
        let copy = MenuItem::new(
            "song-copy-lyrics",
            match loading {
                true => t!("lyrics-loading"),
                false => t!("lyrics-copy"),
            },
        )
        .icon(COPY_ICON)
        .on_click(move |_, _, cx| find_and_copy_lyrics(&detail, cx));
        match loading {
            true => copy.disabled(),
            false => copy,
        }
    }

    /// The button that shows a local song's file in the system's file manager. `None` for a song
    /// that is not a file on disk.
    fn reveal_button(track: &Track) -> Option<Button> {
        let path = local_reveal_path(track)?.to_owned();
        Some(
            Button::new("song-reveal")
                .reachable()
                .outline()
                .icon(REVEAL_ICON)
                .label(t!("song-show-in-folder"))
                .on_click(move |_, _, cx| cx.reveal_path(&path)),
        )
    }

    /// The button that plays the provider's station of the song, where it seeds one and the
    /// song itself can be played.
    fn radio_button(&self, track: &Track, cx: &Context<Self>) -> Option<Button> {
        let id = track.id.as_ref().filter(|_| track.playable)?;
        let session = Musicat::global(cx).session.read(cx);
        let shelf = session.catalog_shelf(id)?;
        if !session.features_of(shelf).has::<dyn Radio>() {
            return None;
        }
        let playback = self.playback.clone();
        let seed = track.clone();
        Some(
            Button::new("song-radio")
                .reachable()
                .outline()
                .icon("icons/radio.svg")
                .tooltip("menu-start-radio")
                .on_click(move |_, _, cx| {
                    playback.update(cx, |playback, cx| playback.play_radio(&seed, cx));
                }),
        )
    }

    /// The song the open menu is for, while it still stands where it was asked for.
    fn menu_track(&self, cx: &App) -> Option<Track> {
        let (song, _) = self.context_menu.as_ref()?;
        let detail = self.detail.read(cx);
        match song {
            Menued::Song => detail.track(),
            Menued::Album(place) => place.find(&self.album),
            Menued::Similar(place) => place.find(detail.similar()),
        }
        .cloned()
    }

    fn menu(&self, cx: &mut Context<Self>) -> Option<Popup> {
        let (_, position) = self.context_menu.as_ref()?;
        let position = *position;
        let track = self.menu_track(cx)?;

        Some(
            Popup::new(position, self.track_menu.for_track(&track, cx)).on_close(cx.listener(
                |this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                },
            )),
        )
    }

    /// Formats the track date, using the album date when it supplies compatible detail.
    fn release_label(&self, track: &Track, cx: &Context<Self>) -> Option<SharedString> {
        let album = self
            .detail
            .read(cx)
            .album()
            .and_then(|detail| detail.album.release_date);
        track.release_date_with(album).map(release_date_label)
    }

    /// Where the song stands on its album, or `None` for a song that came out alone or whose
    /// album does not list it.
    fn place(&self, track: &Track, cx: &Context<Self>) -> Option<Place> {
        if self.album.len() < 2 {
            return None;
        }
        let album = track.album_id.clone()?;
        let name = self.album_name(track, cx)?;
        let id = track.id.as_ref()?;
        let at = self
            .album
            .iter()
            .position(|listed| listed.id.as_ref() == Some(id))?;
        let view = self.me.clone();
        let listed = self.album.clone();
        Some(
            Place::new(self.album.clone(), at, album, name, self.playback.clone()).on_context_menu(
                move |place, event, _, cx| {
                    let song = Menued::Album(Bound::at(&listed, place));
                    view.update(cx, |this, cx| this.open_menu(song, event, cx))
                        .ok();
                },
            ),
        )
    }

    /// The songs the provider's radio plays after this one, a deck `width` wide that plays as
    /// that station does. `None` where the provider seeds no radio or found nothing to play.
    fn similar(&self, track: &Track, width: Pixels, cx: &Context<Self>) -> Option<Picks> {
        let detail = self.detail.read(cx);
        let tracks = detail.similar().clone();
        let loading = detail.similar_loading();
        if tracks.is_empty() && !loading {
            return None;
        }
        let pages = Shape::deep(width, tracks.len(), SIMILAR_ROWS).pages;
        let origin = track
            .id
            .as_ref()
            .map(|seed| Origin::radio(seed).named(track.name.clone()));
        let queued = tracks.clone();
        let listed = tracks.clone();
        let playback = self.playback.clone();
        let view = self.me.clone();

        Some(
            Picks::new(
                "song-similar",
                tracks,
                self.playback.clone(),
                width,
                self.similar_page,
            )
            .title("song-similar")
            .rows(SIMILAR_ROWS)
            .detailed()
            .credited()
            .loading(loading)
            .on_previous(cx.listener(move |this, _, _, cx| {
                // back from the page that shows, which a deck grown wider leaves below the
                // one last chosen
                let shown = this.similar_page.min(pages.saturating_sub(1));
                this.similar_page = shown.saturating_sub(1);
                this.context_menu = None;
                cx.notify();
            }))
            .on_next(cx.listener(move |this, _, _, cx| {
                this.similar_page = (this.similar_page + 1).min(pages.saturating_sub(1));
                this.context_menu = None;
                cx.notify();
            }))
            .on_context_menu(move |place, event, _, cx| {
                let song = Menued::Similar(Bound::at(&listed, place));
                view.update(cx, |this, cx| this.open_menu(song, event, cx))
                    .ok();
            })
            .on_start(move |place, cx| {
                playback.update(cx, |playback, cx| {
                    playback.start(queued.as_ref().clone(), place, origin.clone(), cx)
                });
            }),
        )
    }

    /// Opens the menu of `song` where the pointer asked for it.
    fn open_menu(&mut self, song: Menued, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.track_menu.reset(cx);
        self.context_menu = Some((song, event.position));
        cx.notify();
    }

    /// The small print that closes the page: what kind of song it is, and its label, tempo,
    /// language, ISRC and copyright where the provider gave them. Its disc and track stand
    /// there too when the album's rows above cannot tell them, `listed` saying whether they show.
    fn fine_print(
        &self,
        track: &Track,
        listed: bool,
        chips: Chips,
        cx: &Context<Self>,
    ) -> FinePrint {
        let detail = self.detail.read(cx);
        let album = detail.album();
        let meta = &track.meta;
        let label = album
            .and_then(|detail| detail.album.label_name())
            .map(|label| SharedString::from(label.to_owned()));
        // the album's artist is worth naming only when the song is by someone else, as on a
        // compilation
        let own = match track.artist_refs.is_empty() {
            true => track.album_artist == track.artists,
            false => track
                .artist_refs
                .iter()
                .any(|artist| *artist.name == *track.album_artist),
        };
        let album_artist = (!track.album_artist.is_empty() && !own)
            .then(|| SharedString::from(track.album_artist.to_string()));
        let languages = (!meta.languages.is_empty()).then(|| {
            SharedString::from(
                meta.languages
                    .iter()
                    .map(|language| Self::language_label(language))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        let notice = album
            .and_then(|album| album.album.copyright_lines().first().copied())
            .map(copyright_notice);
        let number = position(track, &self.album, listed).map(|(disc, number)| match disc {
            Some(disc) => t!("song-disc-track", disc = disc, track = number),
            None => t!("song-track", track = number),
        });

        FinePrint::new()
            .chips(chips)
            .fact("song-fact-label", t!("song-label"), label)
            .fact(
                "song-fact-album-artist",
                t!("song-album-artist"),
                album_artist,
            )
            .fact(
                "song-fact-tempo",
                t!("song-tempo"),
                meta.bpm
                    .map(|bpm| t!("unit-bpm", value = f64::from(bpm.round()))),
            )
            .fact("song-fact-position", t!("song-position"), number)
            .fact("song-fact-language", t!("song-language"), languages)
            .fact(
                "song-fact-isrc",
                t!("tags-isrc"),
                meta.isrc.clone().map(SharedString::from),
            )
            .notice(notice)
    }

    /// The kinds of song the song is, as chips: its genres and moods, its tags, and the words
    /// its uploader tagged it with on its own service.
    fn chips(&self, track: &Track, cx: &Context<Self>) -> Chips {
        let uploaded = self
            .detail
            .read(cx)
            .notes()
            .map(|notes| notes.tags.as_slice())
            .unwrap_or_default();
        Chips::new()
            .with(&track.genres)
            .with(&track.meta.moods)
            .with(&track.meta.tags)
            .with(uploaded)
    }

    /// Whether the song carries tags of its own, as against only its genres and moods.
    fn tagged(&self, track: &Track, cx: &Context<Self>) -> bool {
        !track.meta.tags.is_empty()
            || self
                .detail
                .read(cx)
                .notes()
                .is_some_and(|notes| !notes.tags.is_empty())
    }

    /// What the song's uploader wrote about it, where its provider keeps that. A time it names
    /// plays the song from there.
    fn description(&self, track: &Track, cx: &Context<Self>) -> Option<Description> {
        let detail = self.detail.read(cx);
        let text = detail.notes()?.description.as_deref()?;
        let key = SharedString::from(format!("song-description-{}", detail.id()?));
        let (playback, song) = (self.playback.clone(), track.clone());
        Some(
            Description::new(key, t!("song-description"), text)?
                .moments(track.duration, move |at, cx| {
                    play_from(&playback, &song, at, cx)
                }),
        )
    }

    /// The first comments on the song. Their button opens the comments panel with all of
    /// them, offered while the window has room for the panel and it does not show this song's
    /// already.
    fn comments(
        &self,
        track: &Track,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<CommentsPreview> {
        let preview = CommentsPreview::of(self.detail.read(cx))?;
        let (playback, played) = (self.playback.clone(), track.clone());
        let preview = preview.on_moment(move |at, cx| play_from(&playback, &played, at, cx));
        let thread = Musicat::global(cx).comments.clone();
        let shown = {
            let thread = thread.read(cx);
            thread.wanted() && track.id.is_some() && thread.track() == track.id.as_ref()
        };
        if shown || !SidebarRight::available(window) {
            return Some(preview);
        }
        let song = track.clone();
        Some(preview.on_open(move |_, window, cx| {
            thread.update(cx, |thread, cx| thread.choose(song.clone(), cx));
            window.dispatch_action(Box::new(ShowComments), cx);
        }))
    }

    /// The page while its song is still being read: the hero and a few rows as skeletons, where
    /// the real ones will stand.
    fn loading(&self, cx: &Context<Self>) -> [AnyElement; 2] {
        let inset = cx.theme().metrics.inset;
        let hero = PageHero::new("song-hero", "")
            .eyebrow(t!("song-eyebrow"))
            .pending(true);
        [
            Stage::new(hero, &self.scrollbar)
                .cover(None, None)
                .into_any_element(),
            div()
                .px(inset)
                .flex()
                .flex_col()
                .gap_1()
                .children((0..PENDING_ROWS).map(|row| Card::skeleton(("song-pending", row))))
                .into_any_element(),
        ]
    }

    /// The hero with the cover washed down to its colours behind it. A song with no cover goes
    /// without.
    fn stage(&self, track: &Track, actions: Div, cx: &Context<Self>) -> Stage {
        let stage = Stage::new(self.hero(track, actions, cx), &self.scrollbar);
        match self.cover(track, cx) {
            Some(cover) => stage.cover(Some(cover), None),
            None => stage,
        }
    }

    /// The About the artist card, left out when the song's provider keeps no biographies.
    fn artist_profile(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.read(cx);
        let artist = detail.artist()?;
        let has_bios = Shelf::of_track(detail.id()?).is_some_and(|shelf| {
            Musicat::global(cx)
                .session
                .read(cx)
                .features_of(shelf)
                .has::<ArtistBios>()
        });
        if !show_song_artist_profile(has_bios, artist) {
            return None;
        }

        Some(
            AboutArtist::new("song-artist-profile", artist.name.clone())
                .cover(artist.cover_large.clone())
                .biography(artist.biography.clone())
                .on_open(cx.listener(|this, _, _, cx| {
                    this.about_open = true;
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// Closes the About the artist dialog when it is open, and says whether it was.
    pub(crate) fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.about_open {
            return false;
        }
        self.about_open = false;
        cx.notify();
        true
    }

    fn about_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.about_open {
            return None;
        }

        let detail = self.detail.read(cx);
        let artist = detail.artist()?;
        let artist_id = detail.track()?.artist_refs.first()?.id.clone();

        Some(
            about_modal(
                artist.name.clone().into(),
                artist.biography.clone(),
                artist_id.map(|id| id.text().into()),
                &self.about_bar,
                cx,
            )
            .action(
                Button::new("song-about-close")
                    .reachable()
                    .label(t!("common-dismiss"))
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.about_open = false;
                        cx.notify();
                    })),
            )
            .on_dismiss(cx.listener(|this, _, _, cx| {
                this.about_open = false;
                cx.notify();
            }))
            .into_any_element(),
        )
    }
}

impl SongView {
    /// The page a song shows instead of its hero when it cannot be read: the No connection
    /// state as soon as the network is gone, and the failure of its own load otherwise.
    /// Opening the same song again is the retry.
    fn failure(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.detail.read(cx).id()?.to_owned();
        let lost = Shelf::of_track(&id).is_some_and(|shelf| trouble::unreachable(shelf, cx));
        let reason = match lost {
            true => None,
            false => Some(self.detail.read(cx).error()?.to_owned()),
        };
        let detail = self.detail.clone();

        Some(
            trouble::lost(
                "song-lost",
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| {
                    let id = id.clone();
                    detail.update(cx, |detail, cx| detail.open(&id, cx));
                },
                cx,
            )
            .size_full()
            .into_any_element(),
        )
    }
}

impl Render for SongView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.detail.read(cx).track().map(|track| {
            let owner = track.id.as_ref().and_then(Shelved::track);
            (owner, self.cover(track, cx))
        });
        let (owner, cover) = shown.unwrap_or_default();
        self.cover_viewer.update(cx, |viewer, cx| {
            viewer.close_if_stale(owner.as_ref(), cover.as_deref(), window, cx)
        });
        if let Some(failure) = self.failure(cx) {
            CoverViewer::unseen(&self.cover_viewer, cx);
            return div()
                .id("song-failure")
                .role(Role::Alert)
                .relative()
                .size_full()
                .child(failure)
                .into_any_element();
        }

        let inset = cx.theme().metrics.inset;
        let (track, loading) = {
            let detail = self.detail.read(cx);
            (detail.track().cloned(), detail.is_loading())
        };
        let wide = Chrome::room(window, cx).fits(Room::Wide);
        let gutter = rems(GUTTER).to_pixels(window.rem_size());
        let profile = self.artist_profile(cx);

        div()
            .relative()
            .size_full()
            .child(
                Page::new("song-page", &self.scrollbar)
                    .hold()
                    .pt(inset)
                    .pb(inset)
                    .when(loading && track.is_none(), |page| {
                        page.children(self.loading(cx))
                    })
                    .when_some(track, |page, track| {
                        let detail = self.detail.read(cx);
                        let place = self.place(&track, cx);
                        let listed = place.is_some();
                        let rail = Rail::new([
                            Credits::of(detail).map(IntoElement::into_any_element),
                            track
                                .id
                                .as_ref()
                                .and_then(|id| Yours::of(id, self.plays, cx))
                                .map(IntoElement::into_any_element),
                            FansBoard::of(detail).map(IntoElement::into_any_element),
                        ]);
                        let side: Vec<AnyElement> = match rail.is_empty() {
                            true => Vec::new(),
                            false => vec![rail.into_any_element()],
                        };
                        // A song on no album leaves the leading column short beside a tall
                        // narrow one, so the songs like it join that column. Under an album's
                        // songs they take the page's whole width instead.
                        let full = Page::framed_span(window, cx).landing();
                        let beside = wide && place.is_none() && !side.is_empty();
                        let similar = self.similar(
                            &track,
                            match beside {
                                true => (full - gutter) * (1. - SIDE),
                                false => full,
                            },
                            cx,
                        );
                        let (leading, closing) = match beside {
                            true => (similar, None),
                            false => (None, similar),
                        };
                        // Where the uploader both tagged the song and wrote about it, the
                        // chips close what they wrote, as one thing said about the song. Any
                        // other song keeps them at the foot of the page.
                        let chips = self.chips(&track, cx);
                        let description = self.description(&track, cx);
                        let closes =
                            description.is_some() && self.tagged(&track, cx) && !chips.is_empty();
                        let (tags, chips) = match closes {
                            true => (Some(chips), Chips::new()),
                            false => (None, chips),
                        };
                        let about = description.map(|description| {
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap_4()
                                .child(description)
                                .children(tags)
                        });
                        let main: Vec<AnyElement> = [
                            place.map(IntoElement::into_any_element),
                            about.map(IntoElement::into_any_element),
                            self.comments(&track, window, cx)
                                .map(IntoElement::into_any_element),
                            leading.map(IntoElement::into_any_element),
                        ]
                        .into_iter()
                        .flatten()
                        .collect();
                        let fine_print = self.fine_print(&track, listed, chips, cx);
                        // while the waveform is read its bars stand at rest, so nothing under
                        // it moves as it arrives
                        let detail = self.detail.read(cx);
                        let waveform = (detail.waveform().is_some() || detail.waveform_loading())
                            .then(|| self.waveform.clone());
                        let actions = self.actions(&track, window, cx);
                        page.child(self.stage(&track, actions, cx)).child(
                            div()
                                .px(inset)
                                .flex()
                                .flex_col()
                                .gap(rems(GUTTER))
                                .children(waveform)
                                .children(columns(main, side, wide))
                                .children(closing)
                                .children(profile)
                                .when(!fine_print.is_empty(), |this| this.child(fine_print)),
                        )
                    }),
            )
            .children(self.menu(cx))
            .children(self.about_dialog(cx))
            .child(self.cover_viewer.clone())
            .into_any_element()
    }
}

/// Which of the page's songs a menu is open for.
enum Menued {
    /// The open song itself.
    Song,
    /// A song on its album.
    Album(Bound),
    /// A song among those like it.
    Similar(Bound),
}

/// A song in one of the page's lists, held by its place and its id together, so a list that
/// changes under an open menu never hands the menu whichever song took that place.
struct Bound {
    place: usize,
    id: Option<TrackId>,
}

impl Bound {
    /// The song at `place` in `listed`, the list the listener clicked in.
    fn at(listed: &[Track], place: usize) -> Self {
        Self {
            place,
            id: listed.get(place).and_then(|track| track.id.clone()),
        }
    }

    /// The song in `listed` this was bound to, while it still stands at its place.
    fn find<'a>(&self, listed: &'a [Track]) -> Option<&'a Track> {
        let id = self.id.as_ref()?;
        listed
            .get(self.place)
            .filter(|track| track.id.as_ref() == Some(id))
    }
}

/// The page's two columns: `main`, which leads, and the narrower `side` beside it. On a page
/// too narrow for both, or with only one of them filled, everything stands in one column, the
/// leading sections first. `None` when neither holds anything.
fn columns(main: Vec<AnyElement>, side: Vec<AnyElement>, wide: bool) -> Option<Div> {
    let column = || div().flex().flex_col().min_w_0().gap(rems(GUTTER));
    match (main.is_empty(), side.is_empty()) {
        (true, true) => None,
        (false, false) if wide => Some(
            div()
                .flex()
                .items_start()
                .gap(rems(GUTTER))
                .child(column().flex_1().children(main))
                .child(column().flex_none().w(relative(SIDE)).children(side)),
        ),
        _ => Some(column().children(main).children(side)),
    }
}

/// Plays `song` from `at`: a seek while it is the song the player shows, on whichever device
/// it steers, which also takes it off a pause, and a start from there otherwise.
fn play_from(playback: &Entity<Playback>, song: &Track, at: Duration, cx: &mut App) {
    playback.update(cx, |playback, cx| {
        let shown = playback
            .shown_track(cx)
            .is_some_and(|shown| shown.id.is_some() && shown.id == song.id);
        match shown {
            true => {
                playback.seek(at, cx);
                if !playback.shown_playing(cx) {
                    playback.resume(cx);
                }
            }
            false => playback.start_from(song.clone(), at, cx),
        }
    });
}

/// Finds the open song's lyrics and copies them, or says why there are none to copy.
fn find_and_copy_lyrics(detail: &Entity<SongDetail>, cx: &mut App) {
    detail.update(cx, |detail, cx| {
        detail.load_lyrics(
            |result, cx| match result {
                Ok(sheet) => copy_lyrics(sheet, cx),
                Err(LyricsState::Instrumental) => {
                    Toasts::show(Outcome::Info, "lyrics-instrumental", cx)
                }
                Err(LyricsState::Failed(_)) => Toasts::show(Outcome::Failed, "lyrics-failed", cx),
                Err(_) => Toasts::show(Outcome::Info, "lyrics-missing", cx),
            },
            cx,
        );
    });
}

/// Copies the original text of the whole sheet, including any backing vocals.
fn copy_lyrics(lyrics: Lyrics, cx: &mut App) {
    let text = match lyrics {
        Lyrics::Plain { text, .. } => text,
        Lyrics::Synced { lines } => lines
            .iter()
            .flat_map(|line| {
                std::iter::once(line.text.as_str())
                    .chain(line.secondary.iter().map(|lane| lane.text.as_str()))
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    if text.trim().is_empty() {
        Toasts::show(Outcome::Info, "lyrics-missing", cx);
        return;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    Toasts::show(Outcome::Done, "toast-lyrics-copied", cx);
}

/// The album name and optional route id for the song hero's meta line, or `None` when the song
/// names no album.
fn album_link_info(
    album_name: Option<&str>,
    track: &Track,
) -> Option<(String, Option<SharedString>)> {
    let name = album_name
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| track.album.to_string());
    if name.trim().is_empty() {
        return None;
    }
    let id = track.album_id.as_ref().map(|id| id.text().into());
    Some((name, id))
}

/// The local file path to reveal in the system's file manager, or `None` for any track that is not
/// a local file on disk (such as streaming tracks, outside songs, stations or managed downloads).
fn local_reveal_path(track: &Track) -> Option<&Path> {
    track.id.as_ref()?.local()
}

/// The disc and track number of `track` on its album of `album`, for a page whose album rows
/// cannot tell them: none are `listed`, or the album spans discs, which the rows do not number.
/// The disc is `None` on an album of one disc, and nothing is told for a song without a number.
fn position(track: &Track, album: &[Track], listed: bool) -> Option<(Option<u32>, u32)> {
    if track.track_number == 0 {
        return None;
    }
    let discs = track.disc_number > 1 || album.iter().any(|song| song.disc_number > 1);
    if listed && !discs {
        return None;
    }
    Some((discs.then(|| track.disc_number.max(1)), track.track_number))
}

/// Whether the song page's About the artist card has anything to show: the provider keeps
/// biographies, or the artist profile already carries one.
fn show_song_artist_profile(has_bios: bool, artist: &ArtistProfile) -> bool {
    has_bios
        || artist
            .biography
            .as_deref()
            .is_some_and(|biography| !biography.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use music::{ItemId, TrackId};

    use super::*;

    #[test]
    fn reveal_path_accepts_non_ascii_and_missing_local_files() {
        let missing = PathBuf::from("/music/Björk/Homogenic/01 Jóga (missing).flac");
        let track = Track {
            id: Some(TrackId::Local(missing.clone())),
            ..Default::default()
        };
        assert_eq!(local_reveal_path(&track), Some(missing.as_path()));
    }

    #[test]
    fn reveal_path_rejects_streaming_outside_and_station_tracks() {
        let streaming = Track {
            id: Some(TrackId::Provider("track-123".to_owned())),
            cover: Some("file:///tmp/cache/cover.jpg".into()),
            ..Default::default()
        };
        let outside = Track {
            id: Some(TrackId::outside("youtube", "dQw4w9WgXcQ")),
            ..Default::default()
        };
        let station = Track {
            id: Some(TrackId::Station(
                "https://stream.example.test/radio".to_owned(),
            )),
            ..Default::default()
        };
        let without_id = Track::default();

        assert_eq!(local_reveal_path(&streaming), None);
        assert_eq!(local_reveal_path(&outside), None);
        assert_eq!(local_reveal_path(&station), None);
        assert_eq!(local_reveal_path(&without_id), None);
    }

    #[test]
    fn song_artist_profile_hides_when_provider_lacks_bios_and_bio_is_empty() {
        let empty = ArtistProfile {
            name: "Local Artist".to_owned(),
            ..Default::default()
        };
        let with_bio = ArtistProfile {
            name: "Outside Artist".to_owned(),
            biography: Some("Short biography".to_owned()),
            ..Default::default()
        };

        assert!(!show_song_artist_profile(false, &empty));
        assert!(show_song_artist_profile(true, &empty));
        assert!(show_song_artist_profile(false, &with_bio));
    }

    #[test]
    fn album_link_prefers_album_detail_and_preserves_route_id() {
        let track = Track {
            album: "Track Album".into(),
            album_id: Some(ItemId::provider("album-42")),
            ..Default::default()
        };
        assert_eq!(
            album_link_info(Some("Detail Album"), &track),
            Some((
                "Detail Album".to_owned(),
                Some(SharedString::from("album-42"))
            ))
        );
        assert_eq!(
            album_link_info(None, &track),
            Some((
                "Track Album".to_owned(),
                Some(SharedString::from("album-42"))
            ))
        );

        let blank = Track {
            album: "   ".into(),
            ..Default::default()
        };
        assert_eq!(album_link_info(None, &blank), None);
    }

    #[test]
    fn a_song_keeps_its_disc_and_track_where_the_album_rows_cannot_tell_them() {
        let song = |disc, number| Track {
            disc_number: disc,
            track_number: number,
            ..Default::default()
        };
        let one_disc = [song(1, 1), song(1, 2)];
        let two_discs = [song(1, 1), song(2, 1)];

        // the rows of an album of one disc number the song already
        assert_eq!(position(&one_disc[1], &one_disc, true), None);
        // the rows do not tell the first song of the second disc from the first of the first
        assert_eq!(
            position(&two_discs[0], &two_discs, true),
            Some((Some(1), 1))
        );
        assert_eq!(
            position(&two_discs[1], &two_discs, true),
            Some((Some(2), 1))
        );
        // a single, or a song whose album shows no rows, tells its place in the facts
        assert_eq!(position(&song(1, 1), &[], false), Some((None, 1)));
        assert_eq!(position(&song(2, 3), &[], false), Some((Some(2), 3)));
        assert_eq!(position(&song(0, 0), &[], false), None);
    }

    #[test]
    fn a_menu_stays_with_the_song_it_was_opened_for() {
        let song = |id: &str| Track {
            id: Some(TrackId::Provider(id.to_owned())),
            ..Track::default()
        };
        let before = [song("video"), song("ada")];
        let bound = Bound::at(&before, 0);
        assert_eq!(bound.find(&before).and_then(|t| t.id.clone()), before[0].id);

        // the list was read again and another song took the place the menu was opened on
        let after = [song("ada"), song("bo")];
        assert!(bound.find(&after).is_none());
        assert!(Bound::at(&after, 5).find(&after).is_none());
    }
}
