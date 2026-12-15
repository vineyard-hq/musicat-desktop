use gpui::{Context, EntityId, EventEmitter, Pixels};

use crate::{Destination, SettingsPage};

pub enum NavigationEvent {
    /// The page on show changed. `visit` is the entry moved to, and `restore` whether it returns
    /// to where the reader left it, for a step back or forward through history, rather than
    /// starting at the top. Read its spot with `Navigation::spot` while handling the event, since
    /// a move made in the same update may only save it then. `left` is the visit the move stepped
    /// off, which `Navigation::leave` records the scroll of, or `None` when the move replaced it.
    Moved {
        destination: Destination,
        visit: Visit,
        restore: bool,
        left: Option<Visit>,
    },
}

/// One entry of the history, which stays the same while the entry is in the trail. Listeners hear
/// moves only after the update that made them, so they name the entry they mean by its visit
/// rather than by its place, which a later move may have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visit(u64);

/// Where a page stood when the reader left it: how far down, and the scroller that offset was
/// read from. A page that scrolls one of several views, such as Search's genre browser or its
/// results, is put back only while the same view shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Spot {
    pub offset: Pixels,
    /// The scroller the offset belongs to, or `None` for a page never left.
    pub scroller: Option<EntityId>,
}

/// One page in the history, and how far down it was scrolled when the reader left it.
struct Entry {
    visit: Visit,
    destination: Destination,
    scroll: Spot,
}

pub struct Navigation {
    trail: Vec<Entry>,
    at: usize,
    /// The visit the next new entry takes.
    next: u64,
}

impl EventEmitter<NavigationEvent> for Navigation {}

impl Navigation {
    pub fn new(start: Destination) -> Self {
        Self {
            trail: vec![Entry::fresh(Visit(0), start)],
            at: 0,
            next: 1,
        }
    }

    pub fn current(&self) -> Destination {
        self.trail[self.at].destination.clone()
    }

    /// The entry on show now.
    pub fn visit(&self) -> Visit {
        self.trail[self.at].visit
    }

    /// Where the page of `visit` stood when the reader last left it, or the top for an entry no
    /// longer in the trail.
    pub fn spot(&self, visit: Visit) -> Spot {
        self.trail
            .iter()
            .find(|entry| entry.visit == visit)
            .map_or_else(Spot::default, |entry| entry.scroll)
    }

    /// Records how far down the page of `left` was scrolled when the reader left it, so a step
    /// back or forward to it puts it there again. An entry no longer in the trail is ignored.
    pub fn leave(&mut self, left: Visit, scroll: Spot) {
        if let Some(entry) = self.trail.iter_mut().find(|entry| entry.visit == left) {
            entry.scroll = scroll;
        }
    }

    /// A new entry for `destination`, which starts at the top.
    fn entry(&mut self, destination: Destination) -> Entry {
        let visit = Visit(self.next);
        self.next += 1;
        Entry::fresh(visit, destination)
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
                self.trail[self.at] = self.entry(destination);
                None
            }
            false => {
                let entry = self.entry(destination);
                self.trail.push(entry);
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
        self.trail[self.at] = self.entry(destination);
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

    /// Tells listeners the page changed. `left` is the place of the entry the move stepped off,
    /// if it is still in the trail, and `restore` whether the page returns to where it was
    /// scrolled.
    fn arrive(&mut self, left: Option<usize>, restore: bool, cx: &mut Context<Self>) {
        let left = left.map(|left| self.trail[left].visit);
        let entry = &self.trail[self.at];
        cx.emit(NavigationEvent::Moved {
            destination: entry.destination.clone(),
            visit: entry.visit,
            restore,
            left,
        });
        cx.notify();
    }
}

impl Entry {
    /// A page visited anew, which starts at the top.
    fn fresh(visit: Visit, destination: Destination) -> Self {
        Self {
            visit,
            destination,
            scroll: Spot::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, Entity, TestAppContext, px};

    use super::*;

    /// Stands in for the root view: it keeps how far down each page is scrolled, records the
    /// scroll every move hands it and, as the root does, saves the page it is leaving.
    #[derive(Default)]
    struct Reader {
        shown: Option<Destination>,
        scrolled: Vec<(Destination, Pixels)>,
        moves: Vec<Option<Pixels>>,
    }

    impl Reader {
        fn scroll(&mut self, page: Destination, at: Pixels) {
            self.scrolled.retain(|(seen, _)| *seen != page);
            self.scrolled.push((page, at));
        }

        fn offset(&self) -> Pixels {
            self.scrolled
                .iter()
                .find(|(page, _)| Some(page) == self.shown.as_ref())
                .map_or(Pixels::ZERO, |(_, at)| *at)
        }
    }

    /// Opens a trail on Home with a reader listening to it.
    fn trail(cx: &mut TestAppContext) -> (Entity<Navigation>, Rc<RefCell<Reader>>) {
        let navigation = cx.new(|_| Navigation::new(Destination::Home));
        let reader = Rc::new(RefCell::new(Reader {
            shown: Some(Destination::Home),
            ..Reader::default()
        }));
        let heard = reader.clone();
        cx.update(|cx| {
            cx.subscribe(
                &navigation,
                move |navigation, event: &NavigationEvent, cx| {
                    let NavigationEvent::Moved {
                        destination,
                        visit,
                        restore,
                        left,
                    } = event;
                    let mut reader = heard.borrow_mut();
                    if let Some(left) = *left {
                        let spot = Spot {
                            offset: reader.offset(),
                            scroller: None,
                        };
                        navigation.update(cx, |navigation, _| navigation.leave(left, spot));
                    }
                    let spot = navigation.read(cx).spot(*visit);
                    reader.moves.push(restore.then_some(spot.offset));
                    reader.shown = Some(destination.clone());
                },
            )
            .detach()
        });
        (navigation, reader)
    }

    #[gpui::test]
    fn stepping_through_history_restores_the_scroll_a_fresh_visit_starts_at_the_top(
        cx: &mut TestAppContext,
    ) {
        let (navigation, reader) = trail(cx);
        let step = |cx: &mut TestAppContext, f: fn(&mut Navigation, &mut Context<Navigation>)| {
            navigation.update(cx, f);
        };
        let scroll = |page: Destination, at: f32| reader.borrow_mut().scroll(page, px(at));

        step(cx, |n, cx| n.go(Destination::History, cx));
        scroll(Destination::History, 120.);
        step(cx, |n, cx| n.go(Destination::Releases, cx));
        scroll(Destination::Releases, 40.);
        step(cx, |n, cx| n.back(cx));
        scroll(Destination::History, 75.);
        step(cx, |n, cx| n.forward(cx));
        step(cx, |n, cx| n.back(cx));
        step(cx, |n, cx| n.back(cx));
        // a page visited again through a link starts at the top, whatever it was before
        step(cx, |n, cx| n.go(Destination::Search, cx));
        step(cx, |n, cx| n.replace(Destination::Releases, cx));

        assert_eq!(
            reader.borrow().moves,
            vec![
                None,
                None,
                Some(px(120.)),
                Some(px(40.)),
                Some(px(75.)),
                Some(Pixels::ZERO),
                None,
                None,
            ]
        );
    }

    #[gpui::test]
    fn two_moves_in_one_update_save_each_page_to_its_own_entry(cx: &mut TestAppContext) {
        let (navigation, reader) = trail(cx);
        reader.borrow_mut().scroll(Destination::Home, px(30.));
        // listeners hear both moves only once the update is over
        navigation.update(cx, |n, cx| {
            n.go(Destination::History, cx);
            n.go(Destination::Releases, cx);
        });
        navigation.update(cx, |n, cx| n.back(cx));
        navigation.update(cx, |n, cx| n.back(cx));
        assert_eq!(
            reader.borrow().moves[2..],
            [Some(Pixels::ZERO), Some(px(30.))]
        );
    }

    #[gpui::test]
    fn a_step_back_in_the_same_update_finds_the_page_it_just_left(cx: &mut TestAppContext) {
        let (navigation, reader) = trail(cx);
        reader.borrow_mut().scroll(Destination::Home, px(30.));
        // Home is saved only when the first move is heard, after Back has already been made
        navigation.update(cx, |n, cx| {
            n.go(Destination::History, cx);
            n.back(cx);
        });
        assert_eq!(reader.borrow().moves, [None, Some(px(30.))]);
    }

    #[gpui::test]
    fn a_replaced_page_keeps_no_scroll(cx: &mut TestAppContext) {
        let (navigation, reader) = trail(cx);
        navigation.update(cx, |n, cx| n.go(Destination::History, cx));
        reader.borrow_mut().scroll(Destination::History, px(300.));
        // the move replaces History, so nothing of it is saved
        navigation.update(cx, |n, cx| n.replace(Destination::Releases, cx));
        navigation.update(cx, |n, cx| n.go(Destination::Search, cx));
        navigation.update(cx, |n, cx| n.back(cx));
        assert_eq!(reader.borrow().moves.last(), Some(&Some(Pixels::ZERO)));
    }
}
