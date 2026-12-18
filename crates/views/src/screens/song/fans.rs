//! Who plays a song the most, as its page shows where the provider ranks fans.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, ElementId, FocusHandle, FontWeight, SharedString, Window, div};
use i18n::t;
use music::{Fan, Fans};
use router::Destination;
use state::{Peek, SongDetail};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Avatar, Button, Choices, Initials, KeyboardStop as _, Label, Stop, TabBar,
    Text, WalksChoices as _, tabular,
};

use super::rail::Rail;
use crate::shared::format;
use crate::shared::person_row::{opening, person_row};

/// How wide a fan's place on the board is, in the small text it is set in, so one to five line
/// up.
const PLACE: f32 = 1.2;

/// Who played the song the most, of all time or in its first days as the tabs pick, where the
/// provider ranks both. Each row opens the fan's own page. The pick is kept per song, so
/// another song opens on its top fans again.
#[derive(IntoElement)]
pub(crate) struct FansBoard {
    /// What the board's own state is kept under, which names the song.
    key: ElementId,
    fans: Fans,
}

impl FansBoard {
    /// The board of the song `detail` has open, or `None` when its provider ranks no fans.
    pub(crate) fn of(detail: &SongDetail) -> Option<Self> {
        let id = detail.id()?;
        let fans = detail.fans().filter(|fans| !fans.is_empty())?.clone();
        Some(Self {
            key: SharedString::from(format!("song-fans-{id}")).into(),
            fans,
        })
    }
}

impl RenderOnce for FansBoard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = *cx.theme();
        let pad = theme.metrics.pad;
        let first_picked = window.use_keyed_state(self.key, cx, |_, _| false);
        let (top, first) = (!self.fans.top.is_empty(), !self.fans.first.is_empty());
        let showing_first = first && (*first_picked.read(cx) || !top);
        let tab = |id: &'static str, label: SharedString, choice: bool| {
            let picked = first_picked.clone();
            Button::new(id)
                .small()
                .ghost()
                .label(label)
                .selected(showing_first == choice)
                .on_click(move |_, _, cx| {
                    picked.update(cx, |picked, cx| {
                        *picked = choice;
                        cx.notify();
                    });
                })
        };
        let tabs = (top && first).then(|| {
            TabBar::new("song-fans-boards")
                .name(t!("song-fans-boards"))
                .flex_none()
                .items([
                    tab("song-fans-top", t!("song-fans-top"), false),
                    tab("song-fans-first", t!("song-fans-first"), true),
                ])
        });
        let (fans, caption) = match showing_first {
            true => (
                self.fans.first,
                t!("song-fans-first-caption", days = self.fans.first_days),
            ),
            false => (self.fans.top, t!("song-fans-top-caption")),
        };
        let count = fans.len();
        // the rows that open a page are one stop for Tab, walked with the arrows
        let choices = Choices::keyed("song-fans-keys", window, cx);
        let linked = fans
            .iter()
            .enumerate()
            .filter(|(_, fan)| fan.page.is_some())
            .map(|(place, _)| place);
        choices.arrange(linked, None, window, cx);
        let rows: Vec<AnyElement> = fans
            .into_iter()
            .enumerate()
            .map(|(place, fan)| {
                let focus = fan.page.is_some().then(|| choices.focus(place, cx));
                fan_row(place, fan, focus, cx)
            })
            .collect();

        div()
            .id("song-fans")
            .role(Role::Group)
            .aria_label(t!("song-fans"))
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .min_w_0()
                    .child(Rail::head("song-fans-heading", t!("song-fans")))
                    .children(tabs),
            )
            .child(
                Label::new(caption)
                    .spoken("song-fans-caption")
                    .min_w_0()
                    .truncate()
                    .pb_2()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground),
            )
            // the rows pad themselves for their hover, so they step out by as much
            .child(
                div()
                    .id("song-fans-list")
                    .role(Role::List)
                    .set_size(count)
                    .flex()
                    .flex_col()
                    .mx(-pad)
                    .walks(&choices)
                    .children(rows),
            )
    }
}

/// One row of the board: the fan's place, face and name, and how many times they played the
/// song. It opens their page where they have one. The row is keyed by who the fan is, so it
/// keeps its id when the other board ranks them elsewhere, and `place`, counted from 0, only
/// tells screen readers where it stands.
fn fan_row(place: usize, fan: Fan, focus: Option<FocusHandle>, cx: &mut App) -> AnyElement {
    let theme = *cx.theme();
    let thumb = theme.metrics.thumb;
    let name = SharedString::from(fan.who.name.clone());
    let plays = plays(&fan);
    let face = match fan.who.avatar.clone() {
        Some(avatar) => Avatar::new(Some(avatar)).size(thumb).into_any_element(),
        None => Initials::new(name.clone(), thumb).into_any_element(),
    };
    let key = SharedString::from(format!("song-fan-{}", fan.who.id));
    let row = person_row(key, cx)
        .set_index(place)
        // a row with a page takes the link role from `Link` and is named by its label, and one
        // without stays a label, which AccessKit names by its value
        .map(|this| match fan.page.is_some() {
            true => this.aria_label(name.clone()),
            false => this.role(Role::Label).aria_value(name.clone()),
        })
        .aria_description(plays.clone())
        .child(
            div()
                .flex_none()
                .w(theme.text(Text::Small) * PLACE)
                .whitespace_nowrap()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .font_features(tabular())
                .child(SharedString::from((place + 1).to_string())),
        )
        .child(face)
        .child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(name),
                )
                .when(fan.verified, |this| {
                    this.child(
                        gpui::svg()
                            .flex_none()
                            .size(theme.text(Text::Small))
                            .path(icons::path("icons/circle-check.svg"))
                            .text_color(theme.primary),
                    )
                }),
        )
        .child(
            div()
                .flex_none()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .font_features(tabular())
                .child(plays),
        );
    match fan.page {
        Some(page) => opening(
            row.when_some(focus, |row, focus| {
                row.keyboard_stop(Stop::Link, &focus, cx)
            }),
            Destination::Artist(page.text().into()),
            Some(Peek::Artist(page)),
            cx,
        ),
        None => row.into_any_element(),
    }
}

/// How many times the fan played the song, as the board words it.
fn plays(fan: &Fan) -> SharedString {
    let shown = format::count(fan.plays);
    t!("song-fan-plays", count = fan.plays, shown = shown.as_ref())
}
