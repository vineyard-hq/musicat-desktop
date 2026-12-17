use std::rc::Rc;

use gpui::accesskit::Role;
use gpui::div;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Render, ScrollHandle, SharedString, Window};
use i18n::t;
use music::ItemId;
use router::{Destination, navigate};
use state::{Filed, Folder, FolderShuffle, Library, Playback, Shelf};
use ui::InSet as _;
use ui::{ActiveTheme as _, Button, Card, Deck, PinKind, Scrollbar, Steady, Vacancy, snapped};

use crate::chrome::Chrome;
use crate::shared::album_grid::CardGrid;
use crate::shared::card_walk::{CardWalk, Lay, Top};
use crate::shared::cards;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::{Page, Span};
use crate::shared::shelved::routed;
use crate::shared::tracks::{PlaybackStatus, playback_status};

/// One folder of playlists: the folders and playlists directly inside it as cards, and a
/// Shuffle over everything below it. The folder comes from the library's outline, so the page
/// loads nothing of its own until Shuffle is pressed.
pub(crate) struct FolderView {
    library: Entity<Library>,
    playback: Entity<Playback>,
    shuffle: Entity<FolderShuffle>,
    scrollbar: Entity<Scrollbar>,
    id: Option<ItemId>,
    /// What the folder on show holds, read again only when the library changes or another
    /// folder opens.
    contents: Rc<Contents>,
    playback_status: PlaybackStatus,
    width: Steady,
}

/// What one folder holds, as the page draws it.
#[derive(Default)]
struct Contents {
    /// The folders, then the playlists, directly inside, each a card. Entries the library no
    /// longer knows are left out.
    cards: Vec<Filed>,
    /// Every playlist anywhere below the folder that the library holds, which Shuffle plays.
    inside: Vec<ItemId>,
}

impl FolderView {
    /// Starts the page at the top when navigation returns to it.
    pub(crate) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.scrollbar
            .update(cx, |bar, _| bar.place(gpui::Pixels::ZERO));
        cx.notify();
    }

    pub(crate) fn new(
        library: Entity<Library>,
        playback: Entity<Playback>,
        shuffle: Entity<FolderShuffle>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&library, |this, _, cx| {
            this.freshen(cx);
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
        cx.observe(&shuffle, |_, _, cx| cx.notify()).detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let id = cx.entity_id();

        Self {
            library,
            playback,
            shuffle,
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id)),
            id: None,
            contents: Rc::default(),
            playback_status: current_playback,
            width: Steady::default(),
        }
    }

    /// Shows the folder `id`, the text form its route carries, from the top.
    pub(crate) fn open(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = routed(id);
        if self.id.as_ref() == Some(&id) {
            return;
        }
        self.id = Some(id);
        self.freshen(cx);
        self.scrollbar
            .read(cx)
            .scroll()
            .set_offset(gpui::Point::default());
        cx.notify();
    }

    /// Reads what the folder on show holds from the library's outline.
    fn freshen(&mut self, cx: &App) {
        let Some(folder) = self.folder(cx) else {
            self.contents = Rc::default();
            return;
        };
        let library = self.library.read(cx);
        let outline = library.outline(Shelf::of(&folder.id));
        let folders = folder.entries.iter().filter(|entry| match entry {
            Filed::Folder(id) => outline.folder(id).is_some(),
            Filed::Playlist(_) => false,
        });
        let playlists = folder.entries.iter().filter(|entry| match entry {
            Filed::Playlist(id) => library.playlist(id).is_some(),
            Filed::Folder(_) => false,
        });
        let cards = folders.chain(playlists).cloned().collect();
        let inside = outline
            .playlists_in(&folder.id)
            .into_iter()
            .filter(|id| library.playlist(id).is_some())
            .cloned()
            .collect();
        self.contents = Rc::new(Contents { cards, inside });
    }

    /// The width the cards span, held steady at rest.
    fn span(&self, window: &Window, cx: &App) -> Span {
        Page::span(window, cx.theme().metrics.inset * 2., cx).held(self.width.get())
    }

    fn folder<'a>(&self, cx: &'a App) -> Option<&'a Folder> {
        let id = self.id.as_ref()?;
        self.library.read(cx).outline(Shelf::of(id)).folder(id)
    }

    fn header(&self, folder: &Folder, cx: &App) -> AnyElement {
        let library = self.library.read(cx);
        let outline = library.outline(Shelf::of(&folder.id));
        let path = outline.path(&folder.id);
        let inside = self.contents.inside.clone();

        let mut strip = HeroMetaStrip::new();
        if let [above @ .., _] = path.as_slice()
            && !above.is_empty()
        {
            strip = strip.item(trail(above, cx));
        }
        let pin = cards::folder_pin(folder, cx);

        PageHero::new("folder-hero", folder.name.clone())
            .cover(pin.cover.clone())
            .fallback(PinKind::Folder.icon())
            .glyph(PinKind::Folder.icon())
            .eyebrow(t!("kind-folder"))
            .pin(Some(pin))
            .meta(strip.text(cards::holding(folder)))
            .actions(self.shuffle_button(Shelf::of(&folder.id), inside, cx))
            .into_any_element()
    }

    /// Reads every playlist below the folder and shuffles them together. The button waits while
    /// the read runs.
    fn shuffle_button(&self, shelf: Shelf, inside: Vec<ItemId>, cx: &App) -> AnyElement {
        let gathering = self.shuffle.read(cx).gathering();
        let shuffle = self.shuffle.clone();

        div()
            .flex()
            .child(
                Button::new("folder-shuffle")
                    .reachable()
                    .label(t!("player-shuffle"))
                    .icon("icons/shuffle.svg")
                    .primary()
                    .disabled(gathering || inside.is_empty())
                    .on_click(move |_, _, cx| {
                        let inside = inside.clone();
                        shuffle.update(cx, |shuffle, cx| shuffle.play(shelf, inside, cx));
                    }),
            )
            .into_any_element()
    }

    /// The folders and playlists directly inside, folders first, a grid row at a time, as one
    /// list named for the folder. Only the rows in view are built.
    fn cards(&self, name: SharedString, window: &mut Window, cx: &mut App) -> AnyElement {
        let grid = CardGrid::layout(self.span(window, cx), window);
        let columns = grid.columns.max(1);
        let contents = self.contents.clone();
        let total = contents.cards.len();
        let rows = total.div_ceil(columns);
        let tile = Card::tile_height(grid.card, window, cx);
        let library = self.library.clone();
        let playback = self.playback.clone();
        let gap = snapped(window.rem_size() * 1.5, window);
        // the grid is one stop for Tab, its cards walked with the arrows
        let walk = CardWalk::open("folder-keys", window, cx);
        let top = Top::default();
        let lay = Lay::grid(total, columns, tile, gap, &top);
        let caret = walk.caret(&lay, window, cx);

        let deck = Deck::new("folder-deck")
            .rows(std::iter::repeat_n(tile, rows))
            .gap(gap)
            .draw(move |row, _, cx| {
                let start = row * columns;
                let end = (start + columns).min(total);
                let cards = (start..end).filter_map(|seat| {
                    let library = library.read(cx);
                    let card = match &contents.cards[seat] {
                        Filed::Folder(id) => {
                            let inner = library.outline(Shelf::of(id)).folder(id)?;
                            let key = SharedString::from(format!("folder-folder-{}", inner.id));
                            cards::folder_card(key, inner, &playback, cx)
                        }
                        Filed::Playlist(id) => {
                            let playlist = library.playlist(id)?;
                            let key =
                                SharedString::from(format!("folder-playlist-{}", playlist.id));
                            cards::playlist_card(key, playlist, &playback, cx)
                        }
                    };
                    Some(
                        card.tile(grid.card)
                            .flat()
                            .set_index(seat)
                            .caret(caret == Some(seat))
                            .into_any_element(),
                    )
                });
                CardGrid::new(grid).children(cards).into_any_element()
            });
        walk.walked(
            div().id("folder-contents").list(name, Some(total)),
            lay,
            window,
            cx,
        )
        .w_full()
        .flex_none()
        .child(deck)
        .child(top.measure())
        .into_any_element()
    }
}

impl Render for FolderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pad = cx.theme().metrics.inset;
        let span = Page::span(window, pad * 2., cx);
        self.width.glide(span.now(), span.sliding());

        let shelf = self.id.as_ref().map(Shelf::of);
        let arriving = shelf.is_some_and(|shelf| self.library.read(cx).outlining(shelf, cx));
        let body = match self.folder(cx) {
            None if arriving => vec![
                PageHero::new("folder-hero", "")
                    .pending(true)
                    .into_any_element(),
            ],
            None => vec![
                Vacancy::new(t!("folder-missing"))
                    .icon(PinKind::Folder.icon())
                    .into_any_element(),
            ],
            Some(folder) if folder.entries.is_empty() => vec![
                self.header(folder, cx),
                Vacancy::new(t!("folder-empty"))
                    .icon(PinKind::Folder.icon())
                    .into_any_element(),
            ],
            Some(folder) => vec![
                self.header(folder, cx),
                self.cards(folder.name.clone().into(), window, cx),
            ],
        };

        Page::new("folder-page", &self.scrollbar)
            .py(pad)
            .child(div().px(pad).flex().flex_col().gap_6().children(body))
    }
}

/// The folders above the one on show, outermost first, each a way back up.
fn trail(path: &[&Folder], cx: &App) -> AnyElement {
    let theme = *cx.theme();
    div()
        .flex()
        .items_center()
        .gap_1()
        .children(path.iter().enumerate().flat_map(|(place, step)| {
            let opened = SharedString::from(step.id.text());
            let name = SharedString::from(step.name.clone());
            let link = div()
                .id(("folder-trail", place))
                .role(Role::Link)
                .aria_label(name.clone())
                .cursor_pointer()
                .hover(move |style| style.text_color(theme.foreground))
                .child(name)
                .on_click(move |_, _, cx| navigate(Destination::Folder(opened.clone()), cx))
                .into_any_element();
            let slash = (place > 0).then(|| div().child("/").into_any_element());
            slash.into_iter().chain([link])
        }))
        .into_any_element()
}
