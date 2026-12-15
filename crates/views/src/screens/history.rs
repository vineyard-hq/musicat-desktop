use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Render, ScrollHandle, SharedString, Window, div,
};
use i18n::t;
use music::Track;
use state::{History, HistoryState, Musicat, Network, Playback};
use ui::{
    ActiveTheme as _, Button, Label, Listing as _, Modal, Scrollbar, TableDelegate, TableEvent,
    TableState, runtime,
};

use crate::chrome::{Searchable, Tool, Toolbar, Tooled};
use crate::shared::blend::Joined;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::Page;
use crate::shared::stage::Stage;
use crate::shared::tracks::{
    HISTORY_COLUMNS, PlaybackStatus, TrackSource, TrackTable as _, Tracks, playback_status,
};
use crate::shared::trouble;

struct HistoryTracks(Entity<History>);

impl Tracks for HistoryTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        self.0.read(cx).tracks().into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        matches!(self.0.read(cx).state(), HistoryState::Loading)
    }
}

pub(crate) struct HistoryView {
    /// What playback showed when this page last redrew for it, so a notify that changes none
    /// of it, such as a volume step, leaves the page alone.
    playback_status: PlaybackStatus,
    history: Entity<History>,
    scrollbar: Entity<Scrollbar>,
    table: Entity<TableState<TrackSource>>,
    toolbar: Entity<Toolbar>,
    clearing: bool,
}

impl HistoryView {
    /// The scrollbar of the page, whose place Back and Forward keep.
    pub(crate) fn page_bar(&self) -> Entity<Scrollbar> {
        self.scrollbar.clone()
    }

    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.table.deselect(cx);
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        history: Entity<History>,
        playback: Entity<Playback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let width = Page::table_width(window, cx);
        let id = cx.entity_id();
        let scrollbar = cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id));
        let table = cx.new(|cx| {
            let menu = cx.new(|_| Scrollbar::inset().watching(id));
            crate::shared::tracks::follow_downloads(cx);
            let source = TrackSource::new(
                HISTORY_COLUMNS,
                HistoryTracks(history.clone()),
                playback.clone(),
                menu,
                cx,
            )
            .with_history(history.clone())
            .with_liked(Musicat::global(cx).library.clone())
            .table(cx.weak_entity());
            TableState::new(TableDelegate::new(source, width, cx), cx).follow(&scrollbar, cx)
        });

        let chrome = crate::chrome::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe(&history, |this, _, cx| {
            this.table.rebuild(cx);
            cx.notify();
        })
        .detach();
        let current_playback = playback_status(&playback, cx);
        cx.observe(&playback, |this, playback, cx| {
            if !this.playback_status.changed(&playback, cx) {
                return;
            }
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |this, _, cx| {
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&table, |this, _, event, cx| match event {
            TableEvent::DoubleClicked(display) => this.table.play(*display, cx),
            TableEvent::Activated(display) => this.table.play_or_toggle(*display, cx),
            TableEvent::Removed => this.table.drop_picked(cx),
            _ => {}
        })
        .detach();

        let toolbar = Toolbar::searchable(&cx.entity(), cx);
        Self {
            playback_status: current_playback,
            history,
            scrollbar,
            table,
            toolbar,
            clearing: false,
        }
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.history.update(cx, |history, cx| history.refresh(cx));
    }

    fn note(&self, cx: &App) -> Option<AnyElement> {
        let history = self.history.read(cx);
        let note = match history.state() {
            HistoryState::Loading => return None,
            HistoryState::Failed => {
                // the reason tells a lost connection from any other failure. Offline mode reads
                // the history kept on this computer, so its failure stays one to try again.
                let reason = history.error().unwrap_or_default().to_owned();
                let history = self.history.clone();
                let retry = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    // a refresh keeps the plays already loaded until new ones land
                    history.update(cx, |history, cx| history.refresh(cx))
                };
                let failure = match Network::offline(cx) {
                    true => trouble::local_failure("history-lost", retry),
                    false => trouble::lost(
                        "history-lost",
                        t!("history-not-loaded"),
                        Some(&reason),
                        retry,
                        cx,
                    ),
                };
                return Some(failure.into_any_element());
            }
            _ if self.table.row_count(cx) > 0 => return None,
            _ if self.table.filtering(cx) => t!("library-no-matches"),
            _ => t!("history-empty"),
        };
        Some(
            Label::new(note)
                .vacant()
                .status("history-empty")
                .into_any_element(),
        )
    }

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let (count, duration) = {
            let history = self.history.read(cx);
            let tracks = history.tracks();
            let duration: std::time::Duration = tracks.iter().map(|track| track.duration).sum();
            (tracks.len(), duration)
        };
        let mut strip = HeroMetaStrip::new().text(t!("count-songs", count = count));
        if !duration.is_zero() {
            strip = strip.text(runtime(duration));
        }

        PageHero::new("history-hero", t!("nav-history"))
            .fallback("icons/rotate-ccw-clock.svg")
            .accent()
            .when(Stage::shown(cx), PageHero::shadowed)
            .eyebrow(t!("kind-playlist"))
            .meta(strip)
            .actions(
                div().flex().items_center().child(
                    Button::new("clear-history")
                        .outline()
                        .icon("icons/trash-2.svg")
                        .label(t!("history-clear"))
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clearing = true;
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    }

    fn confirmation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Modal::new("clear-history", t!("history-clear-title"))
            .detail(t!("history-clear-confirm"))
            .action(
                Button::new("cancel-clear-history")
                    .ghost()
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
            )
            .action(
                Button::new("apply-clear-history")
                    .destructive()
                    .label(t!("common-delete"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.history.update(cx, |history, cx| history.clear(cx));
                        this.dismiss(cx);
                    })),
            )
            .on_dismiss(cx.listener(|this, _, _, cx| this.dismiss(cx)))
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.clearing = false;
        cx.notify();
    }
}

impl Render for HistoryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inset = cx.theme().metrics.inset;
        let note = self.note(cx);
        let page = Page::new("history-page", &self.scrollbar)
            .pt(inset)
            .pb(inset)
            .child(Stage::new(self.header(cx), &self.scrollbar).accent())
            .table(&self.table)
            .when_some(note, |this, note| this.child(note));

        div()
            .size_full()
            .child(page)
            .when(self.clearing, |this| this.child(self.confirmation(cx)))
    }
}

impl Searchable for HistoryView {
    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.table.set_query(query, cx);
        cx.notify();
    }

    fn hint() -> SharedString {
        "filter-history".into()
    }
}

impl Tooled for HistoryView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, _cx: &App) -> Vec<Tool> {
        Vec::new()
    }
}
