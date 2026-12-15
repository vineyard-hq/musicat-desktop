//! Where the keys take the keyboard in the library's grid of tiles.

use super::DeckRow;

/// One step the keys take through the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Walk {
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
pub(super) enum Reach {
    /// The key means something else here, so it goes on to the page.
    Pass,
    /// The key takes the keyboard to the tile at this place.
    To(usize),
    /// The grid has no tile to take the keyboard to.
    Nowhere,
}

/// The tile the keys reached in a grid, and how the grid came to hold the focus. One rule holds
/// throughout: a screen reader hears the marked tile as focused, and Enter or Space open it,
/// only while it is in view, and a keyboard that comes into a grid with no tile marked starts
/// from the first tile in view. `K` is what a tile stands for, which finds it again however the
/// listing changes.
#[derive(Clone, Debug)]
pub(super) struct Keys<K> {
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
    /// Lets the mark go, for a grid shown afresh: another section, a new search, or a return to
    /// the page that starts it at its top.
    pub(super) fn reset(&mut self) {
        self.mark = None;
        self.parked = false;
    }

    /// The pointer pressed the grid, which waits for a key before it marks a tile.
    pub(super) fn click(&mut self) {
        self.clicked = true;
        self.mark = None;
    }

    /// Finds the mark again in a deck laid out anew. `find` answers where the tile standing for
    /// the item at the place given now stands, and what the tile there stands for.
    pub(super) fn relocate(&mut self, find: impl FnOnce(&K, usize) -> Option<(K, usize)>) {
        let Some(mark) = self.mark.take() else {
            return;
        };
        self.mark = find(&mark.item, mark.display).map(|(item, display)| Mark {
            item,
            display,
            ..mark
        });
    }

    /// Brings the mark up to date as the grid is drawn, answering the place of the tile a screen
    /// reader hears as focused: the marked one, while the grid holds the focus and the tile is in
    /// view. A grid the keyboard holds with no tile marked marks `entry`, the first tile in view,
    /// while one the pointer focused, or whose marked tile scrolled away, waits for a key. A
    /// marked tile that was in view and is no longer is let go. `shown` tells whether the tile at
    /// a place is in view.
    pub(super) fn draw(
        &mut self,
        focused: bool,
        entry: impl FnOnce() -> Option<(K, usize)>,
        shown: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        if !focused {
            self.clicked = false;
            self.parked = false;
        }
        if self.mark.is_none() && focused && !self.clicked && !self.parked {
            self.mark = entry().map(|(item, display)| Mark::new(item, display));
        }
        let mark = self.mark.as_mut()?;
        let now = shown(mark.display);
        if mark.seen && !now {
            self.mark = None;
            self.parked = focused;
            return None;
        }
        mark.shown = now;
        mark.seen |= now;
        (focused && now).then_some(mark.display)
    }

    /// Where a key that takes `step` leads in `rows`: from the marked tile, or from `entry`, the
    /// first tile in view, when none is marked. An arrow into a grid with no tile marked marks
    /// `entry` rather than moving on from it, while Home, End and the page keys move from there.
    /// A grid the pointer focused passes the arrows on, which seek and set the volume there, and
    /// Home, End or a page key hands it to the keyboard.
    pub(super) fn reach(&mut self, rows: &[DeckRow], step: Walk, entry: Option<usize>) -> Reach {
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

    /// Marks the tile at `display`, standing for `item`, that a key reached. A key that leaves
    /// the mark where it was, at an end of the grid, keeps what it knew of it.
    pub(super) fn mark(&mut self, item: K, display: usize) {
        let kept = self
            .mark
            .as_ref()
            .is_some_and(|mark| mark.item == item && mark.display == display);
        if !kept {
            self.mark = Some(Mark::new(item, display));
        }
    }

    /// The tile Enter or Space opens, by what it stands for and its place: the marked one while
    /// it is in view, and none in a grid the pointer focused.
    pub(super) fn opens(&self) -> Option<(&K, usize)> {
        self.mark
            .as_ref()
            .filter(|mark| mark.shown && !self.clicked)
            .map(|mark| (&mark.item, mark.display))
    }
}

impl<K> Mark<K> {
    /// A mark on a tile not yet seen in view.
    fn new(item: K, display: usize) -> Self {
        Self {
            item,
            display,
            shown: false,
            seen: false,
        }
    }
}

/// The tile, by its place in the listing, that `walk` takes the keyboard to from the tile at
/// `from`. Up and Down keep the column, landing on the last tile of a shorter row, and cross the
/// headings between groups. Left and Right go through the tiles in reading order, so they run on
/// from the end of one row to the start of the next. At either end of the grid the keyboard stays
/// where it is. A `from` the grid does not hold, or a grid without tiles, answers `None`.
pub(super) fn walk(rows: &[DeckRow], from: usize, walk: Walk) -> Option<usize> {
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

/// The tile the keyboard starts from when it comes into the grid: the first one at or after the
/// row of the deck at `top`, which is the row at the top of the view, or the row after it when
/// `past` says the top one is partly scrolled away. Failing those, the first tile of the grid.
pub(super) fn entry(rows: &[DeckRow], top: usize, past: bool) -> Option<usize> {
    let start = top + usize::from(past);
    first_tile(rows.get(start..).unwrap_or_default()).or_else(|| first_tile(rows))
}

/// Where the tile the keys marked stands once the deck is laid out anew: its new place when
/// `item` still finds it, and otherwise the tile nearest the place `was` it stood, which is the
/// one that moved up into it or, past the end, the last. `item` tells what the tile at a place
/// stands for. A grid left without tiles answers `None`.
pub(super) fn settle<K: PartialEq>(
    rows: &[DeckRow],
    key: &K,
    was: usize,
    item: impl Fn(usize) -> Option<K>,
) -> Option<usize> {
    let order: Vec<usize> = tiles(rows).collect();
    let holds = |display: usize| item(display).as_ref() == Some(key);
    // the tile seldom moves, so its old place is asked first
    if order.contains(&was) && holds(was) {
        return Some(was);
    }
    order
        .iter()
        .copied()
        .find(|display| holds(*display))
        .or_else(|| order.iter().copied().find(|display| *display >= was))
        .or_else(|| order.last().copied())
}

/// The places of the tiles of `rows` in reading order, skipping headings.
fn tiles(rows: &[DeckRow]) -> impl Iterator<Item = usize> + '_ {
    rows.iter()
        .flat_map(|row| match row {
            DeckRow::Cards(cards) => cards.as_slice(),
            DeckRow::Heading(_) => &[],
        })
        .map(|(display, _)| *display)
}

/// The first tile of `rows`, skipping headings.
fn first_tile(rows: &[DeckRow]) -> Option<usize> {
    rows.iter().find_map(|row| match row {
        DeckRow::Cards(cards) => cards.first().map(|(display, _)| *display),
        DeckRow::Heading(_) => None,
    })
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn the_keyboard_enters_at_the_first_tile_in_view() {
        let rows = grid();
        // the heading at the top of the view yields to the row under it
        assert_eq!(entry(&rows, 0, false), Some(0));
        assert_eq!(entry(&rows, 2, false), Some(3));
        // a row partly scrolled away gives way to the next
        assert_eq!(entry(&rows, 2, true), Some(6));
        // past the last row the grid starts from its first tile
        assert_eq!(entry(&rows, 9, false), Some(0));
        assert_eq!(entry(&[], 0, false), None);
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
        assert_eq!(keys.draw(true, first, in_view(3)), Some(0));
        assert_eq!(keys.opens(), Some((&"a", 0)));
    }

    #[test]
    fn a_return_to_the_top_of_the_page_starts_the_grid_from_its_first_tile() {
        // End reached the last tile, which was then opened
        let mut keys = Keys::default();
        keys.draw(true, first, in_view(3));
        assert_eq!(keys.reach(&grid(), Walk::Last, Some(0)), Reach::To(8));
        keys.mark("i", 8);
        assert_eq!(keys.draw(true, first, |display| display >= 7), Some(8));
        // coming back put the page at its top, and Tab brings the keyboard in again
        keys.reset();
        assert_eq!(keys.draw(false, first, in_view(3)), None);
        assert_eq!(keys.opens(), None);
        assert_eq!(keys.draw(true, first, in_view(3)), Some(0));
        assert_eq!(keys.opens(), Some((&"a", 0)));
    }

    #[test]
    fn a_marked_tile_out_of_view_while_the_grid_was_away_is_let_go() {
        let mut keys = Keys::default();
        keys.mark("i", 8);
        assert_eq!(keys.draw(true, first, |display| display >= 7), Some(8));
        // the page went back to its top without the grid being told
        assert_eq!(keys.draw(false, first, in_view(3)), None);
        assert_eq!(keys.draw(true, first, in_view(3)), Some(0));
    }

    #[test]
    fn a_marked_tile_scrolled_away_is_neither_heard_nor_opened_until_a_key() {
        let mut keys = Keys::default();
        keys.draw(true, first, in_view(3));
        // the wheel took the marked tile out of view
        assert_eq!(keys.draw(true, first, |display| display >= 6), None);
        assert_eq!(keys.opens(), None);
        // nothing is marked behind the listener's back
        assert_eq!(keys.draw(true, first, |display| display >= 6), None);
        // the next arrow starts from the first tile in view rather than moving on from it
        assert_eq!(keys.reach(&grid(), Walk::Right, Some(6)), Reach::To(6));
    }

    #[test]
    fn a_tile_a_key_is_gliding_toward_stays_marked_until_it_arrives() {
        let mut keys = Keys::default();
        keys.mark("i", 8);
        assert_eq!(keys.draw(true, first, in_view(3)), None);
        assert_eq!(keys.opens(), None);
        assert_eq!(keys.draw(true, first, |display| display >= 7), Some(8));
        assert_eq!(keys.opens(), Some((&"i", 8)));
    }

    #[test]
    fn a_grid_the_pointer_focused_passes_the_arrows_and_takes_home_end_and_pages() {
        let rows = grid();
        let mut keys = Keys::default();
        keys.click();
        assert_eq!(keys.draw(true, first, in_view(3)), None);
        for arrow in [Walk::Up, Walk::Down, Walk::Left, Walk::Right] {
            assert_eq!(keys.reach(&rows, arrow, Some(0)), Reach::Pass);
        }
        assert_eq!(keys.opens(), None);
        // a page key moves on from the first tile in view, and the grid is the keyboard's now
        assert_eq!(keys.reach(&rows, Walk::PageDown(1), Some(0)), Reach::To(3));
        keys.mark("d", 3);
        assert_eq!(keys.draw(true, first, in_view(6)), Some(3));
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
        keys.mark("e", 4);
        keys.draw(true, first, in_view(9));
        keys.relocate(|item, was| {
            assert_eq!((*item, was), ("e", 4));
            Some(("e", 3))
        });
        assert_eq!(keys.opens(), Some((&"e", 3)));
        keys.relocate(|_, _| None);
        assert_eq!(keys.opens(), None);
    }
}
