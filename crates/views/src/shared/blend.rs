use gpui::App;
use i18n::t;
use music::ItemId;
use state::{Library, Shelf};
use ui::{Filter, FilterChange, FlagAxis};

const LOCAL_ONLY: &str = "filter-local-only";
const STREAMING_ONLY: &str = "filter-streaming-only";
/// The glyph that marks a local file on a library page that mixes the two shelves.
pub(crate) const LOCAL_MARK: &str = "icons/file-music.svg";
/// The glyph that marks a row read through the YouTube account connected beside the Musicat
/// account, on a library page that lists it after the listener's own.
pub(crate) const LINKED_MARK: &str = "icons/youtubemusic.svg";

/// Iterator over the four borrowed slices of a [`Joined`].
pub(crate) type JoinedIter<'a, T> = std::iter::Chain<
    std::iter::Chain<
        std::iter::Chain<std::slice::Iter<'a, T>, std::slice::Iter<'a, T>>,
        std::slice::Iter<'a, T>,
    >,
    std::slice::Iter<'a, T>,
>;

/// Two lists read as one, every row of `head` before the rows of `tail`, with an optional
/// middle `extra` slice belonging to the first list and an optional `after` slice behind both.
/// The library pages list the streaming shelf and the local one together through it, and what
/// the account connected beside the Musicat account lists after them, without copying any.
pub(crate) struct Joined<'a, T> {
    head: &'a [T],
    extra: &'a [T],
    tail: &'a [T],
    after: &'a [T],
}

impl<T> Clone for Joined<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Joined<'_, T> {}

impl<'a, T> Joined<'a, T> {
    pub(crate) fn new(head: &'a [T], tail: &'a [T]) -> Self {
        Self {
            head,
            extra: &[],
            tail,
            after: &[],
        }
    }

    /// Attaches an extra streaming slice right after `head` and before `tail`.
    pub(crate) fn with_extra(mut self, extra: &'a [T]) -> Self {
        self.extra = extra;
        self
    }

    /// Whether `row` falls inside the extra slice attached via [`Self::with_extra`].
    pub(crate) fn in_extra(&self, row: usize) -> bool {
        row >= self.head.len() && row - self.head.len() < self.extra.len()
    }

    /// Attaches a slice behind both lists, whose rows are the last ones even with no sort on.
    pub(crate) fn with_after(mut self, after: &'a [T]) -> Self {
        self.after = after;
        self
    }

    /// Whether `row` falls inside the slice attached via [`Self::with_after`].
    pub(crate) fn in_after(&self, row: usize) -> bool {
        row >= self.before() && row < self.len()
    }

    /// How many rows come before the slice attached via [`Self::with_after`].
    fn before(&self) -> usize {
        self.head.len() + self.extra.len() + self.tail.len()
    }

    pub(crate) fn extra_first(&self) -> Option<&'a T> {
        self.extra.first()
    }

    pub(crate) fn extra_last(&self) -> Option<&'a T> {
        self.extra.last()
    }

    pub(crate) fn len(&self) -> usize {
        self.before() + self.after.len()
    }

    pub(crate) fn get(&self, row: usize) -> Option<&'a T> {
        if let Some(item) = self.head.get(row) {
            return Some(item);
        }
        let row = row - self.head.len();
        if let Some(item) = self.extra.get(row) {
            return Some(item);
        }
        let row = row - self.extra.len();
        if let Some(item) = self.tail.get(row) {
            return Some(item);
        }
        self.after.get(row - self.tail.len())
    }

    pub(crate) fn first(&self) -> Option<&'a T> {
        self.get(0)
    }

    pub(crate) fn iter(&self) -> JoinedIter<'a, T> {
        self.head
            .iter()
            .chain(self.extra.iter())
            .chain(self.tail.iter())
            .chain(self.after.iter())
    }

    /// Whether both lists hold something, the only time a page mixes the two. What is attached
    /// behind them is streamed too, so it counts with the first.
    pub(crate) fn mixed(&self) -> bool {
        let streamed = !self.head.is_empty() || !self.extra.is_empty() || !self.after.is_empty();
        streamed && !self.tail.is_empty()
    }

    pub(crate) fn to_vec(self) -> Vec<T>
    where
        T: Clone,
    {
        self.iter().cloned().collect()
    }
}

impl<'a, T> From<&'a [T]> for Joined<'a, T> {
    fn from(rows: &'a [T]) -> Self {
        Self::new(rows, &[])
    }
}

impl<'a, T> IntoIterator for Joined<'a, T> {
    type Item = &'a T;
    type IntoIter = JoinedIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// One part of the library across both shelves, the streaming rows first.
pub(crate) fn joined<'a, T: 'a>(
    library: &'a Library,
    pick: impl Fn(&'a state::LibraryState) -> &'a [T],
) -> Joined<'a, T> {
    Joined::new(
        pick(library.state(Shelf::Streaming)),
        pick(library.state(Shelf::Local)),
    )
}

/// The shelf a library page is narrowed to by its Local only or Streaming only filter. The two
/// rule each other out, so turning one on turns the other off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reach(Option<Shelf>);

impl Reach {
    /// Whether a row with this id stays on the page.
    pub(crate) fn keeps(self, id: &ItemId) -> bool {
        self.keeps_shelf(Shelf::of(id))
    }

    pub(crate) fn keeps_shelf(self, shelf: Shelf) -> bool {
        self.0.is_none_or(|kept| kept == shelf)
    }

    pub(crate) fn active(self) -> bool {
        self.0.is_some()
    }

    /// Whether a page that `mixed` both shelves badges its local rows. It does unless the Local
    /// only filter is on, when every row left is local and the badge would tell nothing apart.
    pub(crate) fn marks_local(self, mixed: bool) -> bool {
        mixed && self.0 != Some(Shelf::Local)
    }

    /// The two flags, offered while the page mixes both shelves and kept while one is on, so a
    /// filter that emptied the page can still be turned off.
    pub(crate) fn axes(self, mixed: bool) -> Vec<Filter> {
        if !mixed && !self.active() {
            return Vec::new();
        }
        vec![
            Filter::Flag(FlagAxis {
                key: LOCAL_ONLY,
                label: t!("filter-local-only"),
                on: self.0 == Some(Shelf::Local),
            }),
            Filter::Flag(FlagAxis {
                key: STREAMING_ONLY,
                label: t!("filter-streaming-only"),
                on: self.0 == Some(Shelf::Streaming),
            }),
        ]
    }

    /// Applies a change aimed at one of the two flags, and says whether it was one. A reset is
    /// left to the caller, which clears its other filters along with this one.
    pub(crate) fn filter(&mut self, change: &FilterChange) -> bool {
        let (shelf, on) = match change {
            FilterChange::Flag(LOCAL_ONLY, on) => (Shelf::Local, *on),
            FilterChange::Flag(STREAMING_ONLY, on) => (Shelf::Streaming, *on),
            _ => return false,
        };
        match on {
            true => self.0 = Some(shelf),
            false if self.0 == Some(shelf) => self.0 = None,
            false => {}
        }
        true
    }
}

/// Whether either shelf still has `part` on its way.
pub(crate) fn waiting(library: &Library, part: state::LibraryPart, cx: &App) -> bool {
    library.waiting(Shelf::Streaming, part, cx) || library.waiting(Shelf::Local, part, cx)
}

#[cfg(test)]
mod tests {
    use super::Joined;

    #[test]
    fn joined_with_extra_indexes_and_marks_slices_in_order() {
        let joined = Joined::new(&[1, 2], &[5]).with_extra(&[3, 4]);
        assert_eq!(joined.len(), 5);
        assert!(joined.mixed());
        assert_eq!(
            joined.iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(joined.get(0), Some(&1));
        assert_eq!(joined.get(2), Some(&3));
        assert_eq!(joined.get(4), Some(&5));
        assert_eq!(joined.get(5), None);
        assert!(!joined.in_extra(1));
        assert!(joined.in_extra(2));
        assert!(joined.in_extra(3));
        assert!(!joined.in_extra(4));
    }

    #[test]
    fn joined_with_empty_head_and_non_empty_extra_and_tail_is_mixed() {
        let joined = Joined::new(&[], &[3]).with_extra(&[1, 2]);
        assert!(joined.mixed());
        assert_eq!(joined.first(), Some(&1));
        assert!(joined.in_extra(0));
        assert!(joined.in_extra(1));
        assert!(!joined.in_extra(2));
    }
}
