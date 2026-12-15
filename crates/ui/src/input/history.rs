use std::ops::Range;

use gpui::SharedString;

/// The most edits a field remembers, the oldest going first.
const DEPTH: usize = 100;

/// One state of a field an undo or redo returns to: what it held and where the selection sat.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Snapshot {
    pub content: SharedString,
    pub selected_range: Range<usize>,
    pub selection_reversed: bool,
}

/// The edits a field can step back and forward through. A run of typed characters counts as one
/// edit, so an undo takes back what was typed since the caret last moved rather than one letter.
#[derive(Default)]
pub(super) struct History {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Where the caret stood after the last typed text, while more typing there joins that edit.
    typing: Option<usize>,
}

impl History {
    /// Remembers `before`, the state an edit just left. `typed` is the caret after the edit when
    /// it inserted text at a bare caret, so further typing right there joins it as one edit.
    pub fn record(&mut self, before: Snapshot, typed: Option<usize>) {
        self.redo.clear();
        let joins = self.typing.is_some() && self.typing == Some(before.selected_range.start);
        self.typing = typed;
        if joins && typed.is_some() && before.selected_range.is_empty() {
            return;
        }
        if self.undo.len() == DEPTH {
            self.undo.remove(0);
        }
        self.undo.push(before);
    }

    /// The state to return to on undo, given the `current` one, which redo then brings back.
    pub fn undo(&mut self, current: Snapshot) -> Option<Snapshot> {
        let previous = self.undo.pop()?;
        self.redo.push(current);
        self.typing = None;
        Some(previous)
    }

    /// The state an undo left, given the `current` one, which undo then brings back.
    pub fn redo(&mut self, current: Snapshot) -> Option<Snapshot> {
        let next = self.redo.pop()?;
        self.undo.push(current);
        self.typing = None;
        Some(next)
    }

    /// Ends the edit being typed, so the next one stands on its own.
    pub fn seal(&mut self) {
        self.typing = None;
    }

    /// Forgets every edit, for text replaced from outside the field.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(content: &str, caret: usize) -> Snapshot {
        Snapshot {
            content: content.to_owned().into(),
            selected_range: caret..caret,
            selection_reversed: false,
        }
    }

    #[test]
    fn joins_a_run_of_typing() {
        let mut history = History::default();
        history.record(at("", 0), Some(1));
        history.record(at("a", 1), Some(2));
        history.record(at("ab", 2), Some(3));
        assert_eq!(history.undo(at("abc", 3)), Some(at("", 0)));
        assert_eq!(history.undo(at("", 0)), None);
        assert_eq!(history.redo(at("", 0)), Some(at("abc", 3)));
    }

    #[test]
    fn splits_typing_where_the_caret_moved() {
        let mut history = History::default();
        history.record(at("", 0), Some(1));
        history.record(at("a", 1), Some(2));
        history.record(at("ab", 0), Some(1));
        assert_eq!(history.undo(at("xab", 1)), Some(at("ab", 0)));
        assert_eq!(history.undo(at("ab", 0)), Some(at("", 0)));
    }

    #[test]
    fn keeps_other_edits_apart() {
        let mut history = History::default();
        history.record(at("", 0), Some(1));
        history.record(at("a", 1), None);
        history.record(at("", 0), Some(1));
        assert_eq!(history.undo(at("b", 1)), Some(at("", 0)));
        assert_eq!(history.undo(at("", 0)), Some(at("a", 1)));
        assert_eq!(history.undo(at("a", 1)), Some(at("", 0)));
    }

    #[test]
    fn a_new_edit_drops_what_redo_held() {
        let mut history = History::default();
        history.record(at("", 0), None);
        history.undo(at("a", 1));
        history.record(at("", 0), None);
        assert_eq!(history.redo(at("b", 1)), None);
    }

    #[test]
    fn forgets_the_oldest_past_its_depth() {
        let mut history = History::default();
        for index in 0..=DEPTH {
            history.record(at(&index.to_string(), 0), None);
        }
        let mut oldest = None;
        while let Some(snapshot) = history.undo(at("", 0)) {
            oldest = Some(snapshot);
        }
        assert_eq!(oldest, Some(at("1", 0)));
    }
}
