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
}
