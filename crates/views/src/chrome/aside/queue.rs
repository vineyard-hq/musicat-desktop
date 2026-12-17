//! The queue tab of the panel: its rows, what dropping onto it does and the pin that keeps the
//! playing song in view.

use std::{collections::HashSet, ops::Range, path::PathBuf, rc::Rc};

use gpui::prelude::*;

use gpui::accesskit::{Role, Toggled};
use gpui::{
    App, Bounds, ClickEvent, Context, Div, DragMoveEvent, Entity, ExternalPaths, FocusHandle,
    FontWeight, Modifiers, MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollStrategy,
    SharedString, UniformListScrollHandle, Window, div, px, uniform_list,
};
use i18n::t;
use music::features::Radio;
use music::{Contributor, RadioSeed, Shape, Track};
use router::{Destination, LibraryTab, Link as _};
use state::{
    ListenMode, Musicat, Playback, Queue, QueuePosition, QueueSections as Sections,
    QueueSlot as Slot, QueueView, Shelf, Whence,
};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Avatar, Button, Card, ClippedText, Deselect, Dismiss, DraggedPin, Edge,
    Glowing as _, Initials, Label, PREFETCH_REACH, Perch, Pin, PinKind, Pinnable as _, Popup,
    Remove, Scrollbar, Scroller, Spot, Tails as _, Text, drop_gap, drop_marker, picked_gap_sits,
    prefetch, snapped,
};

use crate::chrome::{Chrome, PlayerBar, section_label};
use crate::shared::artist_links::ArtistLinks as _;
use crate::shared::card_walk::{CardWalk, Lay};
use crate::shared::effects;
use crate::shared::grid_walk::DeckRow;
use crate::shared::menus::ItemMenu;
use crate::shared::pins::Pinned as _;
use crate::shared::playlist_editor::{Edit, PlaylistEditor};

use super::sheet::FADE;
use super::{PanelFrame, PanelHeader};

const QUEUE: &str = "queue";
/// How many text heights across the picture of whoever queued a song is.
const ADDER_FACE: f32 = 1.4;
const BULLET: SharedString = SharedString::new_static("·");
/// Blank rows after the last queued song, on top of the ones that clear the player bar.
const TAIL_ROWS: usize = 1;

/// What a drop onto the queue carried: drag within the app, or files from another program.
enum Dragged<'a> {
    Pin(&'a DraggedPin),
    Paths(&'a [PathBuf]),
}

/// Where the last pin of the now-playing heading asked the queue to rest, kept until it lands.
#[derive(Clone, Copy)]
struct Pinned {
    goal: Pixels,
    /// How many rows the queue listed when the pin was last applied.
    rows: usize,
    /// The offset gpui settled on after that, or `None` before the list has been laid out again.
    rested: Option<Pixels>,
    /// The scrollbar's nudge count at the pin, which moves once the reader scrolls themselves.
    nudges: u64,
}

#[derive(Clone)]
struct ContextMenuState {
    track: Track,
    revision: u64,
    position: Point<Pixels>,
}

#[derive(Clone, Copy)]
struct RowLook {
    playing: bool,
    drop_line: Option<Edge>,
    /// Whether the row is a song someone queued by hand, which names who did when it is known.
    queued: bool,
    /// Whether the row is on another device, where local queue editing is disabled.
    remote: bool,
    /// Whether the provider mixed the song in as a recommendation.
    recommended: bool,
    /// Whether the row is part of the picked selection, which a drag carries together.
    picked: bool,
    /// Whether the keyboard marks the row in a list that holds the focus.
    caret: bool,
}

/// The queue rows picked in the panel, by the row identity of each song, so a pick stays with
/// its row while the queue moves under it and two copies of one song are picked apart.
#[derive(Clone, Default)]
struct Picked {
    uids: HashSet<String>,
    /// The row a shift click walks from.
    anchor: Option<String>,
}

impl Picked {
    fn clear(&mut self) {
        self.uids.clear();
        self.anchor = None;
    }

    fn is_empty(&self) -> bool {
        self.uids.is_empty()
    }

    fn holds(&self, uid: &str) -> bool {
        self.uids.contains(uid)
    }

    /// Picks `uid` as a click does: alone, toggled into the set with the secondary modifier, or
    /// as a walk from the anchor to it with shift, over the rows `order` lists. Unpicking the
    /// anchor hands it to the nearest picked row after it, or before it, as the table does.
    fn pick(&mut self, uid: &str, order: &[String], extend: bool, toggle: bool) {
        if toggle {
            if self.uids.insert(uid.to_owned()) {
                self.anchor = Some(uid.to_owned());
            } else {
                self.uids.remove(uid);
                if self.anchor.as_deref() == Some(uid) {
                    self.anchor = self.nearest(uid, order);
                }
            }
            return;
        }
        if extend && let Some(anchor) = self.anchor.as_ref() {
            let from = order.iter().position(|held| held == anchor);
            let to = order.iter().position(|held| held == uid);
            if let (Some(from), Some(to)) = (from, to) {
                let (low, high) = (from.min(to), from.max(to));
                self.uids = order[low..=high].iter().cloned().collect();
                return;
            }
        }
        self.uids.clear();
        self.uids.insert(uid.to_owned());
        self.anchor = Some(uid.to_owned());
    }

    /// The picked row closest to `uid` in `order`, looking after it first.
    fn nearest(&self, uid: &str, order: &[String]) -> Option<String> {
        let at = order.iter().position(|held| held == uid)?;
        let (before, after) = order.split_at(at);
        after
            .iter()
            .chain(before.iter().rev())
            .find(|held| self.holds(held))
            .cloned()
    }

    /// Drops picks `listed` no longer answers for, and the anchor with its row.
    fn retain(&mut self, listed: impl Fn(&str) -> bool) {
        self.uids.retain(|uid| listed(uid));
        if self
            .anchor
            .as_deref()
            .is_some_and(|anchor| !self.uids.contains(anchor))
        {
            self.anchor = None;
        }
    }
}

/// The queue tab of the side panel: what plays before and after the song now playing, which a
/// drop of songs or files adds to and a drag reorders.
pub(crate) struct QueuePanel {
    queue: Entity<Queue>,
    playback: Entity<Playback>,
    context_menu: Option<ContextMenuState>,
    track_menu: ItemMenu,
    drop_gap: Option<usize>,
    /// The upcoming rows picked with Ctrl or Shift, which a drag moves together.
    picked: Picked,
    /// The history rows picked with Ctrl or Shift, which a drag copies into the queue together.
    /// Only one of the two sections holds picks at a time.
    past_picked: Picked,
    /// Whether the press now bubbling up started on a row, so the panel keeps the picks.
    row_pressed: bool,
    /// Holds the focus once a row is picked, so Escape reaches the panel.
    focus: FocusHandle,
    /// The queue row being dragged, kept so a release outside the panel can remove it.
    dragged_queue: Option<(Spot, DraggedPin)>,
    scroll: UniformListScrollHandle,
    scrollbar: Entity<Scrollbar>,
    past_len: usize,
    /// Track and occurrence last shown, so Previous can select another copy of the same song.
    queue_track: Option<(music::TrackId, Option<String>)>,
    anchor: bool,
    /// The last pin while it has not landed yet, cleared once it does.
    queue_pin: Option<Pinned>,
    pub(super) panel: PanelFrame,
}

impl QueuePanel {
    pub(super) fn new(
        queue: Entity<Queue>,
        playback: Entity<Playback>,
        panel: PanelFrame,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&queue, |this, queue, cx| {
            let revision = queue.read(cx).revision();
            if this
                .context_menu
                .as_ref()
                .is_some_and(|menu| menu.revision != revision)
            {
                this.track_menu.reset(cx);
                this.context_menu = None;
            }
            this.panel.redraw(cx);
        })
        .detach();
        cx.observe(&playback, |this, _, cx| this.panel.redraw(cx))
            .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |this, _, cx| this.panel.redraw(cx))
            .detach();
        let library = Musicat::global(cx).library.clone();
        cx.observe(&library, |this, _, cx| {
            if this.context_menu.is_some() {
                this.panel.redraw(cx);
            }
        })
        .detach();
        let settings = Musicat::global(cx).settings.clone();
        cx.observe(&settings, |this, _, cx| this.panel.redraw(cx))
            .detach();

        let me = cx.entity_id();
        let scroll = UniformListScrollHandle::new();
        let scrollbar =
            cx.new(|_| Scrollbar::new(scroll.0.borrow().base_handle.clone()).watching(me));
        let playlist_scrollbar = cx.new(|_| Scrollbar::inset().watching(me));

        Self {
            queue,
            playback,
            context_menu: None,
            track_menu: ItemMenu::new(playlist_scrollbar, cx),
            drop_gap: None,
            picked: Picked::default(),
            past_picked: Picked::default(),
            row_pressed: false,
            focus: cx.focus_handle(),
            dragged_queue: None,
            scroll,
            scrollbar,
            past_len: 0,
            queue_track: None,
            anchor: true,
            queue_pin: None,
            panel,
        }
    }

    /// Pins the now-playing row again on the next draw.
    pub(super) fn anchor(&mut self, cx: &mut Context<Self>) {
        self.anchor = true;
        cx.notify();
    }

    pub(super) fn menu_open(&self) -> bool {
        self.context_menu.is_some()
    }

    pub(super) fn scrollbar_active(&self, cx: &App) -> bool {
        self.scrollbar.read(cx).hovered()
    }

    /// Closes the track menu over the queue.
    pub(super) fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.track_menu.reset(cx);
        self.context_menu = None;
        cx.notify();
    }

    /// The controls that change this app's own queue, at the end of the panel's title row.
    fn controls(&self, sections: &Sections, cx: &mut Context<Self>) -> Div {
        let theme = *cx.theme();

        div()
            .flex()
            .items_center()
            .gap_1()
            // Only where a station exists to keep the queue going, and never under an internet
            // radio station, which has no end for it to follow.
            .when(
                Musicat::global(cx)
                    .session
                    .read(cx)
                    .features_of(Shelf::Streaming)
                    .has::<dyn Radio>()
                    && !self.playback.read(cx).listen_mode().live(),
                |this| {
                    this.child(
                        Button::new("toggle-radio")
                            .reachable()
                            .ghost()
                            .small()
                            .icon("icons/radio.svg")
                            .tooltip("queue-radio")
                            .aria_toggled(Toggled::from(self.playback.read(cx).suggesting()))
                            .tint(match self.playback.read(cx).radio() {
                                true => theme.primary,
                                false => theme.muted_foreground,
                            })
                            .disabled(!self.playback.read(cx).suggestions_allowed())
                            // repeat all loops the queue, so nothing is left to follow it
                            .reason(t!("queue-radio-repeat-all"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.playback
                                    .update(cx, |playback, cx| playback.toggle_radio(cx));
                            })),
                    )
                },
            )
            // the account's songs of the queue as a new playlist, outside songs among them;
            // files on this computer and stations stay out, since the account cannot hold them,
            // and the dialog says how many outside songs the account cannot hold either
            .when_some(self.lined_up(cx), |this, songs| {
                this.child(
                    Button::new("save-queue")
                        .reachable()
                        .ghost()
                        .small()
                        .icon("icons/list-plus.svg")
                        .tooltip("queue-save")
                        .tint(theme.muted_foreground)
                        .disabled(songs.is_empty())
                        .on_click(move |_, window, cx| {
                            PlaylistEditor::open(Edit::SaveQueue(songs.clone()), window, cx);
                        }),
                )
            })
            .child(
                Button::new("reset-queue")
                    .reachable()
                    .ghost()
                    .small()
                    .label(t!("queue-reset"))
                    .tint(theme.muted_foreground)
                    .disabled(!self.queue.read(cx).reordered())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.queue.update(cx, |queue, cx| queue.reset(cx));
                    })),
            )
            .child(
                Button::new("clear-queue")
                    .reachable()
                    .ghost()
                    .small()
                    .label(t!("queue-clear"))
                    .tint(theme.muted_foreground)
                    .disabled(sections.upcoming == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.playback
                            .update(cx, |playback, cx| playback.clear_queued(cx));
                    })),
            )
    }

    /// The account's songs from the one playing to the end of what is lined up, or `None` while
    /// no account is signed in to save them to.
    fn lined_up(&self, cx: &App) -> Option<Vec<Track>> {
        let session = Musicat::global(cx).session.read(cx);
        if !session.shelf_in_use(Shelf::Streaming) {
            return None;
        }
        let songs = self
            .queue
            .read(cx)
            .lined_up()
            // a playlist of the account never holds a file or a station
            .filter(|track| {
                track
                    .id
                    .as_ref()
                    .is_some_and(|id| id.provider().is_some() || id.is_outside())
            })
            .cloned()
            .collect();
        Some(songs)
    }

    /// The picked rows as upcoming indices, in play order. The queue is walked once, so a wide
    /// selection costs no more than the queue is long.
    fn picked_rows(&self, cx: &App) -> Vec<usize> {
        self.queue
            .read(cx)
            .upcoming_uids()
            .enumerate()
            .filter(|(_, uid)| self.picked.holds(uid))
            .map(|(index, _)| index)
            .collect()
    }

    /// The pins of the picked upcoming songs in queue order, which a drag of the selection
    /// carries out of the queue.
    fn picked_pins(&self, cx: &App) -> Rc<[Pin]> {
        let queue = self.queue.read(cx);
        song_pins(&self.picked, queue.upcoming().zip(queue.upcoming_uids()))
    }

    /// The pins of the picked history songs in play order, which a drag copies into the queue.
    fn past_picked_pins(&self, cx: &App) -> Rc<[Pin]> {
        let queue = self.queue.read(cx);
        song_pins(&self.past_picked, queue.past().zip(queue.past_uids()))
    }

    /// The picked rows a drag pressed on upcoming row `held` moves together, when that row is
    /// one of several picked. A drag from a row outside the selection moves that row alone.
    fn picked_move(&self, held: Spot, cx: &App) -> Option<Vec<usize>> {
        let rows = self.picked_rows(cx);
        (rows.len() > 1 && rows.contains(&held.index)).then_some(rows)
    }

    /// Picks the upcoming row `uid` as a click with Shift or Ctrl does.
    fn pick(&mut self, uid: &str, extend: bool, toggle: bool, cx: &mut Context<Self>) {
        let order: Vec<String> = self
            .queue
            .read(cx)
            .upcoming_uids()
            .map(str::to_owned)
            .collect();
        self.past_picked.clear();
        self.picked.pick(uid, &order, extend, toggle);
        cx.notify();
    }

    /// Picks the history row `uid` as a click with Shift or Ctrl does.
    fn pick_past(&mut self, uid: &str, extend: bool, toggle: bool, cx: &mut Context<Self>) {
        let order: Vec<String> = self.queue.read(cx).past_uids().map(str::to_owned).collect();
        self.picked.clear();
        self.past_picked.pick(uid, &order, extend, toggle);
        cx.notify();
    }

    fn has_picks(&self) -> bool {
        !self.picked.is_empty() || !self.past_picked.is_empty()
    }

    fn clear_picks(&mut self) {
        self.picked.clear();
        self.past_picked.clear();
    }

    /// Drops picks for rows the queue no longer lists, or every pick over another device's
    /// queue, which this app does not edit.
    fn settle_picked(&mut self, editable: bool, cx: &App) {
        if !editable {
            self.clear_picks();
            return;
        }
        let queue = self.queue.read(cx);
        let listed: HashSet<&str> = queue.upcoming_uids().collect();
        self.picked.retain(|uid| listed.contains(uid));
        let played: HashSet<&str> = queue.past_uids().collect();
        self.past_picked.retain(|uid| played.contains(uid));
    }

    /// Clears every pick on Escape, or lets the key go on when nothing is picked. While a drag
    /// of the picks runs, the key does nothing, since the drag carries what it started with.
    fn deselect(&mut self, cx: &mut Context<Self>) {
        if !self.has_picks() {
            cx.propagate();
            return;
        }
        if cx.has_active_drag() {
            return;
        }
        self.clear_picks();
        cx.notify();
    }

    /// Clears every pick after a press that landed on no row.
    fn drop_picks(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.row_pressed) || !self.has_picks() {
            return;
        }
        self.clear_picks();
        cx.notify();
    }

    fn set_gap(
        &mut self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        row: usize,
        from: Option<Spot>,
        cx: &mut Context<Self>,
    ) {
        let Some(gap) = drop_gap(bounds, position, row) else {
            return;
        };
        let gap = match from {
            Some(held) => {
                // the gaps the dragged rows already sit in would change nothing
                let sits = match self.picked_move(held, cx) {
                    Some(rows) => picked_gap_sits(&rows, gap),
                    None => gap == held.index || gap == held.index + 1,
                };
                (!sits).then_some(gap)
            }
            None => Some(gap),
        };
        if self.drop_gap != gap {
            self.drop_gap = gap;
            cx.notify();
        }
    }

    /// Whether the queue can take `dragged`: a song selection (every group carries only songs) or
    /// a single song or playable collection. Stations and folders are refused.
    fn accepts(dragged: &DraggedPin) -> bool {
        dragged.is_group() || !matches!(dragged.pin.kind, PinKind::Station | PinKind::Folder)
    }

    /// Applies a drop anywhere on the queue at the gap the marker shows, since the marker reaches
    /// past a row into the header and spacing around it. A track moved within the queue stays put
    /// when no gap is marked, and a track dragged in from elsewhere then goes to the end. Files
    /// from another program go in at the marked gap, or at the end when none is marked.
    fn land(&mut self, dropped: Dragged<'_>, cx: &mut Context<Self>) {
        let gap = self.drop_gap.take();
        match dropped {
            Dragged::Pin(dragged) => match (dragged.spot(QUEUE), gap) {
                (Some(held), Some(gap)) => {
                    let rows = self.picked_move(held, cx);
                    self.queue.update(cx, |queue, cx| {
                        if queue.revision() != held.revision {
                            return;
                        }
                        match rows {
                            Some(rows) => queue.move_upcoming_to_gap_many(&rows, gap, cx),
                            None => queue.move_upcoming_to_gap(held.index, gap, cx),
                        }
                    });
                }
                (Some(_), None) => {}
                (None, gap) => self.playback.update(cx, |playback, cx| {
                    playback.enqueue_pins(&dragged.pins(), gap, cx)
                }),
            },
            Dragged::Paths(paths) => self.playback.update(cx, |playback, cx| {
                playback.enqueue_paths(paths.to_vec(), gap, cx)
            }),
        }
        cx.notify();
    }

    /// Removes the dragged row only if it was released past the panel, away from any place that
    /// takes it, and still names the same occurrence in Musicat's queue.
    fn remove_dragged(&mut self, cx: &mut Context<Self>) {
        let Some((spot, dragged)) = self.dragged_queue.take() else {
            return;
        };
        if !cx.has_active_drag() || !dragged.discards() {
            return;
        }
        let queue = self.queue.read(cx);
        if queue.revision() != spot.revision {
            return;
        }
        let Some(uid) = queue
            .uid(QueuePosition::Upcoming(spot.index))
            .map(str::to_owned)
        else {
            return;
        };
        self.playback
            .update(cx, |playback, cx| playback.remove_queued(&uid, cx));
    }

    fn row(
        track: Track,
        index: usize,
        position: QueuePosition,
        queue_revision: u64,
        (look, listing, group): (RowLook, &state::QueueView, &Rc<[Pin]>),
        (place, total): (usize, usize),
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let remote = look.remote;
        let theme = *cx.theme();
        let queue_index = position.upcoming().filter(|_| !remote);
        let uid = listing.uid(position, cx);
        let remote_pick = listing.remote_pick(position, cx);
        let play_uid = uid.clone();
        let press_pick = remote_pick.clone();
        let press_uid = uid.clone();
        let current = position == QueuePosition::Current;
        let removable = !remote && !current;
        let title = match position {
            QueuePosition::Past(_) => theme.muted_foreground,
            QueuePosition::Current => theme.primary,
            QueuePosition::Upcoming(_) => theme.foreground,
        };
        let station = ListenMode::of(Some(&track)).live();
        let pin = track.pin();
        let menu_track = track.clone();
        // A queue entry keeps its uid while it moves, so its nodes stay put for screen readers.
        let key = match (uid.as_deref(), position) {
            (Some(uid), QueuePosition::Past(_)) => format!("past-{uid}"),
            (Some(uid), QueuePosition::Current) => format!("now-{uid}"),
            (Some(uid), QueuePosition::Upcoming(_)) => format!("next-{uid}"),
            (None, _) => index.to_string(),
        };
        let added = track
            .meta
            .added_by
            .as_deref()
            .filter(|added| look.queued && !added.name.is_empty() && added.name != added.id);
        let mut about = match added {
            Some(added) => format!(
                "{}, {}",
                track.artists,
                t!("queue-added-by", name = added.name.as_str())
            ),
            None => track.artists.to_string(),
        };
        if look.recommended {
            about = format!("{about}, {}", t!("queue-recommended"));
        }
        let about = SharedString::from(about);

        let card = Card::new(
            SharedString::from(format!("queue-track-{key}")),
            SharedString::from(track.name.clone()),
        )
        .aria_description(about)
        .cover(track.cover.as_deref().map(str::to_owned))
        // A row with nothing under its title, as a radio station's is, keeps it centred
        .when(!track.artists.is_empty() || added.is_some(), |card| {
            card.bare_meta(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .child(
                        ui::InlineLinks::artists(
                            SharedString::from(format!("queue-track-artist-{key}")),
                            &track.artist_refs,
                            track.artists.clone(),
                            theme.muted_foreground,
                        )
                        .text_size(theme.text(Text::Small))
                        .truncate(),
                    )
                    .when_some(added, |this, added| this.child(adder(added, &theme))),
            )
        })
        .tint(title)
        .chosen(look.picked)
        .caret(look.caret)
        .when(track.explicit, Card::explicit)
        .when(look.recommended, Card::recommended)
        .when(station, |card| card.fallback("icons/radio.svg").stops())
        .when(!remote || current || remote_pick.is_some(), |card| {
            card.play(
                look.playing,
                cx.listener(move |this, _, _, cx| {
                    this.playback
                        .update(cx, |playback, cx| match (remote, play_uid.as_deref()) {
                            (true, _) if current => playback.toggle_play(cx),
                            (true, _) => {
                                if let Some(pick) = &remote_pick {
                                    playback.jump_remote_queue(pick, cx);
                                }
                            }
                            (false, Some(uid)) => playback.play_queue(uid, cx),
                            _ => {}
                        });
                }),
            )
        })
        .menu(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            this.track_menu.reset(cx);
            this.context_menu = Some(ContextMenuState {
                track: menu_track.clone(),
                revision: queue_revision,
                position: event.position,
            });
            cx.notify();
        }))
        .when(!current && (!remote || press_pick.is_some()), |card| {
            card.press(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let modifiers = match event {
                    ClickEvent::Mouse(click) => click.down.modifiers,
                    _ => Modifiers::default(),
                };
                // Shift or Ctrl picks rows of this app's own queue to move together, and a plain
                // click plays the row as before
                let (extend, toggle) =
                    (modifiers.shift, modifiers.secondary(cx) && !modifiers.shift);
                if !remote
                    && (extend || toggle)
                    && let Some(uid) = press_uid.as_deref()
                {
                    window.focus(&this.focus, cx);
                    match position {
                        QueuePosition::Upcoming(_) => this.pick(uid, extend, toggle, cx),
                        _ => this.pick_past(uid, extend, toggle, cx),
                    }
                    return;
                }
                if this.has_picks() {
                    this.clear_picks();
                    cx.notify();
                }
                if let Some(pick) = &press_pick {
                    this.playback
                        .update(cx, |playback, cx| playback.jump_remote_queue(pick, cx));
                } else if let Some(uid) = press_uid.as_deref() {
                    this.playback
                        .update(cx, |playback, cx| playback.play_queue(uid, cx));
                }
            }))
        })
        .when(removable, |card| {
            card.collapsed_action(
                Button::new(SharedString::from(format!("remove-queued-track-{key}")))
                    .ghost()
                    .small()
                    .mr_1()
                    .icon("icons/x.svg")
                    .tooltip("menu-remove-from-queue")
                    .tint(theme.muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(uid) = uid.as_deref() {
                            this.playback
                                .update(cx, |playback, cx| playback.remove_row(uid, cx));
                        }
                    })),
            )
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.row_pressed = true),
        )
        .when_some(queue_index, |this, target| {
            this.on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    let dragged = event.drag(cx);
                    if !Self::accepts(dragged) {
                        return;
                    }
                    this.set_gap(
                        event.bounds,
                        event.event.position,
                        target,
                        dragged.spot(QUEUE),
                        cx,
                    );
                }),
            )
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    this.set_gap(event.bounds, event.event.position, target, None, cx);
                },
            ))
        })
        .when_some(pin, |this, pin| match queue_index {
            Some(index) => {
                let group = match look.picked {
                    true => group.clone(),
                    false => Rc::from([]),
                };
                this.pin_from_selection(
                    pin,
                    Spot::new(QUEUE, index).revision(queue_revision),
                    group,
                )
            }
            None if look.picked => this.pin_selection(pin, group.clone()),
            None => this.pin(pin),
        });

        let item = div()
            .id(SharedString::from(format!("queue-track-container-{key}")))
            .role(Role::ListItem)
            .set_index(place)
            .relative()
            .min_w_0()
            .child(card)
            .when_some(look.drop_line, |this, edge| {
                this.child(drop_marker(edge, cx))
            });
        // The section headings share the list with the songs, so each song carries the count
        // of the songs itself and the headings read none.
        div()
            .id(SharedString::from(format!("queue-track-{key}")))
            .items_of(total)
            .min_w_0()
            .child(item)
    }

    fn menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ContextMenuState {
            track, position, ..
        } = self.context_menu.clone()?;

        Some(
            Popup::new(position, self.track_menu.for_track(&track, cx))
                .on_close(cx.listener(|this, _, _, cx| this.dismiss(cx))),
        )
    }

    /// The trip back to the now-playing row, or to the top while nothing is playing, once the
    /// queue has drifted far enough from it to want one.
    pub(super) fn recall(&self, window: &Window, cx: &App) -> Option<Div> {
        let sections = self.playback.read(cx).shown_queue(cx).sections;
        let goal = self.resting_offset(&sections, window, cx)?;
        let tooltip = match sections.current {
            true => "queue-return-playing",
            false => "nav-return-top",
        };
        let perch = ui::return_to("queue-return-top", &self.scrollbar, goal, tooltip, cx)?;

        Some(self.panel.raise_perch(perch, cx))
    }

    fn pin(&mut self, sections: &Sections, window: &Window, cx: &Context<Self>) {
        let Some(index) = sections.current_index() else {
            self.anchor = false;
            return;
        };

        let handle = self.scroll.0.borrow().base_handle.clone();
        if handle.bounds().size.height <= px(0.) {
            self.panel.remeasure.wanted.set(true);
            return;
        }

        let goal = Self::pinned_offset(index, window, cx);
        handle.set_offset(gpui::point(handle.offset().x, -goal));
        self.queue_pin = Some(Pinned {
            goal,
            rows: sections.len(),
            rested: None,
            nudges: self.scrollbar.read(cx).nudges(),
        });
        self.anchor = false;
    }

    /// Applies the last pin again when rows arrive under it, as when the upcoming songs load
    /// after the restored one and gpui clamped the pin short. It lets go once the pin lands or
    /// the queue is scrolled away from where it rested.
    fn settle_pin(&mut self, sections: &Sections, cx: &App) {
        let Some(pinned) = self.queue_pin else {
            return;
        };
        let handle = self.scroll.0.borrow().base_handle.clone();
        let at = -handle.offset().y;
        let moved = self.scrollbar.read(cx).nudges() != pinned.nudges
            || pinned
                .rested
                .is_some_and(|rested| (at - rested).abs() > px(0.5));
        if at >= pinned.goal - px(0.5) || moved {
            self.queue_pin = None;
            return;
        }
        self.queue_pin = Some(match sections.len() == pinned.rows {
            true => Pinned {
                rested: Some(at),
                ..pinned
            },
            false => {
                handle.set_offset(gpui::point(handle.offset().x, -pinned.goal));
                Pinned {
                    rows: sections.len(),
                    rested: None,
                    ..pinned
                }
            }
        });
    }

    /// How far `pin` scrolls the queue so the previous song is the only history row left above
    /// the now-playing heading. A queue without history stays at the top. gpui clamps the
    /// offset when it lays the list out, so a queue too short to scroll stays where it fits.
    fn pinned_offset(index: usize, window: &Window, cx: &App) -> Pixels {
        let row = snapped(cx.theme().metrics.list_row, window);
        row * index.saturating_sub(2) as f32
    }

    /// Where the queue rests once `pin` has placed the now-playing row, in scrolled pixels,
    /// clamped the way gpui clamps the list. Zero while nothing is playing, so a recall falls
    /// back to the top, and None before the list has been laid out.
    fn resting_offset(&self, sections: &Sections, window: &Window, cx: &App) -> Option<Pixels> {
        let handle = self.scroll.0.borrow().base_handle.clone();
        if handle.bounds().size.height <= px(0.) {
            return None;
        }
        let Some(index) = sections.current_index() else {
            return Some(Pixels::ZERO);
        };
        let goal = Self::pinned_offset(index, window, cx);
        Some(goal.clamp(Pixels::ZERO, handle.max_offset().y))
    }

    /// The name and page of the collection the current track was queued from. `None` for a track
    /// added on its own or an origin without a name, so the header shows no source.
    fn playing_from(
        &self,
        origin: &state::Origin,
        cx: &App,
    ) -> Option<(SharedString, Destination)> {
        let id = SharedString::from(origin.id.text());
        let place = match origin.whence {
            Whence::Album => Destination::Album(id),
            Whence::Playlist => Destination::Playlist(id),
            Whence::Artist => Destination::Artist(id),
            Whence::Radio => Destination::Song(id),
            Whence::CollectionRadio(RadioSeed::Album) => Destination::Album(id),
            Whence::CollectionRadio(RadioSeed::Playlist) => Destination::Playlist(id),
            Whence::CollectionRadio(RadioSeed::Artist) => Destination::Artist(id),
            Whence::Saved | Whence::Local => Destination::Library(LibraryTab::Songs),
        };
        let name = match origin.whence {
            Whence::Saved => match Musicat::global(cx).library.read(cx).shape(Shelf::Streaming) {
                Shape::Saved => t!("library-liked-songs"),
                Shape::Catalog(_) => t!("nav-songs"),
            },
            Whence::Local => t!("nav-local"),
            Whence::Radio | Whence::CollectionRadio(_) => {
                t!("queue-from-radio", name = origin.name.as_deref()?)
            }
            Whence::Album | Whence::Playlist | Whence::Artist => origin.name.clone()?,
        };

        Some((name, place))
    }

    /// What Delete does on the queue: removes the song the keyboard marks, as its remove button
    /// and its menu's Remove from queue do, and the mark goes on to the song that takes its
    /// place. The song playing now stays, as it has no such button.
    fn remove_marked(
        &self,
        walk: &CardWalk<Occurrence>,
        listing: &QueueView,
        sections: &Sections,
        caret: Option<usize>,
        cx: &mut Context<Self>,
    ) -> impl Fn(&Remove, &mut Window, &mut App) + 'static {
        let (walk, listing, sections) = (walk.clone(), listing.clone(), sections.clone());
        cx.listener(move |this, _: &Remove, _, cx| {
            let Some(Slot::Track(position)) = caret.and_then(|index| sections.slot(index)) else {
                return;
            };
            if position == QueuePosition::Current {
                return;
            }
            if let Some(uid) = listing.uid(position, cx) {
                walk.hand_on(cx);
                this.playback
                    .update(cx, |playback, cx| playback.remove_row(&uid, cx));
            }
        })
    }

    /// The queue's rows as the keyboard walks them, one song to a row: the headings between
    /// the sections are passed over, a song counts as in view while any of it shows above the
    /// player bar, and one the keys reach scrolls into view. The mark holds on to the occurrence
    /// it reached as playback moves on or the queue is reordered, and is let go once that
    /// occurrence leaves the queue, unless Delete removed it, when it goes on to the song in its
    /// place.
    fn lay(&self, listing: &QueueView, sections: &Sections, cx: &App) -> Lay<Occurrence> {
        let rows = (0..sections.len())
            .map(|index| match sections.slot(index) {
                Some(Slot::Track(_)) => DeckRow::Cards(vec![(index, index)]),
                _ => DeckRow::Heading(index + 1),
            })
            .collect();
        let under = (self.panel.bottom(cx) / cx.theme().metrics.list_row).ceil() as usize;
        let count = sections.len() + under + TAIL_ROWS;
        let top = cx.theme().metrics.pad;
        let bottom = self.panel.bottom(cx);
        let (scroll, whole, paged, reveal) = (
            self.scroll.clone(),
            self.scroll.clone(),
            self.scroll.clone(),
            self.scroll.clone(),
        );
        Lay::new(
            rows,
            move |place, _, _| {
                let state = scroll.0.borrow();
                let Some(size) = state.last_item_size else {
                    return false;
                };
                let height = (size.contents.height - top) / count.max(1) as f32;
                let start = top + height * place as f32;
                let scrolled = -state.base_handle.offset().y;
                start + height > scrolled && start < scrolled + size.item.height - bottom
            },
            // The list's foot runs under the player bar, so a row further down is brought in
            // as far as the row that many rows past it, which leaves it standing above the bar.
            move |place, _, _| {
                let below = {
                    let state = reveal.0.borrow();
                    state.last_item_size.is_none_or(|size| {
                        let height = (size.contents.height - top) / count.max(1) as f32;
                        top + height * place as f32 >= -state.base_handle.offset().y
                    })
                };
                let target = match below {
                    true => (place + under).min(count.saturating_sub(1)),
                    false => place,
                };
                reveal.scroll_to_item(target, ScrollStrategy::Nearest)
            },
        )
        // the keyboard comes in on the first song wholly above the player bar
        .whole(move |place, _, _| {
            let state = whole.0.borrow();
            let Some(size) = state.last_item_size else {
                return false;
            };
            let height = (size.contents.height - top) / count.max(1) as f32;
            let start = top + height * place as f32;
            let scrolled = -state.base_handle.offset().y;
            start >= scrolled && start + height <= scrolled + size.item.height - bottom
        })
        // Page Down and Page Up walk as many songs as show above the player bar
        .paging(move |_, _| {
            let state = paged.0.borrow();
            let Some(size) = state.last_item_size else {
                return 1;
            };
            let height = (size.contents.height - top) / count.max(1) as f32;
            ((size.item.height - bottom) / height).floor().max(1.) as usize
        })
        .keyed({
            let (listing, sections) = (listing.clone(), sections.clone());
            move |place, cx| match sections.slot(place)? {
                Slot::Track(position) => Some(match listing.uid(position, cx) {
                    Some(uid) => Occurrence::Uid(uid),
                    None => Occurrence::At(position),
                }),
                Slot::Header(_) => None,
            }
        })
        .off_page()
    }

    fn rows(
        &self,
        listing: QueueView,
        sections: Sections,
        caret: Option<usize>,
        cx: &mut Context<Self>,
    ) -> gpui::UniformList {
        let remote = !listing.editable();
        let from = listing
            .origin(cx)
            .and_then(|origin| self.playing_from(&origin, cx));
        let drop_gap = self.drop_gap;
        let upcoming = sections.upcoming;
        let audible = listing.playing;
        // the picks the rows draw, and the pins a drag of them carries
        let selection = self.picked.clone();
        let past_selection = self.past_picked.clone();
        let group = self.picked_pins(cx);
        let past_group = self.past_picked_pins(cx);
        // A uniform list only draws rows inside its padding, so the space under a see-through
        // player bar is made of blank rows, which keeps the songs scrolling under it drawn.
        let under = (self.panel.bottom(cx) / cx.theme().metrics.list_row).ceil() as usize;

        uniform_list(
            "queue-rows",
            sections.len() + under + TAIL_ROWS,
            cx.processor(move |_, range: Range<usize>, window, cx| {
                let reach = (range.len() as f32 * PREFETCH_REACH).ceil() as usize;
                let near = (range.start.saturating_sub(reach)..range.start)
                    .chain(range.end..(range.end + reach).min(sections.len()));
                let revision = listing.revision(cx);
                let row = |index, cx: &mut Context<Self>| match sections.slot(index) {
                    None => div().into_any_element(),
                    Some(Slot::Header(key)) => {
                        let label = section_label(key, cx);
                        match (key, from.clone()) {
                            ("queue-now-playing", Some((name, place))) => label
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(cx.theme().text(Text::Small))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(BULLET),
                                )
                                .child(Label::new(t!("queue-from")).eyebrow().spoken("queue-from"))
                                .child(source_link(name, place, cx))
                                .into_any_element(),
                            _ => label.into_any_element(),
                        }
                    }
                    Some(Slot::Track(position)) => {
                        let Some(track) = listing.track(position, cx) else {
                            return div().into_any_element();
                        };
                        let drop_line = match (position.upcoming(), drop_gap) {
                            (Some(queued), Some(gap)) if gap == queued => Some(Edge::Above),
                            (Some(queued), Some(gap))
                                if gap == upcoming && queued + 1 == upcoming =>
                            {
                                Some(Edge::Below)
                            }
                            _ => None,
                        };
                        let look = RowLook {
                            caret: caret == Some(index),
                            playing: audible && position == QueuePosition::Current,
                            drop_line,
                            queued: sections.kind(position) == Some(state::QueueKind::Queued),
                            remote,
                            recommended: listing.recommended(position, cx),
                            picked: listing.uid(position, cx).is_some_and(|uid| match position {
                                QueuePosition::Upcoming(_) => selection.holds(&uid),
                                QueuePosition::Past(_) => past_selection.holds(&uid),
                                QueuePosition::Current => false,
                            }),
                        };
                        let place = track_place(&sections, position);
                        Self::row(
                            track,
                            index,
                            position,
                            revision,
                            (
                                look,
                                &listing,
                                match position {
                                    QueuePosition::Past(_) => &past_group,
                                    _ => &group,
                                },
                            ),
                            (place, sections.tracks()),
                            cx,
                        )
                        .into_any_element()
                    }
                };
                let rows = range.map(|index| row(index, cx)).collect();
                for index in near {
                    prefetch(row(index, cx), window, cx);
                }
                rows
            }),
        )
    }
}

impl Render for QueuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.panel.remeasure.wanted.set(false);
        self.scrollbar.read(cx).sync();
        let listing = self.playback.read(cx).shown_queue(cx);
        let sections = listing.sections.clone();
        let remote = !listing.editable();
        let empty = sections.is_empty();
        self.settle_picked(!remote, cx);
        if !cx.has_active_drag() {
            self.drop_gap = None;
            self.dragged_queue = None;
        }

        // Removing a played row shortens history without changing the current occurrence.
        let current = listing
            .track(QueuePosition::Current, cx)
            .and_then(|track| track.id)
            .map(|id| (id, listing.uid(QueuePosition::Current, cx)));
        if sections.past > self.past_len || self.queue_track != current {
            self.anchor = true;
        }
        self.past_len = sections.past;
        self.queue_track = current;
        self.settle_pin(&sections, cx);
        if self.anchor {
            self.pin(&sections, window, cx);
        }

        let controls = (!remote).then(|| self.controls(&sections, cx));
        // the list is one stop for Tab, its songs walked with the arrows and Enter playing the
        // one marked
        let walk = CardWalk::open("queue-keys", window, cx);
        let lay = self.lay(&listing, &sections, cx);
        let caret = walk.caret(&lay, window, cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Deselect, _, cx| this.deselect(cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| this.deselect(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.drop_picks(cx)),
            )
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if event.button == MouseButton::Left && this.context_menu.is_none() {
                    this.drop_picks(cx);
                }
            }))
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    if this.drop_gap.take().is_some() {
                        cx.notify();
                    }
                    let dragged = event.drag(cx);
                    let inside = event.bounds.contains(&event.event.position);
                    let held = dragged
                        .spot(QUEUE)
                        .filter(|spot| !remote && this.queue.read(cx).revision() == spot.revision);
                    // a selection moves within the queue but never leaves it on a drop outside
                    let group = held.is_some_and(|held| this.picked_move(held, cx).is_some());
                    let spot = held.filter(|_| !group);
                    this.dragged_queue = spot.map(|spot| (spot, dragged.clone()));
                    dragged.mark_discard(spot.is_some() && !inside);
                    if held.is_some() {
                        dragged.mark_moving(group && inside);
                    }
                }),
            )
            .when(!remote, |this| {
                this.on_mouse_up_out(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.remove_dragged(cx)),
                )
            })
            .on_drag_move(
                cx.listener(|this, _: &DragMoveEvent<ExternalPaths>, _, cx| {
                    if this.drop_gap.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                PanelHeader::new("queue-title")
                    .titled(self.panel.titled)
                    .when_some(controls, PanelHeader::controls),
            )
            .child(
                div()
                    .id("queue-drop")
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when(!remote, |this| {
                        this.on_drop(cx.listener(|this, dragged: &DraggedPin, _, cx| {
                            this.land(Dragged::Pin(dragged), cx)
                        }))
                        .on_drop(cx.listener(
                            |this, dragged: &ExternalPaths, _, cx| {
                                this.land(Dragged::Paths(dragged.paths()), cx)
                            },
                        ))
                    })
                    .when(empty, |this| {
                        this.child(
                            Label::new(t!("queue-empty"))
                                .vacant()
                                .spoken("queue-empty")
                                .flex_1(),
                        )
                    })
                    .when(!empty, |this| {
                        this.child(
                            div().flex_1().min_h_0().child(
                                Scroller::listing("queue-rows", &self.scrollbar)
                                    .bottom_inset(self.panel.bottom(cx))
                                    .bar_bottom(self.panel.bar_clearance)
                                    .when(effects(), |this| {
                                        // Beside a floating island the rows fade out at the foot
                                        // as the page does. The fullscreen queue keeps its own.
                                        let under = match self.panel.titled {
                                            true if PlayerBar::floating(window, cx) => {
                                                cx.theme().metrics.inset
                                            }
                                            true => Pixels::ZERO,
                                            false => px(FADE * 0.5),
                                        };
                                        let scrolled =
                                            -self.scroll.0.borrow().base_handle.offset().y
                                                > px(0.5);
                                        let over = match scrolled {
                                            true => cx.theme().metrics.pad * 2.,
                                            false => Pixels::ZERO,
                                        };
                                        this.fade_edges(over, under)
                                    })
                                    .child(
                                        // the songs carry their count themselves, see `row`
                                        walk.walked(
                                            div()
                                                .id("queue-list")
                                                .list(t!("queue-title"), None)
                                                .when(!remote, |list| {
                                                    list.on_action(self.remove_marked(
                                                        &walk, &listing, &sections, caret, cx,
                                                    ))
                                                }),
                                            lay,
                                            window,
                                            cx,
                                        )
                                        .size_full()
                                        .child(
                                            self.rows(listing, sections.clone(), caret, cx)
                                                .px_2()
                                                .pt(cx.theme().metrics.pad)
                                                .track_scroll(&self.scroll)
                                                .size_full(),
                                        ),
                                    ),
                            ),
                        )
                    })
                    .when(self.panel.titled, |this| {
                        this.children(self.recall(window, cx))
                    }),
            )
            .children(self.menu(cx))
            .child(self.panel.remeasure.finish())
    }
}

/// The part of a queue row that names who queued the song: a bullet, their round picture or
/// initials, and "Added by NAME".
fn adder(added: &Contributor, theme: &ui::Theme) -> Div {
    let face = theme.text(Text::Small) * ADDER_FACE;
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(BULLET)
        .child(match &added.avatar {
            Some(image) => Avatar::new(Some(image.clone()))
                .size(face)
                .into_any_element(),
            None => Initials::new(added.name.clone(), face).into_any_element(),
        })
        .child(t!("queue-added-by", name = added.name.as_str()))
}

/// Which song of the queue the keyboard marked: the occurrence's own id, or its place in play
/// order for a queue shown without ids.
#[derive(Clone, Debug, PartialEq)]
enum Occurrence {
    Uid(String),
    At(QueuePosition),
}

/// Where the song at `position` stands among every song the queue lists, counted from 0 and
/// leaving out the section headings.
fn track_place(sections: &Sections, position: QueuePosition) -> usize {
    let current = usize::from(sections.current);
    match position {
        QueuePosition::Past(at) => at,
        QueuePosition::Current => sections.past,
        QueuePosition::Upcoming(at) => sections.past + current + at,
    }
}

/// The song pins of the `tracks` whose row identities `picked` holds, in their order. Fewer
/// than two picks carry nothing, since a single row drags its own pin.
fn song_pins<'a>(picked: &Picked, tracks: impl Iterator<Item = (&'a Track, &'a str)>) -> Rc<[Pin]> {
    if picked.uids.len() < 2 {
        return Rc::from([]);
    }
    tracks
        .filter(|(_, uid)| picked.holds(uid))
        .filter_map(|(track, _)| track.pin())
        .filter(|pin| pin.kind == PinKind::Song)
        .collect()
}

fn source_link(name: SharedString, to: Destination, cx: &App) -> impl IntoElement {
    let theme = *cx.theme();
    div()
        .id("queue-source")
        .role(Role::Link)
        .aria_label(name.clone())
        .min_w_0()
        .flex_shrink(1.)
        .truncate()
        .tails()
        .text_size(theme.text(Text::Small))
        .text_color(theme.muted_foreground)
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .hover(|style| style.underline())
        .link(to)
        .child(ClippedText::new("name", name).perch(Perch::Above))
        .glowed_text(theme.muted_foreground, theme.foreground)
}

#[cfg(test)]
mod tests {
    use super::Picked;

    fn listing(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn marks<'a>(picked: &Picked, order: &'a [String]) -> Vec<&'a str> {
        order
            .iter()
            .map(String::as_str)
            .filter(|uid| picked.holds(uid))
            .collect()
    }

    #[test]
    fn a_shift_click_walks_from_the_anchor_both_ways() {
        let order = listing(&["a", "b", "c", "d"]);
        let mut picked = Picked::default();

        picked.pick("b", &order, false, false);
        picked.pick("d", &order, true, false);
        assert_eq!(marks(&picked, &order), ["b", "c", "d"]);

        picked.pick("a", &order, true, false);
        assert_eq!(marks(&picked, &order), ["a", "b"]);
    }

    #[test]
    fn a_secondary_click_toggles_one_row() {
        let order = listing(&["a", "b", "c"]);
        let mut picked = Picked::default();

        picked.pick("a", &order, false, true);
        picked.pick("c", &order, false, true);
        assert_eq!(marks(&picked, &order), ["a", "c"]);

        picked.pick("a", &order, false, true);
        assert_eq!(marks(&picked, &order), ["c"]);
    }

    #[test]
    fn unpicking_the_anchor_hands_it_to_a_picked_row() {
        let order = listing(&["a", "b", "c", "d", "e"]);
        let mut picked = Picked::default();

        picked.pick("a", &order, false, true);
        picked.pick("c", &order, false, true);
        picked.pick("c", &order, false, true);
        picked.pick("e", &order, true, false);
        assert_eq!(marks(&picked, &order), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn pruning_drops_what_the_queue_no_longer_lists() {
        let order = listing(&["a", "b", "c"]);
        let mut picked = Picked::default();
        picked.pick("b", &order, false, true);
        picked.pick("c", &order, false, true);

        picked.retain(|uid| ["a", "b"].contains(&uid));
        assert_eq!(marks(&picked, &order), ["b"]);

        // the anchor goes too, so a shift click after it starts a new walk
        picked.retain(|uid| uid == "a");
        assert!(!picked.holds("b"));
        assert!(picked.anchor.is_none());
    }
}
