//! Where the keys take the keyboard in a grid of cards: the library's grid of tiles, and the
//! rails, shelves and decks of the other pages, a rail being a grid one row deep.

use gpui::Pixels;

/// How many frames a marked tile on its way into view is waited for, about a second.
const ARRIVAL_FRAMES: u32 = 60;

/// One row of a grid of cards as it is laid out: a heading over a group, at the place of the
/// group's first card, or a row of cards, each by its place in the listing and its row in the
/// source.
#[derive(Clone, Debug)]
pub(crate) enum DeckRow {
    Heading(usize),
    Cards(Vec<(usize, usize)>),
}

impl DeckRow {
    /// One row holding the cards at places `0..count`, as a rail lays them out.
    pub(crate) fn rail(count: usize) -> Vec<Self> {
        vec![Self::Cards(
            (0..count).map(|place| (place, place)).collect(),
        )]
    }
}

/// One step the keys take through the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Walk {
    Up,
    Down,
    Left,
    Right,
    First,
    Last,
    /// Down by this many rows of tiles, for Page Down.
    PageDown(usize),
    /// Up by this many rows of tiles, for Page Up.
    PageUp(usize),
}

impl Walk {
    /// Whether the step is an arrow key's, which a grid the pointer focused leaves to playback.
    fn arrow(self) -> bool {
        matches!(self, Walk::Up | Walk::Down | Walk::Left | Walk::Right)
    }
}

/// What a key does in the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The key means something else here, so it goes on to the page.
    Pass,
    /// The key takes the keyboard to the tile at this place.
    To(usize),
    /// The grid has no tile to take the keyboard to.
    Nowhere,
}

/// What Enter or Space does in the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Press<'a, K> {
    /// Opens the tile standing for this item at this place.
    Open(&'a K, usize),
    /// The keyboard holds the grid but no tile in view is marked, so the key does nothing.
    Hold,
    /// The pointer focused the grid, so the key keeps the meaning it has on the page.
    Pass,
}

/// The tile the keys reached in a grid, and how the grid came to hold the focus. One rule holds
/// throughout: a screen reader hears the marked tile as focused, and Enter or Space open it,
/// only while it is in view, and a keyboard that comes into a grid with no tile marked starts
/// from the first tile in view. `K` is what a tile stands for, which finds it again however the
/// listing changes.
#[derive(Clone, Debug)]
pub(crate) struct Keys<K> {
    mark: Option<Mark<K>>,
    /// Whether the pointer focused the grid, whose arrows and Space then keep the meaning they
    /// have on the page until a key that only the grid has a use for takes it over.
    clicked: bool,
    /// Whether the marked tile scrolled out of view while the grid held the focus, so no tile is
    /// marked until the next key.
    parked: bool,
}

/// A tile the keys reached.
#[derive(Clone, Debug)]
struct Mark<K> {
    item: K,
    /// Its place in the listing as the deck was last laid out.
    display: usize,
    /// Whether it was in view when the grid was last drawn.
    shown: bool,
    /// Whether it has been in view since the keys reached it.
    seen: bool,
    /// How many times the reader had scrolled the grid themselves when the keys reached it. A
    /// scroll of theirs while it is still on its way into view calls it off.
    nudges: u64,
    /// How many frames it has been drawn on its way into view, which a set that scrolls after
    /// it draws waits for by asking for more of them.
    waited: u32,
}

impl<K> Default for Keys<K> {
    fn default() -> Self {
        Self {
            mark: None,
            clicked: false,
            parked: false,
        }
    }
}

impl<K: PartialEq> Keys<K> {
    /// The place of the marked tile, if any.
    pub(crate) fn marked(&self) -> Option<usize> {
        self.mark.as_ref().map(|mark| mark.display)
    }

    /// Lets the mark go, for a grid shown afresh: another section, a new search, or a return to
    /// the page that starts it at its top.
    pub(crate) fn reset(&mut self) {
        self.mark = None;
        self.parked = false;
    }

    /// The pointer pressed the grid, which waits for a key before it marks a tile.
    pub(crate) fn click(&mut self) {
        self.clicked = true;
        self.mark = None;
    }

    /// Finds the mark again in a deck laid out anew. `find` answers where the tile standing for
    /// the item at the place given now stands, and what the tile there stands for. Answers
    /// whether a mark was let go because `find` found nothing.
    pub(crate) fn relocate(&mut self, find: impl FnOnce(&K, usize) -> Option<(K, usize)>) -> bool {
        let Some(mark) = self.mark.take() else {
            return false;
        };
        self.mark = find(&mark.item, mark.display).map(|(item, display)| Mark {
            item,
            display,
            ..mark
        });
        self.mark.is_none()
    }

    /// Waits for a key before marking a tile again, in a grid the keyboard holds whose marked
    /// tile went away, rather than marking whatever is first in view behind the listener's back.
    pub(crate) fn park(&mut self, focused: bool) {
        self.parked = focused;
    }

    /// Lets the marked tile go, as one scrolled out of view, so nothing is pressed or heard
    /// until the next key, which starts from the first tile in view.
    pub(crate) fn let_go(&mut self, focused: bool) {
        self.mark = None;
        self.parked = focused;
    }

    /// Brings the mark up to date as the grid is drawn, answering the place of the tile a screen
    /// reader hears as focused: the marked one, while the grid holds the focus and the tile is in
    /// view. A grid the keyboard holds with no tile marked marks `entry`, the first tile in view,
    /// while one the pointer focused, or whose marked tile scrolled away, waits for a key. A
    /// marked tile that was in view and is no longer is let go, and so is one still on its way
    /// into view once the reader scrolled the grid themselves, `nudges` counting their scrolls.
    /// `shown` tells whether the tile at a place is in view.
    pub(crate) fn draw(
        &mut self,
        focused: bool,
        nudges: u64,
        entry: impl FnOnce() -> Option<(K, usize)>,
        shown: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        if !focused {
            self.clicked = false;
            self.parked = false;
        }
        if self.mark.is_none() && focused && !self.clicked && !self.parked {
            self.mark = entry().map(|(item, display)| Mark::new(item, display, nudges));
        }
        let mark = self.mark.as_mut()?;
        let now = shown(mark.display);
        let interrupted = !mark.seen && !now && mark.nudges != nudges;
        if (mark.seen && !now) || interrupted {
            self.mark = None;
            self.parked = focused;
            return None;
        }
        mark.shown = now;
        mark.seen |= now;
        if !mark.seen {
            mark.waited += 1;
        }
        (focused && now).then_some(mark.display)
    }

    /// Whether the marked tile is still on its way into view, so the set draws again until it
    /// arrives: a list that scrolls to a tile only as it lays out has drawn the tile's ring
    /// before the scroll, from where it was. A tile that never arrives stops the wait after a
    /// second or so of frames.
    pub(crate) fn arriving(&self) -> bool {
        self.mark
            .as_ref()
            .is_some_and(|mark| !mark.seen && mark.waited < ARRIVAL_FRAMES)
    }

    /// Where a key that takes `step` leads in `rows`: from the marked tile, or from `entry`, the
    /// first tile in view, when none is marked. An arrow into a grid with no tile marked marks
    /// `entry` rather than moving on from it, while Home, End and the page keys move from there.
    /// A grid the pointer focused passes the arrows on, which seek and set the volume there, and
    /// Home, End or a page key hands it to the keyboard.
    pub(crate) fn reach(&mut self, rows: &[DeckRow], step: Walk, entry: Option<usize>) -> Reach {
        if self.clicked && step.arrow() {
            return Reach::Pass;
        }
        self.clicked = false;
        self.parked = false;
        let from_entry = || {
            entry.and_then(|entry| match step.arrow() {
                true => Some(entry),
                false => walk(rows, entry, step),
            })
        };
        let reached = match &self.mark {
            Some(mark) => walk(rows, mark.display, step).or_else(from_entry),
            None => from_entry(),
        };
        match reached {
            Some(display) => Reach::To(display),
            None => Reach::Nowhere,
        }
    }

    /// Marks the tile at `display`, standing for `item`, that a key reached once the reader had
    /// scrolled `nudges` times. A key that leaves the mark where it was, at an end of the grid,
    /// keeps what it knew of it.
    pub(crate) fn mark(&mut self, item: K, display: usize, nudges: u64) {
        let kept = self
            .mark
            .as_ref()
            .is_some_and(|mark| mark.item == item && mark.display == display);
        if !kept {
            self.mark = Some(Mark::new(item, display, nudges));
        }
    }

    /// What Enter or Space does: opens the marked tile while it is in view, does nothing while
    /// the keyboard holds the grid with no tile in view marked, such as one a key is still
    /// gliding toward, and passes on in a grid the pointer focused.
    pub(crate) fn press(&self) -> Press<'_, K> {
        if self.clicked {
            return Press::Pass;
        }
        match self.mark.as_ref().filter(|mark| mark.shown) {
            Some(mark) => Press::Open(&mark.item, mark.display),
            None => Press::Hold,
        }
    }
}

impl<K> Mark<K> {
    /// A mark on a tile not yet seen in view, reached once the reader had scrolled `nudges` times.
    fn new(item: K, display: usize, nudges: u64) -> Self {
        Self {
            item,
            display,
            shown: false,
            seen: false,
            nudges,
            waited: 0,
        }
    }
}

/// Where each row of the deck stands, worked out once whenever the deck is laid out anew or its
/// rows change height, so a frame asks it what is in view without walking the whole library.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layout {
    tops: Vec<Pixels>,
    heights: Vec<Pixels>,
    /// The first and last tile of each row of tiles, by place, with the row's index in the deck.
    /// Places rise down the deck, so a tile's row is found by a binary search.
    spans: Vec<(usize, usize, usize)>,
    /// What the layout was worked out for: the tile and heading heights and the gap.
    measure: (Pixels, Pixels, Pixels),
}

impl Layout {
    /// The layout of `rows`, `heights` tall and `gap` apart, for tiles `tile` and headings
    /// `heading` tall.
    pub(crate) fn new(
        rows: &[DeckRow],
        heights: Vec<Pixels>,
        gap: Pixels,
        tile: Pixels,
        heading: Pixels,
    ) -> Self {
        let mut tops = Vec::with_capacity(heights.len());
        let mut top = Pixels::ZERO;
        for height in &heights {
            tops.push(top);
            top += *height + gap;
        }
        let spans = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                DeckRow::Cards(cards) => Some((cards.first()?.0, cards.last()?.0, index)),
                DeckRow::Heading(_) => None,
            })
            .collect();
        Self {
            tops,
            heights,
            spans,
            measure: (tile, heading, gap),
        }
    }

    /// Whether this layout was worked out for tiles `tile` and headings `heading` tall, `gap`
    /// apart.
    pub(crate) fn fits(&self, tile: Pixels, heading: Pixels, gap: Pixels) -> bool {
        self.measure == (tile, heading, gap)
    }

    pub(crate) fn heights(&self) -> &[Pixels] {
        &self.heights
    }

    /// Where the row at `index` stands and how tall it is.
    pub(crate) fn row(&self, index: usize) -> Option<(Pixels, Pixels)> {
        Some((*self.tops.get(index)?, *self.heights.get(index)?))
    }

    /// The index in the deck of the row holding the tile at `display`.
    pub(crate) fn row_of(&self, display: usize) -> Option<usize> {
        let after = self
            .spans
            .partition_point(|(first, _, _)| *first <= display);
        let (_, last, index) = *self.spans.get(after.checked_sub(1)?)?;
        (display <= last).then_some(index)
    }

    /// Whether any of the row holding the tile at `display` shows in a view `view` tall that has
    /// scrolled `depth` into the deck. A tile taller than the view is in view while it shows.
    pub(crate) fn shows(&self, display: usize, depth: Pixels, view: Pixels) -> bool {
        self.row_of(display)
            .and_then(|index| self.row(index))
            .is_some_and(|(top, height)| top < depth + view && top + height > depth)
    }

    /// The tile the keyboard starts from as it comes into the grid, the first tile in view: that
    /// of the first row of tiles wholly in a view `view` tall scrolled `depth` into the deck, or,
    /// when none fits, of the row that shows the most of itself. With no row in view, the first
    /// tile of the grid.
    pub(crate) fn entry(&self, depth: Pixels, view: Pixels) -> Option<usize> {
        let bottom = depth + view;
        // the rows of tiles from the first whose foot is below the top of the view
        let start = self.spans.partition_point(|(_, _, index)| {
            self.row(*index)
                .is_some_and(|(top, height)| top + height <= depth)
        });
        let mut best: Option<(Pixels, usize)> = None;
        for &(first, _, index) in &self.spans[start..] {
            let Some((top, height)) = self.row(index) else {
                break;
            };
            if top >= bottom {
                break;
            }
            if top >= depth && top + height <= bottom {
                return Some(first);
            }
            let shown = (top + height).min(bottom) - top.max(depth);
            if best.is_none_or(|(most, _)| shown > most) {
                best = Some((shown, first));
            }
        }
        best.map(|(_, first)| first)
            .or_else(|| self.spans.first().map(|(first, ..)| *first))
    }
}

/// How many rows of tiles a page key walks: those `view` shows whole, tiles `tile` tall with
/// `gap` between rows, and at least one.
pub(crate) fn page_rows(view: Pixels, tile: Pixels, gap: Pixels) -> usize {
    let stride = tile + gap;
    match stride > Pixels::ZERO {
        // the last row whole in view needs no gap after it
        true => (((view + gap) / stride).floor() as usize).max(1),
        false => 1,
    }
}

/// The tile, by its place in the listing, that `walk` takes the keyboard to from the tile at
/// `from`. Up and Down keep the column, landing on the last tile of a shorter row, and cross the
/// headings between groups. Left and Right go through the tiles in reading order, so they run on
/// from the end of one row to the start of the next. At either end of the grid the keyboard stays
/// where it is. A `from` the grid does not hold, or a grid without tiles, answers `None`.
pub(crate) fn walk(rows: &[DeckRow], from: usize, walk: Walk) -> Option<usize> {
    let lines: Vec<&[(usize, usize)]> = rows
        .iter()
        .filter_map(|row| match row {
            DeckRow::Cards(cards) if !cards.is_empty() => Some(cards.as_slice()),
            _ => None,
        })
        .collect();
    let order: Vec<usize> = lines
        .iter()
        .flat_map(|line| line.iter().map(|(display, _)| *display))
        .collect();
    let index = order.iter().position(|display| *display == from)?;
    let (line, column) = lines.iter().enumerate().find_map(|(line, cards)| {
        cards
            .iter()
            .position(|(display, _)| *display == from)
            .map(|column| (line, column))
    })?;
    let last_line = lines.len() - 1;
    let at = |line: usize| {
        let cards = lines[line.min(last_line)];
        cards[column.min(cards.len() - 1)].0
    };

    Some(match walk {
        Walk::Up => at(line.saturating_sub(1)),
        Walk::Down => at(line + 1),
        Walk::PageUp(rows) => at(line.saturating_sub(rows.max(1))),
        Walk::PageDown(rows) => at(line + rows.max(1)),
        Walk::Left => order[index.saturating_sub(1)],
        Walk::Right => order[(index + 1).min(order.len() - 1)],
        Walk::First => order[0],
        Walk::Last => order[order.len() - 1],
    })
}

/// Where the tile the keys marked stands once the deck is laid out anew: its new place when
/// `item` still finds it, and otherwise the tile nearest the place `was` it stood, which is the
/// one that moved up into it or, past the end, the last. `item` tells what the tile at a place
/// stands for. A grid left without tiles answers `None`.
pub(crate) fn settle<K: PartialEq>(
    rows: &[DeckRow],
    key: &K,
    was: usize,
    item: impl Fn(usize) -> Option<K>,
) -> Option<usize> {
    let holds = |display: usize| item(display).as_ref() == Some(key);
    // the tile seldom moves, so its old place is asked first, before anything is gathered
    if holds(was) {
        return Some(was);
    }
    let order: Vec<usize> = tiles(rows).collect();
    order
        .iter()
        .copied()
        .find(|display| holds(*display))
        .or_else(|| order.iter().copied().find(|display| *display >= was))
        .or_else(|| order.last().copied())
}

/// The places of the tiles of `rows` in reading order, skipping headings.
pub(crate) fn tiles(rows: &[DeckRow]) -> impl Iterator<Item = usize> + '_ {
    rows.iter()
        .flat_map(|row| match row {
            DeckRow::Cards(cards) => cards.as_slice(),
            DeckRow::Heading(_) => &[],
        })
        .map(|(display, _)| *display)
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::*;

    /// Tiles shown by display place: a heading, a full row of three, a full row, a row of one
    /// that ends a group, then a heading and a row of two.
    fn grid() -> Vec<DeckRow> {
        let cards = |range: std::ops::Range<usize>| DeckRow::Cards(range.map(|d| (d, d)).collect());
        vec![
            DeckRow::Heading(0),
            cards(0..3),
            cards(3..6),
            cards(6..7),
            DeckRow::Heading(7),
            cards(7..9),
        ]
    }

    #[test]
    fn a_tile_end_reaches_off_screen_is_waited_for_and_ringed_once_it_scrolls_in() {
        let rows = grid();
        let mut keys: Keys<usize> = Keys::default();
        let entry = || Some((0, 0));
        assert_eq!(keys.draw(true, 0, entry, |place| place < 3), Some(0));
        let Reach::To(last) = keys.reach(&rows, Walk::Last, Some(0)) else {
            panic!("End reaches the last tile");
        };
        keys.mark(last, last, 0);
        // the list scrolls to it only as it lays out, after this frame drew it out of view
        assert_eq!(keys.draw(true, 0, entry, |place| place < 3), None);
        assert!(
            keys.arriving(),
            "the set stops drawing before the tile arrives"
        );
        // the next frame finds it in view and rings it
        assert_eq!(keys.draw(true, 0, entry, |place| place >= 6), Some(last));
        assert!(!keys.arriving());
    }

    #[test]
    fn a_tile_that_never_arrives_stops_the_wait() {
        let mut keys: Keys<usize> = Keys::default();
        keys.mark(8, 8, 0);
        for _ in 0..ARRIVAL_FRAMES {
            assert_eq!(keys.draw(true, 0, || None, |_| false), None);
        }
        assert!(!keys.arriving());
    }

    #[test]
    fn left_and_right_run_on_across_rows_and_stop_at_either_end() {
        let rows = grid();
        assert_eq!(walk(&rows, 2, Walk::Right), Some(3));
        assert_eq!(walk(&rows, 3, Walk::Left), Some(2));
        assert_eq!(walk(&rows, 6, Walk::Right), Some(7));
        assert_eq!(walk(&rows, 0, Walk::Left), Some(0));
        assert_eq!(walk(&rows, 8, Walk::Right), Some(8));
    }

    #[test]
    fn up_and_down_keep_the_column_and_cross_headings() {
        let rows = grid();
        assert_eq!(walk(&rows, 1, Walk::Down), Some(4));
        assert_eq!(walk(&rows, 4, Walk::Up), Some(1));
        // a shorter row takes the keyboard to its last tile
        assert_eq!(walk(&rows, 5, Walk::Down), Some(6));
        assert_eq!(walk(&rows, 6, Walk::Down), Some(7));
        assert_eq!(walk(&rows, 8, Walk::Up), Some(6));
    }

    #[test]
    fn the_top_and_bottom_rows_hold_the_keyboard() {
        let rows = grid();
        assert_eq!(walk(&rows, 1, Walk::Up), Some(1));
        assert_eq!(walk(&rows, 8, Walk::Down), Some(8));
        assert_eq!(walk(&rows, 7, Walk::Down), Some(7));
    }

    #[test]
    fn page_keys_move_by_rows_and_stop_at_the_ends() {
        let rows = grid();
        assert_eq!(walk(&rows, 1, Walk::PageDown(2)), Some(6));
        assert_eq!(walk(&rows, 1, Walk::PageDown(10)), Some(8));
        assert_eq!(walk(&rows, 8, Walk::PageUp(10)), Some(1));
        // a page of no rows still moves one
        assert_eq!(walk(&rows, 1, Walk::PageDown(0)), Some(4));
    }

    #[test]
    fn home_and_end_go_to_the_first_and_last_tile() {
        let rows = grid();
        assert_eq!(walk(&rows, 4, Walk::First), Some(0));
        assert_eq!(walk(&rows, 4, Walk::Last), Some(8));
    }

    #[test]
    fn a_grid_one_tile_wide_walks_down_and_right_alike() {
        let rows: Vec<DeckRow> = (0..3).map(|d| DeckRow::Cards(vec![(d, d)])).collect();
        assert_eq!(walk(&rows, 0, Walk::Down), Some(1));
        assert_eq!(walk(&rows, 0, Walk::Right), Some(1));
        assert_eq!(walk(&rows, 2, Walk::Down), Some(2));
        assert_eq!(walk(&rows, 2, Walk::Right), Some(2));
    }

    #[test]
    fn a_tile_the_grid_lost_or_an_empty_grid_has_nowhere_to_go() {
        assert_eq!(walk(&grid(), 42, Walk::Down), None);
        assert_eq!(walk(&[], 0, Walk::Right), None);
    }

    /// The layout of `grid()`: headings 20 tall, rows of tiles 100 tall, 10 apart, so the rows
    /// stand at 0 (heading), 30, 140, 250, 360 (heading) and 390.
    fn layout() -> Layout {
        let rows = grid();
        let heights = rows
            .iter()
            .map(|row| match row {
                DeckRow::Heading(_) => px(20.),
                DeckRow::Cards(_) => px(100.),
            })
            .collect();
        Layout::new(&rows, heights, px(10.), px(100.), px(20.))
    }

    #[test]
    fn the_keyboard_enters_at_the_first_row_wholly_in_view() {
        let layout = layout();
        // the heading at the top of the view yields to the row under it
        assert_eq!(layout.entry(px(0.), px(300.)), Some(0));
        // a row partly scrolled away gives way to the next whole one
        assert_eq!(layout.entry(px(40.), px(300.)), Some(3));
        // past the last row the grid starts from its first tile
        assert_eq!(layout.entry(px(900.), px(300.)), Some(0));
        assert_eq!(Layout::default().entry(px(0.), px(300.)), None);
    }

    #[test]
    fn a_view_shorter_than_a_row_enters_at_the_row_that_shows_the_most() {
        let layout = layout();
        // the row at 140 fills a view 60 tall from 160, though none fits whole
        assert_eq!(layout.entry(px(160.), px(60.)), Some(3));
        // the row at 30 shows 80 of itself and the one at 140 only 30
        assert_eq!(layout.entry(px(50.), px(120.)), Some(0));
        // a tile that can never be whole still counts as in view while it shows
        assert!(layout.shows(3, px(160.), px(60.)));
        assert!(!layout.shows(0, px(160.), px(60.)));
    }

    #[test]
    fn a_tile_finds_its_row_through_the_headings() {
        let layout = layout();
        assert_eq!(layout.row_of(0), Some(1));
        assert_eq!(layout.row_of(5), Some(2));
        assert_eq!(layout.row_of(6), Some(3));
        assert_eq!(layout.row_of(8), Some(5));
        assert_eq!(layout.row_of(9), None);
        assert_eq!(layout.row(5), Some((px(390.), px(100.))));
        assert!(layout.fits(px(100.), px(20.), px(10.)));
        assert!(!layout.fits(px(90.), px(20.), px(10.)));
    }

    /// What each place of a listing shows, by a name standing in for a stable id.
    fn shows<'a>(names: &'a [&'static str]) -> impl Fn(usize) -> Option<&'static str> + 'a {
        move |display| names.get(display).copied()
    }

    #[test]
    fn the_mark_stays_put_while_its_tile_does() {
        let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        assert_eq!(settle(&grid(), &"e", 4, shows(&names)), Some(4));
    }

    #[test]
    fn the_mark_follows_its_tile_when_one_before_it_goes() {
        // "b" went, so "e" moved up from place 4 to place 3
        let names = ["a", "c", "d", "e", "f", "g", "h", "i"];
        let rows = vec![
            DeckRow::Cards((0..3).map(|d| (d, d)).collect()),
            DeckRow::Cards((3..6).map(|d| (d, d)).collect()),
            DeckRow::Cards((6..8).map(|d| (d, d)).collect()),
        ];
        assert_eq!(settle(&rows, &"e", 4, shows(&names)), Some(3));
    }

    #[test]
    fn the_mark_follows_its_tile_through_a_new_order() {
        let names = ["i", "h", "g", "f", "e", "d", "c", "b", "a"];
        assert_eq!(settle(&grid(), &"b", 1, shows(&names)), Some(7));
    }

    #[test]
    fn a_mark_whose_tile_went_moves_to_the_one_now_in_its_place() {
        // "e" went: "f" took its place, and past the end the last tile takes it
        let names = ["a", "b", "c", "d", "f", "g", "h", "i"];
        let rows = vec![
            DeckRow::Cards((0..4).map(|d| (d, d)).collect()),
            DeckRow::Cards((4..8).map(|d| (d, d)).collect()),
        ];
        assert_eq!(settle(&rows, &"e", 4, shows(&names)), Some(4));
        assert_eq!(settle(&rows, &"z", 12, shows(&names)), Some(7));
        assert_eq!(settle(&[], &"e", 4, shows(&names)), None);
    }

    /// The keys of `grid()`, with the tiles at places below `shown` in view.
    fn in_view(shown: usize) -> impl Fn(usize) -> bool {
        move |display| display < shown
    }

    /// The first tile in view, as the page finds it.
    fn first() -> Option<(&'static str, usize)> {
        Some(("a", 0))
    }

    #[test]
    fn the_keyboard_entering_a_grid_marks_the_first_tile_in_view() {
        let mut keys = Keys::default();
        assert_eq!(keys.draw(true, 0, first, in_view(3)), Some(0));
        assert_eq!(keys.press(), Press::Open(&"a", 0));
    }

    #[test]
    fn a_return_to_the_top_of_the_page_starts_the_grid_from_its_first_tile() {
        // End reached the last tile, which was then opened
        let mut keys = Keys::default();
        keys.draw(true, 0, first, in_view(3));
        assert_eq!(keys.reach(&grid(), Walk::Last, Some(0)), Reach::To(8));
        keys.mark("i", 8, 0);
        assert_eq!(keys.draw(true, 0, first, |display| display >= 7), Some(8));
        // coming back put the page at its top, and Tab brings the keyboard in again
        keys.reset();
        assert_eq!(keys.draw(false, 0, first, in_view(3)), None);
        assert_eq!(keys.press(), Press::Hold);
        assert_eq!(keys.draw(true, 0, first, in_view(3)), Some(0));
        assert_eq!(keys.press(), Press::Open(&"a", 0));
    }

    #[test]
    fn a_marked_tile_out_of_view_while_the_grid_was_away_is_let_go() {
        let mut keys = Keys::default();
        keys.mark("i", 8, 0);
        assert_eq!(keys.draw(true, 0, first, |display| display >= 7), Some(8));
        // the page went back to its top without the grid being told
        assert_eq!(keys.draw(false, 0, first, in_view(3)), None);
        assert_eq!(keys.draw(true, 0, first, in_view(3)), Some(0));
    }

    #[test]
    fn a_marked_tile_scrolled_away_is_neither_heard_nor_opened_until_a_key() {
        let mut keys = Keys::default();
        keys.draw(true, 0, first, in_view(3));
        // the wheel took the marked tile out of view
        assert_eq!(keys.draw(true, 0, first, |display| display >= 6), None);
        assert_eq!(keys.press(), Press::Hold);
        // nothing is marked behind the listener's back
        assert_eq!(keys.draw(true, 0, first, |display| display >= 6), None);
        // the next arrow starts from the first tile in view rather than moving on from it
        assert_eq!(keys.reach(&grid(), Walk::Right, Some(6)), Reach::To(6));
    }

    #[test]
    fn a_tile_a_key_is_gliding_toward_stays_marked_until_it_arrives() {
        let mut keys = Keys::default();
        keys.mark("i", 8, 0);
        assert_eq!(keys.draw(true, 0, first, in_view(3)), None);
        assert_eq!(keys.press(), Press::Hold);
        assert_eq!(keys.draw(true, 0, first, |display| display >= 7), Some(8));
        assert_eq!(keys.press(), Press::Open(&"i", 8));
    }

    #[test]
    fn a_grid_the_pointer_focused_passes_the_arrows_and_takes_home_end_and_pages() {
        let rows = grid();
        let mut keys = Keys::default();
        keys.click();
        assert_eq!(keys.draw(true, 0, first, in_view(3)), None);
        for arrow in [Walk::Up, Walk::Down, Walk::Left, Walk::Right] {
            assert_eq!(keys.reach(&rows, arrow, Some(0)), Reach::Pass);
        }
        // Enter and Space keep their meaning on the page
        assert_eq!(keys.press(), Press::Pass);
        // a page key moves on from the first tile in view, and the grid is the keyboard's now
        assert_eq!(keys.reach(&rows, Walk::PageDown(1), Some(0)), Reach::To(3));
        keys.mark("d", 3, 0);
        assert_eq!(keys.draw(true, 0, first, in_view(6)), Some(3));
        assert_eq!(keys.reach(&rows, Walk::Down, Some(0)), Reach::To(6));

        let mut keys = Keys::<&str>::default();
        keys.click();
        assert_eq!(keys.reach(&rows, Walk::Last, Some(0)), Reach::To(8));
        let mut keys = Keys::<&str>::default();
        keys.click();
        assert_eq!(keys.reach(&rows, Walk::First, Some(3)), Reach::To(0));
    }

    #[test]
    fn the_mark_follows_its_tile_when_the_deck_is_laid_out_anew() {
        let mut keys = Keys::default();
        keys.mark("e", 4, 0);
        keys.draw(true, 0, first, in_view(9));
        keys.relocate(|item, was| {
            assert_eq!((*item, was), ("e", 4));
            Some(("e", 3))
        });
        assert_eq!(keys.press(), Press::Open(&"e", 3));
        keys.relocate(|_, _| None);
        assert_eq!(keys.press(), Press::Hold);
    }

    #[test]
    fn a_scroll_of_the_readers_calls_off_a_tile_still_on_its_way() {
        let mut keys = Keys::default();
        keys.draw(true, 0, first, in_view(3));
        // End aims at the last tile, then the wheel stops the glide before it arrives
        assert_eq!(keys.reach(&grid(), Walk::Last, Some(0)), Reach::To(8));
        keys.mark("i", 8, 0);
        assert_eq!(keys.draw(true, 0, first, in_view(6)), None);
        assert_eq!(keys.draw(true, 1, first, in_view(6)), None);
        // nothing is marked or opened, and the next arrow starts from the first tile in view
        assert_eq!(keys.press(), Press::Hold);
        assert_eq!(keys.draw(true, 1, first, in_view(6)), None);
        assert_eq!(keys.reach(&grid(), Walk::Left, Some(3)), Reach::To(3));
    }

    #[test]
    fn enter_and_space_do_nothing_while_the_keyboards_tile_is_on_its_way_or_gone() {
        let mut keys = Keys::default();
        keys.draw(true, 0, first, in_view(3));
        keys.mark("i", 8, 0);
        keys.draw(true, 0, first, in_view(3));
        assert_eq!(keys.press(), Press::Hold);
        // the marked tile scrolled out of view under the wheel
        let mut keys = Keys::default();
        keys.draw(true, 0, first, in_view(3));
        keys.draw(true, 1, first, |display| display >= 6);
        assert_eq!(keys.press(), Press::Hold);
        // only a grid the pointer focused hands them on
        keys.click();
        assert_eq!(keys.press(), Press::Pass);
    }

    #[test]
    fn a_page_counts_the_rows_in_view_without_a_gap_after_the_last() {
        let (tile, gap) = (px(100.), px(10.));
        // two rows and the gap between them fill 210 pixels exactly
        assert_eq!(page_rows(px(210.), tile, gap), 2);
        assert_eq!(page_rows(px(209.), tile, gap), 1);
        assert_eq!(page_rows(px(320.), tile, gap), 3);
        // a view shorter than a row still walks one
        assert_eq!(page_rows(px(50.), tile, gap), 1);
    }
}
