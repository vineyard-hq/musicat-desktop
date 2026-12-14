use gpui::{Context, EventEmitter, Pixels};

use crate::{Destination, SettingsPage};

pub enum NavigationEvent {
    /// The page on show changed. `scroll` is where that page stood when the reader last left it,
    /// for a step back or forward through history, and `None` for a fresh visit, which starts at
    /// the top.
    Moved {
        destination: Destination,
        scroll: Option<Pixels>,
    },
}

/// One page in the history, and how far down it was scrolled when the reader left it.
struct Entry {
    destination: Destination,
    scroll: Pixels,
}

pub struct Navigation {
    trail: Vec<Entry>,
    at: usize,
    /// The entry the last move left, which `leave` records the scroll of.
    left: Option<usize>,
}

impl EventEmitter<NavigationEvent> for Navigation {}

impl Navigation {
    pub fn new(start: Destination) -> Self {
        Self {
            trail: vec![Entry::fresh(start)],
            at: 0,
            left: None,
        }
    }

    pub fn current(&self) -> Destination {
        self.trail[self.at].destination.clone()
    }

    /// Records how far down the page the last move left was scrolled, so a step back or forward
    /// to it puts it there again. A move that replaced that page leaves nothing to record.
    pub fn leave(&mut self, scroll: Pixels) {
        if let Some(entry) = self.left.take().and_then(|left| self.trail.get_mut(left)) {
            entry.scroll = scroll;
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.at > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.at + 1 < self.trail.len()
    }

    pub fn go(&mut self, destination: Destination, cx: &mut Context<Self>) {
        if self.current() == destination {
            return;
        }

        let replacing = self.current() == Destination::Fullscreen;
        let from = self.at;
        self.trail.truncate(self.at + 1);
        let left = match replacing {
            true => {
                self.trail[self.at] = Entry::fresh(destination);
                None
            }
            false => {
                self.trail.push(Entry::fresh(destination));
                self.at = self.trail.len() - 1;
                Some(from)
            }
        };
        self.arrive(left, false, cx);
    }

    pub fn back(&mut self, cx: &mut Context<Self>) {
        if !self.can_go_back() {
            return;
        }
        let from = self.at;
        self.at -= 1;
        self.arrive(Some(from), true, cx);
    }

    /// Replaces the current page without leaving its stale destination in navigation history.
    pub fn replace(&mut self, destination: Destination, cx: &mut Context<Self>) {
        if self.current() == destination {
            return;
        }
        self.trail[self.at] = Entry::fresh(destination);
        self.arrive(None, false, cx);
    }

    /// Returns from a drill-in to `parent`. Stepping back keeps the trail free of a parent,
    /// drill-in, parent loop when the page before shows the parent's settings tab. Elsewhere the
    /// drill-in is replaced so Back does not reopen it.
    pub fn up(&mut self, parent: Destination, cx: &mut Context<Self>) {
        let tab = |destination: &Destination| destination.settings_page().map(SettingsPage::tab);
        let before = self.at.checked_sub(1).map(|at| &self.trail[at].destination);
        match before.is_some_and(|before| {
            *before == parent || (tab(before).is_some() && tab(before) == tab(&parent))
        }) {
            true => self.back(cx),
            false => self.replace(parent, cx),
        }
    }

    /// Opens settings on Account. A link that names a settings page goes to it instead.
    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.go(Destination::Settings(SettingsPage::Account), cx);
    }

    /// Leaves settings for the page under them: the last page before the run of settings pages
    /// that ends here. Forward still reaches the settings pages, as in a browser. Settings that
    /// were the first page shown give way to Home, since there is nothing under them.
    pub fn close_settings(&mut self, cx: &mut Context<Self>) {
        if !self.current().in_settings() {
            return;
        }
        match self.trail[..self.at]
            .iter()
            .rposition(|entry| !entry.destination.in_settings())
        {
            Some(under) => {
                let from = self.at;
                self.at = under;
                self.arrive(Some(from), true, cx);
            }
            None => self.replace(Destination::Home, cx),
        }
    }

    /// The page settings show over: the last page before the run of settings pages that ends at
    /// the current one, or `None` when settings are not on show or nothing came before them.
    pub fn under_settings(&self) -> Option<Destination> {
        if !self.current().in_settings() {
            return None;
        }
        self.trail[..self.at]
            .iter()
            .rev()
            .map(|entry| &entry.destination)
            .find(|destination| !destination.in_settings())
            .cloned()
    }

    pub fn forward(&mut self, cx: &mut Context<Self>) {
        if !self.can_go_forward() {
            return;
        }
        let from = self.at;
        self.at += 1;
        self.arrive(Some(from), true, cx);
    }

    /// Tells listeners the page changed. `left` is the entry the move stepped off, if it is
    /// still in the trail, and `restore` whether the page returns to where it was scrolled.
    fn arrive(&mut self, left: Option<usize>, restore: bool, cx: &mut Context<Self>) {
        self.left = left;
        let entry = &self.trail[self.at];
        cx.emit(NavigationEvent::Moved {
            destination: entry.destination.clone(),
            scroll: restore.then_some(entry.scroll),
        });
        cx.notify();
    }
}

impl Entry {
    /// A page visited anew, which starts at the top.
    fn fresh(destination: Destination) -> Self {
        Self {
            destination,
            scroll: Pixels::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, Entity, TestAppContext, px};

    use super::*;

    /// The scroll every move handed its listeners, in order.
    type Moves = Rc<RefCell<Vec<Option<Pixels>>>>;

    /// Opens a trail on Home that records the scroll every move hands its listeners.
    fn trail(cx: &mut TestAppContext) -> (Entity<Navigation>, Moves) {
        let navigation = cx.new(|_| Navigation::new(Destination::Home));
        let moves = Rc::new(RefCell::new(Vec::new()));
        let heard = moves.clone();
        cx.update(|cx| {
            cx.subscribe(&navigation, move |_, event: &NavigationEvent, _| {
                let NavigationEvent::Moved { scroll, .. } = event;
                heard.borrow_mut().push(*scroll);
            })
            .detach()
        });
        (navigation, moves)
    }

    #[gpui::test]
    fn stepping_through_history_restores_the_scroll_a_fresh_visit_starts_at_the_top(
        cx: &mut TestAppContext,
    ) {
        let (navigation, moves) = trail(cx);
        let step = |cx: &mut TestAppContext, f: fn(&mut Navigation, &mut Context<Navigation>)| {
            navigation.update(cx, f);
        };
        let leave = |cx: &mut TestAppContext, at: Pixels| {
            navigation.update(cx, |navigation, _| navigation.leave(at));
        };

        step(cx, |n, cx| n.go(Destination::History, cx));
        leave(cx, px(120.));
        step(cx, |n, cx| n.go(Destination::Releases, cx));
        leave(cx, px(40.));
        step(cx, |n, cx| n.back(cx));
        leave(cx, px(75.));
        step(cx, |n, cx| n.forward(cx));
        leave(cx, px(10.));
        step(cx, |n, cx| n.back(cx));
        step(cx, |n, cx| n.back(cx));
        // a page visited again through a link starts at the top, whatever it was before
        step(cx, |n, cx| n.go(Destination::Search, cx));
        step(cx, |n, cx| n.replace(Destination::Releases, cx));

        assert_eq!(
            *moves.borrow(),
            vec![
                None,
                None,
                Some(px(40.)),
                Some(px(75.)),
                Some(px(10.)),
                Some(px(120.)),
                None,
                None,
            ]
        );
    }

    #[gpui::test]
    fn a_replaced_page_keeps_no_scroll(cx: &mut TestAppContext) {
        let (navigation, moves) = trail(cx);
        navigation.update(cx, |n, cx| n.go(Destination::History, cx));
        navigation.update(cx, |n, cx| n.replace(Destination::Releases, cx));
        // nothing is left to record, so the entry under Releases keeps its fresh top
        navigation.update(cx, |n, _| n.leave(px(300.)));
        navigation.update(cx, |n, cx| n.go(Destination::Search, cx));
        navigation.update(cx, |n, cx| n.back(cx));
        assert_eq!(moves.borrow().last(), Some(&Some(Pixels::ZERO)));
    }
}
