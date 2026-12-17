//! The cards of a profile: what plays now, the top tracks and artists, what was played last, the
//! pinned playlists and the saved albums, each from the listener's library, history and
//! playback. Every kind keeps the shape it has elsewhere in Musicat, rows for songs, circles for
//! artists and covers for playlists and albums, so a card is told from its neighbours by more
//! than its title. A card's title row holds what belongs to it alone: the range of a top list,
//! the way to choose playlists, the way to the whole list. While the cards are being arranged
//! it holds the grip, the moves and Hide instead, and what the card lists stands still.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Pixels, SharedString, Window, div, px};
use i18n::t;
use logic::profile::{CardKind, Move, Range, top_artists, top_tracks};
use music::{ItemId, Track, TrackId};
use router::{Destination, LibraryTab, navigate};
use state::{HistoryState, LibraryState, Musicat, PlaybackState};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Button, Card, Checkbox, InfoCard, Label, MenuItem, Picker, Skeleton, Text,
    Vacancy,
};

use super::{ProfileView, now};
use crate::shared::card_walk::{CardWalk, Lay, Top};
use crate::shared::cards;

/// How many rows a list card shows.
const LISTED: usize = 5;
/// How many playlists a profile pins at most.
const PINNED: usize = 4;
/// How wide a tile in a card stands at least, in covers, and how many a card shows at most.
const TILE: f32 = 0.6;
const MOST_TILES: usize = 5;
/// The width of a card's border, which its tiles leave room for.
const EDGE: Pixels = px(1.);
/// How much of a card's content shows while the cards are being arranged.
const DIMMED: f32 = 0.5;
/// The mark laid over the cover of the song that plays.
const PLAYING: &str = "icons/audio-lines.svg";

impl ProfileView {
    /// One of the listener's cards, `width` wide: its glyph and title, what belongs in its
    /// title row, and its content.
    pub(super) fn own_card(
        &self,
        kind: CardKind,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let pad = theme.metrics.pad;
        let kept = self.kept(cx);
        let range = kept.ranges.get(&kind).copied().unwrap_or_default();
        // while the cards are arranged a press belongs to the drag, so nothing in them opens
        let open = !self.customizing;
        // the room inside the card's inset and border
        let inner = width - (pad * 2. + EDGE) * 2.;
        let body = match kind {
            CardKind::NowPlaying => self.now_playing(open, cx),
            CardKind::TopTracks => self.top_tracks(range, open, cx),
            CardKind::TopArtists => self.top_artists(range, inner, cx),
            CardKind::Recent => self.recent(open, cx),
            CardKind::PinnedPlaylists => self.pinned(&kept.pinned, inner, open, window, cx),
            CardKind::SavedAlbums => self.albums(inner, open, window, cx),
        };
        let action = match open {
            true => self.card_action(kind, range, cx),
            false => self.card_tools(kind, cx),
        };
        InfoCard::new(i18n::lookup(title_key(kind), None))
            .spoken(card_key(kind))
            .strong()
            .icon(icon(kind))
            .when(!open, |card| card.lead(ui::grip(cx)))
            .action(action)
            .p(pad * 2.)
            .pb(pad)
            .gap(pad)
            .bg(theme.secondary)
            .child(div().when(!open, |this| this.opacity(DIMMED)).child(body))
            .into_any_element()
    }

    /// What a card's title row ends in while the profile is read: the range of a top list, the
    /// way to choose the pinned playlists, or the way to the whole of what the card lists. A
    /// card with none of them, or with nothing to choose or show, keeps the room, so every title
    /// row stands as tall.
    fn card_action(&self, kind: CardKind, range: Range, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        if !self.lists_anything(kind, cx) {
            return div().h(theme.metrics.control_small).into_any_element();
        }
        match kind {
            CardKind::TopTracks | CardKind::TopArtists => {
                let me = cx.entity().downgrade();
                let key = card_key(kind);
                let items: Vec<MenuItem> = Range::ALL
                    .into_iter()
                    .map(|each| {
                        let me = me.clone();
                        MenuItem::new(
                            SharedString::from(format!("{key}-{}", range_key(each))),
                            i18n::lookup(range_key(each), None),
                        )
                        .checked(each == range)
                        .on_click(move |_, _, cx| {
                            me.update(cx, |this, cx| {
                                this.keep(cx, |kept| {
                                    kept.ranges.insert(kind, each);
                                })
                            })
                            .ok();
                        })
                    })
                    .collect();
                Picker::new(
                    range_picker(kind),
                    &self.popovers,
                    i18n::lookup(range_key(range), None),
                )
                .name(t!(
                    "profile-range-named",
                    card = i18n::lookup(title_key(kind), None).to_string()
                ))
                .width(Picker::NARROW)
                .items(items)
                .into_any_element()
            }
            CardKind::PinnedPlaylists if !self.choosing => Button::new("profile-choose")
                .ghost()
                .small()
                .label(t!("profile-menu-choose-playlists"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.choosing = true;
                    cx.notify();
                }))
                .into_any_element(),
            CardKind::Recent => Button::new("profile-recent-all")
                .ghost()
                .small()
                .label(t!("common-show-all"))
                .trailing("icons/chevron-right.svg")
                .name(t!("profile-recent-all"))
                .on_click(|_, _, cx| navigate(Destination::History, cx))
                .into_any_element(),
            CardKind::SavedAlbums => Button::new("profile-albums-all")
                .ghost()
                .small()
                .label(t!("common-show-all"))
                .trailing("icons/chevron-right.svg")
                .name(t!("profile-albums-all"))
                .on_click(|_, _, cx| navigate(Destination::Library(LibraryTab::Albums), cx))
                .into_any_element(),
            _ => div().h(theme.metrics.control_small).into_any_element(),
        }
    }

    /// Whether the library or the history holds anything for the card's action to choose from
    /// or show in full. A top list keeps its range picker even when the range is empty, since
    /// another range may not be.
    fn lists_anything(&self, kind: CardKind, cx: &App) -> bool {
        let musicat = Musicat::global(cx);
        let shelf = self.session.read(cx).primary_shelf();
        match kind {
            CardKind::PinnedPlaylists => {
                !musicat.library.read(cx).state(shelf).playlists().is_empty()
            }
            CardKind::SavedAlbums => !musicat.library.read(cx).state(shelf).albums().is_empty(),
            CardKind::Recent => !musicat.history.read(cx).tracks().is_empty(),
            _ => true,
        }
    }

    /// What a card's title row ends in while the cards are being arranged: the menu of moves
    /// that stand in for a drag, and Hide.
    fn card_tools(&self, kind: CardKind, cx: &mut Context<Self>) -> AnyElement {
        let layout = self.kept(cx).layout;
        let me = cx.entity().downgrade();
        let key = card_key(kind);
        let title = i18n::lookup(title_key(kind), None).to_string();
        let items: Vec<MenuItem> = [
            (Move::Up, "profile-menu-move-up", "icons/chevron-up.svg"),
            (
                Move::Down,
                "profile-menu-move-down",
                "icons/chevron-down.svg",
            ),
            (
                Move::Across,
                "profile-menu-move-across",
                "icons/arrow-right-left.svg",
            ),
        ]
        .into_iter()
        .map(|(step, label, icon)| {
            let me = me.clone();
            let item = MenuItem::new(
                SharedString::from(format!("{key}-{label}")),
                i18n::lookup(label, None),
            )
            .icon(icon)
            .on_click(move |_, _, cx| {
                me.update(cx, |this, cx| {
                    this.rearrange(cx, |layout| layout.moved(kind, step))
                })
                .ok();
            });
            match layout.can_move(kind, step) {
                true => item,
                false => item.disabled(),
            }
        })
        .collect();

        div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                Picker::icon(key, &self.popovers, "icons/ellipsis.svg")
                    .ghost()
                    .tooltip("profile-card-menu")
                    .name(t!("profile-card-menu-named", card = title.clone()))
                    .width(Picker::WIDE)
                    .items(items),
            )
            .child(
                Button::new(SharedString::from(format!("{key}-hide")))
                    .ghost()
                    .small()
                    .icon("icons/eye-off.svg")
                    .tooltip("profile-menu-hide")
                    .name(t!("profile-hide-named", card = title))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.rearrange(cx, |layout| layout.hide(kind))
                    })),
            )
            .into_any_element()
    }

    /// The song in the player, marked while it plays.
    fn now_playing(&self, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let playback = Musicat::global(cx).playback.read(cx);
        let Some(track) = playback.track().cloned() else {
            return Vacancy::new(t!("profile-nothing-playing"))
                .spoken("profile-idle")
                .into_any_element();
        };
        let playing = matches!(playback.state(), PlaybackState::Playing);
        let key = occurrence_keys(std::slice::from_ref(&track)).remove(0);
        let row = track_row("profile-now", key, 0, &track, open, cx)
            .when(playing, |row| row.glyph(PLAYING));
        rows(CardKind::NowPlaying, [row.into_any_element()], cx)
    }

    /// The most played songs in `range`, counted from the plays this computer kept, each with
    /// its place and how often it was played.
    fn top_tracks(&self, range: Range, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let history = Musicat::global(cx).history.read(cx);
        let tops = top_tracks(history.tracks(), range.since(now()), LISTED);
        if tops.is_empty() {
            return loading_or(history.state(), "profile-top-none", cx);
        }
        let tracks: Vec<Track> = tops.iter().map(|(track, _)| track.clone()).collect();
        let listed: Vec<AnyElement> = tops
            .iter()
            .zip(occurrence_keys(&tracks))
            .enumerate()
            .map(|(index, ((track, plays), key))| {
                let row = track_row("profile-top", key, index, track, open, cx)
                    .description(t!(
                        "profile-track-plays",
                        artists = track.artists.to_string(),
                        count = *plays
                    ))
                    .trailing(
                        Label::new(t!("profile-plays", count = *plays))
                            .text_color(theme.muted_foreground)
                            .text_size(theme.text(Text::Small)),
                    );
                ranked(index, row, cx)
            })
            .collect();
        rows(CardKind::TopTracks, listed, cx)
    }

    /// The most played artists in `range`, counted from the plays this computer kept, as the
    /// circles artists are everywhere else.
    fn top_artists(&self, range: Range, inner: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let (most, tile) = tiles(inner, cx);
        let history = Musicat::global(cx).history.read(cx);
        let tops = top_artists(history.tracks(), range.since(now()), most.min(LISTED));
        if tops.is_empty() {
            return loading_or(history.state(), "profile-top-none", cx);
        }
        let listed: Vec<AnyElement> = tops
            .into_iter()
            .enumerate()
            .map(|(index, artist)| {
                // a play names its artist without an id, so the circle has no page to open
                Card::new(
                    SharedString::from(format!("profile-artist-{}", artist.name)),
                    SharedString::from(artist.name.to_string()),
                )
                .tile(tile)
                .size(Text::Label)
                .cover(artist.cover.as_deref().map(str::to_owned))
                .circle()
                .fallback("icons/user-round.svg")
                .meta(t!("profile-plays", count = artist.plays))
                .flat()
                .set_index(index)
                .into_any_element()
            })
            .collect();
        tile_row(CardKind::TopArtists, listed, cx)
    }

    /// The last plays, newest first, a song played twice listed at each play.
    fn recent(&self, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let history = Musicat::global(cx).history.read(cx);
        let tracks: Vec<Track> = history.tracks().iter().take(LISTED).cloned().collect();
        if tracks.is_empty() {
            return loading_or(history.state(), "profile-recent-none", cx);
        }
        let listed: Vec<AnyElement> = tracks
            .iter()
            .zip(occurrence_keys(&tracks))
            .enumerate()
            .map(|(index, (track, key))| {
                track_row("profile-recent", key, index, track, open, cx).into_any_element()
            })
            .collect();
        rows(CardKind::Recent, listed, cx)
    }

    /// The playlists the listener pinned, or their first ones until they choose, or the library's
    /// playlists to choose from while the chooser is open.
    fn pinned(
        &self,
        chosen: &Option<Vec<ItemId>>,
        inner: Pixels,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let (columns, tile) = tiles(inner, cx);
        let musicat = Musicat::global(cx);
        let playback = musicat.playback.clone();
        let shelf = self.session.read(cx).primary_shelf();
        let state = musicat.library.read(cx).state(shelf);
        if let Some(waiting) = unready(state, cx) {
            return waiting;
        }
        let playlists = state.playlists().to_vec();
        if playlists.is_empty() {
            return Vacancy::new(t!("profile-playlists-none"))
                .spoken("profile-playlists-none")
                .into_any_element();
        }
        // a pinned playlist since deleted from the library neither shows nor takes a place
        let picked: Vec<ItemId> = match chosen {
            Some(chosen) => chosen
                .iter()
                .filter(|id| playlists.iter().any(|playlist| playlist.id == **id))
                .cloned()
                .collect(),
            None => playlists
                .iter()
                .take(PINNED)
                .map(|p| p.id.clone())
                .collect(),
        };
        if self.choosing {
            let full = picked.len() >= PINNED;
            let count = playlists.len();
            let choices = playlists.into_iter().enumerate().map(|(index, playlist)| {
                let on = picked.contains(&playlist.id);
                let id = playlist.id.clone();
                let base = picked.clone();
                Checkbox::new(
                    SharedString::from(format!("profile-choose-box-{}", playlist.id.text())),
                    on,
                )
                .label(playlist.name)
                .disabled(!on && full)
                .set_index(index)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = base.clone();
                    match next.iter().position(|held| *held == id) {
                        Some(at) => {
                            next.remove(at);
                        }
                        None => next.push(id.clone()),
                    }
                    this.keep(cx, |kept| kept.pinned = Some(next));
                }))
            });
            let choices: Vec<Checkbox> = choices.collect();
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .pb(theme.metrics.pad)
                .child(
                    Label::new(t!("profile-choose-playlists", max = PINNED))
                        .spoken("profile-choose-playlists")
                        .text_color(theme.muted_foreground)
                        .text_size(theme.text(Text::Small)),
                )
                .child(
                    div()
                        .id("profile-choose-list")
                        .list(t!("profile-choose-playlists", max = PINNED), Some(count))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(choices),
                )
                .child(
                    div().flex().child(
                        Button::new("profile-choose-done")
                            .outline()
                            .small()
                            .icon("icons/check.svg")
                            .label(t!("profile-choose-done"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choosing = false;
                                cx.notify();
                            })),
                    ),
                )
                .into_any_element();
        }
        let shown: Vec<_> = picked
            .iter()
            .filter_map(|id| playlists.iter().find(|playlist| playlist.id == *id))
            .cloned()
            .collect();
        if shown.is_empty() {
            return Vacancy::new(t!("profile-playlists-unpinned"))
                .spoken("profile-playlists-unpinned")
                .into_any_element();
        }
        let listed: Vec<Card> = shown
            .into_iter()
            .enumerate()
            .map(|(index, playlist)| {
                let id = SharedString::from(format!("profile-playlist-{}", playlist.id.text()));
                let detail = match playlist.track_count {
                    0 => SharedString::default(),
                    count => t!("profile-playlist-tracks", count = count),
                };
                let card = match open {
                    true => cards::playlist_card(id, &playlist, &playback, cx),
                    false => Card::new(id, playlist.name.clone()).cover(playlist.cover),
                };
                card.tile(tile)
                    .size(Text::Label)
                    .fallback("icons/list-music.svg")
                    .meta(detail)
                    .flat()
                    .set_index(index)
            })
            .collect();
        let walk = Walked {
            columns,
            tile,
            open,
        };
        walk.tile_row(CardKind::PinnedPlaylists, listed, window, cx)
    }

    /// The first albums the listener saved, as the covers albums are everywhere else.
    fn albums(
        &self,
        inner: Pixels,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (most, tile) = tiles(inner, cx);
        let musicat = Musicat::global(cx);
        let playback = musicat.playback.clone();
        let shelf = self.session.read(cx).primary_shelf();
        let state = musicat.library.read(cx).state(shelf);
        if let Some(waiting) = unready(state, cx) {
            return waiting;
        }
        let albums = state.albums();
        if albums.is_empty() {
            return Vacancy::new(t!("profile-albums-none"))
                .spoken("profile-albums-none")
                .into_any_element();
        }
        let listed: Vec<Card> = albums
            .iter()
            .take(most)
            .cloned()
            .enumerate()
            .map(|(index, album)| {
                let id = SharedString::from(format!("profile-album-{}", album.id.text()));
                let card = match open {
                    true => cards::album_card(id, &album, &playback, cx),
                    false => Card::new(id, album.name.clone())
                        .cover(album.cover.clone())
                        .meta(SharedString::from(album.artists)),
                };
                card.tile(tile)
                    .size(Text::Label)
                    .fallback("icons/disc-3.svg")
                    .flat()
                    .set_index(index)
            })
            .collect();
        let walk = Walked {
            columns: most,
            tile,
            open,
        };
        walk.tile_row(CardKind::SavedAlbums, listed, window, cx)
    }
}

/// The Fluent key of a card's title.
pub(super) fn title_key(kind: CardKind) -> &'static str {
    match kind {
        CardKind::NowPlaying => "profile-now-playing",
        CardKind::TopTracks => "profile-top-tracks",
        CardKind::TopArtists => "profile-top-artists",
        CardKind::Recent => "profile-recent",
        CardKind::PinnedPlaylists => "profile-pinned-playlists",
        CardKind::SavedAlbums => "profile-saved-albums",
    }
}

/// The element id and menu key of a card, stable from frame to frame.
pub(super) fn card_key(kind: CardKind) -> &'static str {
    match kind {
        CardKind::NowPlaying => "profile-card-now",
        CardKind::TopTracks => "profile-card-top-tracks",
        CardKind::TopArtists => "profile-card-top-artists",
        CardKind::Recent => "profile-card-recent",
        CardKind::PinnedPlaylists => "profile-card-playlists",
        CardKind::SavedAlbums => "profile-card-albums",
    }
}

/// The glyph before a card's title.
fn icon(kind: CardKind) -> &'static str {
    match kind {
        CardKind::NowPlaying => PLAYING,
        CardKind::TopTracks => "icons/music.svg",
        CardKind::TopArtists => "icons/mic-vocal.svg",
        CardKind::Recent => "icons/clock.svg",
        CardKind::PinnedPlaylists => "icons/pin.svg",
        CardKind::SavedAlbums => "icons/disc-3.svg",
    }
}

/// The key of a top list's range picker.
fn range_picker(kind: CardKind) -> &'static str {
    match kind {
        CardKind::TopArtists => "profile-range-top-artists",
        _ => "profile-range-top-tracks",
    }
}

/// The Fluent key naming a range.
fn range_key(range: Range) -> &'static str {
    match range {
        Range::Week => "profile-range-week",
        Range::Month => "profile-range-month",
        Range::All => "profile-range-all",
    }
}

/// How many tiles a card `inner` wide shows in a row, and how wide each stands.
fn tiles(inner: Pixels, cx: &App) -> (usize, Pixels) {
    let theme = cx.theme();
    let gap = tile_gap(cx);
    let least = theme.metrics.cover * TILE;
    let count = (((inner + gap) / (least + gap)).floor() as usize).clamp(2, MOST_TILES);
    let width = (inner - gap * (count - 1) as f32) / count as f32;
    (count, px((width / px(1.)).floor()))
}

/// The room between two tiles of a card.
fn tile_gap(cx: &App) -> Pixels {
    cx.theme().metrics.pad * 1.5
}

/// Tiles side by side, wrapping where a card is too narrow for them all, as the list the card of
/// `kind` names.
fn tile_row(kind: CardKind, tiles: Vec<AnyElement>, cx: &App) -> AnyElement {
    tile_list(kind, tiles.len())
        .flex()
        .flex_wrap()
        .gap(tile_gap(cx))
        .pb(cx.theme().metrics.pad)
        .children(tiles)
        .into_any_element()
}

/// How the tiles of a card that opens what they show are laid out, so the keyboard can walk them.
struct Walked {
    columns: usize,
    tile: Pixels,
    /// Whether the tiles open what they show; while the cards are arranged they stand still and
    /// the keyboard leaves them alone.
    open: bool,
}

impl Walked {
    /// [`tile_row`] as one stop for Tab, its tiles walked with the arrows while they open.
    fn tile_row(
        self,
        kind: CardKind,
        tiles: Vec<Card>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        if !self.open {
            let tiles = tiles.into_iter().map(IntoElement::into_any_element);
            return tile_row(kind, tiles.collect(), cx);
        }
        let walk = CardWalk::open(
            SharedString::from(format!("{}-keys", card_key(kind))),
            window,
            cx,
        );
        let top = Top::default();
        let tall = Card::tile_height(self.tile, window, cx);
        let lay = Lay::grid(tiles.len(), self.columns, tall, tile_gap(cx), &top);
        let caret = walk.caret(&lay, window, cx);
        let count = tiles.len();
        let tiles: Vec<AnyElement> = tiles
            .into_iter()
            .enumerate()
            .map(|(place, tile)| tile.caret(caret == Some(place)).into_any_element())
            .collect();
        walk.walked(tile_list(kind, count), lay, window, cx)
            .relative()
            .flex()
            .flex_wrap()
            .gap(tile_gap(cx))
            .pb(cx.theme().metrics.pad)
            .children(tiles)
            .child(top.measure())
            .into_any_element()
    }
}

/// The list the tiles of the card of `kind` stand in.
fn tile_list(kind: CardKind, count: usize) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("{}-list", card_key(kind))))
        .list(i18n::lookup(title_key(kind), None), Some(count))
}

/// Rows under a card's title, as the list the card of `kind` names. They reach past the card's
/// inset by their own, so their covers line up with the title while their hover fills the
/// card's width.
fn rows(kind: CardKind, rows: impl IntoIterator<Item = AnyElement>, cx: &App) -> AnyElement {
    let rows: Vec<AnyElement> = rows.into_iter().collect();
    let count = rows.len();
    div()
        .id(SharedString::from(format!("{}-list", card_key(kind))))
        .list(i18n::lookup(title_key(kind), None), Some(count))
        .flex()
        .flex_col()
        .mx(-cx.theme().metrics.pad)
        .children(rows)
        .into_any_element()
}

/// A row of a top list with its place before it.
fn ranked(index: usize, row: Card, cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex()
        .items_center()
        .child(
            div()
                .flex()
                .flex_none()
                .justify_end()
                .w(theme.metrics.pad * 3.)
                .child(
                    Label::new(SharedString::from((index + 1).to_string()))
                        .text_color(theme.muted_foreground)
                        .text_size(theme.text(Text::Small)),
                ),
        )
        .child(div().flex_1().min_w_0().child(row))
        .into_any_element()
}

/// A skeleton while the history loads, a line saying it could not be loaded when it failed, or
/// the line `empty` names once it loaded with nothing to show.
fn loading_or(state: &HistoryState, empty: &'static str, cx: &App) -> AnyElement {
    match state {
        HistoryState::Loading => Skeleton::new()
            .w_full()
            .h(cx.theme().metrics.list_row)
            .into_any_element(),
        HistoryState::Failed => Vacancy::new(t!("profile-recent-failed"))
            .spoken("profile-recent-failed")
            .into_any_element(),
        _ => Vacancy::new(i18n::lookup(empty, None))
            .spoken(empty)
            .into_any_element(),
    }
}

/// A skeleton while the library loads, or a line saying it could not be loaded when it failed,
/// so a card never mistakes either for an empty library.
fn unready(state: &LibraryState, cx: &App) -> Option<AnyElement> {
    match state {
        LibraryState::Loading => Some(
            Skeleton::new()
                .w_full()
                .h(cx.theme().metrics.list_row)
                .into_any_element(),
        ),
        LibraryState::Failed(_) => Some(
            Vacancy::new(t!("profile-library-failed"))
                .spoken("profile-library-failed")
                .into_any_element(),
        ),
        _ => None,
    }
}

/// One track as a row with its cover and artists, its element id made of `kind` and `key`.
/// While `open` it is the track's card as every list draws it, with its menu and its tint
/// while it plays, and a press opens the track's page. Otherwise it stands still.
fn track_row(
    kind: &'static str,
    key: SharedString,
    index: usize,
    track: &Track,
    open: bool,
    cx: &App,
) -> Card {
    let id = SharedString::from(format!("{kind}-{key}"));
    let card = match open {
        true => {
            let playback = Musicat::global(cx).playback.clone();
            cards::track_card(id, track, &playback, cx)
        }
        false => Card::new(id, track.name.clone()).cover(track.cover.as_deref().map(str::to_owned)),
    };
    // legacy radio station plays have no page to open
    let destination = track.id.as_ref().filter(|_| open).and_then(|id| match id {
        TrackId::Station(_) => None,
        id => Some(Destination::Song(SharedString::from(id.to_string()))),
    });
    card.fallback("icons/music.svg")
        .meta(SharedString::from(track.artists.to_string()))
        .set_index(index)
        .map(|card| match destination {
            Some(destination) => card.press(move |_, _, cx| navigate(destination.clone(), cx)),
            None => card.flat(),
        })
}

/// A key for each of `tracks` that names the play rather than its place in the list: the track's
/// id, or its name when it has none, with the time it was played. A key met again gets a count
/// after it, so every key stays unique and keeps to its track from frame to frame.
fn occurrence_keys(tracks: &[Track]) -> Vec<SharedString> {
    let mut met: HashMap<String, usize> = HashMap::new();
    tracks
        .iter()
        .map(|track| {
            let name = match &track.id {
                Some(id) => id.to_string(),
                None => format!("untitled:{}", track.name),
            };
            let played = track.added_at.map(|at| at.to_string()).unwrap_or_default();
            let base = format!("{name}@{played}");
            let seen = met.entry(base.clone()).or_default();
            *seen += 1;
            match *seen {
                1 => SharedString::from(base),
                repeat => SharedString::from(format!("{base}#{repeat}")),
            }
        })
        .collect()
}
