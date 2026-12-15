//! What the listener has to do with a song, as its page tells them.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{App, FontWeight, SharedString, Window, div};
use i18n::t;
use music::TrackId;
use router::Destination;
use state::{Musicat, Peek, Shelf, Spot};
use ui::{ActiveTheme as _, InlineLink, InlineLinks, Text};

use super::rail::Rail;
use crate::shared::ahead::rest;
use crate::shared::format::{relative_stamp, stamp};
use crate::shared::shelved::routed;

/// What the listener has to do with a song: how often they played it and when last, as far as
/// their history goes, when they liked it, which of their own playlists hold it and whether it
/// is downloaded.
#[derive(IntoElement)]
pub(crate) struct Yours {
    /// How many plays the history holds, and the Unix time of the last.
    plays: Option<(usize, i64)>,
    /// Whether the listener liked the song, with the Unix time they did where their library
    /// tells it. A service that keeps no day for a favorite still has it liked.
    liked: Option<Option<i64>>,
    /// Whether the song is downloaded.
    downloaded: bool,
    /// The listener's playlists that hold the song, each as the link that opens it.
    playlists: Vec<InlineLink>,
}

impl Yours {
    /// What the listener has to do with the song `id`, of which the history holds `plays`.
    /// `None` for a song they neither played nor kept in any way.
    pub(crate) fn of(id: &TrackId, plays: Option<(usize, i64)>, cx: &App) -> Option<Self> {
        let library = Musicat::global(cx).library.read(cx);
        // the day the tables show under Date liked, else the one the favorite row keeps
        let day = library
            .track_liked_at(id)
            .or_else(|| library.track_saved_at(id));
        let liked = liked(library.saved(id), day);
        let downloaded = id.provider().is_some_and(|id| state::downloaded(id, cx));
        let playlists: Vec<InlineLink> = library
            .state(playlist_shelf(id))
            .playlists()
            .iter()
            .filter(|playlist| library.holds(&playlist.id, id) == Some(true))
            .map(|playlist| InlineLink::new(playlist.name.clone(), Some(playlist.id.text().into())))
            .collect();
        (plays.is_some() || liked.is_some() || downloaded || !playlists.is_empty()).then_some(
            Self {
                plays,
                liked,
                downloaded,
                playlists,
            },
        )
    }
}

impl RenderOnce for Yours {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = *cx.theme();
        let line = window.line_height();
        let caption = |id: &'static str, text: SharedString| {
            div()
                .id(id)
                .role(Role::Label)
                .aria_value(text.clone())
                .min_w_0()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let said = |id: &'static str, text: SharedString| {
            div()
                .id(id)
                .role(Role::Label)
                .aria_value(text.clone())
                .font_weight(FontWeight::MEDIUM)
                .child(text)
        };
        // one fact: what it is about as an icon beside its first line, then the lines
        let fact = |icon: &'static str| {
            div().flex().gap_3().min_w_0().child(
                div().flex().flex_none().items_center().h(line).child(
                    gpui::svg()
                        .size(theme.text(Text::Body))
                        .path(icons::path(icon))
                        .text_color(theme.muted_foreground),
                ),
            )
        };
        let lines = || div().flex().flex_col().flex_1().min_w_0();

        let plays = self.plays.map(|(count, last)| {
            fact("icons/play.svg").child(
                lines()
                    .child(said(
                        "song-yours-plays",
                        t!("song-yours-plays", count = count),
                    ))
                    .child(caption("song-yours-last", relative_stamp(Some(last)))),
            )
        });
        let liked = self.liked.map(|at| {
            let said_liked = match at {
                Some(at) => {
                    let date = stamp(Some(at));
                    t!("song-yours-liked", date = date.as_ref())
                }
                None => t!("song-yours-liked-undated"),
            };
            fact("icons/heart.svg").child(lines().child(said("song-yours-liked", said_liked)))
        });
        let playlists = (!self.playlists.is_empty()).then(|| {
            let count = self.playlists.len();
            let names = self
                .playlists
                .iter()
                .map(|playlist| playlist.label.as_ref())
                .collect::<Vec<_>>()
                .join(", ");
            fact("icons/list-music.svg").child(
                lines()
                    .child(
                        InlineLinks::new(
                            "song-yours-playlists",
                            self.playlists,
                            names,
                            theme.foreground,
                        )
                        .wrap()
                        .font_weight(FontWeight::MEDIUM)
                        .on_click(|id, cx| router::navigate(Destination::Playlist(id), cx))
                        .on_rest(|id, resting, cx| {
                            rest(Peek::Playlist(routed(&id), 0), Spot::Link, resting, cx)
                        }),
                    )
                    .child(caption(
                        "song-yours-filed",
                        t!("song-yours-playlists", count = count),
                    )),
            )
        });
        let downloaded = self.downloaded.then(|| {
            fact("icons/download.svg")
                .child(lines().child(said("song-yours-downloaded", t!("filter-downloaded"))))
        });

        div()
            .id("song-yours")
            .role(Role::Group)
            .aria_label(t!("song-yours"))
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .pb_3()
                    .child(Rail::head("song-yours-heading", t!("song-yours"))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(plays)
                    .children(liked)
                    .children(playlists)
                    .children(downloaded),
            )
    }
}

/// Whether a song is liked, as a favorite `saved` or one with a `day` it was liked, with that
/// day when known. A favorite the service keeps no day for is liked all the same.
fn liked(saved: bool, day: Option<i64>) -> Option<Option<i64>> {
    (saved || day.is_some()).then_some(day)
}

/// The shelf whose playlists may hold the song `id`. An outside song sits on no shelf, yet the
/// account's playlists can take one, while a local playlist never does. Which of them hold it
/// is read from the playlists the library already keeps, so the account is never asked.
fn playlist_shelf(id: &TrackId) -> Shelf {
    Shelf::of_track(id).unwrap_or(Shelf::Streaming)
}

#[cfg(test)]
mod tests {
    use music::TrackId;
    use state::Shelf;

    use super::{liked, playlist_shelf};

    #[test]
    fn a_favorite_without_a_day_is_still_liked() {
        assert_eq!(liked(true, None), Some(None));
        assert_eq!(liked(true, Some(1_700_000_000)), Some(Some(1_700_000_000)));
        assert_eq!(liked(false, None), None);
    }

    #[test]
    fn an_outside_song_is_looked_for_in_the_accounts_playlists() {
        let outside = TrackId::outside(music::SOUNDCLOUD, "42");
        assert_eq!(playlist_shelf(&outside), Shelf::Streaming);
        let file = TrackId::Local("song.flac".into());
        assert_eq!(playlist_shelf(&file), Shelf::Local);
    }
}
