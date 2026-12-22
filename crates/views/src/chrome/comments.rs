//! The Comments panel of the right sidebar: what listeners said about the song playing, in the
//! order its service ranks them, and at the panel's foot the ones left at a moment of the song,
//! popping up as playback passes them the way the service's own player shows them. Long comments
//! fold behind Read more, and the pop-ups keep to the panel's lowest third. `state::Comments`
//! reads them, and this only draws them.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, Entity, EventEmitter, FontWeight, ListAlignment, ListOffset,
    ListState, Pixels, Render, SharedString, StyleRefinement, StyledText, Window, canvas, div,
    list, px, svg,
};
use i18n::t;
use music::{Comment, TrackId};
use state::{CommentsState, Musicat, Network, Playback};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Badge, Button, Glass as _, Glowing as _, Label, Scrollbar, Scroller,
    Skeleton, Text, clock, ease_out_cubic, snapped, tabular,
};

use crate::chrome::Chrome;
use crate::chrome::members::portrait;
use crate::shared::format::count;

/// How long a comment playback passed stays up.
const LINGER: Duration = Duration::from_secs(5);
/// How long a comment takes to rise into place, and to fade away at the end.
const RISE: Duration = Duration::from_millis(280);
const FADE: Duration = Duration::from_millis(360);
/// How far below its place a comment comes in from.
const LIFT: Pixels = px(10.);
/// How long the comments stay up once the pointer leaves them.
const HELD: Duration = Duration::from_millis(1500);
/// How long a comment a pop brought into view stays lit, and how long it then takes to dim.
const LIT: Duration = Duration::from_millis(1000);
const DIM: Duration = Duration::from_millis(900);
/// How many comments stay up at once. A newer one sends the oldest away.
const SHOWN: usize = 3;
/// How much of the panel's height the comments that pop up may stand in, from its foot or from
/// the top of a bar that runs under it. One that would stand higher is not shown.
const REACH: f32 = 1. / 3.;
/// How often playback is checked for the comments it passed.
const BEAT: Duration = Duration::from_millis(150);
/// A move further than this between two checks is a seek, which passes no comment.
const JUMP: Duration = Duration::from_millis(1500);
/// How long a seek to a comment's moment may take to land before the pops stop waiting on it.
const LANDING: Duration = Duration::from_secs(2);
/// How much of the song a run of timed comments takes in from its first, so a dense stretch
/// does not flicker. What is up changes at most once a run, and only a run's first few come up.
const RUN: Duration = Duration::from_secs(2);
/// How many comments from the end of the list the next page is asked for.
const AHEAD: usize = 20;
/// How far past the list's edges comments are laid out unseen, so a scroll finds them ready.
const OVERDRAW: Pixels = px(400.);
/// How many rows stand in for the comments while the first page loads.
const PLACES: usize = 6;
/// How many lines of a comment that pops up show.
const POP_LINES: usize = 2;
/// How many lines of a comment in the list show until the listener asks for the rest.
const FOLD: usize = 4;
/// How big a reply's face is beside a comment's.
const REPLY_FACE: f32 = 0.75;
/// How thick the short rule before a thread's line is.
const RULE: Pixels = px(1.);

/// The panel: its title, the comments, and the ones playback passed popping up at its foot.
pub(crate) struct Comments {
    list: Entity<CommentList>,
    pops: Entity<Pops>,
}

/// What the list asks of the panel around it.
enum ListEvent {
    /// The listener played the song from the moment of this comment.
    Played(Comment),
}

/// What the pops ask of the panel around them.
enum PopEvent {
    /// The listener pressed the pop of this comment, to find it in the list.
    Reveal(String),
}

impl Comments {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let thread = Musicat::global(cx).comments.clone();
        cx.observe(&thread, |_, _, cx| cx.notify()).detach();
        let list = cx.new(CommentList::new);
        cx.subscribe(&list, |this, _, event: &ListEvent, cx| match event {
            // the comment pops up as if playback had just passed it
            ListEvent::Played(comment) => this
                .pops
                .update(cx, |pops, cx| pops.show(comment.clone(), cx)),
        })
        .detach();
        let pops = cx.new(Pops::new);
        cx.subscribe(&pops, |this, _, event: &PopEvent, cx| match event {
            PopEvent::Reveal(comment) => this
                .list
                .update(cx, |list, cx| list.reveal(comment.clone(), cx)),
        })
        .detach();
        // the pops stand clear of a bar that comes under the panel
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        Self { list, pops }
    }
}

impl Render for Comments {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let thread = Musicat::global(cx).comments.read(cx);
        // comments a song's page asked for name their song, since it is not the one playing
        let chosen = (!thread.of_playing())
            .then(|| {
                thread
                    .song()
                    .map(|song| SharedString::from(song.name.clone()))
            })
            .flatten();
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(snapped(theme.metrics.header, window))
            // The title starts where the queue's section labels do.
            .pl_4()
            .pr_2()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(theme.text(Text::Body))
                    .child(t!("comments-title")),
            )
            .when_some(chosen, |this, song| {
                this.child(
                    div()
                        .id("comments-song")
                        .role(Role::Label)
                        .aria_value(song.clone())
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text(Text::Small))
                        .text_color(theme.muted_foreground)
                        .child(song),
                )
            });
        let state = thread.state().clone();
        let empty = thread.comments().is_empty();
        let vacancy = match state {
            CommentsState::Idle => Some(t!("comments-nothing")),
            CommentsState::Unsupported => Some(t!("comments-unsupported")),
            CommentsState::Failed(_) => Some(t!("comments-failed")),
            // a listing with pages left stays up, so it reads on to the comments they hold
            CommentsState::Ready if empty && !thread.has_more() => Some(t!("comments-empty")),
            CommentsState::Loading | CommentsState::Ready => None,
        };
        let content = match (vacancy, &state) {
            (Some(vacancy), _) => Label::new(vacancy)
                .vacant()
                .spoken("comments-empty")
                .flex_1()
                .into_any_element(),
            (None, CommentsState::Loading) => div()
                .flex_1()
                .min_h_0()
                .child(places(cx))
                .into_any_element(),
            (None, _) => self
                .list
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
        };
        // The pops stand over a bar that runs under the panel, and the list fades out under
        // them and scrolls clear of that bar.
        let pad = theme.metrics.pad;
        let under = Chrome::sidebar_bottom(cx);
        let floating = self.pops.update(cx, |pops, cx| {
            pops.zone = under;
            pops.below = under + pad;
            pops.floating(Instant::now(), cx.reduce_motion())
        });
        self.list
            .update(cx, |list, cx| list.set_foot(under, floating, cx));
        div()
            .id("comments")
            .role(Role::Complementary)
            .aria_label(t!("comments-title"))
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(content)
                    .child(self.pops.clone()),
            )
    }
}

/// The comments in the order the service ranks them, each with its replies under it. Only the
/// comments in sight are drawn, and the list asks for the next page as the listener nears its
/// end.
struct CommentList {
    scrollbar: Entity<Scrollbar>,
    playback: Entity<Playback>,
    /// The rows: one for each comment with its replies, then the foot of the list.
    rows: ListState,
    /// The song the list shows, and which reading of its comments, so a new one starts at the
    /// top.
    track: Option<TrackId>,
    edition: usize,
    /// The comments the rows hold, by id, so only what changed is laid out again.
    ids: Vec<String>,
    /// The comment to scroll into view on the next frame.
    revealing: Option<String>,
    /// The comment a pop brought into view, lit for a moment from when it was asked for.
    lit: Option<(String, Instant)>,
    /// How far the list scrolls on past its last comment, clear of what floats at the foot.
    inset: Pixels,
    /// How tall what floats at the foot stands right now, which the comments fade out under.
    under: Pixels,
    /// The comments the listener opened in full, by id.
    unfolded: HashSet<String>,
    /// The comments that ran past `FOLD` lines when they were last laid out folded, by id, which
    /// offer to show the rest. Their text tells as it is laid out.
    long: Rc<RefCell<HashSet<String>>>,
    /// The reading and length of the list the foot was last looked for once more, a frame on.
    looked: Option<(usize, usize)>,
}

impl EventEmitter<ListEvent> for CommentList {}

impl CommentList {
    fn new(cx: &mut Context<Self>) -> Self {
        let me = cx.entity_id();
        let thread = Musicat::global(cx).comments.clone();
        cx.observe(&thread, |this: &mut Self, _, cx| {
            this.sync(cx);
            cx.notify();
        })
        .detach();
        // the foot of the list is a row of its own, so it scrolls clear of what floats there
        let rows = ListState::new(1, ListAlignment::Top, OVERDRAW);
        let mut list = Self {
            scrollbar: cx.new(|_| Scrollbar::list(rows.clone()).watching(me)),
            playback: Musicat::global(cx).playback.clone(),
            rows,
            track: None,
            edition: 0,
            ids: Vec::new(),
            revealing: None,
            lit: None,
            inset: Pixels::ZERO,
            under: Pixels::ZERO,
            unfolded: HashSet::new(),
            long: Rc::default(),
            looked: None,
        };
        list.sync(cx);
        list
    }

    /// Brings the rows in line with the comments read: a new song, or the same one read afresh
    /// as for another account, starts over at the top, and otherwise only the rows that changed
    /// are laid out again, so a page read later leaves the rest where they stand and the
    /// listener's scroll with them.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let thread = Musicat::global(cx).comments.read(cx);
        let track = thread.track().cloned();
        let edition = thread.edition();
        let ids: Vec<String> = thread
            .comments()
            .iter()
            .map(|comment| comment.id.clone())
            .collect();
        if track != self.track || edition != self.edition {
            // a comment a pop asked for on the listing before is nowhere in this one
            self.revealing = None;
            self.lit = None;
            self.unfolded.clear();
            self.long.borrow_mut().clear();
            self.rows.reset(ids.len() + 1);
        } else if let Some((range, count)) = spliced(&self.ids, &ids) {
            self.rows.splice(range, count);
        }
        self.track = track;
        self.edition = edition;
        self.ids = ids;
    }

    /// Lets the list scroll `inset` on past its last comment, clear of a bar that runs under
    /// the panel, and fades the comments out under the `under` that floats there now.
    fn set_foot(&mut self, inset: Pixels, under: Pixels, cx: &mut Context<Self>) {
        if (self.inset, self.under) != (inset, under) {
            (self.inset, self.under) = (inset, under);
            cx.notify();
        }
    }

    /// Scrolls `comment` into view and lights it for a moment, reading pages on until it is
    /// among them.
    fn reveal(&mut self, comment: String, cx: &mut Context<Self>) {
        self.revealing = Some(comment);
        cx.notify();
    }

    /// Glides the list so the comment asked for stands a third of the way down it. One not read
    /// yet waits for the next page, which this asks for, and one the listing never reaches is
    /// let go.
    fn scroll_to_revealed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(comment) = self.revealing.take() else {
            return;
        };
        let thread = Musicat::global(cx).comments.clone();
        let Some(index) = thread
            .read(cx)
            .comments()
            .iter()
            .position(|it| it.id == comment)
        else {
            if thread.read(cx).has_more() {
                self.revealing = Some(comment);
                cx.defer(move |cx| thread.update(cx, |thread, cx| thread.more(cx)));
            }
            return;
        };
        self.lit = Some((comment, Instant::now()));
        // the list knows where a row starts only by going there, so it goes and comes back
        let from = self.rows.scroll_px_offset_for_scrollbar();
        self.rows.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: Pixels::ZERO,
        });
        let top = -self.rows.scroll_px_offset_for_scrollbar().y;
        self.rows.set_offset_from_scrollbar(from);
        let goal = (top - self.scrollbar.read(cx).viewport() / 3.).max(Pixels::ZERO);
        self.scrollbar.update(cx, |bar, _| bar.aim(-goal, window));
    }

    /// How strongly `comment` is lit, from 1 just after a pop brought it into view down to 0.
    fn lit(&self, comment: &str, now: Instant) -> f32 {
        let Some((_, since)) = self.lit.as_ref().filter(|(lit, _)| lit == comment) else {
            return 0.;
        };
        let dimming = now.saturating_duration_since(*since).saturating_sub(LIT);
        1. - ease_out_cubic(dimming.as_secs_f32() / DIM.as_secs_f32())
    }

    /// Asks for the next page once the listener scrolled within `AHEAD` comments of the end, or
    /// once the foot of the list shows, as it does when every comment read fits in a tall panel
    /// without scrolling. The state reads one page at a time and stops at the listing's end.
    fn read_ahead(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let thread = Musicat::global(cx).comments.clone();
        if !thread.read(cx).has_more() {
            return;
        }
        let near = reads_ahead(self.rows.logical_scroll_top().item_ix, self.ids.len());
        let foot = self.rows.bounds_for_item(self.ids.len());
        // the foot is measured only as the list lays it out, after this, so a page too short to
        // scroll looks once more in the next frame, and once only for each length of the list
        let looked = (self.edition, self.ids.len());
        if foot.is_none() && !near && self.looked != Some(looked) {
            self.looked = Some(looked);
            let me = cx.entity();
            window.on_next_frame(move |_, cx| {
                me.update(cx, |_, cx| cx.notify());
            });
        }
        if !(near || in_sight(foot, self.rows.viewport_bounds())) {
            return;
        }
        cx.defer(move |cx| thread.update(cx, |thread, cx| thread.more(cx)));
    }

    /// The row at `index`: a comment with its replies under it, or past the last comment the
    /// foot of the list, which says more are on their way and leaves the room that keeps the
    /// last comment clear of a bar under the panel.
    fn item(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let thread = Musicat::global(cx).comments.read(cx);
        let comments = thread.comments();
        let Some(comment) = comments.get(index).cloned() else {
            let more = thread.has_more();
            return div()
                .flex()
                .flex_col()
                .when(more, |this| {
                    this.child(
                        div()
                            .flex()
                            .justify_center()
                            .py_2()
                            .text_size(theme.text(Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(t!("comments-loading")),
                    )
                })
                .child(div().h(theme.metrics.pad + self.inset))
                .into_any_element();
        };
        let me = cx.entity();
        let lit = self.lit(&comment.id, Instant::now());
        let row = self.row(&comment, None, index, &me, cx);
        let row = match lit > 0. {
            true => div()
                .rounded(theme.radius)
                .bg(theme.secondary_hover.opacity(lit))
                .child(row)
                .into_any_element(),
            false => row,
        };
        div()
            .px_2()
            .child(self.threaded(row, &comment, &me, cx))
            .into_any_element()
    }
}

impl Render for CommentList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.read_ahead(window, cx);
        self.scroll_to_revealed(window, cx);
        // the lit comment dims frame by frame, and is let go once it is dark
        if let Some((_, since)) = self.lit {
            match Instant::now().saturating_duration_since(since) < LIT + DIM {
                true => window.request_animation_frame(),
                false => self.lit = None,
            }
        }
        let metrics = cx.theme().metrics;
        Scroller::listing("comments-scroll", &self.scrollbar)
            .size_full()
            .bottom_inset(self.inset)
            // the comments melt away as they scroll up under the header
            .fade_scrolled(metrics.inset)
            // and under the comments that pop up at the foot
            .fade_bottom(self.under)
            .fade_remaining(self.under + metrics.inset)
            .child(
                div()
                    .id("comments-list")
                    .role(Role::List)
                    .aria_label(t!("comments-title"))
                    // the comments come a page at a time and the service gives no total, so
                    // the list says how many it holds only once every page is in
                    .map(|list| {
                        let thread = Musicat::global(cx).comments.read(cx);
                        match thread.has_more() {
                            true => list,
                            false => list.set_size(thread.comments().len()),
                        }
                    })
                    .size_full()
                    .child(list(self.rows.clone(), cx.processor(Self::item)).size_full()),
            )
    }
}

impl CommentList {
    /// One comment: the face and name of whoever wrote it, the moment of the song it was left
    /// at, which plays the song from there, what it says, when it was written and how many
    /// liked it. A reply is drawn smaller, under the comment it answers.
    fn row(
        &self,
        comment: &Comment,
        answered: Option<&Comment>,
        index: usize,
        me: &Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let theme = *cx.theme();
        let name = SharedString::from(comment.author.name.clone());
        let label = match comment.at.map(clock) {
            Some(time) => t!(
                "comments-row-at",
                name = name.as_str(),
                time = time.as_ref(),
                text = comment.body.as_str()
            ),
            None => t!(
                "comments-row",
                name = name.as_str(),
                text = comment.body.as_str()
            ),
        };
        let key = comment.id.as_str();
        let author = div()
            .min_w_0()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(name);
        // comments of a song a page chose, not the one playing, start that song from the moment
        let chosen = {
            let thread = Musicat::global(cx).comments.read(cx);
            (!thread.of_playing())
                .then(|| thread.song().cloned())
                .flatten()
        };
        let moment = comment.at.map(|at| {
            let playback = self.playback.clone();
            let chosen = chosen.clone();
            let (me, played) = (me.clone(), comment.clone());
            let time = clock(at);
            // reads as the time beside the name, set like the player's clock, and only shows it
            // is a button under the pointer
            inline(
                Button::new(SharedString::from(format!("comment-at-{key}")))
                    .name(t!("comments-play-from", time = time.as_ref()))
                    .label(time)
                    .on_click(move |_, _, cx| {
                        playback.update(cx, |playback, cx| match chosen.clone() {
                            Some(song) => playback.start_from(song, at, cx),
                            None => playback.seek(at, cx),
                        });
                        me.update(cx, |_, cx| cx.emit(ListEvent::Played(played.clone())));
                    }),
                cx,
            )
        });
        let face = match answered {
            Some(_) => theme.metrics.control_small * REPLY_FACE,
            None => theme.metrics.control_small,
        };
        let artist = comment.by_artist.then(|| {
            div()
                .id(SharedString::from(format!("comment-artist-{key}")))
                .role(Role::Label)
                .aria_label(t!("comments-artist"))
                .flex_none()
                .child(Badge::text(t!("comments-artist")))
        });

        div()
            .id(SharedString::from(format!("comment-{key}")))
            .role(Role::ListItem)
            .aria_label(label)
            .set_index(index)
            .flex()
            .gap_3()
            .px_2()
            .py_2()
            .rounded(theme.radius)
            .child(
                div()
                    .flex_none()
                    .pt_0p5()
                    .child(author_face(comment, face, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .text_size(theme.text(Text::Small))
                            .child(author)
                            .children(artist)
                            .children(moment),
                    )
                    .child(self.body(comment, answered, me, cx))
                    .child(meta(comment, cx)),
            )
            .glowed(theme.secondary_hover)
            .into_any_element()
    }

    /// What a comment says, cut short at `FOLD` lines while it runs longer, with a button under
    /// it that shows the rest and folds it again.
    fn body(
        &self,
        comment: &Comment,
        answered: Option<&Comment>,
        me: &Entity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let open = self.unfolded.contains(&comment.id);
        let long = open || self.long.borrow().contains(&comment.id);
        let text = StyledText::new(said(comment, answered));
        // whether the text runs past its lines shows only once it is laid out at the row's
        // width, so the button comes on the next frame, and goes again when a wider panel fits it
        let tell = {
            let (laid, long, id) = (text.layout().clone(), self.long.clone(), comment.id.clone());
            let me = me.downgrade();
            move |_: Vec<Bounds<Pixels>>, window: &mut Window, _: &mut App| {
                let changed = match laid.truncated() {
                    true => long.borrow_mut().insert(id.clone()),
                    false => long.borrow_mut().remove(&id),
                };
                if changed {
                    let me = me.clone();
                    window.on_next_frame(move |_, cx| {
                        me.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            }
        };
        let fold = long.then(|| {
            let (me, id) = (me.clone(), comment.id.clone());
            inline(
                Button::new(SharedString::from(format!("comment-fold-{}", comment.id)))
                    .label(match open {
                        true => t!("common-show-less"),
                        false => t!("comments-read-more"),
                    })
                    .expanded(open)
                    .on_click(move |_, _, cx| me.update(cx, |list, cx| list.fold(&id, cx))),
                cx,
            )
            // the word starts where the text above it does
            .ml_neg_1()
        });

        div()
            .flex()
            .flex_col()
            .items_start()
            .child(
                div()
                    .w_full()
                    .text_size(theme.text(Text::Label))
                    .text_color(theme.foreground)
                    .when(!open, |this| {
                        this.line_clamp(FOLD)
                            .text_ellipsis()
                            .on_children_prepainted(tell)
                    })
                    .child(text),
            )
            .children(fold)
    }

    /// Shows the whole of `comment`, or folds it back to its first lines.
    fn fold(&mut self, comment: &str, cx: &mut Context<Self>) {
        if !self.unfolded.remove(comment) {
            self.unfolded.insert(comment.to_owned());
        }
        cx.notify();
    }

    /// A comment's row with its replies under it: a line that shows or hides them, and the
    /// replies themselves while they show.
    fn threaded(
        &self,
        row: AnyElement,
        comment: &Comment,
        me: &Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let thread = Musicat::global(cx).comments.read(cx);
        let total = thread.reply_count(comment);
        // a service can hand out a thread without saying how many replies it holds
        if total == 0 && comment.thread.is_none() {
            return row;
        }
        let open = thread.thread_open(&comment.id);
        let reading = thread.thread_reading(&comment.id);
        let more = thread.thread_has_more(comment);
        let replies: Vec<Comment> = match open {
            true => thread.replies(&comment.id).to_vec(),
            false => Vec::new(),
        };
        let key = comment.id.as_str();
        let toggled = comment.clone();
        let toggle = inline(
            Button::new(SharedString::from(format!("comment-thread-{key}")))
                .label(match open {
                    true => t!("comments-replies-hide"),
                    false if total == 0 => t!("comments-replies-show"),
                    false => t!("comments-replies", count = total),
                })
                .trailing(match open {
                    true => "icons/chevron-up.svg",
                    false => "icons/chevron-down.svg",
                })
                .expanded(open)
                .on_click(move |_, _, cx| {
                    let thread = Musicat::global(cx).comments.clone();
                    thread.update(cx, |thread, cx| thread.toggle_thread(&toggled, cx));
                }),
            cx,
        );
        let further = (open && more && !reading).then(|| {
            let asked = comment.clone();
            inline(
                Button::new(SharedString::from(format!("comment-more-{key}")))
                    .label(t!("comments-replies-more"))
                    .on_click(move |_, _, cx| {
                        let thread = Musicat::global(cx).comments.clone();
                        thread.update(cx, |thread, cx| thread.more_replies(&asked, cx));
                    }),
                cx,
            )
        });
        let rows = replies
            .iter()
            .enumerate()
            .map(|(index, reply)| self.row(reply, Some(comment), index, me, cx))
            .collect::<Vec<_>>();
        let theme = *cx.theme();

        // the replies and the line under them start where the text of their comment does
        let under = div()
            .flex()
            .gap_3()
            .px_2()
            .child(div().flex_none().w(theme.metrics.control_small));
        div()
            .flex()
            .flex_col()
            .child(row)
            .child(
                under.child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .when(!rows.is_empty(), |this| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("comment-replies-{key}")))
                                    .role(Role::List)
                                    .aria_label(t!("comments-replies", count = total))
                                    // the thread's own count, not the page of it loaded
                                    .when(total > 0, |list| list.set_size(total))
                                    .flex()
                                    .flex_col()
                                    .children(rows),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pb_1()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(
                                    div()
                                        .flex_none()
                                        .w(theme.metrics.control_small / 2.)
                                        .h(RULE)
                                        .bg(theme.border),
                                )
                                .child(toggle)
                                .children(further)
                                .when(reading, |this| this.child(t!("comments-loading-replies"))),
                        ),
                ),
            )
            .into_any_element()
    }
}

/// A comment row and a timed pop-up show the same initials when the network is off.
pub(crate) fn author_face(comment: &Comment, size: Pixels, cx: &App) -> AnyElement {
    let author = &comment.author;
    portrait(
        &author.id,
        &author.name,
        avatar(comment, Network::lost(cx)),
        size,
    )
}

/// A comment already in memory can scroll into view after the listener goes offline.
/// Keep the URL out of the artwork loader then, even if the avatar might be cached.
fn avatar(comment: &Comment, offline: bool) -> Option<&String> {
    comment.author.avatar.as_ref().filter(|_| !offline)
}

/// Under a comment's text: when it was written, and how many liked it at the end.
fn meta(comment: &Comment, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let written = age(comment.posted);
    div()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .text_size(theme.text(Text::Small))
        .text_color(theme.muted_foreground)
        .when(!written.is_empty(), |this| this.child(written))
        .child(div().flex_1())
        .children(like_count(comment, cx))
}

/// How many listeners liked the comment, as a heart and the count beside it. `None` while
/// nobody liked it, or where the service does not count.
pub(crate) fn like_count(comment: &Comment, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    let likes = comment.likes.filter(|likes| *likes > 0)?;
    Some(
        div()
            .id(SharedString::from(format!("comment-likes-{}", comment.id)))
            .role(Role::Label)
            .aria_label(t!("comments-likes", count = likes))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px_1()
            .font_features(tabular())
            .child(
                svg()
                    .path(icons::path("icons/heart.svg"))
                    .size(theme.text(Text::Small))
                    .text_color(theme.muted_foreground),
            )
            .child(count(likes))
            .into_any_element(),
    )
}

/// A button set as a word among the small muted text around it: no taller than that text, and
/// filled only under the pointer.
pub(crate) fn inline(button: Button, cx: &App) -> Button {
    let theme = cx.theme();
    button
        .ghost()
        .small()
        .tint(theme.muted_foreground)
        .h_auto()
        .px_1()
        .py_0()
        .text_size(theme.text(Text::Small))
        .font_features(tabular())
}

/// A comment playback passed, up at the foot of the panel for a while.
#[derive(Clone, Debug)]
struct Pop {
    comment: Comment,
    /// When it came up.
    born: Instant,
    /// When it is gone. A newer comment that sends it away brings this forward.
    ends: Instant,
    /// Tells apart two pops of the same comment, as when the listener plays a part again.
    key: usize,
    /// Whether it has stood within the panel's lowest `REACH`, so being crowded out of it fades
    /// it away rather than dropping it before it ever shows.
    placed: bool,
}

/// The comments up at the panel's foot, newest last, and the key the next one takes.
#[derive(Default)]
struct Stack {
    pops: Vec<Pop>,
    next: usize,
}

impl Stack {
    /// Puts `comment` up at the foot of the others. One already up stays where it is, up for as
    /// long again, rather than coming up twice.
    fn put_up(&mut self, comment: Comment, now: Instant) {
        let up = self
            .pops
            .iter_mut()
            .find(|pop| pop.comment.id == comment.id && pop.ends > now + FADE);
        if let Some(pop) = up {
            pop.ends = pop.ends.max(now + LINGER);
            return;
        }
        self.pops.push(Pop {
            comment,
            born: now,
            ends: now + LINGER,
            key: self.next,
            placed: false,
        });
        self.next += 1;
    }

    /// Sends every pop away, fading.
    fn fade_all(&mut self, now: Instant) -> bool {
        for pop in &mut self.pops {
            pop.ends = pop.ends.min(now + FADE);
        }
        !self.pops.is_empty()
    }

    /// Keeps no more than `SHOWN` up: the one a newer comment sends away fades, and any older
    /// one goes at once. Then lets go of the pops whose time is over. Answers whether anything
    /// changed.
    fn crowd(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let crowd = self.pops.len().saturating_sub(SHOWN);
        if crowd > 1 {
            self.pops.drain(..crowd - 1);
            changed = true;
        }
        if let Some(pop) = self.pops.first_mut().filter(|_| crowd > 0)
            && pop.ends > now + FADE
        {
            pop.ends = now + FADE;
            changed = true;
        }
        let before = self.pops.len();
        self.pops.retain(|pop| pop.ends > now);
        changed || self.pops.len() != before
    }

    /// Lets go the pops that would stand higher than `room` over the panel's foot, keeping the
    /// newest, which stands at the foot. One that was up fades away as a crowded out one does,
    /// and one that never stood within it goes before it shows. A pop not measured yet is
    /// judged once it is, and one on its way out already gives its room back.
    fn fit(&mut self, room: Pixels, heights: &HashMap<usize, Pixels>, now: Instant) {
        let mut stack = Pixels::ZERO;
        for pop in self.pops.iter_mut().rev() {
            if pop.ends <= now + FADE {
                continue;
            }
            let Some(height) = heights.get(&pop.key) else {
                continue;
            };
            stack += *height;
            match (stack <= room, pop.placed) {
                (true, _) => pop.placed = true,
                (false, true) => pop.ends = now + FADE,
                // one that goes unseen holds no room against those behind it
                (false, false) => {
                    pop.ends = now;
                    stack -= *height;
                }
            }
        }
        self.pops.retain(|pop| pop.ends > now);
    }
}

/// What a check of playback found.
#[derive(Debug, PartialEq)]
enum Step {
    /// Playback came to these timed comments, the latest few at most.
    Passed(Vec<Comment>),
    /// Playback jumped away, and what was up goes with where it was.
    Jumped,
    /// Another song plays, or none, so nothing of the last one stays.
    Changed,
    /// Nothing happened worth a pop.
    Still,
}

/// Follows playback through the song's timed comments, a run at a time, so every pass through
/// the song pops up the same ones. It knows nothing of drawing.
#[derive(Default)]
struct Cue {
    /// The song, the position and how many seeks playback had taken at the last check.
    track: Option<TrackId>,
    last: Duration,
    seeks: u64,
    /// The moment the listener played the song from by pressing a comment's, and when, while
    /// the seek is on its way there. The pops of that moment are up already.
    landing: Option<(Duration, Instant)>,
    /// Where each run of the song's timed comments starts, and the listing they were worked out
    /// from.
    runs: Vec<usize>,
    ran: (usize, usize),
}

impl Cue {
    /// Forgets the song, as when the panel stops wanting its comments.
    fn reset(&mut self) {
        self.track = None;
        self.runs.clear();
        self.landing = None;
    }

    /// Works out where the runs of `timed` start, unless they are known for this listing. A run
    /// takes in every comment within `RUN` of its first, and the next one starts at the first
    /// comment after it, so the runs depend on the comments alone.
    fn chart(&mut self, timed: &[Comment]) {
        // the listing changes, from the comments read so far to the ones the service pins,
        // whenever its length or where it lies does
        let listing = (timed.as_ptr() as usize, timed.len());
        if self.ran == listing && !self.runs.is_empty() {
            return;
        }
        self.ran = listing;
        self.runs.clear();
        let mut opened: Option<Duration> = None;
        for (index, comment) in timed.iter().enumerate() {
            let at = comment.at.unwrap_or_default();
            if opened.is_none_or(|start| at >= start + RUN) {
                self.runs.push(index);
                opened = Some(at);
            }
        }
    }

    /// The comments the run `run` of `timed` pops up: its first few.
    fn run(&self, timed: &[Comment], run: usize) -> Vec<Comment> {
        let start = self.runs[run];
        let end = self.runs.get(run + 1).copied().unwrap_or(timed.len());
        timed[start..end].iter().take(SHOWN).cloned().collect()
    }

    /// The run `comment` belongs to, or the comment alone when it is in none, its moment noted
    /// as the one a seek is on its way to.
    fn pressed(
        &mut self,
        track: Option<&TrackId>,
        timed: &[Comment],
        comment: Comment,
        seeks: u64,
        now: Instant,
    ) -> Vec<Comment> {
        // the seek to the comment's moment is this press's own
        self.seeks = seeks;
        // the runs of the last song are none of this one's
        if track != self.track.as_ref() {
            self.track = track.cloned();
            self.runs.clear();
        }
        self.chart(timed);
        let mut shown = match timed.iter().position(|it| it.id == comment.id) {
            Some(index) => {
                let run = self.runs.partition_point(|start| *start <= index) - 1;
                self.run(timed, run)
            }
            None => Vec::new(),
        };
        if let Some(at) = comment.at {
            self.landing = Some((at, now));
        }
        if shown.iter().all(|it| it.id != comment.id) {
            shown.truncate(SHOWN - 1);
            shown.push(comment);
            shown.sort_by_key(|it| it.at);
        }
        shown
    }

    /// What playback did since the last check, now at `position` of `track` with `seeks` seeks
    /// taken. A seek taken since passes no comment, however short it was.
    fn step(
        &mut self,
        track: Option<&TrackId>,
        timed: &[Comment],
        position: Duration,
        seeks: u64,
        now: Instant,
    ) -> Step {
        let sought = std::mem::replace(&mut self.seeks, seeks) != seeks;
        if track != self.track.as_ref() {
            self.track = track.cloned();
            self.last = position;
            self.runs.clear();
            self.landing = None;
            return Step::Changed;
        }
        self.chart(timed);
        let step = match self.landing {
            // the moment a pressed comment played the song from has its comments up already,
            // and until the seek lands, playback still reports where it was
            Some((target, since)) => {
                if position.abs_diff(target) <= JUMP || now.duration_since(since) > LANDING {
                    self.landing = None;
                }
                Step::Still
            }
            // a seek leaves where playback was, and its comments go with it
            None if sought => Step::Jumped,
            None => match (
                position.checked_sub(self.last),
                self.last.checked_sub(position),
            ) {
                // the runs playback came to the start of come up, the latest few at most
                (Some(step), _) if step <= JUMP => {
                    let at = |comment: &Comment| comment.at.unwrap_or_default();
                    let from = timed.partition_point(|comment| at(comment) <= self.last);
                    let to = timed.partition_point(|comment| at(comment) <= position);
                    let first = self.runs.partition_point(|start| *start < from);
                    let last = self.runs.partition_point(|start| *start < to);
                    let passed: Vec<Comment> =
                        (first..last).flat_map(|run| self.run(timed, run)).collect();
                    match passed.is_empty() {
                        true => Step::Still,
                        false => {
                            Step::Passed(passed[passed.len().saturating_sub(SHOWN)..].to_vec())
                        }
                    }
                }
                // a small step back is the position settling between reports
                (None, Some(back)) if back <= JUMP => Step::Still,
                // a seek leaves where playback was, and its comments go with it
                _ => Step::Jumped,
            },
        };
        self.last = position;
        step
    }
}

/// The comments playback passed, popping up at the foot of the panel a run at a time. Pressing
/// one finds it in the list, and nothing changes while the pointer rests on them.
struct Pops {
    stack: Stack,
    cue: Cue,
    /// How tall each pop stood in the last frame, by key, which it grows to as it comes in.
    heights: Rc<RefCell<HashMap<usize, Pixels>>>,
    /// Whether the pointer rests on the pops.
    hovered: bool,
    /// How far above the panel's foot they stand, clear of a bar under the panel.
    below: Pixels,
    /// How tall a bar that runs under the panel stands. The list fades out over it.
    zone: Pixels,
    /// How tall the panel under the title stood in the last frame, whose lowest `REACH` the
    /// pops keep to.
    tall: Rc<Cell<Pixels>>,
    /// The reading of the song's comments the pops come from. Another one, as for another
    /// account, lets them go, since what they point at is not in it.
    edition: usize,
    _beat: gpui::Task<()>,
}

impl EventEmitter<PopEvent> for Pops {}

impl Pops {
    fn new(cx: &mut Context<Self>) -> Self {
        let beat = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(BEAT).await;
                if this.update(cx, |this, cx| this.check(cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            stack: Stack::default(),
            cue: Cue::default(),
            heights: Rc::default(),
            hovered: false,
            below: Pixels::ZERO,
            zone: Pixels::ZERO,
            tall: Rc::default(),
            edition: Musicat::global(cx).comments.read(cx).edition(),
            _beat: beat,
        }
    }

    /// Puts up the run of the moment the listener played the song from by pressing `comment`'s,
    /// in place of whatever was up, the pressed one always among them. A seek passes no comment,
    /// so they would not come up otherwise.
    fn show(&mut self, comment: Comment, cx: &mut Context<Self>) {
        // a song a page chose pops nothing up until it plays, which the next check sees
        if comment.at.is_none() || !Musicat::global(cx).comments.read(cx).of_playing() {
            return;
        }
        self.renew(cx);
        let now = Instant::now();
        let thread = Musicat::global(cx).comments.read(cx);
        let seeks = Musicat::global(cx).playback.read(cx).seeks();
        let shown = self
            .cue
            .pressed(thread.track(), thread.timed(), comment, seeks, now);
        self.stack.pops.clear();
        for comment in shown {
            self.stack.put_up(comment, now);
        }
        cx.notify();
    }

    /// Finds the comment of the pop `key` in the list, and lets the pop go.
    fn reveal(&mut self, key: usize, cx: &mut Context<Self>) {
        if self.renew(cx) {
            return;
        }
        let now = Instant::now();
        let Some(pop) = self.stack.pops.iter_mut().find(|pop| pop.key == key) else {
            return;
        };
        pop.ends = pop.ends.min(now + FADE);
        // a reply shows under the comment it answers
        let row = pop.comment.parent.clone();
        cx.emit(PopEvent::Reveal(
            row.unwrap_or_else(|| pop.comment.id.clone()),
        ));
        cx.notify();
    }

    /// How far each pop has come in and gone at `now`, as its opacity, how far it has risen and
    /// the room it takes, and whether any of them is still on its way. A newer one makes its
    /// room from nothing, pushing the ones above it up as it does, and an older one gives its
    /// room back as it fades, so none of them ever jumps.
    fn shapes(&self, now: Instant, still: bool) -> (Vec<(f32, f32, Pixels)>, bool) {
        let mut moving = false;
        let heights = self.heights.borrow();
        let shapes = self
            .stack
            .pops
            .iter()
            .map(|pop| {
                let risen = (now.saturating_duration_since(pop.born).as_secs_f32()
                    / RISE.as_secs_f32())
                .min(1.);
                let left = (pop.ends.saturating_duration_since(now).as_secs_f32()
                    / FADE.as_secs_f32())
                .min(1.);
                let height = heights.get(&pop.key).copied();
                moving |= risen < 1. || left < 1. || height.is_none();
                let (risen, grown) = match still {
                    true => (1., 1.),
                    false => {
                        let eased = ease_out_cubic(risen);
                        (eased, eased.min(ease_out_cubic(left)))
                    }
                };
                // a comment shows only once it has made some room, so it never lies over the
                // one it pushes up, and never shows cut short
                let opacity = (risen * risen).min(left);
                (
                    opacity,
                    risen,
                    height.map_or(Pixels::ZERO, |height| height * grown),
                )
            })
            .collect();
        (shapes, moving)
    }

    /// How tall what floats at the panel's foot stands with pops `stack` tall over it: a bar
    /// that runs under the panel, and the pops over that.
    fn over(&self, stack: Pixels) -> Pixels {
        match stack > Pixels::ZERO {
            true => self.below + stack,
            false => self.zone,
        }
    }

    /// How tall what floats at the panel's foot stands at `now`, for the list to fade out under.
    fn floating(&self, now: Instant, still: bool) -> Pixels {
        let (shapes, _) = self.shapes(now, still);
        self.over(shapes.iter().map(|(_, _, tall)| *tall).sum())
    }

    /// Lets every pop and the cue go when the song's comments were read afresh since they came
    /// up, and answers whether they did. Pages read on keep them.
    fn renew(&mut self, cx: &mut Context<Self>) -> bool {
        let edition = Musicat::global(cx).comments.read(cx).edition();
        if edition == self.edition {
            return false;
        }
        self.edition = edition;
        self.cue.reset();
        self.stack.pops.clear();
        cx.notify();
        true
    }

    /// Puts up the timed comments playback passed since the last check, and lets the ones that
    /// have been up long enough go.
    fn check(&mut self, cx: &mut Context<Self>) {
        self.renew(cx);
        let musicat = Musicat::global(cx);
        let thread = musicat.comments.read(cx);
        // the comments pop up only while the panel shows them, for the song playing
        if !thread.wanted() || !thread.of_playing() || *thread.state() != CommentsState::Ready {
            self.cue.reset();
            if !self.stack.pops.is_empty() {
                self.stack.pops.clear();
                cx.notify();
            }
            return;
        }
        // the comments follow the song the panel shows, on another device while one is steered
        let playback = musicat.playback.read(cx);
        let (position, seeks) = (playback.shown_live_position(cx), playback.seeks());
        let now = Instant::now();
        let mut changed = false;
        match self
            .cue
            .step(thread.track(), thread.timed(), position, seeks, now)
        {
            Step::Changed => {
                self.stack.pops.clear();
                cx.notify();
                return;
            }
            Step::Jumped => changed |= self.stack.fade_all(now),
            // nothing changes under the pointer: a run that comes meanwhile is let go
            Step::Passed(passed) if !self.hovered => {
                changed = true;
                for comment in passed {
                    self.stack.put_up(comment, now);
                }
            }
            Step::Passed(_) | Step::Still => {}
        }

        // what the pointer rests on stays up, and goes a moment after it leaves
        if self.hovered {
            for pop in self
                .stack
                .pops
                .iter_mut()
                .filter(|pop| pop.ends > now + FADE)
            {
                pop.ends = pop.ends.max(now + HELD);
            }
        }
        changed |= self.stack.crowd(now);
        self.heights
            .borrow_mut()
            .retain(|key, _| self.stack.pops.iter().any(|pop| pop.key == *key));
        // one starting to fade needs the frames that fade it
        changed |= self.stack.pops.iter().any(|pop| pop.ends <= now + FADE);
        if changed {
            cx.notify();
        }
    }
}

impl Render for Pops {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renew(cx);
        let theme = *cx.theme();
        let still = cx.reduce_motion();
        let now = Instant::now();
        let tall = self.tall.get();
        if tall > Pixels::ZERO {
            let room = room(tall, Chrome::sidebar_bottom(cx), self.below);
            self.stack.fit(room, &self.heights.borrow(), now);
        }
        if self.stack.pops.is_empty() {
            // the pops went, and with them the pointer resting on them
            self.hovered = false;
        }
        let (shapes, moving) = self.shapes(now, still);
        // how tall the comments stand together
        let stack: Pixels = shapes.iter().map(|(_, _, tall)| *tall).sum();
        let me = cx.entity().downgrade();
        // the newest stands at the foot, and each older one on the room of those after it
        let mut under = Pixels::ZERO;
        let mut slots = Vec::with_capacity(self.stack.pops.len());
        for (pop, (opacity, risen, tall)) in self.stack.pops.iter().zip(shapes).rev() {
            let key = pop.key;
            let measured = self.heights.clone();
            let me = me.clone();
            slots.push(
                div()
                    .absolute()
                    .left(theme.metrics.pad)
                    .right(theme.metrics.pad)
                    .bottom(under - LIFT * (1. - risen))
                    .on_children_prepainted(move |bounds, window, _| {
                        let Some(card) = bounds.first() else {
                            return;
                        };
                        let height = card.size.height;
                        if measured.borrow_mut().insert(key, height) == Some(height) {
                            return;
                        }
                        let me = me.clone();
                        window.on_next_frame(move |_, cx| {
                            me.update(cx, |_, cx| cx.notify()).ok();
                        });
                    })
                    .child(
                        div().pt_2().child(
                            card(&pop.comment, key, cx)
                                .opacity(opacity)
                                .cursor_pointer()
                                .hover(|style| style.border_color(theme.muted_foreground))
                                // Tab reaches it, and Enter or Space finds it in the list
                                .focusable()
                                .tab_stop(true)
                                .focus_visible(|style| style.border_color(theme.primary))
                                .on_click(cx.listener(move |this, _, _, cx| this.reveal(key, cx))),
                        ),
                    ),
            );
            under += tall;
        }
        // drawn oldest first, as they stack
        slots.reverse();
        if moving {
            window.request_animation_frame();
        }
        // the panel's height, which a pop up fits to again as it changes
        let gauge = {
            let (tall, up) = (self.tall.clone(), !self.stack.pops.is_empty());
            canvas(
                move |bounds, window, _| {
                    let height = bounds.size.height;
                    if tall.replace(height) != height && up {
                        window.on_next_frame(move |_, cx| {
                            me.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0()
        };
        div().absolute().inset_0().child(gauge).child(
            div()
                .id("comment-pops")
                .absolute()
                .left_0()
                .right_0()
                .bottom(self.below)
                .h(stack)
                // the list under them takes the wheel, but no press meant for a comment
                .block_mouse_except_scroll()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.hovered = *hovered;
                    cx.notify();
                }))
                .children(slots),
        )
    }
}

/// How tall the pops may stand together over the panel's foot: the lowest `REACH` of a panel
/// `tall` high, counted from the top of the `under` a bar that runs under it takes, less the
/// `below` they stand clear of.
fn room(tall: Pixels, under: Pixels, below: Pixels) -> Pixels {
    (tall - under) * REACH + under - below
}

/// Whether a list scrolled to `top` is near enough its last of `len` comments to read on.
fn reads_ahead(top: usize, len: usize) -> bool {
    top + AHEAD >= len
}

/// Whether a row laid out at `row` shows in a list laid out at `viewport`. A row not laid out
/// yet, as one far past the end of what shows, does not.
fn in_sight(row: Option<Bounds<Pixels>>, viewport: Bounds<Pixels>) -> bool {
    row.is_some_and(|row| row.top() < viewport.bottom() && row.bottom() > viewport.top())
}

/// The rows to lay out again when the comments the rows hold go from `held` to `ids`: the
/// stretch between what stayed at the start and what stayed at the end, and how many rows take
/// its place. `None` when nothing changed.
fn spliced(held: &[String], ids: &[String]) -> Option<(Range<usize>, usize)> {
    let same = held
        .iter()
        .zip(ids)
        .take_while(|(was, is)| was == is)
        .count();
    let tail = held.len().min(ids.len()) - same;
    let kept = held
        .iter()
        .rev()
        .zip(ids.iter().rev())
        .take(tail)
        .take_while(|(was, is)| was == is)
        .count();
    (same + kept != held.len() || same + kept != ids.len())
        .then(|| (same..held.len() - kept, ids.len() - same - kept))
}

/// A comment as it pops up: the face and name of whoever wrote it, the moment it was left at,
/// and the start of what it says.
fn card(comment: &Comment, key: usize, cx: &App) -> gpui::Stateful<gpui::Div> {
    let theme = cx.theme();
    let time = clock(comment.at.unwrap_or_default());
    let label = t!(
        "comments-row-at",
        name = comment.author.name.as_str(),
        time = time.as_ref(),
        text = comment.body.as_str()
    );
    div()
        .popover_surface(cx)
        .id(("comment-pop", key))
        .role(Role::Button)
        .aria_label(label)
        .flex()
        .gap_2()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .shadow_lg()
        .child(
            div()
                .flex_none()
                .child(author_face(comment, theme.metrics.control_small, cx)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .text_size(theme.text(Text::Small))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(comment.author.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_features(tabular())
                                .text_color(theme.muted_foreground)
                                .child(time),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text(Text::Label))
                        .line_clamp(POP_LINES)
                        .text_ellipsis()
                        .child(comment.body.clone()),
                ),
        )
}

/// Rows of placeholders where the comments go, while the first page loads.
fn places(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .flex()
        .flex_col()
        .gap_4()
        .px_4()
        .pt_2()
        .children((0..PLACES).map(|index| {
            div()
                .flex()
                .gap_3()
                .child(
                    Skeleton::new()
                        .circle()
                        .flex_none()
                        .size(theme.metrics.control_small),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .gap_2()
                        .child(Skeleton::new().h(theme.text(Text::Small)).w_1_3())
                        .child(
                            Skeleton::new()
                                .h(theme.text(Text::Label))
                                .w(match index % 3 {
                                    0 => gpui::relative(0.9),
                                    1 => gpui::relative(0.7),
                                    _ => gpui::relative(0.8),
                                }),
                        ),
                )
        }))
}

/// What a comment says, without the name a reply opens with when that only names whoever wrote
/// the comment it sits under.
fn said(comment: &Comment, answered: Option<&Comment>) -> SharedString {
    let body = comment.body.as_str();
    let rest = answered
        .and_then(|answered| answered.mention.as_deref())
        .and_then(|mention| body.strip_prefix(mention))
        .filter(|rest| rest.is_empty() || rest.starts_with([':', ' ', ',']))
        .map(|rest| rest.trim_start_matches([':', ',']).trim_start())
        .filter(|rest| !rest.is_empty());
    SharedString::from(rest.unwrap_or(body).to_owned())
}

/// How long ago a comment was written, the way comment lists put it. A service that only tells
/// the age roughly is shown no more precisely than it told it.
pub(crate) fn age(posted: Option<i64>) -> SharedString {
    let Some(posted) = posted else {
        return SharedString::default();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    let minutes = (i64::try_from(now).unwrap_or(i64::MAX) - posted).max(0) / 60;
    let (hours, days) = (minutes / 60, minutes / (60 * 24));
    match () {
        _ if minutes == 0 => t!("date-just-now"),
        _ if hours == 0 => t!("comments-age-minutes", count = minutes),
        _ if days == 0 => t!("comments-age-hours", count = hours),
        _ if days < 7 => t!("comments-age-days", count = days),
        _ if days < 30 => t!("comments-age-weeks", count = days / 7),
        _ if days < 365 => t!("comments-age-months", count = days / 30),
        _ => t!("comments-age-years", count = days / 365),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed(id: &str, seconds: u64) -> Comment {
        Comment {
            id: id.to_owned(),
            body: format!("at {seconds}"),
            at: Some(Duration::from_secs(seconds)),
            ..Comment::default()
        }
    }

    #[test]
    fn an_already_loaded_comment_stops_offering_its_avatar_while_offline() {
        let mut comment = timed("held", 10);
        let url = "https://example.invalid/face.png";
        comment.author.avatar = Some(url.to_owned());
        assert_eq!(avatar(&comment, false).map(String::as_str), Some(url));
        assert!(avatar(&comment, true).is_none());
        assert_eq!(avatar(&comment, false).map(String::as_str), Some(url));
    }

    fn ids(comments: &[Comment]) -> Vec<&str> {
        comments.iter().map(|comment| comment.id.as_str()).collect()
    }

    fn song(id: &str) -> TrackId {
        TrackId::outside(music::SOUNDCLOUD, id)
    }

    fn secs(seconds: f32) -> Duration {
        Duration::from_secs_f32(seconds)
    }

    #[test]
    fn playing_on_pops_up_each_run_once() {
        let listing = [
            timed("a", 10),
            timed("b", 11),
            timed("c", 30),
            timed("d", 31),
        ];
        let track = song("1");
        let mut cue = Cue::default();
        let now = Instant::now();
        assert_eq!(
            cue.step(Some(&track), &listing, secs(9.), 0, now),
            Step::Changed
        );
        assert_eq!(
            cue.step(Some(&track), &listing, secs(9.5), 0, now),
            Step::Still
        );
        // one run starts at a and takes in b, which comes up with it
        match cue.step(Some(&track), &listing, secs(10.2), 0, now) {
            Step::Passed(passed) => assert_eq!(ids(&passed), ["a", "b"]),
            other => panic!("expected a pass, got {other:?}"),
        }
        // passing b alone starts no run of its own
        assert_eq!(
            cue.step(Some(&track), &listing, secs(11.2), 0, now),
            Step::Still
        );
        // a settling report a little behind passes nothing again
        assert_eq!(
            cue.step(Some(&track), &listing, secs(10.9), 0, now),
            Step::Still
        );
        let mut at = 10.9;
        let mut passed = Vec::new();
        while at < 31.5 {
            at += 1.;
            if let Step::Passed(comments) = cue.step(Some(&track), &listing, secs(at), 0, now) {
                passed.extend(comments);
            }
        }
        assert_eq!(ids(&passed), ["c", "d"]);
    }

    #[test]
    fn a_seek_passes_nothing_and_sends_the_pops_away() {
        let listing = [timed("a", 10), timed("b", 40)];
        let track = song("1");
        let mut cue = Cue::default();
        let now = Instant::now();
        cue.step(Some(&track), &listing, secs(5.), 0, now);
        // forwards past a
        assert_eq!(
            cue.step(Some(&track), &listing, secs(39.), 0, now),
            Step::Jumped
        );
        // and back to the start
        assert_eq!(
            cue.step(Some(&track), &listing, secs(1.), 0, now),
            Step::Jumped
        );
        // play then carries on from where the seek landed
        assert_eq!(
            cue.step(Some(&track), &listing, secs(2.), 0, now),
            Step::Still
        );
    }

    #[test]
    fn a_short_seek_passes_nothing() {
        let listing = [timed("a", 10), timed("b", 20)];
        let track = song("1");
        let mut cue = Cue::default();
        let now = Instant::now();
        cue.step(Some(&track), &listing, secs(9.2), 0, now);
        // the timeline moves on a second, past a, by a seek rather than by playing
        assert_eq!(
            cue.step(Some(&track), &listing, secs(10.2), 1, now),
            Step::Jumped
        );
        // and play carries on from there, popping up what it reaches
        assert_eq!(
            cue.step(Some(&track), &listing, secs(11.), 1, now),
            Step::Still
        );
        match cue.step(Some(&track), &listing, secs(20.1), 1, now) {
            Step::Jumped => {}
            other => panic!("a long move is a jump, got {other:?}"),
        }
        cue.step(Some(&track), &listing, secs(19.5), 1, now);
        cue.step(Some(&track), &listing, secs(19.9), 1, now);
        match cue.step(Some(&track), &listing, secs(20.3), 1, now) {
            Step::Passed(passed) => assert_eq!(ids(&passed), ["b"]),
            other => panic!("expected a pass, got {other:?}"),
        }
    }

    #[test]
    fn a_pressed_moment_is_not_taken_for_a_seek_away() {
        let listing = [timed("a", 10), timed("b", 40)];
        let track = song("1");
        let mut cue = Cue::default();
        let now = Instant::now();
        cue.step(Some(&track), &listing, secs(1.), 0, now);
        // pressing a's moment seeks there first, and the pops it put up stay
        cue.pressed(Some(&track), &listing, listing[0].clone(), 1, now);
        assert_eq!(
            cue.step(Some(&track), &listing, secs(10.), 1, now),
            Step::Still
        );
    }

    #[test]
    fn the_foot_in_sight_reads_on() {
        let viewport = Bounds::new(
            gpui::point(px(0.), px(100.)),
            gpui::size(px(300.), px(800.)),
        );
        let row = |top: f32| {
            Some(Bounds::new(
                gpui::point(px(0.), px(top)),
                gpui::size(px(300.), px(40.)),
            ))
        };
        // a tall panel showing every comment read and the foot under them
        assert!(in_sight(row(600.), viewport));
        // the foot laid out ahead, past the panel's bottom
        assert!(!in_sight(row(950.), viewport));
        // or not laid out at all
        assert!(!in_sight(None, viewport));
    }

    #[test]
    fn a_new_song_starts_over() {
        let first = [timed("a", 10)];
        let second = [timed("z", 3)];
        let mut cue = Cue::default();
        let now = Instant::now();
        cue.step(Some(&song("1")), &first, secs(9.5), 0, now);
        assert_eq!(
            cue.step(Some(&song("2")), &second, secs(2.5), 0, now),
            Step::Changed
        );
        match cue.step(Some(&song("2")), &second, secs(3.2), 0, now) {
            Step::Passed(passed) => assert_eq!(ids(&passed), ["z"]),
            other => panic!("expected a pass, got {other:?}"),
        }
        assert_eq!(cue.step(None, &[], Duration::ZERO, 0, now), Step::Changed);
    }

    #[test]
    fn a_pressed_moment_shows_its_run_and_waits_for_the_seek() {
        let listing = [timed("a", 10), timed("b", 11), timed("c", 50)];
        let track = song("1");
        let mut cue = Cue::default();
        let now = Instant::now();
        cue.step(Some(&track), &listing, secs(1.), 0, now);
        let shown = cue.pressed(Some(&track), &listing, listing[1].clone(), 0, now);
        assert_eq!(ids(&shown), ["a", "b"]);
        // playback still reports where it was until the seek lands
        assert_eq!(
            cue.step(Some(&track), &listing, secs(1.1), 0, now),
            Step::Still
        );
        assert_eq!(
            cue.step(Some(&track), &listing, secs(11.), 0, now),
            Step::Still
        );
        assert_eq!(cue.landing, None);
        // a comment outside the listing still comes up alone
        let lone = timed("x", 70);
        assert_eq!(
            ids(&cue.pressed(Some(&track), &listing, lone, 0, now)),
            ["x"]
        );
    }

    #[test]
    fn no_more_than_a_few_stay_up() {
        let mut stack = Stack::default();
        let now = Instant::now();
        for (index, id) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
            stack.put_up(timed(id, index as u64), now);
        }
        // one already up stays where it is rather than coming up twice
        stack.put_up(timed("e", 4), now);
        assert_eq!(stack.pops.len(), 5);
        assert!(stack.crowd(now));
        let up: Vec<&str> = stack
            .pops
            .iter()
            .map(|pop| pop.comment.id.as_str())
            .collect();
        assert_eq!(up, ["b", "c", "d", "e"]);
        // the oldest left fades out rather than vanishing
        assert!(stack.pops[0].ends <= now + FADE);
        assert!(stack.fade_all(now));
        assert!(stack.crowd(now + FADE + Duration::from_millis(1)));
        assert!(stack.pops.is_empty());
    }

    #[test]
    fn the_pops_keep_to_the_lowest_third() {
        let tall = px(600.);
        let below = px(8.);
        let reach = room(tall, Pixels::ZERO, below);
        assert_eq!(reach, px(192.));
        // a bar under the panel lifts the third up with it
        assert_eq!(room(tall, px(60.), below), px(232.));

        let now = Instant::now();
        let mut stack = Stack::default();
        for id in ["old", "mid", "new"] {
            stack.put_up(timed(id, 1), now);
        }
        stack.pops[0].placed = true;
        let heights: HashMap<usize, Pixels> =
            stack.pops.iter().map(|pop| (pop.key, px(80.))).collect();
        stack.fit(reach, &heights, now);
        // the newest two fit; the one that was up fades rather than vanishing
        let up: Vec<&str> = stack
            .pops
            .iter()
            .map(|pop| pop.comment.id.as_str())
            .collect();
        assert_eq!(up, ["old", "mid", "new"]);
        assert!(stack.pops[0].ends <= now + FADE);
        assert!(stack.pops[1].placed && stack.pops[2].placed);

        // one that never stood within reach goes before it shows
        let mut fresh = Stack::default();
        for id in ["old", "new"] {
            fresh.put_up(timed(id, 1), now);
        }
        let heights: HashMap<usize, Pixels> =
            fresh.pops.iter().map(|pop| (pop.key, px(150.))).collect();
        fresh.fit(reach, &heights, now);
        let up: Vec<&str> = fresh
            .pops
            .iter()
            .map(|pop| pop.comment.id.as_str())
            .collect();
        assert_eq!(up, ["new"]);
    }

    #[test]
    fn scrolling_near_the_end_reads_the_next_page() {
        assert!(reads_ahead(0, 10));
        assert!(!reads_ahead(0, 50));
        assert!(reads_ahead(30, 50));
    }

    #[test]
    fn a_page_read_later_leaves_the_rows_above_it_alone() {
        let held: Vec<String> = ["a", "b"].map(String::from).to_vec();
        let more: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        assert_eq!(spliced(&held, &more), Some((2..2, 2)));
        assert_eq!(spliced(&more, &more), None);
        let changed: Vec<String> = ["a", "x", "c", "d"].map(String::from).to_vec();
        assert_eq!(spliced(&more, &changed), Some((1..2, 1)));
        assert_eq!(spliced(&more, &[]), Some((0..4, 0)));
    }

    #[test]
    fn a_reply_drops_the_name_it_opens_with() {
        let parent = Comment {
            mention: Some("@someone".into()),
            ..Comment::default()
        };
        let reply = |body: &str| Comment {
            body: body.into(),
            ..Comment::default()
        };
        assert_eq!(said(&reply("@someone: agreed"), Some(&parent)), "agreed");
        assert_eq!(said(&reply("@someone"), Some(&parent)), "@someone");
        assert_eq!(
            said(&reply("@someoneelse hi"), Some(&parent)),
            "@someoneelse hi"
        );
        assert_eq!(said(&reply("plain"), None), "plain");
    }
}
