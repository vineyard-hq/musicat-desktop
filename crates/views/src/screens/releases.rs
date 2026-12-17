use std::collections::HashSet;
use std::rc::Rc;

use gpui::accesskit::{Role, Toggled};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Render, ScrollHandle, SharedString, Window, div,
};
use i18n::t;
use state::{
    Musicat, NewRelease, Playback, ReleaseGroup, ReleaseKind, ReleasePeriod, Releases,
    ReleasesState, release_groups,
};
use ui::InSet as _;
use ui::{ActiveTheme as _, Button, Card, Deck, Label, Scrollbar, Steady, Text, Vacancy, snapped};

use crate::chrome::Chrome;
use crate::shared::album_grid::CardGrid;
use crate::shared::card_walk::{CardWalk, Lay, Top};
use crate::shared::cards;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::{Page, Span};
use crate::shared::stage::Stage;
use crate::shared::tracks::{PlaybackStatus, playback_status};
use crate::shared::trouble;

/// How many rows of placeholder cards stand in for the feed while nothing has landed.
const PENDING_ROWS: usize = 2;

/// The releases of the followed artists, newest first, under a heading for this week, last
/// week and each month before, over a grid of its releases. Pills above the feed pick the kinds of release it shows.
pub(crate) struct ReleasesView {
    /// What playback showed when this page last redrew for it, so a notify that changes none
    /// of it, such as a volume step, leaves the page alone.
    playback_status: PlaybackStatus,
    releases: Entity<Releases>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    /// The kinds the feed shows. Appearances start hidden, since a busy guest would bury the
    /// artists' own releases.
    kinds: HashSet<ReleaseKind>,
    width: Steady,
}

impl ReleasesView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        releases: Entity<Releases>,
        playback: Entity<Playback>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&releases, |_, _, cx| cx.notify()).detach();
        let current_playback = playback_status(&playback, cx);
        cx.observe(&playback, |this, playback, cx| {
            if this.playback_status.changed(&playback, cx) {
                cx.notify();
            }
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let id = cx.entity_id();

        Self {
            playback_status: current_playback,
            releases,
            playback,
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id)),
            kinds: [
                ReleaseKind::Album,
                ReleaseKind::Single,
                ReleaseKind::Compilation,
            ]
            .into_iter()
            .collect(),
            width: Steady::default(),
        }
    }

    /// Fetches the feed unless it is loaded or loading.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.releases.update(cx, |releases, cx| releases.load(cx));
    }

    /// Shows or hides a kind. Showing appearances for the first time has the feed read them.
    fn toggle(&mut self, kind: ReleaseKind, cx: &mut Context<Self>) {
        if !self.kinds.remove(&kind) {
            self.kinds.insert(kind);
            if kind == ReleaseKind::AppearsOn {
                self.releases
                    .update(cx, |releases, cx| releases.show_appearances(cx));
            }
        }
        cx.notify();
    }

    /// The page hero, counting the `count` releases the chosen kinds show.
    fn header(&self, count: usize, cx: &App) -> AnyElement {
        let releases = self.releases.read(cx);
        let (done, total) = releases.progress();
        let strip = match releases.is_loading() && total > 0 {
            true => HeroMetaStrip::new()
                .text(t!("count-releases", count = count))
                .text(t!("releases-checking", done = done, total = total)),
            false => HeroMetaStrip::new().text(t!("count-releases", count = count)),
        };

        PageHero::new("releases-hero", t!("nav-releases"))
            .fallback("icons/bell.svg")
            .accent()
            .when(Stage::shown(cx), PageHero::shadowed)
            .when(releases.state() != ReleasesState::Unsupported, |hero| {
                hero.eyebrow(t!("releases-eyebrow")).meta(strip)
            })
            .into_any_element()
    }

    fn filters(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("releases-filters")
            .role(Role::Group)
            .aria_label(t!("releases-filters"))
            .flex()
            .flex_wrap()
            .gap_1()
            .children(ReleaseKind::ALL.into_iter().map(|kind| {
                let on = self.kinds.contains(&kind);
                Button::new(filter_id(kind))
                    .reachable()
                    .label(filter_label(kind))
                    .small()
                    .outline()
                    .selected(on)
                    .aria_toggled(Toggled::from(on))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(kind, cx)))
            }))
            .into_any_element()
    }

    /// What the page says instead of the feed, when it has nothing to show.
    fn note(&self, shown: usize, cx: &App) -> Option<AnyElement> {
        let releases = self.releases.read(cx);
        if releases.is_incomplete() {
            let feed = self.releases.clone();
            return Some(
                Vacancy::new(t!("releases-incomplete"))
                    .spoken("releases-incomplete")
                    .icon("icons/circle-alert.svg")
                    .action(
                        Button::new("releases-retry")
                            .reachable()
                            .label(t!("trouble-retry"))
                            .outline()
                            .on_click(move |_, _, cx| feed.update(cx, |feed, cx| feed.retry(cx))),
                    )
                    .into_any_element(),
            );
        }
        let label = match releases.state() {
            ReleasesState::Idle | ReleasesState::Loading => return None,
            ReleasesState::Unsupported if Musicat::global(cx).session.read(cx).guest() => {
                t!("releases-guest")
            }
            ReleasesState::Unsupported => t!("releases-unsupported"),
            ReleasesState::Offline => t!("releases-offline"),
            ReleasesState::Failed => {
                let reason = releases.error().map(str::to_owned);
                let feed = self.releases.clone();
                return Some(
                    trouble::lost(
                        "releases-lost",
                        t!("releases-not-loaded"),
                        reason.as_deref(),
                        move |_, _, cx| feed.update(cx, |feed, cx| feed.retry(cx)),
                        cx,
                    )
                    .into_any_element(),
                );
            }
            ReleasesState::Ready if shown > 0 => return None,
            ReleasesState::Ready if releases.progress().1 == 0 => t!("releases-no-artists"),
            ReleasesState::Ready if releases.releases().is_empty() => t!("releases-empty"),
            ReleasesState::Ready => t!("releases-filtered"),
        };

        Some(
            div()
                .id("releases-empty")
                .role(Role::Status)
                .aria_label(label.clone())
                .child(Vacancy::new(label).icon("icons/bell.svg").py_6())
                .into_any_element(),
        )
    }

    /// The width the cards span, held steady at rest.
    fn span(&self, window: &Window, cx: &App) -> Span {
        Page::span(window, cx.theme().metrics.inset * 2., cx).held(self.width.get())
    }

    /// Placeholder cards for a feed that has nothing to show yet.
    fn pending(&self, window: &Window, cx: &App) -> AnyElement {
        let grid = CardGrid::layout(self.span(window, cx), window);
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children((0..PENDING_ROWS).map(|row| {
                CardGrid::new(grid).children((0..grid.columns).map(move |column| {
                    let index = row * grid.columns + column;
                    Card::skeleton(("releases-skeleton", index))
                        .tile(grid.card)
                        .into_any_element()
                }))
            }))
            .into_any_element()
    }

    /// The feed: each period's heading, then its releases as one list, built a grid row at a
    /// time. Only the rows on screen are built, so hundreds of followed artists scroll as
    /// lightly as one.
    fn feed(
        &self,
        releases: Rc<Vec<NewRelease>>,
        groups: Rc<Vec<ReleaseGroup>>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let grid = CardGrid::layout(self.span(window, cx), window);
        let columns = grid.columns.max(1);
        let tile = Card::tile_height(grid.card, window, cx);
        let heading = snapped(window.rem_size() * 3., window);
        let gap = snapped(window.rem_size() * 1.5, window);

        let mut parts = Vec::with_capacity(groups.len() * 2);
        for group in 0..groups.len() {
            let period = groups[group].period;
            let total = groups[group].releases.len();
            let (id, name) = period_name(period);
            let releases = releases.clone();
            let seats_of = groups.clone();
            let playback = self.playback.clone();
            // each period's grid is one stop for Tab, its releases walked with the arrows
            let walk = CardWalk::open(SharedString::from(format!("{id}-keys")), window, cx);
            let top = Top::default();
            let lay = Lay::grid(total, columns, tile, gap, &top);
            let caret = walk.caret(&lay, window, cx);
            // A deck of its own per period, so the period's list holds every row of it.
            let deck = Deck::new(("releases-deck", group))
                .rows((0..total.div_ceil(columns)).map(|_| tile))
                .gap(gap)
                .draw(move |row, _, cx| {
                    let seats = &seats_of[group].releases;
                    let start = row * columns;
                    let end = (start + columns).min(seats.len());
                    let cards = (start..end).filter_map(|seat| {
                        let release = releases.get(seats[seat])?;
                        let id = SharedString::from(format!(
                            "release-{}-{}",
                            release.day, release.album.id
                        ));
                        Some(
                            cards::album_card(id, &release.album, &playback, cx)
                                .tile(grid.card)
                                .flat()
                                .set_index(seat)
                                .caret(caret == Some(seat))
                                .into_any_element(),
                        )
                    });
                    CardGrid::new(grid).children(cards).into_any_element()
                });
            parts.push(
                div()
                    .h(heading)
                    .flex_none()
                    .child(period_heading(period, cx))
                    .into_any_element(),
            );
            parts.push(
                walk.walked(
                    div()
                        .id(SharedString::from(format!("{id}-list")))
                        .list(name, Some(total)),
                    lay,
                    window,
                    cx,
                )
                .w_full()
                .flex_none()
                .child(deck)
                .child(top.measure())
                .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(gap)
            .children(parts)
            .into_any_element()
    }
}

impl Render for ReleasesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pad = cx.theme().metrics.inset;
        let span = Page::span(window, pad * 2., cx);
        self.width.glide(span.now(), span.sliding());

        let feed = self.releases.read(cx);
        let releases = feed.releases();
        let loading = feed.is_loading();
        let load_more = feed.can_load_more();
        let supported = feed.state() != ReleasesState::Unsupported;
        let groups = Rc::new(release_groups(&releases, &self.kinds));
        let shown = groups.len();
        let count = groups.iter().map(|group| group.releases.len()).sum();
        let body = match (shown, loading) {
            (0, true) => Some(self.pending(window, cx)),
            (0, false) => None,
            _ => Some(self.feed(releases, groups, window, cx)),
        };
        let note = self.note(shown, cx);

        Page::new("releases-page", &self.scrollbar)
            .py(pad)
            .child(Stage::new(self.header(count, cx), &self.scrollbar).accent())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .pt_6()
                    .px(pad)
                    .when(supported, |content| content.child(self.filters(cx)))
                    .children(note)
                    .children(body)
                    .when(load_more, |content| {
                        content.child(
                            div().flex().justify_center().child(
                                Button::new("releases-load-more")
                                    .reachable()
                                    .outline()
                                    .label(t!("releases-load-more"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.releases.update(cx, |feed, cx| feed.load_more(cx));
                                    })),
                            ),
                        )
                    }),
            )
    }
}

/// The heading over one period's releases: this week, last week, or the month's name, with
/// its year when that is not the current one.
fn period_heading(period: ReleasePeriod, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (id, label) = period_name(period);
    Label::new(label)
        .heading(id, 2)
        .size_full()
        .flex()
        .items_end()
        .text_size(theme.text(Text::Title))
        .font_weight(FontWeight::BOLD)
        .into_any_element()
}

/// The element id of a period's heading and the words it shows, which also name the period's
/// releases as a list.
fn period_name(period: ReleasePeriod) -> (SharedString, SharedString) {
    match period {
        ReleasePeriod::ThisWeek => ("releases-this-week".into(), t!("releases-this-week")),
        ReleasePeriod::LastWeek => ("releases-last-week".into(), t!("releases-last-week")),
        ReleasePeriod::Month { year, month } => {
            let id = SharedString::from(format!("releases-month-{year}-{month}"));
            let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
            let label = match year == now.date().year() {
                true => t!("releases-month", month = month),
                false => t!(
                    "releases-month-year",
                    month = month,
                    year = year.to_string()
                ),
            };
            (id, label)
        }
    }
}

/// The element id of a kind's filter pill.
fn filter_id(kind: ReleaseKind) -> &'static str {
    match kind {
        ReleaseKind::Album => "releases-filter-albums",
        ReleaseKind::Single => "releases-filter-singles",
        ReleaseKind::Compilation => "releases-filter-compilations",
        ReleaseKind::AppearsOn => "releases-filter-appears-on",
    }
}

/// A kind's filter pill label, resolved for the active language.
fn filter_label(kind: ReleaseKind) -> SharedString {
    match kind {
        ReleaseKind::Album => t!("releases-filter-albums"),
        ReleaseKind::Single => t!("releases-filter-singles"),
        ReleaseKind::Compilation => t!("releases-filter-compilations"),
        ReleaseKind::AppearsOn => t!("releases-filter-appears-on"),
    }
}
