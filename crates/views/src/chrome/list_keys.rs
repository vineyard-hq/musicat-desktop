//! Keeps the keys that walk the page's list inside a region beside the page.

use gpui::prelude::*;
use ui::{
    Activate, PageDown, PageUp, Remove, SelectAllRows, SelectFirst, SelectLast, SelectNext,
    SelectPrevious,
};

/// Ends here every key that walks, selects, opens or removes in a list when nothing inside took
/// it, so a key pressed in the sidebar or the panel beside the page never reaches the page's own
/// list, which the workspace walks with the same actions.
pub(crate) trait KeepsListKeys: InteractiveElement + Sized {
    fn keeps_list_keys(self) -> Self {
        self.on_action(|_: &SelectNext, _, _| {})
            .on_action(|_: &SelectPrevious, _, _| {})
            .on_action(|_: &PageDown, _, _| {})
            .on_action(|_: &PageUp, _, _| {})
            .on_action(|_: &SelectFirst, _, _| {})
            .on_action(|_: &SelectLast, _, _| {})
            .on_action(|_: &SelectAllRows, _, _| {})
            .on_action(|_: &Activate, _, _| {})
            .on_action(|_: &Remove, _, _| {})
    }
}

impl<E: InteractiveElement> KeepsListKeys for E {}
