use gpui::SharedString;
use gpui::accesskit::Role;
use gpui::prelude::*;

/// Where an item stands in its list, grid, menu or row of tabs, as screen readers count it.
///
/// AccessKit numbers an item's place from 0, and the Windows and Linux adapters read the set's
/// size off the nearest node above the item that carries one, never off the item itself. So the
/// item takes its index and the list around it, which must be a node with an id and a role, the
/// count. A count put on an item reaches only the nodes inside it, which is how an item keeps
/// its own cells and buttons from announcing the list's count: `set_index` gives the item a
/// count of 0, the adapters' "no count", for everything inside it.
pub trait InSet: StatefulInteractiveElement {
    /// Marks the element as item `index` of the set around it, counting from 0. Whatever the
    /// item holds reads no count of its own unless a nearer list inside it declares one, so an
    /// item that is also a list calls `set_size` after this.
    fn set_index(self, index: usize) -> Self {
        self.aria_position_in_set(index).aria_size_of_set(0)
    }

    /// Marks the element as holding a set of `count` items, the size each item in it announces.
    fn set_size(self, count: usize) -> Self {
        self.aria_size_of_set(count)
    }

    /// Makes the element the list a screen reader names `name` around a set of items placed
    /// with `set_index`, `count` of them in all, or `None` when the total is not known, which
    /// leaves the items a place and no count rather than one from a list further out.
    fn list(self, name: impl Into<SharedString>, count: Option<usize>) -> Self {
        self.role(Role::List)
            .aria_label(name)
            .aria_size_of_set(count.unwrap_or(0))
    }

    /// Makes the element the radio group a screen reader names `name` around `count` choices
    /// placed with `set_index`, the way `list` does for a list.
    fn choices(self, name: impl Into<SharedString>, count: Option<usize>) -> Self {
        self.list(name, count).role(Role::RadioGroup)
    }

    /// Makes the element an unnamed group around a run of the set's items, telling each of
    /// them, placed with `set_index`, that the whole set holds `count`. A set whose items share
    /// their parent with headings, or with anything else that is not an item, cannot carry its
    /// count on that parent, since the adapters would give it to the headings too: the list
    /// around them takes no count, each run of items between two headings sits in one of these,
    /// and the headings stand beside the runs. The items keep their places across the runs.
    fn items_of(self, count: usize) -> Self {
        self.role(Role::Group).aria_size_of_set(count)
    }

    /// Keeps the nodes inside the element, which are not items of the set around it, from
    /// announcing that set's count, as a column header inside a header row would. The element
    /// itself still reads the count of the set around it, since the adapters start at a node's
    /// parent, so a heading or a header row stands outside every node that carries a count, as
    /// `items_of` arranges. The element needs an id and a role to be a node at all.
    fn outside_set(self) -> Self {
        self.aria_size_of_set(0)
    }
}

impl<E: StatefulInteractiveElement> InSet for E {}
