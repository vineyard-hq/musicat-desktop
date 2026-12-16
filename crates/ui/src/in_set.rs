use gpui::prelude::*;

/// Where an item stands in its list, grid, menu or row of tabs, as screen readers count it.
///
/// AccessKit numbers an item's place from 0, and the Windows and Linux adapters read the set's
/// size off the nearest node above the item that carries one, never off the item itself. So the
/// item takes its index and the list around it, which must be a node with an id and a role, the
/// count. A count put on an item would reach only the nodes inside it.
pub trait InSet: StatefulInteractiveElement {
    /// Marks the element as item `index` of the set around it, counting from 0.
    fn set_index(self, index: usize) -> Self {
        self.aria_position_in_set(index)
    }

    /// Marks the element as holding a set of `count` items, the size each item in it announces.
    fn set_size(self, count: usize) -> Self {
        self.aria_size_of_set(count)
    }
}

impl<E: StatefulInteractiveElement> InSet for E {}
