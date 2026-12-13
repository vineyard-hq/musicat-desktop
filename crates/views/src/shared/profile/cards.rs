//! The cards of a profile: what plays now, the top tracks and artists, what was played last, the
//! pinned playlists and the saved albums. The listener's own come from their library, history
//! and playback, each with a menu to range, choose, move, keep for friends or hide it; the
//! demo's come from its made-up listener and honour who each card is meant for.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, SharedString, Window, div};
use i18n::t;
use logic::profile::{CardKind, Layout, Move, Range, Visibility, top_artists, top_tracks};
use music::{ItemId, Track, TrackId};
use router::Destination;
use state::{HistoryState, LibraryState, Sonora};
use ui::{
    ActiveTheme as _, Button, Card, Checkbox, InfoCard, Label, MenuItem, Picker, Skeleton, Text,
    Vacancy,
};

use super::demo::{self, Friendship};
use super::{Frame, ProfileDialog, now};

/// A change a card's menu makes to the dialog.
type Change = Box<dyn Fn(&mut ProfileDialog, &mut Context<ProfileDialog>)>;

/// How many rows a list card shows.
const LISTED: usize = 5;
/// How many playlists a profile pins at most.
const PINNED: usize = 4;

impl ProfileDialog {
    /// The demo listener's cards in their columns, a card kept for friends standing closed
    /// until the demo's request is accepted.
    pub(super) fn demo_cards(
        &self,
        friendship: Friendship,
        frame: Frame,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.columns(&demo::layout(), frame, cx, move |_, kind, cx| {
            demo_card(kind, friendship, cx)
        })
    }

    /// Lays `layout`'s shown cards out in two columns, or in one read across the rows when the
    /// profile is narrow.
    fn columns(
        &self,
        layout: &Layout,
        frame: Frame,
        cx: &mut Context<Self>,
        card: impl Fn(&Self, CardKind, &mut Context<Self>) -> AnyElement,
    ) -> AnyElement {
        let theme = *cx.theme();
        let columns: Vec<Vec<CardKind>> = match frame.columns {
            true => layout.columns.to_vec(),
            false => vec![layout.single()],
        };
        div()
            .flex()
            .items_start()
            .gap(theme.metrics.pad * 2.)
            .children(columns.into_iter().map(|kinds| {
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(theme.metrics.pad * 2.)
                    .children(kinds.into_iter().map(|kind| card(self, kind, cx)))
            }))
            .into_any_element()
    }

    /// One of the listener's own cards, with its menu and, for a card kept for friends, a note
    /// saying so.
    pub(super) fn own_card(&self, kind: CardKind, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let kept = self.kept(cx);
        let range = kept.ranges.get(&kind).copied().unwrap_or_default();
        let friends =
            kept.visibility.get(&kind).copied().unwrap_or_default() == Visibility::Friends;
        let title = match kind.ranged() {
            true => t!(
                "profile-card-ranged",
                card = i18n::lookup(title_key(kind), None).to_string(),
                range = i18n::lookup(range_key(range), None).to_string()
            ),
            false => i18n::lookup(title_key(kind), None),
        };
        let body = match kind {
            CardKind::NowPlaying => self.now_playing(cx),
            CardKind::TopTracks => self.top_tracks(range, cx),
            CardKind::TopArtists => self.top_artists(range, cx),
            CardKind::Recent => self.recent(cx),
            CardKind::PinnedPlaylists => self.pinned(&kept.pinned, cx),
            CardKind::SavedAlbums => self.albums(cx),
        };
        InfoCard::new(title)
            .spoken(card_key(kind))
            .p(theme.metrics.pad * 1.5)
            .gap(theme.metrics.pad * 1.5)
            .action(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(friends, |this| {
                        this.child(
                            Label::new(t!("profile-visibility-friends-short"))
                                .icon("icons/lock.svg")
                                .text_color(theme.muted_foreground)
                                .text_size(theme.text(Text::Small)),
                        )
                    })
                    .child(self.card_menu(kind, range, friends, cx)),
            )
            .child(body)
            .into_any_element()
    }

    /// The owner's menu of a card: its range, its playlists, the moves that stand in for a drag,
    /// who it is for, and Hide, or Show for a hidden card.
    fn card_menu(
        &self,
        kind: CardKind,
        range: Range,
        friends: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let layout = self.kept(cx).layout;
        let hidden = layout.is_hidden(kind);
        let me = cx.entity().downgrade();
        let act = move |change: Change| {
            let me = me.clone();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                me.update(cx, |this, cx| change(this, cx)).ok();
            }
        };
        let key = card_key(kind);
        let mut items = Vec::new();
        if kind.ranged() {
            for each in Range::ALL {
                items.push(
                    MenuItem::new(
                        SharedString::from(format!("{key}-{}", range_key(each))),
                        i18n::lookup(range_key(each), None),
                    )
                    .checked(each == range)
                    .on_click(act(Box::new(move |this, cx| {
                        this.keep(cx, |kept| {
                            kept.ranges.insert(kind, each);
                        })
                    }))),
                );
            }
            items.push(MenuItem::separator(SharedString::from(format!(
                "{key}-ranges"
            ))));
        }
        if kind == CardKind::PinnedPlaylists {
            items.push(
                MenuItem::new(
                    SharedString::from(format!("{key}-choose")),
                    t!("profile-menu-choose-playlists"),
                )
                .icon("icons/list-music.svg")
                .on_click(act(Box::new(|this, cx| {
                    this.choosing = true;
                    cx.notify();
                }))),
            );
            items.push(MenuItem::separator(SharedString::from(format!(
                "{key}-chosen"
            ))));
        }
        let steps = match hidden {
            true => Vec::new(),
            false => vec![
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
            ],
        };
        for (step, label, icon) in steps {
            let item = MenuItem::new(
                SharedString::from(format!("{key}-{label}")),
                i18n::lookup(label, None),
            )
            .icon(icon)
            .on_click(act(Box::new(move |this, cx| {
                this.rearrange(cx, |layout| layout.moved(kind, step))
            })));
            items.push(match layout.can_move(kind, step) {
                true => item,
                false => item.disabled(),
            });
        }
        if !hidden {
            items.push(MenuItem::separator(SharedString::from(format!(
                "{key}-moves"
            ))));
        }
        for (audience, label) in [
            (Visibility::Everyone, "profile-visibility-everyone"),
            (Visibility::Friends, "profile-visibility-friends"),
        ] {
            items.push(
                MenuItem::new(
                    SharedString::from(format!("{key}-{label}")),
                    i18n::lookup(label, None),
                )
                .checked((audience == Visibility::Friends) == friends)
                .tooltip("profile-visibility-note")
                .on_click(act(Box::new(move |this, cx| {
                    this.keep(cx, |kept| {
                        kept.visibility.insert(kind, audience);
                    })
                }))),
            );
        }
        items.push(MenuItem::separator(SharedString::from(format!(
            "{key}-audience"
        ))));
        items.push(match hidden {
            true => MenuItem::new(
                SharedString::from(format!("{key}-show")),
                t!("profile-menu-show"),
            )
            .icon("icons/plus.svg")
            .on_click(act(Box::new(move |this, cx| {
                this.rearrange(cx, |layout| layout.show(kind))
            }))),
            false => MenuItem::new(
                SharedString::from(format!("{key}-hide")),
                t!("profile-menu-hide"),
            )
            .icon("icons/eye-off.svg")
            .on_click(act(Box::new(move |this, cx| {
                this.rearrange(cx, |layout| layout.hide(kind))
            }))),
        });

        Picker::icon(key, &self.popovers, "icons/ellipsis.svg")
            .ghost()
            .tooltip("profile-card-menu")
            .name(t!(
                "profile-card-menu-named",
                card = i18n::lookup(title_key(kind), None).to_string()
            ))
            .width(Picker::WIDE)
            .items(items)
            .into_any_element()
    }

    fn now_playing(&self, cx: &mut Context<Self>) -> AnyElement {
        match Sonora::global(cx).playback.read(cx).track().cloned() {
            Some(track) => {
                let key = occurrence_keys(std::slice::from_ref(&track)).remove(0);
                track_card("profile-now", key, 0, 1, &track, None)
            }
            None => Vacancy::new(t!("profile-nothing-playing"))
                .spoken("profile-idle")
                .into_any_element(),
        }
    }

    /// The most played songs in `range`, counted from the plays this computer kept.
    fn top_tracks(&self, range: Range, cx: &mut Context<Self>) -> AnyElement {
        let history = Sonora::global(cx).history.read(cx);
        let tops = top_tracks(history.tracks(), range.since(now()), LISTED);
        if tops.is_empty() {
            return loading_or(history.state(), "profile-top-none", cx);
        }
        let count = tops.len();
        let tracks: Vec<Track> = tops.iter().map(|(track, _)| track.clone()).collect();
        div()
            .flex()
            .flex_col()
            .children(tops.iter().zip(occurrence_keys(&tracks)).enumerate().map(
                |(index, ((track, plays), key))| {
                    track_card("profile-top", key, index, count, track, Some(*plays))
                },
            ))
            .child(source_note(cx))
            .into_any_element()
    }

    /// The most played artists in `range`, counted from the plays this computer kept.
    fn top_artists(&self, range: Range, cx: &mut Context<Self>) -> AnyElement {
        let history = Sonora::global(cx).history.read(cx);
        let tops = top_artists(history.tracks(), range.since(now()), LISTED);
        if tops.is_empty() {
            return loading_or(history.state(), "profile-top-none", cx);
        }
        let count = tops.len();
        div()
            .flex()
            .flex_col()
            .children(tops.into_iter().enumerate().map(|(index, artist)| {
                Card::new(
                    SharedString::from(format!("profile-artist-{}", artist.name)),
                    SharedString::from(artist.name.to_string()),
                )
                .cover(artist.cover.as_deref().map(str::to_owned))
                .circle()
                .fallback("icons/user-round.svg")
                .meta(t!("profile-plays", count = artist.plays))
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
            }))
            .child(source_note(cx))
            .into_any_element()
    }

    /// The last plays, newest first, a song played twice listed at each play.
    fn recent(&self, cx: &mut Context<Self>) -> AnyElement {
        let history = Sonora::global(cx).history.read(cx);
        let tracks: Vec<Track> = history.tracks().iter().take(LISTED).cloned().collect();
        if tracks.is_empty() {
            return loading_or(history.state(), "profile-recent-none", cx);
        }
        let count = tracks.len();
        div()
            .flex()
            .flex_col()
            .children(tracks.iter().zip(occurrence_keys(&tracks)).enumerate().map(
                |(index, (track, key))| {
                    track_card("profile-recent", key, index, count, track, None)
                },
            ))
            .into_any_element()
    }

    /// The playlists the listener pinned, or their first ones until they choose, or the library's
    /// playlists to choose from while the chooser is open.
    fn pinned(&self, chosen: &Option<Vec<ItemId>>, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let shelf = self.session.read(cx).primary_shelf();
        let library = Sonora::global(cx).library.read(cx);
        let state = library.state(shelf);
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
            let count = playlists.len();
            let full = picked.len() >= PINNED;
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    Label::new(t!("profile-choose-playlists", max = PINNED))
                        .spoken("profile-choose-playlists")
                        .text_color(theme.muted_foreground)
                        .text_size(theme.text(Text::Small)),
                )
                .children(playlists.into_iter().enumerate().map(|(index, playlist)| {
                    let on = picked.contains(&playlist.id);
                    let id = playlist.id.clone();
                    let base = picked.clone();
                    div()
                        .id(SharedString::from(format!(
                            "profile-choose-{}",
                            playlist.id.text()
                        )))
                        .aria_position_in_set(index + 1)
                        .aria_size_of_set(count)
                        .child(
                            Checkbox::new(
                                SharedString::from(format!(
                                    "profile-choose-box-{}",
                                    playlist.id.text()
                                )),
                                on,
                            )
                            .label(playlist.name)
                            .disabled(!on && full)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let mut next = base.clone();
                                    match next.iter().position(|held| *held == id) {
                                        Some(at) => {
                                            next.remove(at);
                                        }
                                        None => next.push(id.clone()),
                                    }
                                    this.keep(cx, |kept| kept.pinned = Some(next));
                                },
                            )),
                        )
                }))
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
        let count = shown.len();
        div()
            .flex()
            .flex_col()
            .children(shown.into_iter().enumerate().map(|(index, playlist)| {
                let id = SharedString::from(playlist.id.text());
                let detail = match playlist.track_count {
                    0 => SharedString::default(),
                    count => t!("profile-playlist-tracks", count = count),
                };
                Card::new(
                    SharedString::from(format!("profile-playlist-{id}")),
                    playlist.name,
                )
                .cover(playlist.cover)
                .fallback("icons/list-music.svg")
                .meta(detail)
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .press(move |_, window, cx| {
                    ProfileDialog::leave_for(Destination::Playlist(id.clone()), window, cx)
                })
            }))
            .into_any_element()
    }

    /// The first albums the listener saved, and how many there are in all.
    fn albums(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let shelf = self.session.read(cx).primary_shelf();
        let library = Sonora::global(cx).library.read(cx);
        let state = library.state(shelf);
        if let Some(waiting) = unready(state, cx) {
            return waiting;
        }
        let albums = state.albums();
        if albums.is_empty() {
            return Vacancy::new(t!("profile-albums-none"))
                .spoken("profile-albums-none")
                .into_any_element();
        }
        let total = albums.len();
        let shown: Vec<_> = albums.iter().take(LISTED - 1).cloned().collect();
        let count = shown.len();
        div()
            .flex()
            .flex_col()
            .children(shown.into_iter().enumerate().map(|(index, album)| {
                let id = SharedString::from(album.id.text());
                Card::new(
                    SharedString::from(format!("profile-album-{}", album.id.text())),
                    album.name,
                )
                .cover(album.cover)
                .fallback("icons/disc-3.svg")
                .meta(SharedString::from(album.artists))
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .press(move |_, window, cx| {
                    ProfileDialog::leave_for(Destination::Album(id.clone()), window, cx)
                })
            }))
            .child(
                Label::new(t!("profile-albums-total", count = total))
                    .spoken("profile-albums-total")
                    .text_color(theme.muted_foreground)
                    .text_size(theme.text(Text::Small)),
            )
            .into_any_element()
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

/// The Fluent key naming a range.
fn range_key(range: Range) -> &'static str {
    match range {
        Range::Week => "profile-range-week",
        Range::Month => "profile-range-month",
        Range::All => "profile-range-all",
    }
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

/// The line under a top list saying where its counts come from.
fn source_note(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .pt_2()
        .child(
            Label::new(t!("profile-top-source"))
                .text_color(theme.muted_foreground)
                .text_size(theme.text(Text::Small)),
        )
        .into_any_element()
}

/// One track as a card with its cover and artists, opening the track's page, its element id
/// made of `kind` and `key`, and `plays` beside the artists when given. A track with no id to
/// open draws the same card with nothing to press.
fn track_card(
    kind: &'static str,
    key: SharedString,
    index: usize,
    count: usize,
    track: &Track,
    plays: Option<usize>,
) -> AnyElement {
    // legacy radio station plays have no page to open
    let destination = track.id.as_ref().and_then(|id| match id {
        TrackId::Station(_) => None,
        id => Some(Destination::Song(SharedString::from(id.to_string()))),
    });
    let meta = match plays {
        Some(plays) => t!(
            "profile-track-plays",
            artists = track.artists.to_string(),
            count = plays
        ),
        None => SharedString::from(track.artists.to_string()),
    };
    Card::new(
        SharedString::from(format!("{kind}-{key}")),
        track.name.clone(),
    )
    .cover(track.cover.as_deref().map(str::to_owned))
    .fallback("icons/music.svg")
    .meta(meta)
    .aria_position_in_set(index + 1)
    .aria_size_of_set(count)
    .when_some(destination, |card, destination| {
        card.press(move |_, window, cx| ProfileDialog::leave_for(destination.clone(), window, cx))
    })
    .into_any_element()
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

/// One card of the demo listener: their made-up songs, or a closed card when it is kept for
/// friends and the demo's request was not accepted.
fn demo_card(kind: CardKind, friendship: Friendship, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let key = card_key(kind);
    let friends_only = demo::visibility(kind) == Visibility::Friends;
    let title = match kind.ranged() {
        true => t!(
            "profile-card-ranged",
            card = i18n::lookup(title_key(kind), None).to_string(),
            range = i18n::lookup(range_key(Range::Month), None).to_string()
        ),
        false => i18n::lookup(title_key(kind), None),
    };
    let card = InfoCard::new(title)
        .spoken(SharedString::from(format!("{key}-demo")))
        .p(theme.metrics.pad * 1.5)
        .gap(theme.metrics.pad * 1.5)
        .when(friends_only, |card| {
            card.action(
                Label::new(t!("profile-visibility-friends-short"))
                    .icon("icons/lock.svg")
                    .text_color(theme.muted_foreground)
                    .text_size(theme.text(Text::Small)),
            )
        });
    if friends_only && friendship != Friendship::Friends {
        return card
            .child(
                Vacancy::new(t!("profile-demo-friends-only", name = demo::NAME))
                    .icon("icons/lock.svg")
                    .spoken(SharedString::from(format!("{key}-demo-closed"))),
            )
            .into_any_element();
    }
    let songs: Vec<&demo::Song> = match kind {
        CardKind::NowPlaying => vec![&demo::NOW_PLAYING],
        CardKind::TopTracks => demo::TOP_TRACKS.iter().collect(),
        CardKind::TopArtists => demo::TOP_ARTISTS.iter().collect(),
        CardKind::Recent => demo::RECENT.iter().collect(),
        CardKind::PinnedPlaylists => demo::PLAYLISTS.iter().collect(),
        CardKind::SavedAlbums => demo::ALBUMS.iter().collect(),
    };
    let count = songs.len();
    let (icon, circle) = match kind {
        CardKind::TopArtists => ("icons/user-round.svg", true),
        CardKind::PinnedPlaylists => ("icons/list-music.svg", false),
        CardKind::SavedAlbums => ("icons/disc-3.svg", false),
        _ => ("icons/music.svg", false),
    };
    card.children(songs.into_iter().enumerate().map(|(index, song)| {
        let meta = match kind {
            CardKind::TopTracks => t!(
                "profile-track-plays",
                artists = song.artist,
                count = song.plays
            ),
            CardKind::TopArtists => t!("profile-plays", count = song.plays),
            CardKind::PinnedPlaylists => t!("profile-playlist-tracks", count = song.plays),
            _ => SharedString::from(song.artist),
        };
        Card::new(
            SharedString::from(format!("{key}-demo-{index}")),
            SharedString::from(song.title),
        )
        .cover(None)
        .fallback(icon)
        .when(circle, Card::circle)
        .meta(meta)
        .aria_position_in_set(index + 1)
        .aria_size_of_set(count)
    }))
    .into_any_element()
}
