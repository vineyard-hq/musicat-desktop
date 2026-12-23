//! Which row of a synced lyrics sheet is followed, and what a followed sheet keeps still when
//! another sheet takes its place.

use std::collections::HashMap;

/// The row of a synced sheet that is followed: the one being sung, while one is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Followed(Option<usize>);

impl Followed {
    /// The row followed, `None` while nothing is sung.
    pub(super) fn row(self) -> Option<usize> {
        self.0
    }

    /// Follows `sung`, the row sung this frame, and answers whether it is another row than the
    /// one followed until now, which the sheet then aims at. With nothing sung nothing is
    /// followed: the row followed before may be no row of the sheet any more, and a scroller told
    /// to hold it would hold whatever stands at its number, the credit included.
    pub(super) fn follow(&mut self, sung: Option<usize>) -> bool {
        let moved = sung.is_some() && self.0 != sung;
        self.0 = sung;
        moved
    }

    /// Stops following, for a sheet put up anew.
    pub(super) fn forget(&mut self) {
        self.0 = None;
    }
}

/// What a sheet that is followed holds still as another takes its place: the row `sung` now,
/// where the row `left`, followed until then, stood. `rows` is how many rows of lines and breaks
/// the new sheet has. Nothing is held when no row was followed, or when none is sung now, as
/// before the first line of the new sheet: the row followed before means nothing in it.
pub(super) fn held(
    left: Option<usize>,
    sung: Option<usize>,
    rows: usize,
) -> Option<(usize, usize)> {
    left.zip(sung.filter(|sung| *sung < rows))
}

/// What the rows of a sheet carry by row number, such as the springs they lag on, once the row
/// that stood at `from` stands at `to`: each goes along by as many rows. The sung line and the
/// rows around it then keep what was theirs, rather than taking over what belonged to whichever
/// row had their new number. A row that would land before the first is dropped.
pub(super) fn moved_with<T>(rows: HashMap<usize, T>, from: usize, to: usize) -> HashMap<usize, T> {
    if from == to {
        return rows;
    }
    rows.into_iter()
        .filter_map(|(row, carried)| Some(((row + to).checked_sub(from)?, carried)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_is_followed_only_while_one_is_sung() {
        let mut followed = Followed::default();
        // a row starts being sung, which the sheet aims at once
        assert!(followed.follow(Some(5)));
        assert!(!followed.follow(Some(5)));
        assert_eq!(followed.row(), Some(5));
        // Nothing is sung, as before the first line of lyrics put up since: the row is let go,
        // so a scroller asked what to keep on a resize is given nothing.
        assert!(!followed.follow(None));
        assert_eq!(followed.row(), None);
        // and the same row is aimed at again when it is sung again
        assert!(followed.follow(Some(5)));
    }

    #[test]
    fn a_sheet_put_up_anew_follows_nothing() {
        let mut followed = Followed::default();
        followed.follow(Some(3));
        followed.forget();
        assert_eq!(followed.row(), None);
        assert!(followed.follow(Some(3)));
    }

    #[test]
    fn a_followed_sheet_holds_the_row_sung_now_where_the_followed_row_stood() {
        // row 20 was followed, and six lines added above leave the sung line at row 26
        assert_eq!(held(Some(20), Some(26), 36), Some((20, 26)));
        // the line itself may be new or the same: only where it is sung counts
        assert_eq!(held(Some(20), Some(20), 30), Some((20, 20)));
        // nothing was followed before
        assert_eq!(held(None, Some(4), 30), None);
    }

    #[test]
    fn a_row_followed_before_is_never_taken_for_a_row_of_the_new_sheet() {
        // Nothing is sung yet in the new sheet, which has as many rows as the number of the row
        // followed before: that number names its credit, and nothing is held.
        assert_eq!(held(Some(3), None, 3), None);
        // nor in a sheet with no lines at all, where row 0 would be the credit
        assert_eq!(held(Some(0), None, 0), None);
        // and a row past the lines is refused even when it is given as sung
        assert_eq!(held(Some(3), Some(3), 3), None);
        assert_eq!(held(Some(0), Some(0), 0), None);
    }

    #[test]
    fn a_stale_row_is_not_held_once_the_sheet_under_it_has_nothing_sung() {
        // The wiring a resize goes through: the sheet follows what is sung each frame and keeps
        // the row followed. Row 7 was sung, then lyrics of seven rows arrive before their first
        // line, where row 7 would be the credit.
        let mut followed = Followed::default();
        followed.follow(Some(7));
        let left = followed.row();
        followed.follow(None);
        // nothing is held as the new sheet arrives, and nothing is kept on a resize after it
        assert_eq!(held(left, followed.row(), 7), None);
        assert_eq!(followed.row(), None);
    }

    #[test]
    fn what_rows_carry_moves_along_with_the_sung_row() {
        let springs = HashMap::from([(19, "above"), (20, "sung"), (21, "below")]);
        // six lines added above: every row goes down six, the sung one with what was its own
        let moved = moved_with(springs.clone(), 20, 26);
        assert_eq!(
            moved,
            HashMap::from([(25, "above"), (26, "sung"), (27, "below")])
        );
        // lines dropped above: rows go up, and one that would pass the first row is dropped
        let moved = moved_with(HashMap::from([(1, "gone"), (20, "sung")]), 20, 18);
        assert_eq!(moved, HashMap::from([(18, "sung")]));
        // the sung row stayed where it was, so nothing changes
        assert_eq!(moved_with(springs.clone(), 20, 20), springs);
    }
}
