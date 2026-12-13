use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    Global, MouseButton, Pixels, Render, ScrollHandle, SharedString, Window, div, px,
};
use i18n::t;
use input::{POWERBAR_CONTEXT, PowerbarDetails, PowerbarQueue};
use router::Destination;
use state::{Hit, Playback, Search, Sonora};
use ui::{
    ActiveTheme as _, Button, Card, Cascade, Dismiss, Dropdown, Input, Kbd, Label, Perch, Room,
    Scrollbar, Scroller, SelectNext, SelectPrevious, Spinner, Submit, Text, Tipped as _, snapped,
};

use crate::chrome::Chrome;
use crate::shared::hits::{HitActions as _, HitCard as _};
use crate::shared::tracks::{PlaybackStatus, playback_status};
use crate::shared::trouble;

/// How many suggestions or recent picks the powerbar lists.
const MAX_HITS: usize = 7;
/// Maximum width of the title bar field and its dropdown, in covers.
const WIDTH: f32 = 3.2;
/// How tall the results may grow, as a share of the room under the title bar, before they scroll.
const REACH: f32 = 0.56;
/// How tall the band grows along the top of the results where rows fade out as they scroll away.
const FADE: Pixels = px(24.);

/// A title bar search. Editing a draft leaves the full results and the page behind it alone.
pub(crate) struct Powerbar {
    open: bool,
    input: Entity<Input>,
    search: Entity<Search>,
    playback: Entity<Playback>,
    playback_status: PlaybackStatus,
    hits: Vec<Hit>,
    cursor: Option<usize>,
    submitted: Entity<Search>,
    restore: Option<FocusHandle>,
    scroll: ScrollHandle,
    /// The results' scrollbar, which drives `scroll`.
    scrollbar: Entity<Scrollbar>,
    /// The results surfacing one after another as they arrive.
    cascade: Cascade,
}

/// What the quick search asks of the window around it.
pub(crate) enum PowerbarEvent {
    /// Hand a query from outside the quick search (such as a toast) to the search page.
    Search(String),
    /// Hand an explicit quick-search submission to the search page, with the quick search entity
    /// so its completed results can be adopted directly.
    Submit {
        query: String,
        quick: Entity<Search>,
    },
}

struct Installed(Entity<Powerbar>);
impl Global for Installed {}

impl EventEmitter<PowerbarEvent> for Powerbar {}

impl Powerbar {
    /// The widest field the title bar should leave room for.
    pub(crate) fn max_width(cx: &App) -> Pixels {
        cx.theme().metrics.cover * WIDTH
    }

    pub fn entity(
        search: Entity<Search>,
        submitted: Entity<Search>,
        window: &mut Window,
        playback: Entity<Playback>,
        cx: &mut App,
    ) -> Entity<Self> {
        // The field's blur subscription and submitted search belong to this window. Reopening
        // from the tray installs a fresh pair.
        let bar = cx.new(|cx| {
            let current_status = playback_status(&playback, cx);

            let input = cx.new(|cx| {
                Input::new("powerbar-label", cx)
                    .name("powerbar-title")
                    .icon("icons/search.svg")
                    .control()
                    .clearable()
            });
            cx.observe(&input, |this: &mut Powerbar, input, cx| {
                if !this.open {
                    return;
                }
                let query = input.read(cx).text().trim().to_owned();
                // A new query starts the keyboard cursor over, while a caret move or a
                // selection in the field leaves it where it was.
                let query = match Sonora::global(cx).links.read(cx).recognizes(&query, cx) {
                    true => "",
                    false => &query,
                };
                if this.search.read(cx).query() == query {
                    // History and pasted links both leave the provider query empty.
                    if query.is_empty() {
                        this.rebuild_items(cx);
                    }
                    return;
                }
                this.cursor = None;
                this.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
                this.search.update(cx, |search, cx| search.ask(query, cx));
                // An emptied field goes back to the search history, which no answer brings.
                this.rebuild_items(cx);
                cx.notify();
            })
            .detach();

            cx.observe(&search, |this: &mut Powerbar, _, cx| {
                this.rebuild_items(cx);
            })
            .detach();

            cx.observe(&playback, |this: &mut Powerbar, playback, cx| {
                let current = playback_status(&playback, cx);
                if this.playback_status != current {
                    this.playback_status = current;
                    cx.notify();
                }
            })
            .detach();

            // An artist link in a result navigates on its own, so the panel goes away with
            // any move to another page. Focus stays with the new page.
            cx.observe(&router::trail(cx), |this: &mut Powerbar, _, cx| {
                this.open = false;
                this.restore = None;
                cx.notify();
            })
            .detach();
            let field = input.read(cx).focus_handle(cx);
            cx.on_blur(&field, window, |this: &mut Powerbar, _, cx| {
                if this.open {
                    this.open = false;
                    this.restore = None;
                    cx.notify();
                }
            })
            .detach();
            cx.observe(&submitted, |this: &mut Powerbar, _, cx| {
                if !this.open && this.on_search_page(cx) {
                    cx.notify();
                }
            })
            .detach();
            cx.observe(&Sonora::global(cx).settings.clone(), |_, _, cx| cx.notify())
                .detach();
            let chrome = Chrome::entity(cx);
            cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
            let scroll = ScrollHandle::new();
            let me = cx.entity_id();
            let scrollbar = cx.new(|_| Scrollbar::new(scroll.clone()).watching(me));

            Self {
                open: false,
                input,
                search,
                submitted,
                playback,
                playback_status: current_status,
                hits: Vec::new(),
                cursor: None,
                restore: None,
                scroll,
                scrollbar,
                cascade: Cascade::default(),
            }
        });
        cx.set_global(Installed(bar.clone()));
        bar
    }

    /// Opens the search page with the full results for `query`, as Enter in the panel does. A
    /// toast that offers another version of a song asks through here.
    pub(crate) fn search_for(query: String, cx: &mut App) {
        let Some(bar) = cx.try_global::<Installed>().map(|i| i.0.clone()) else {
            return;
        };
        bar.update(cx, |_, cx| cx.emit(PowerbarEvent::Search(query)));
    }

    pub fn toggle(window: &mut Window, cx: &mut App) {
        let Some(bar) = cx.try_global::<Installed>().map(|i| i.0.clone()) else {
            return;
        };
        bar.update(cx, |this, cx| {
            if this.open {
                this.close(window, cx);
            } else {
                this.show(window, cx);
            }
        });
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The fullscreen player keeps its pointer visible while the field is in use.
    pub fn active(cx: &App) -> bool {
        cx.try_global::<Installed>()
            .is_some_and(|i| i.0.read(cx).is_open())
    }

    fn on_search_page(&self, cx: &App) -> bool {
        matches!(router::trail(cx).read(cx).current(), Destination::Search)
    }

    /// The shortcut starts fresh. Clicking the displayed query edits it in place.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit("", window, cx);
    }

    fn edit(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            self.restore = window.focused(cx);
        }
        self.open = true;
        self.cursor = None;
        self.cascade.clear();
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        self.input.update(cx, |input, cx| {
            input.set_text(query.to_owned(), cx);
            input.focus(window, cx);
        });
        self.search.update(cx, |search, cx| search.ask(query, cx));
        self.rebuild_items(cx);
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.open = false;
        match self.restore.take() {
            Some(focus) => window.focus(&focus, cx),
            None => ui::FocusFallback::release(window, cx),
        }
        cx.notify();
    }

    fn rebuild_items(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        let hits = match self.recalling(cx) {
            true => recent(cx),
            false => self.search.read(cx).quick_hits(MAX_HITS, cx),
        };

        // Never activate a different result when an answer replaces the selected suggestion.
        if let Some(idx) = self.cursor {
            let picked = self.hits.get(idx).map(Hit::key);
            let found = picked.and_then(|key| hits.iter().position(|hit| hit.key() == key));
            self.cursor = found;
            if let Some(idx) = found {
                self.scroll.scroll_to_item(idx);
            }
        }
        self.hits = hits;
        cx.notify();
    }

    /// Moves the keyboard cursor to the result at `idx` and scrolls it into view. The keyboard
    /// itself stays in the field, so typing goes on refining the query.
    fn choose(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.cursor = Some(idx);
        self.scroll.scroll_to_item(idx);
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let total = self.hits.len();
        if total == 0 {
            return;
        }
        let idx = match self.cursor {
            None => 0,
            Some(i) => (i + 1).min(total - 1),
        };
        self.choose(idx, cx);
    }

    fn select_previous(
        &mut self,
        _: &SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self.cursor else {
            return;
        };
        // Up from the first result lets go of the list, the keyboard staying in the field.
        match current.checked_sub(1) {
            Some(idx) => self.choose(idx, cx),
            None => {
                self.cursor = None;
                cx.notify();
            }
        }
    }

    /// Enter: plays the chosen song at once and opens anything else. With no result chosen it
    /// opens the search page for what is typed.
    fn activate(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        match self.target() {
            Some(hit) => hit.enter(&self.playback, cx),
            None => return self.submit(window, cx),
        }
        self.close(window, cx);
    }

    /// A submitted query belongs to the results page even if a suggestion just arrived.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_owned();
        let links = Sonora::global(cx).links.clone();
        if !links.update(cx, |links, cx| links.open(&query, cx)) {
            cx.emit(PowerbarEvent::Submit {
                query,
                quick: self.search.clone(),
            });
        }
        self.close(window, cx);
    }

    /// Ctrl+Enter: opens the page of the chosen result, a song's included.
    fn details(&mut self, _: &PowerbarDetails, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.target() else {
            return;
        };
        hit.remember(cx);
        hit.open_page(cx);
        self.close(window, cx);
    }

    /// Shift+Enter: queues the chosen song. Other results have nothing to queue.
    fn queue(&mut self, _: &PowerbarQueue, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.target() else {
            return;
        };
        let Hit::Song(track) = &hit else {
            return;
        };
        let track = track.as_ref().clone();
        hit.remember(cx);
        self.playback
            .update(cx, |playback, cx| playback.enqueue(track, cx));
        self.close(window, cx);
    }

    /// Whether the panel lists the search history rather than answers to a query.
    fn recalling(&self, cx: &App) -> bool {
        self.input.read(cx).text().trim().is_empty()
    }

    /// Drops `hit` from the search history and the list, the keyboard cursor staying put.
    fn forget(&mut self, hit: &Hit, cx: &mut Context<Self>) {
        hit.forget(cx);
        self.rebuild_items(cx);
    }

    /// Drops every recent search of the active providers and empties the list.
    fn clear_recent(&mut self, cx: &mut Context<Self>) {
        Hit::clear_recent(cx);
        self.cursor = None;
        self.cascade.clear();
        self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        self.rebuild_items(cx);
    }

    /// The result the keys act on, the one under the keyboard cursor.
    fn target(&self) -> Option<Hit> {
        self.cursor.and_then(|idx| self.hits.get(idx)).cloned()
    }

    /// Whether `hit` is what plays right now, which turns its play button into pause.
    fn playing(&self, hit: &Hit, cx: &App) -> bool {
        match hit {
            Hit::Song(_) | Hit::Station(_) => {
                self.current(hit) && self.playback_status.1 == Some(true)
            }
            _ => hit
                .origin()
                .is_some_and(|origin| self.playback.read(cx).engaged(&origin, cx)),
        }
    }

    /// Whether `hit` is the song or station loaded in the player now, playing or paused.
    fn current(&self, hit: &Hit) -> bool {
        hit.plays()
            .is_some_and(|id| Some(id) == self.playback_status.0)
    }

    /// The card for one result, marked when the keyboard cursor rests on it and tinted when it
    /// is the song or station playing now.
    fn hit_row(
        &self,
        hit: &Hit,
        item_idx: usize,
        total: usize,
        on_open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_play: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> Card {
        let chosen = self.cursor == Some(item_idx);
        let current = self.current(hit);

        hit.card(item_idx, true, current, cx)
            .chosen(chosen)
            .aria_position_in_set(item_idx + 1)
            .aria_size_of_set(total)
            .when(chosen, |card| {
                card.aria_selected(true).aria_active_descendant()
            })
            .press(on_open)
            .play(self.playing(hit, cx), on_play)
    }

    /// One row per result in the order the search ranked them, each wrapped in its entrance.
    /// A row of the search history has a button that drops it.
    fn results(&self, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let total = self.hits.len();
        let recalling = self.recalling(cx);
        let muted = cx.theme().muted_foreground;
        self.hits
            .iter()
            .enumerate()
            .map(|(item_idx, hit)| {
                let shown = self.cascade.level(&hit.key(), window, cx);
                let opened = hit.clone();
                let played = hit.clone();
                let entered = self.playback.clone();
                let playback = self.playback.clone();
                let open_entity = cx.entity();
                let play_entity = cx.entity();
                let card = self.hit_row(
                    hit,
                    item_idx,
                    total,
                    move |_, window, cx| {
                        opened.enter(&entered, cx);
                        open_entity.update(cx, |this, cx| this.close(window, cx));
                    },
                    move |_, window, cx| {
                        played.toggle(&playback, cx);
                        play_entity.update(cx, |this, cx| this.close(window, cx));
                    },
                    cx,
                );
                let forgotten = hit.clone();
                let forget = cx.entity();
                let card = card.when(recalling, |card| {
                    card.collapsed_action(
                        Button::new("powerbar-forget")
                            .ghost()
                            .small()
                            .mr_1()
                            .icon("icons/x.svg")
                            .tooltip("search-forget")
                            .tint(muted)
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                forget.update(cx, |this, cx| this.forget(&forgotten, cx));
                            }),
                    )
                });
                Cascade::surface(card, shown).into_any_element()
            })
            .collect()
    }

    /// What shows under the field while there is a query and nothing to list for it: a spinner
    /// while the answer is on its way, the reason with a retry when the search failed, and "no
    /// matches" once it came back empty.
    fn quiet(&self, cx: &App) -> Option<AnyElement> {
        let search = self.search.read(cx);
        if search.query().is_empty() || !self.hits.is_empty() {
            return None;
        }
        if search.is_loading() {
            return Some(
                div()
                    .flex()
                    .justify_center()
                    .p(cx.theme().metrics.pad * 2.)
                    .child(Spinner::new("powerbar-loading"))
                    .into_any_element(),
            );
        }
        if let Some(reason) = search.error() {
            let again = self.search.clone();
            let query = search.query().to_owned();
            return Some(
                trouble::lost(
                    "powerbar-lost",
                    t!("trouble-not-loaded"),
                    Some(reason),
                    move |_, _, cx| again.update(cx, |search, cx| search.ask(&query, cx)),
                    cx,
                )
                .into_any_element(),
            );
        }
        Some(
            Label::new(t!("search-no-matches"))
                .vacant()
                .spoken("powerbar-empty")
                .into_any_element(),
        )
    }

    /// The row of key hints along the foot of the panel.
    /// The selection determines which actions are available.
    fn hints(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let target = self.target();
        let song = matches!(target, Some(Hit::Song(_)));
        let enter = match target {
            Some(Hit::Song(_) | Hit::Station(_)) => t!("common-play"),
            Some(_) => t!("powerbar-open"),
            None => t!("search-submit"),
        };
        let hint = |id: &'static str, keystroke: &'static str, label: SharedString| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1p5()
                .child(Kbd::new(keystroke).spoken(id))
                .child(label)
        };

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_4()
            .gap_y_1()
            .px(theme.metrics.pad * 2.)
            .py(theme.metrics.pad)
            .border_t_1()
            .border_color(theme.border)
            .text_size(theme.text(Text::Small))
            .text_color(theme.muted_foreground)
            .child(hint("powerbar-hint-enter", "enter", enter))
            .when(song, |this| {
                this.child(hint(
                    "powerbar-hint-details",
                    "secondary-enter",
                    t!("powerbar-song"),
                ))
                .child(hint(
                    "powerbar-hint-queue",
                    "shift-enter",
                    t!("powerbar-queue"),
                ))
            })
    }

    fn panel(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let reach = (window.viewport_size().height - theme.metrics.title_bar) * REACH;
        let tall = snapped(theme.metrics.list_row, window) * self.hits.len() as f32
            + snapped(theme.metrics.pad, window) * 2.;

        self.cascade
            .show(self.hits.iter().map(|hit| SharedString::from(hit.key())));
        let results = self.results(window, cx);
        let quiet = self.quiet(cx);
        let query = self.input.read(cx).text().trim();
        let action = match Sonora::global(cx).links.read(cx).recognizes(query, cx) {
            true => t!("search-open-link"),
            false => t!("powerbar-all", query = query.to_owned()),
        };

        div()
            .flex()
            .flex_col()
            .w_full()
            .when(self.recalling(cx) && !self.hits.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.pad)
                        .pl(theme.metrics.pad * 2.)
                        .pr(theme.metrics.pad)
                        .pt(theme.metrics.pad)
                        .child(
                            Label::new(t!("search-recent"))
                                .eyebrow()
                                .heading("powerbar-recent-heading", 2),
                        )
                        .child(
                            Button::new("powerbar-clear-recent")
                                .ghost()
                                .small()
                                .label(t!("search-clear"))
                                .name(t!("search-clear-recent"))
                                .tint(theme.muted_foreground)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.clear_recent(cx);
                                })),
                        ),
                )
            })
            .map(|this| match quiet {
                Some(quiet) => this.child(quiet),
                // The results stand as tall as their rows up to the reach, a definite height the
                // scroller can fill, and scroll from there.
                None => this.child(
                    div()
                        .id("powerbar-results")
                        .role(Role::ListBox)
                        .aria_label(match self.recalling(cx) {
                            true => t!("search-recent"),
                            false => t!("search-results"),
                        })
                        .flex()
                        .flex_col()
                        .w_full()
                        .h(tall.min(reach))
                        .child(
                            Scroller::new("powerbar-scroll", &self.scrollbar)
                                .fade_scrolled(FADE)
                                .flex()
                                .flex_col()
                                .p(theme.metrics.pad)
                                .children(results),
                        ),
                ),
            })
            .when(self.cursor.is_some(), |this| this.child(self.hints(cx)))
            .when(!query.is_empty(), |this| {
                this.child(
                    Button::new("powerbar-all")
                        .ghost()
                        .w_full()
                        .label(action)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
            })
            .into_any_element()
    }
}

impl Render for Powerbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let wide = Chrome::room(window, cx).fits(Room::Roomy);
        let field = div()
            .id("powerbar-field")
            .min_w_0()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        if !self.open {
            let query = match self.on_search_page(cx) {
                true => self.submitted.read(cx).query().to_owned(),
                false => String::new(),
            };
            let key = input::shown(
                "toggle-powerbar",
                Sonora::global(cx).settings.read(cx).keybinds(),
            );
            let tip = match key {
                Some(key) => t!("powerbar-shortcut", shortcut = Kbd::spelling(&key)),
                None => t!("powerbar-label"),
            };
            let button = Button::new("powerbar-show")
                .name(t!("powerbar-title"))
                .icon("icons/search.svg")
                .when(wide, |button| {
                    let label = match query.is_empty() {
                        true => t!("powerbar-label"),
                        false => SharedString::from(query.clone()),
                    };
                    button
                        .secondary()
                        .w_full()
                        .justify_start()
                        .px_3()
                        .gap_2()
                        .label(label)
                        .when(query.is_empty(), |button| {
                            button.tint(theme.muted_foreground)
                        })
                })
                .when(!wide, |button| button.small().ghost())
                .on_click(cx.listener(move |this, _, window, cx| this.edit(&query, window, cx)));
            return field
                .when(wide, |this| this.w_full())
                .tip_label(tip, Perch::Below)
                .child(button)
                .into_any_element();
        }
        let empty = self.hits.is_empty() && self.recalling(cx);
        let panel = self.panel(window, cx);
        field
            .w_full()
            .key_context(POWERBAR_CONTEXT)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::activate))
            .on_action(cx.listener(Self::queue))
            .on_action(cx.listener(Self::details))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                cx.stop_propagation();
                this.close(window, cx);
            }))
            .child(
                Dropdown::new("powerbar-dropdown", self.input.clone())
                    .w_full()
                    // Keep the recent-search heading and its action readable in a tight title bar.
                    .panel_min_width(theme.metrics.cover * 2.)
                    .open(!empty)
                    .child(panel),
            )
            .into_any_element()
    }
}

/// The latest of the search history, as many as the panel lists.
fn recent(cx: &App) -> Vec<Hit> {
    Hit::recent(cx).into_iter().take(MAX_HITS).collect()
}
