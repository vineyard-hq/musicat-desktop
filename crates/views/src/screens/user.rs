use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Render, ScrollHandle, SharedString, Window, div};
use i18n::t;
use state::{Playback, Profile, Shelf};
use ui::InSet as _;
use ui::{ActiveTheme as _, Card, Label, Scrollbar, Steady};

use crate::chrome::Chrome;
use crate::shared::album_grid::CardGrid;
use crate::shared::card_walk::{CardWalk, Lay, Top};
use crate::shared::cards;
use crate::shared::format;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::{Page, Span};
use crate::shared::tracks::{PlaybackStatus, playback_status};
use crate::shared::trouble;

const FALLBACK: &str = "icons/user.svg";
const PENDING: usize = 6;

pub(crate) struct UserView {
    /// What playback showed when this page last redrew for it, so a notify that changes none
    /// of it, such as a volume step, leaves the page alone.
    playback_status: PlaybackStatus,
    profile: Entity<Profile>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    width: Steady,
}

impl UserView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        profile: Entity<Profile>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        let id = cx.entity_id();

        cx.observe(&profile, |this, _, cx| {
            this.scrollbar
                .read(cx)
                .scroll()
                .set_offset(gpui::Point::default());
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

        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();

        Self {
            playback_status: current_playback,
            profile,
            playback,
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id)),
            width: Steady::default(),
        }
    }

    fn header(&self, cx: &Context<Self>) -> impl IntoElement {
        let profile = self.profile.read(cx);
        let user = profile.user();
        let title = user
            .map(|user| SharedString::from(user.name.clone()))
            .or_else(|| profile.id().map(|id| SharedString::from(id.to_owned())))
            .unwrap_or_default();

        let mut strip = HeroMetaStrip::new();
        if let Some(followers) = user.and_then(|user| user.followers) {
            let value = format::count(followers);
            strip = strip.text(t!("user-followers", count = followers, value = &value));
        }
        if let Some(following) = user.and_then(|user| user.following) {
            let value = format::count(following);
            strip = strip.text(t!("user-following", count = following, value = &value));
        }

        PageHero::new("user-hero", title)
            .pending(user.is_none() && profile.is_loading())
            .cover(user.and_then(|user| user.avatar.clone()))
            .circle()
            .fallback(FALLBACK)
            .eyebrow(t!("user-eyebrow"))
            .meta(strip)
    }

    /// The width the cards span, held steady at rest.
    fn span(&self, window: &Window, cx: &App) -> Span {
        Page::span(window, cx.theme().metrics.inset * 2., cx).held(self.width.get())
    }

    fn playlists(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = CardGrid::layout(self.span(window, cx), window);
        let gap = ui::snapped(window.rem_size() * 1.5, window);
        let tile = Card::tile_height(layout.card, window, cx);
        // the grid is one stop for Tab, its cards walked with the arrows
        let walk = CardWalk::open("user-playlists-keys", window, cx);
        let top = Top::default();
        // skeletons are not cards to walk
        let total = match self.profile.read(cx) {
            profile if profile.is_loading() => 0,
            profile => profile.playlists().len(),
        };
        let lay = Lay::grid(total, layout.columns, tile, gap, &top);
        let caret = walk.caret(&lay, window, cx);
        let profile = self.profile.read(cx);
        let loading = profile.is_loading();
        let listed = profile.playlists();

        let cards = match loading {
            true => (0..PENDING)
                .map(|place| {
                    Card::skeleton(("user-pending", place))
                        .tile(layout.card)
                        .into_any_element()
                })
                .collect(),
            false => listed
                .iter()
                .enumerate()
                .map(|(place, playlist)| {
                    let id = SharedString::from(format!("user-playlist-{}", playlist.id));
                    let card = cards::playlist_card(id, playlist, &self.playback, cx)
                        .tile(layout.card)
                        .flat()
                        .set_index(place)
                        .caret(caret == Some(place));
                    ui::held(("user-playlist-card", place), card).into_any_element()
                })
                .collect::<Vec<_>>(),
        };
        let empty = cards.is_empty();
        // skeletons are not playlists, so a loading grid declares no count
        let count = (!loading).then_some(listed.len());

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child({
                let label = t!("user-playlists");
                Label::new(label)
                    .title()
                    .heading("user-playlists-heading", 2)
            })
            .when(empty, |this| {
                this.child(
                    Label::new(t!("user-playlists-empty"))
                        .vacant()
                        .status("user-playlists-empty"),
                )
            })
            .when(!empty, |this| {
                this.child(
                    walk.walked(
                        div()
                            .id("user-playlists-list")
                            .list(t!("user-playlists"), count),
                        lay,
                        window,
                        cx,
                    )
                    .relative()
                    .flex()
                    .flex_wrap()
                    .w_full()
                    .gap_x(layout.gap)
                    .gap_y(gap)
                    .children(cards)
                    .child(top.measure()),
                )
            })
    }
}

impl UserView {
    /// The page a profile that did not load shows instead of its header and playlists. Opening
    /// the same profile again is the retry, since a failed load leaves the page empty.
    fn failure(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.profile.read(cx).id()?.to_owned();
        let reason = match trouble::unreachable(Shelf::Streaming, cx) {
            true => None,
            false => Some(self.profile.read(cx).error()?.to_owned()),
        };
        let profile = self.profile.clone();

        Some(
            trouble::lost(
                "user-lost",
                t!("trouble-not-loaded"),
                reason.as_deref(),
                move |_, _, cx| {
                    let id = id.clone();
                    profile.update(cx, |profile, cx| profile.open(&id, cx));
                },
                cx,
            )
            .size_full()
            .into_any_element(),
        )
    }
}

impl Render for UserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(failure) = self.failure(cx) {
            return div()
                .id("user-failure")
                .role(Role::Alert)
                .flex()
                .flex_col()
                .size_full()
                .child(failure)
                .into_any_element();
        }

        let theme = *cx.theme();
        let pad = theme.metrics.inset;
        let span = Page::span(window, pad * 2., cx);
        self.width.glide(span.now(), span.sliding());

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                Page::new("user-page", &self.scrollbar)
                    .hold()
                    .side(pad)
                    .py(pad)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_8()
                            .child(self.header(cx))
                            .child(self.playlists(window, cx)),
                    ),
            )
            .into_any_element()
    }
}
