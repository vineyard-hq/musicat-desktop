mod layout;

use std::cell::{Cell as StdCell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AbsoluteLength, AnyElement, App, ClickEvent, Context, Corners, Div, DragMoveEvent, Empty,
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Global, Interactivity, Modifiers,
    MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, ScrollHandle, SharedString, Stateful,
    StyleRefinement, TextAlign, WeakEntity, Window, actions, canvas, div, point, px, rems, svg,
};

use i18n::t;

use crate::InSet as _;
use crate::artwork::{PREFETCH_REACH, Prefetch, artwork_epoch};
use crate::drag::{Edge, drop_gap, drop_marker, picked_gap_sits};
use crate::filters::FilterChange;
use crate::glass::{Glass as _, blurring};
use crate::input::SelectAll;
use crate::layout::Steady;
use crate::menu::{Menu, MenuItem, ShowContextMenu};
use crate::metrics::{Metrics, Text, snapped, text_width};
use crate::motion::{Glow, Glowing as _, glow_fill, solid_fill};
use crate::pin::{DraggedPin, Pin, PinKind, Spot};
use crate::popup::Popup;
use crate::scrollbar::Scrollbar;
use crate::scroller::MiddleScrolling as _;
use crate::skeleton::Skeleton;
use crate::theme::{ActiveTheme as _, Theme};
use crate::tooltip::{ClippedText, Perch, Tipped as _};
use crate::{Filter, SortAxis};

pub use layout::{ColumnSpec, Layout, Sort, Sorting, Width, rank};
use layout::{PADDING, Resolved, SORT_ROOM, TRAIL, reordered, resolve, shifted, stretch};

actions!(
    table,
    [
        SelectNext,
        SelectPrevious,
        PageDown,
        PageUp,
        SelectFirst,
        SelectLast,
        SelectAllRows,
        Deselect,
        Activate,
        Remove,
        MoveRowUp,
        MoveRowDown
    ]
);

pub const TABLE_CONTEXT: &str = "Table";

/// The hover group of a column head, which shows the sort arrow of an unsorted column.
const HEAD_GROUP: &str = "table-head";
const SORT_ARROW: Pixels = px(12.);
const MIN_CELL: Pixels = px(24.);
const GRIP: Pixels = px(9.);
/// Rows kept ready past the visible ones: two below, and one above so a row emerging
/// from behind the head is already drawn rather than popping in as the head lifts.
const OVERSCAN: usize = 2;
const OVERSCAN_ABOVE: usize = 1;
/// How tall a skeleton bar stands against a single-line row.
const SKELETON_BAR: f32 = 0.3;
/// How much of its text line a skeleton bar fills when the cell stacks two lines.
const SKELETON_LINE: f32 = 0.8;
/// How far the bar for the folded line under a title reaches against the title's bar.
const SKELETON_UNDER: f32 = 0.6;
/// How far a skeleton bar reaches across its cell, stepped by row and column so the column
/// edges do not line up into a grid.
const SKELETON_REACH: [f32; 5] = [0.6, 0.85, 0.45, 0.7, 0.55];
/// The widest a skeleton bar's cell counts as, in body text ems, so a bar in a wide column stays
/// about as long as the text that will replace it.
const SKELETON_TEXT: f32 = 16.;

pub const ROW_GROUP: &str = "table-row";
/// The line height, in ems, of a title and of the folded line under it, tighter than body text
/// so the two read as one entry.
pub const STACKED_LEADING: f32 = 1.1;
/// The rule under a row, which its own height includes.
const ROW_RULE: Pixels = px(1.);
/// The end of a rule a row draws itself, which goes in apart from the rest of the rule. gpui
/// carries a filled quad as wide as the overscan on past the window's right edge, and a rule split
/// there stays inside the window as a border always did.
const RULE_END: Pixels = px(1.);
/// The share of its slot a section heading leaves empty above itself, so it sits against the
/// rows it heads rather than reading as one more row.
const HEADING_LIFT: f32 = 0.35;
/// The list a row dragged within its own table names, so a drop on another row can tell it
/// from a pin dragged in from elsewhere.
const ROWS: &str = "table-rows";

/// Whether a table's rows can be dragged into a new order. Only a table in the source's own
/// order offers it, since a move counts places in that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMoves {
    /// The rows keep their order, and a drop on one does nothing.
    Off,
    /// The order is the listener's but cannot be changed here, so a drop on another row
    /// emits [`TableEvent::MoveRefused`] for the view to explain why.
    Refused,
    /// A row dropped between two others emits [`TableEvent::Moved`], and a picked selection
    /// dropped between them emits [`TableEvent::MovedMany`].
    On,
}

/// Which rows of a table's source play now, asked once a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playing {
    /// At most this one row plays.
    One(Option<usize>),
    /// Any row may play, so the table asks each one through [`TableSource::playing`].
    Each,
}

impl Playing {
    /// Whether `row` of `source` plays.
    fn has<S: TableSource>(self, row: usize, source: &S, cx: &App) -> bool {
        match self {
            Playing::One(playing) => playing == Some(row),
            Playing::Each => source.playing(row, cx),
        }
    }
}

pub struct Cell<F> {
    pub field: F,
    pub width: Pixels,
    /// The height a drawn row's cells fill, without the rule under the row.
    pub height: Pixels,
    pub align: TextAlign,
    pub display: usize,
    pub row: usize,
    /// The folded column this cell draws on a second line under its own value.
    pub carries: Option<F>,
    /// Whether the row shows a tooltip of its own, which the cell's clipped text leaves alone.
    pub tipped: bool,
    /// Whether the row folds a column under its title, so a text column can step down a size and
    /// let the title lead.
    pub stacked: bool,
    /// Whether section headings stand over the rows, so a cell can leave out what its heading
    /// already says.
    pub sectioned: bool,
    /// The row's place among the shown rows the source numbers, from zero. It equals `display`
    /// unless rows the source leaves unnumbered, such as folders, come before it.
    pub place: usize,
}

impl<F> Cell<F> {
    pub fn frame(&self) -> Div {
        self.box_of(div())
            .min_w_0()
            .truncate()
            .text_align(self.align)
            .line_height(self.height)
    }

    pub fn middle(&self) -> Div {
        self.box_of(div()).flex().items_center()
    }

    /// The same cell without its field, for an element that picks its frame only as it renders.
    pub fn bare(&self) -> Cell<()> {
        Cell {
            field: (),
            width: self.width,
            height: self.height,
            align: self.align,
            display: self.display,
            row: self.row,
            carries: self.carries.as_ref().map(|_| ()),
            tipped: self.tipped,
            stacked: self.stacked,
            sectioned: self.sectioned,
            place: self.place,
        }
    }

    fn box_of(&self, base: Div) -> Div {
        base.w(self.width + PADDING * 2.)
            .flex_none()
            .h_full()
            .px(PADDING)
    }
}

/// The room a table holds while its source loads with nothing to show yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pending {
    /// The source knows how many rows are coming.
    Rows(usize),
    /// The count is unknown, so the skeletons fill the viewport.
    Screen,
}

pub trait TableSource: 'static {
    type Field: Copy + PartialEq + 'static;

    fn columns(&self) -> &'static [ColumnSpec<Self::Field>];
    fn rows(&self, cx: &App) -> usize;

    /// Whether any of `rows`, the source rows the table shows, has something to draw for `field`.
    /// The table leaves out a column none of them fills. `rows` is empty while the table has no
    /// rows to show, and the source then names the columns its skeleton keeps.
    fn populated(&self, _field: Self::Field, _rows: &[usize], _cx: &App) -> bool {
        true
    }

    /// Whether the rows can be sorted by a field, given whether the rows shown fill it. By
    /// default a field sorts when it has something to show. A source that can order rows by
    /// something it does not show says so here, and the field is offered in the Sort menu with
    /// no column.
    fn sorts_by(&self, _field: Self::Field, populated: bool, _cx: &App) -> bool {
        populated
    }

    /// Whether sorting by a field has a direction. A field that shuffles the rows says no, and the
    /// Sort menu draws no arrow for it and a click only turns it on or off.
    fn directed(&self, _field: Self::Field) -> bool {
        true
    }

    fn cell(&self, cell: Cell<Self::Field>, cx: &mut App) -> AnyElement;

    fn picking(&self) -> bool {
        false
    }

    fn context_menu(&self, _rows: &[usize], _visible: &[Self::Field], _cx: &App) -> Option<Menu> {
        None
    }

    fn context_menu_will_open(&self, _rows: &[usize], _cx: &App) {}

    /// A key naming the item on `row` across a rebuild, such as a track id. With one, an open
    /// context menu survives a rebuild that still holds every item it was opened on.
    fn row_key(&self, _row: usize, _cx: &App) -> Option<SharedString> {
        None
    }

    fn pin(&self, _row: usize, _cx: &App) -> Option<Pin> {
        None
    }

    /// Attach expensive row data only when a drag starts, never on every rendered frame.
    fn drag_pin(&self, row: usize, cx: &App) -> Option<Pin> {
        self.pin(row, cx)
    }

    /// Builds the pins carried by a multi-row drag in `rows` order. A selection only copies,
    /// so sources may skip per-row move-origin work that only a single-row drag uses.
    fn drag_pins(&self, rows: &[usize], cx: &App) -> Vec<Pin> {
        rows.iter()
            .filter_map(|&row| self.drag_pin(row, cx))
            .collect()
    }

    /// Whether the rows can be dragged into a new order. A row only drags when it has a pin.
    fn row_moves(&self, _cx: &App) -> RowMoves {
        RowMoves::Off
    }

    /// Text shown over the whole row the moment the pointer reaches it, following the pointer
    /// for as long as it stays.
    fn tip(&self, _row: usize, _cx: &App) -> Option<SharedString> {
        None
    }

    /// What a screen reader calls the row, such as a track's title and artist. The cells draw
    /// text no reader can reach, so a source that leaves this `None` has rows announced as
    /// nothing but their place in the list.
    fn name(&self, _row: usize, _cx: &App) -> Option<SharedString> {
        None
    }

    fn group(&self, _field: Self::Field, _row: usize, _cx: &App) -> Option<SharedString> {
        None
    }

    /// The section source `row` belongs to, such as the disc an album track sits on. A table
    /// shown in the source's own order draws a heading over the first row of every run of rows
    /// with one section.
    fn section(&self, _row: usize, _cx: &App) -> Option<u32> {
        None
    }

    /// The text of the heading over `section`, read every frame the heading is in view.
    fn heading(&self, _section: u32, _cx: &App) -> SharedString {
        SharedString::default()
    }

    /// The icon drawn in the first column of the heading over `section`.
    fn heading_icon(&self, _section: u32, _cx: &App) -> Option<&'static str> {
        None
    }

    fn compare(&self, _field: Self::Field, a: usize, b: usize, _cx: &App) -> Ordering {
        a.cmp(&b)
    }

    /// Puts `rows` in `direction` order by `field`, keeping rows that tie in the order given.
    /// The default compares pairs through `compare`. A source whose comparison reads entities
    /// overrides this to read what it needs once per sort.
    fn sort(&self, field: Self::Field, direction: Sort, rows: &mut [usize], cx: &App) {
        match direction {
            Sort::Ascending => rows.sort_by(|&a, &b| self.compare(field, a, b, cx)),
            Sort::Descending => rows.sort_by(|&a, &b| self.compare(field, b, a, cx)),
        }
    }

    /// Whether `row` shows at all, before any search or filter. A row that belongs elsewhere,
    /// as a playlist listed inside its folder, answers `false`.
    fn listed(&self, _row: usize, _cx: &App) -> bool {
        true
    }

    /// Whether `row` comes before every row that does not, whichever way the table is sorted,
    /// as a folder leads the playlists beside it.
    fn leads(&self, _row: usize, _cx: &App) -> bool {
        false
    }

    /// Whether `row` takes a number in the index column. A row that does not, as a folder
    /// among playlists, leaves the count to the rows after it.
    fn numbered(&self, _row: usize, _cx: &App) -> bool {
        true
    }

    fn matches(&self, _row: usize, _query: &str, _cx: &App) -> bool {
        true
    }

    /// The axes the filter menu draws. They describe the whole list rather than the rows in
    /// view, so a choice that narrows the table to nothing still leaves every axis standing.
    fn filter_axes(&self, _cx: &App) -> Vec<Filter> {
        vec![]
    }

    /// Returns `true` if the change was applied or `false` if it's not handled by this source
    fn filter(&mut self, _change: FilterChange, _cx: &App) -> bool {
        false
    }

    fn filtered(&self, _cx: &App) -> bool {
        false
    }

    fn playing(&self, _row: usize, _cx: &App) -> bool {
        false
    }

    /// Which rows play now. The table asks once a frame, so a source that finds its playing
    /// row at once answers here rather than have the table ask every row through `playing`.
    fn playing_rows(&self, _cx: &App) -> Playing {
        Playing::Each
    }

    fn is_loading(&self, _cx: &App) -> bool {
        false
    }

    /// Whether every row stands as tall as a stacked one at these `metrics`, even when no column
    /// folded under the title, so a row that names more under its title fits like its neighbours.
    fn tall(&self, _metrics: &Metrics) -> bool {
        false
    }

    /// The skeleton rows to draw while the source has no rows yet, so the page keeps the
    /// height it is about to have. A loading source fills the viewport by default, and `None`
    /// leaves the table empty while it waits.
    fn pending(&self, cx: &App) -> Option<Pending> {
        self.is_loading(cx).then_some(Pending::Screen)
    }
}

fn frame(width: Pixels, align: TextAlign) -> Div {
    div()
        .w(width)
        .flex_none()
        .min_w_0()
        .truncate()
        .text_align(align)
}

/// Keeps a sortable head's label clear of its arrow. The label still lines up with the cells
/// below, and a centred label moves left by `shift` only when it is too wide for the arrow to fit
/// beside it.
fn reserve(frame: Div, align: TextAlign, sortable: bool, shift: Pixels) -> Div {
    match (sortable, align) {
        (false, _) => frame,
        (true, TextAlign::Center) => frame.ml(-shift),
        (true, TextAlign::Right) => frame.pl(SORT_ROOM),
        (true, _) => frame.pr(SORT_ROOM),
    }
}

/// How far a centred label `head` wide moves left so its arrow still fits inside the column.
/// It never moves past the column's left edge.
fn centred_shift(width: Pixels, inner: Pixels, head: Pixels) -> Pixels {
    let gap = SORT_ROOM - SORT_ARROW;
    let reach = PADDING + inner / 2. + head.min(inner) / 2. + gap + SORT_ARROW;
    (reach - width).clamp(Pixels::ZERO, PADDING)
}

/// Where a head's sort arrow starts, from the column's left edge. It sits at the far end of a
/// left-aligned label, before a right-aligned one and after a centred one, so it never moves
/// the label.
fn arrow_at(align: TextAlign, width: Pixels, inner: Pixels, room: Pixels, head: Pixels) -> Pixels {
    let gap = SORT_ROOM - SORT_ARROW;
    let end = PADDING + inner;
    match align {
        TextAlign::Right => end - head.min(inner - room) - gap - SORT_ARROW,
        TextAlign::Center => {
            let shift = centred_shift(width, inner, head);
            (PADDING + inner / 2. - shift + head.min(inner) / 2. + gap).min(width - SORT_ARROW)
        }
        _ => end - SORT_ARROW,
    }
}

/// A heading over the first displayed row of a section. It takes a row's height, so the
/// table lays rows and headings out as one run of equal slots.
struct Heading {
    /// The displayed row the heading stands over.
    display: usize,
    /// The slot the heading takes, which is its row's place plus the headings above it.
    slot: usize,
    section: u32,
}

/// Where a run of slots stands in the table's body: its top below the table's top and its
/// height, the head's room included in the top.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RunPlace {
    top: Pixels,
    height: Pixels,
}

impl RunPlace {
    /// The place of `slots`, each a row's height, under a head `head` tall.
    fn new(slots: Range<usize>, head: Pixels, row_height: Pixels) -> Self {
        Self {
            top: head + row_height * slots.start as f32,
            height: row_height * slots.len() as f32,
        }
    }
}

/// What one slot of the table holds.
enum Slot {
    /// The heading at this index of the delegate's headings.
    Heading(usize),
    Row(usize),
}

pub struct TableDelegate<S: TableSource> {
    source: S,
    columns: Vec<Resolved<S::Field>>,
    width: Steady,
    layout: Layout,
    heads: Vec<Pixels>,
    measured: Option<(i18n::Language, Pixels, SharedString)>,
    /// Whether the columns were laid out for rows with room for a second line, so a change of
    /// row height lays them out again.
    stacks: bool,
    selected: Option<usize>,
    anchor: Option<usize>,
    marked: HashSet<usize>,
    sort: Option<(S::Field, Sort)>,
    query: String,
    /// Set when a search was cleared, so the next render scrolls whatever row is selected by
    /// then back into view. A new search before that render drops it.
    pending_reveal: bool,
    /// The source rows in display order with the filters and the limit applied but not the
    /// search. `order` is these rows while nothing is searched.
    kept: Vec<usize>,
    order: Vec<usize>,
    /// Whether the rows shown fill each of the source's columns, asked again whenever the rows
    /// change rather than on every layout.
    filled: Vec<bool>,
    /// The displayed places of the rows the source leaves unnumbered, in order.
    unnumbered: Vec<usize>,
    /// The headings drawn between the rows, in display order. Only the source's own order has
    /// any, since sorting scatters a section across the table.
    headings: Vec<Heading>,
    /// The most rows the table shows, counted after sorting so a shorter list is the head of
    /// the longer one in the same order.
    limit: Option<usize>,
    revision: u64,
    locked: Option<&'static [&'static str]>,
}

impl<S: TableSource> TableDelegate<S> {
    pub fn new(source: S, width: Pixels, cx: &App) -> Self {
        let heads = vec![Pixels::ZERO; source.columns().len()];
        let filled = vec![true; heads.len()];
        let blank = vec![false; heads.len()];
        let columns = resolve(
            source.columns(),
            width,
            cx.theme().metrics,
            &Layout::default(),
            &heads,
            &blank,
        );
        let mut delegate = Self {
            source,
            columns,
            width: Steady::new(width),
            layout: Layout::default(),
            heads,
            measured: None,
            stacks: cx.theme().metrics.stacks,
            selected: None,
            anchor: None,
            marked: HashSet::new(),
            sort: None,
            query: String::new(),
            pending_reveal: false,
            kept: Vec::new(),
            order: Vec::new(),
            filled,
            unnumbered: Vec::new(),
            headings: Vec::new(),
            limit: None,
            revision: 0,
            locked: None,
        };
        delegate.reorder(cx);
        delegate
    }

    fn measure(&mut self, window: &Window, cx: &App) {
        let stacks = cx.theme().metrics.stacks;
        if self.stacks != stacks {
            self.stacks = stacks;
            self.relayout(cx);
        }
        let stamp = (
            i18n::language(),
            window.rem_size(),
            window.text_style().font_family,
        );
        if self.measured.as_ref() == Some(&stamp) {
            return;
        }
        self.measured = Some(stamp);

        let heads: Vec<Pixels> = self
            .source
            .columns()
            .iter()
            .map(|spec| match spec.icon {
                Some(_) => cx.theme().text(Text::Body),
                None => text_width(spec.label(), window),
            })
            .collect();
        if heads == self.heads {
            return;
        }

        self.heads = heads;
        self.relayout(cx);
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Lets the listener hide and show columns from a right-click on the head. The `locked` keys
    /// never appear in that menu. A change emits `TableEvent::LayoutChanged` for the owner to save.
    pub fn with_column_menu(mut self, locked: &'static [&'static str]) -> Self {
        self.locked = Some(locked);
        self
    }

    pub fn with_sort(mut self, field: S::Field, direction: Sort, cx: &App) -> Self {
        self.sort = Some((field, direction));
        self.reorder(cx);
        self
    }

    /// Lays the columns out for `width`. A change under half a pixel is rounding noise and
    /// leaves them alone, and the answer says whether they were laid out again.
    pub fn set_width(&mut self, width: Pixels, cx: &App) -> bool {
        if !self.width.follow(width) {
            return false;
        }
        self.relayout(cx);
        true
    }

    fn rebuild(&mut self, cx: &App) {
        self.reorder(cx);
        self.relayout(cx);
    }

    pub fn row(&self, display: usize) -> usize {
        self.order.get(display).copied().unwrap_or(display)
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// Returns marked rows in display order, followed by any hidden marks. Returns the caret's
    /// row if there are no marks.
    pub fn picked(&self) -> Vec<usize> {
        if self.marked.is_empty() {
            return self.selected.into_iter().collect();
        }
        let mut rows: Vec<usize> = self
            .order
            .iter()
            .copied()
            .filter(|row| self.marked.contains(row))
            .collect();
        if rows.len() < self.marked.len() {
            let shown: HashSet<usize> = rows.iter().copied().collect();
            let mut unshown: Vec<usize> = self
                .marked
                .iter()
                .copied()
                .filter(|row| !shown.contains(row))
                .collect();
            unshown.sort_unstable();
            rows.extend(unshown);
        }
        rows
    }

    /// Picks source row `row` alone, as a click on it would.
    pub fn select(&mut self, row: usize) {
        self.pick(row, false, false);
    }

    /// Picks the shown rows from source row `first` to source row `last`, as a click on the
    /// first and a shift click on the last would.
    pub fn select_span(&mut self, first: usize, last: usize) {
        self.pick(first, false, false);
        if last != first {
            self.pick(last, true, false);
        }
    }

    /// Marks every row the table shows, leaving out what a search, filter or limit holds back.
    /// The caret lands on the last of them and the anchor on the first, so a shift-walk carries
    /// on from the end. Answers whether anything was marked, which a source that takes one row
    /// at a time, or one with no rows, refuses.
    pub fn pick_every(&mut self) -> bool {
        if !self.source.picking() {
            return false;
        }
        let (Some(&first), Some(&last)) = (self.order.first(), self.order.last()) else {
            return false;
        };

        self.marked = self.order.iter().copied().collect();
        self.anchor = Some(first);
        self.selected = Some(last);
        true
    }

    pub fn clear_selection(&mut self) {
        self.selected = None;
        self.anchor = None;
        self.marked.clear();
    }

    fn pick(&mut self, row: usize, extend: bool, toggle: bool) {
        if !self.source.picking() {
            self.marked.clear();
            self.marked.insert(row);
            self.selected = Some(row);
            self.anchor = Some(row);
            return;
        }
        if toggle {
            if self.marked.contains(&row) {
                self.marked.remove(&row);
                if self.selected == Some(row) {
                    self.selected = self.marked.iter().copied().next();
                }
                if self.anchor == Some(row) {
                    self.anchor = self.selected;
                }
            } else {
                self.marked.insert(row);
                self.selected = Some(row);
                self.anchor = Some(row);
            }
            return;
        }
        if extend && self.anchor.is_some() {
            self.selected = Some(row);
            self.marked = self.span_rows();
            return;
        }
        self.marked.clear();
        self.marked.insert(row);
        self.selected = Some(row);
        self.anchor = Some(row);
    }

    fn holds(&self, row: usize) -> bool {
        self.marked.contains(&row) || self.selected == Some(row)
    }

    fn span_rows(&self) -> HashSet<usize> {
        match self.picked_span() {
            Some((lo, hi)) => self.order[lo..=hi].iter().copied().collect(),
            None => self.selected.into_iter().collect(),
        }
    }

    fn picked_span(&self) -> Option<(usize, usize)> {
        let caret = self.display_of(self.selected?)?;
        let origin = self
            .anchor
            .and_then(|row| self.display_of(row))
            .unwrap_or(caret);
        Some(match origin <= caret {
            true => (origin, caret),
            false => (caret, origin),
        })
    }

    fn display_of(&self, row: usize) -> Option<usize> {
        self.order.iter().position(|&candidate| candidate == row)
    }

    pub fn group(&self, display: usize, cx: &App) -> Option<SharedString> {
        let (field, _) = self.sort?;
        self.source.group(field, self.row(display), cx)
    }

    /// How many slots the rows and the headings between them take together.
    fn slots(&self) -> usize {
        self.order.len() + self.headings.len()
    }

    /// The slot displayed row `display` sits in, below every heading over it or an earlier row.
    fn slot_of(&self, display: usize) -> usize {
        display
            + self
                .headings
                .partition_point(|heading| heading.display <= display)
    }

    /// The displayed row at or right after `slot`, so a run of slots maps onto the rows in it.
    fn display_at(&self, slot: usize) -> usize {
        slot - self.headings.partition_point(|heading| heading.slot < slot)
    }

    /// Which run of rows `slot` falls in: 0 before the first heading, then one more after
    /// each heading, so the rows under one heading share a number.
    fn section_at(&self, slot: usize) -> usize {
        self.headings
            .partition_point(|heading| heading.slot <= slot)
    }

    fn at_slot(&self, slot: usize) -> Slot {
        let above = self
            .headings
            .partition_point(|heading| heading.slot <= slot);
        match above.checked_sub(1) {
            Some(ix) if self.headings[ix].slot == slot => Slot::Heading(ix),
            _ => Slot::Row(slot - above),
        }
    }

    pub fn row_count(&self) -> usize {
        self.order.len()
    }

    /// The fields the rows show, a folded one included, since it still draws under the title.
    fn visible(&self) -> Vec<S::Field> {
        self.columns
            .iter()
            .flat_map(|column| {
                [
                    Some(column.spec.field),
                    column.carries.map(|spec| spec.field),
                ]
            })
            .flatten()
            .collect()
    }

    /// How tall a row stands, a little taller once a column folded under the title or the source
    /// asks for tall rows.
    fn row_height(&self, metrics: Metrics) -> Pixels {
        match self.stacked() || self.source.tall(&metrics) {
            true => metrics.table_stack,
            false => metrics.table_row,
        }
    }

    fn relayout(&mut self, cx: &App) {
        let blank: Vec<bool> = self.filled.iter().map(|filled| !filled).collect();

        self.columns = resolve(
            self.source.columns(),
            self.width.get(),
            cx.theme().metrics,
            &self.layout,
            &self.heads,
            &blank,
        );
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn set_layout(&mut self, layout: Layout, cx: &App) {
        self.layout = layout;
        self.relayout(cx);
    }

    pub fn sorting(&self) -> Option<Sorting> {
        let (field, order) = self.sort?;
        let column = self
            .source
            .columns()
            .iter()
            .find(|spec| spec.field == field)?;

        Some(Sorting {
            column: column.key.to_owned(),
            order,
        })
    }

    pub fn set_sorting(&mut self, sorting: Option<Sorting>, cx: &App) {
        self.sort = sorting.and_then(|sorting| {
            let column = self
                .source
                .columns()
                .iter()
                .filter(|spec| spec.sortable)
                .find(|spec| spec.key == sorting.column)?;
            Some((column.field, sorting.order))
        });
        self.reorder(cx);
    }

    /// Caps the rows at `limit` after sorting and filtering, or shows them all for `None`.
    pub fn set_limit(&mut self, limit: Option<usize>, cx: &App) {
        if self.limit == limit {
            return;
        }
        self.limit = limit;
        self.reorder(cx);
    }

    /// The columns the listener can show or hide. A column the source has nothing for is left
    /// out, since showing it would draw nothing.
    pub fn toggles(&self, cx: &App) -> Vec<Toggle> {
        self.source
            .columns()
            .iter()
            .enumerate()
            .filter(|(ix, _)| self.fills(*ix))
            .map(|(_, spec)| Toggle {
                key: spec.key,
                label: spec.label(),
                visible: !self.layout.hides(spec, cx.theme().metrics.stacks),
            })
            .collect()
    }

    /// The toggles the head's column menu offers, which is none unless the owner opted in
    /// with `with_column_menu`.
    fn choices(&self, cx: &App) -> Vec<Toggle> {
        let Some(locked) = self.locked else {
            return Vec::new();
        };
        self.toggles(cx)
            .into_iter()
            .filter(|toggle| !locked.contains(&toggle.key))
            .collect()
    }

    /// Steps a column through its first order, the reverse, then unsorted. A column with no
    /// direction skips the reverse.
    pub fn cycle(&mut self, column: &str, cx: &App) {
        let spec = self.source.columns().iter().find(|spec| spec.key == column);
        let first = spec.map_or(Sort::Ascending, |spec| spec.first);
        let directed = spec.is_none_or(|spec| self.source.directed(spec.field));
        let next = match self.sorting() {
            Some(current) if current.column == column => match current.order == first && directed {
                true => Some(first.reversed()),
                false => None,
            },
            _ => Some(first),
        };
        self.set_sorting(
            next.map(|order| Sorting {
                column: column.to_owned(),
                order,
            }),
            cx,
        );
    }

    /// The columns the rows can be sorted by. A column the source cannot sort by is left out,
    /// and one it sorts by without showing is offered all the same.
    pub fn sortables(&self, cx: &App) -> Vec<SortAxis> {
        let active = self.sorting();
        self.source
            .columns()
            .iter()
            .enumerate()
            .filter(|(ix, spec)| {
                spec.sortable
                    && (active.as_ref().is_some_and(|sort| sort.column == spec.key)
                        || self.source.sorts_by(spec.field, self.fills(*ix), cx))
            })
            .map(|(_, spec)| SortAxis {
                key: spec.key,
                label: spec.label(),
                order: active
                    .as_ref()
                    .filter(|it| it.column == spec.key)
                    .map(|it| it.order),
                directed: self.source.directed(spec.field),
            })
            .collect()
    }

    pub fn set_query(&mut self, query: &str, cx: &App) {
        let searching = !self.query.is_empty();
        self.query = query.trim().to_lowercase();
        self.search(cx);
        match self.query.is_empty() {
            true => self.pending_reveal |= searching,
            false => self.pending_reveal = false,
        }
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The source rows in display order with the filters applied but not the search. A search
    /// only finds rows, so whatever acts on the whole list, as a play does, reads these.
    pub fn kept(&self) -> &[usize] {
        &self.kept
    }

    /// Changes whenever rows are rebuilt, filtered or sorted, including updates to their data.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Where displayed row `display` falls among the numbered rows shown.
    fn place(&self, display: usize) -> usize {
        display
            - self
                .unnumbered
                .partition_point(|&skipped| skipped < display)
    }

    /// Lays the rows out again after a change to the source, its filters, the sort or the
    /// limit.
    fn reorder(&mut self, cx: &App) {
        let every = !self.source.filtered(cx);
        let mut kept: Vec<usize> = (0..self.source.rows(cx))
            .filter(|row| {
                self.source.listed(*row, cx) && (every || self.source.matches(*row, "", cx))
            })
            .collect();

        if let Some((field, direction)) = self.sort {
            self.source.sort(field, direction, &mut kept, cx);
        }
        kept.sort_by_key(|row| !self.source.leads(*row, cx));
        if let Some(limit) = self.limit {
            kept.truncate(limit);
        }
        self.kept = kept;
        self.search(cx);
    }

    /// Lays the rows out again after a change to the search alone. The rows shown are the kept
    /// rows that match it, so every one of them is in the queue a play starts.
    fn search(&mut self, cx: &App) {
        let order: Vec<usize> = match self.query.is_empty() {
            true => self.kept.clone(),
            false => self
                .kept
                .iter()
                .copied()
                .filter(|&row| self.source.matches(row, &self.query, cx))
                .collect(),
        };

        self.unnumbered = order
            .iter()
            .enumerate()
            .filter(|(_, row)| !self.source.numbered(**row, cx))
            .map(|(display, _)| display)
            .collect();
        self.order = order;
        self.headings = match self.sort {
            Some(_) => Vec::new(),
            None => headings(&self.source, &self.order, cx),
        };
        self.revision = self.revision.wrapping_add(1);
        self.prune_selection();
        if self.refill(cx) {
            self.relayout(cx);
        }
    }

    /// Asks the source which columns the rows shown fill, and answers whether that changed. A
    /// search that finds nothing keeps the columns of the rows it searched.
    fn refill(&mut self, cx: &App) -> bool {
        let rows = match self.order.is_empty() {
            true => &self.kept,
            false => &self.order,
        };
        let filled: Vec<bool> = self
            .source
            .columns()
            .iter()
            .map(|spec| self.source.populated(spec.field, rows, cx))
            .collect();
        if filled == self.filled {
            return false;
        }
        self.filled = filled;
        true
    }

    /// Whether the rows shown fill the source's column at `ix`.
    fn fills(&self, ix: usize) -> bool {
        self.filled.get(ix).copied().unwrap_or(true)
    }

    /// Keeps marks on rows the table shows and moves the caret if its mark is dropped.
    fn prune_selection(&mut self) {
        if !self.marked.is_empty() {
            let shown: HashSet<usize> = self.order.iter().copied().collect();
            self.marked.retain(|row| shown.contains(row));
        }
        if self.selected.is_some_and(|row| !self.marked.contains(&row)) {
            self.selected = self.marked.iter().copied().next();
        }
        if self.anchor.is_some_and(|row| !self.marked.contains(&row)) {
            self.anchor = self.selected;
        }
    }

    /// Whether a column folded under the title, which makes every row two lines tall.
    fn stacked(&self) -> bool {
        self.columns.iter().any(|column| column.carries.is_some())
    }

    fn inner_width(&self, col_ix: usize) -> Pixels {
        let trailing = col_ix + 1 == self.columns.len();
        let gutter = if trailing { TRAIL } else { Pixels::ZERO };
        (self.columns[col_ix].width - PADDING * 2. - gutter).max(MIN_CELL)
    }

    fn offset(&self, col_ix: usize) -> Pixels {
        self.columns
            .iter()
            .take(col_ix)
            .map(|column| column.width)
            .fold(Pixels::ZERO, |total, width| total + width)
    }

    fn direction(&self, field: S::Field) -> Option<Sort> {
        self.sort
            .filter(|(sorted, _)| *sorted == field)
            .map(|(_, direction)| direction)
    }
}

pub enum TableEvent {
    DoubleClicked(usize),
    Activated(usize),
    Removed,
    LayoutChanged,
    SortChanged,
    /// The source row `from` was dropped so it lands at `to`, counted after the move.
    Moved {
        from: usize,
        to: usize,
    },
    /// The picked source rows were dropped together into `gap`, the place before source row
    /// `gap` counted before the move, with the row count as the end. They keep their order
    /// among themselves.
    MovedMany {
        rows: Vec<usize>,
        gap: usize,
    },
    /// A row was dropped on another while [`RowMoves::Refused`].
    MoveRefused,
}

pub struct Toggle {
    pub key: &'static str,
    pub label: SharedString,
    pub visible: bool,
}

#[derive(Clone, Copy, Default)]
pub struct Viewport {
    pub top: Pixels,
    pub height: Pixels,
    /// Sticky chrome already excluded from height, in the scrollbar's coordinates.
    pub covered_top: Pixels,
    /// The band at the bottom of the viewport that chrome such as a see-through player bar
    /// covers. Rows under it are still drawn but a keyboard step scrolls them out from under it.
    pub covered: Pixels,
    /// The band at the top of the viewport that the page above the table, such as an album
    /// hero, still takes while the table has yet to reach the top edge. The rows are seen
    /// through that much less of the viewport, so a keyboard step counts it out.
    pub lead: Pixels,
}

impl Viewport {
    pub fn measured(top: Pixels, height: Pixels, window: &Window) -> Self {
        Self {
            top: top.max(Pixels::ZERO),
            height: match height > Pixels::ZERO {
                true => height,
                false => window.viewport_size().height,
            },
            covered_top: Pixels::ZERO,
            covered: Pixels::ZERO,
            // A top above the table's own is how far the page above it still reaches down.
            lead: (-top).max(Pixels::ZERO),
        }
    }

    /// Marks the bottom `covered` pixels as hidden under overlapping chrome.
    pub fn covered(self, covered: Pixels) -> Self {
        Self {
            covered: covered.max(Pixels::ZERO),
            ..self
        }
    }

    fn rows(&self, row: Pixels) -> usize {
        (self.height / row).ceil().max(0.) as usize + OVERSCAN + OVERSCAN_ABOVE
    }

    /// The first row to draw: the one under the top edge of the viewport — the head's
    /// band counts as in view, since the head is see-through on a glass window — and
    /// `OVERSCAN_ABOVE` more before it.
    fn first(&self, head: Pixels, row: Pixels) -> usize {
        let under_edge = ((self.top - head) / row).floor().max(0.) as usize;
        under_edge.saturating_sub(OVERSCAN_ABOVE)
    }
}

#[derive(Clone)]
struct ColumnResize {
    column: usize,
    origin: StdCell<Pixels>,
}

#[derive(Clone)]
struct ColumnMove {
    column: usize,
    origin: StdCell<Pixels>,
}

struct Sizing {
    column: usize,
    widths: Vec<Pixels>,
}

/// The context menu a table has open: the rows it was opened on, where, and the keys of those
/// rows when the source names them.
#[derive(Clone)]
struct OpenMenu {
    rows: Vec<usize>,
    at: Point<Pixels>,
    keys: Option<Vec<SharedString>>,
    /// Whether a key opened the menu, which then hangs from the row rather than the pointer.
    by_keys: bool,
}

impl OpenMenu {
    fn new<S: TableSource>(rows: Vec<usize>, at: Point<Pixels>, source: &S, cx: &App) -> Self {
        let keys = rows.iter().map(|row| source.row_key(*row, cx)).collect();
        Self {
            rows,
            at,
            keys,
            by_keys: false,
        }
    }

    /// The same menu over the rows that now hold its items, or `None` once one of them is gone
    /// or the source names no rows.
    fn kept<S: TableSource>(self, source: &S, cx: &App) -> Option<Self> {
        let keys = self.keys?;
        let wanted: HashSet<&SharedString> = keys.iter().collect();
        let mut found: HashMap<SharedString, usize> = HashMap::with_capacity(keys.len());
        for row in 0..source.rows(cx) {
            if let Some(key) = source.row_key(row, cx).filter(|key| wanted.contains(key)) {
                found.entry(key).or_insert(row);
            }
        }
        let rows = keys
            .iter()
            .map(|key| found.get(key).copied())
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            rows,
            at: self.at,
            keys: Some(keys),
            by_keys: self.by_keys,
        })
    }
}

pub struct TableState<S: TableSource> {
    delegate: TableDelegate<S>,
    viewport: Viewport,
    corners: Corners<Pixels>,
    /// The corners the head rounds while it sits against the top of the viewport.
    stuck: Corners<Pixels>,
    /// What a screen reader calls the table, given by the page that places it.
    name: Option<SharedString>,
    focus: FocusHandle,
    /// Whether the table held the focus when it was last drawn, to tell when the keyboard comes
    /// onto it.
    held: bool,
    /// The row, by its place in the source, the keyboard came onto while nothing was picked:
    /// ringed, and where the arrows and Enter start from, without being picked itself. It goes
    /// as the focus leaves or anything is picked, so passing through picks nothing.
    entry: Option<usize>,
    scroll: Option<ScrollHandle>,
    /// The scrolling region the table sits in, which a page key glides instead of cutting to.
    bar: Option<Entity<Scrollbar>>,
    context_menu: Option<OpenMenu>,
    /// Where the table was last drawn, which a menu the keyboard opens hangs its rows from.
    drawn_at: Rc<StdCell<Option<gpui::Bounds<Pixels>>>>,
    moving: Option<(usize, usize)>,
    /// The head the left button went down on. Only a release on that same head sorts, so a
    /// press elsewhere on the page that ends over the head leaves the order alone.
    pressed: Option<usize>,
    sizing: Option<Sizing>,
    column_menu: Option<Point<Pixels>>,
    /// The gap a dragged row would land in, counted in displayed rows.
    drop_gap: Option<usize>,
    /// A row of a wider selection pressed down, which picks it alone only once the press ends
    /// in a click, so a drag from it carries the whole selection.
    held_pick: Option<usize>,
    /// The source rows a selection drag carries, beside the pins it was handed, captured as it
    /// starts so a selection changed by a key mid-drag cannot make the drop move rows the drag
    /// does not hold. The pins tell this drag from a later one, or one this table did not start.
    drag_rows: Option<(Rc<[Pin]>, Vec<usize>)>,
    /// The row views drawn since the last sweep, by source row, with the turn each was drawn on.
    drawn_rows: HashMap<usize, (Entity<TableRow<S>>, u64)>,
    /// Counts the renders, so a row view knows whether the table drew it since the last one.
    turn: u64,
    /// Counts the table's notifies. Whatever its cells show and its rows cannot see notifies
    /// the table, so a row drawn under another generation is built again.
    generation: u64,
    /// The rows past the edge whose covers were all ready when last prefetched, so a render
    /// leaves out every row it already found ready under the same cache.
    prefetched: Rc<RefCell<Prefetched>>,
    /// Draws the table again for the hover light on its rows. See [`Pulse`].
    pulse: Entity<Pulse>,
    /// The head, which replays while only the scroll moved. See [`TableHead`].
    head: Entity<TableHead<S>>,
}

/// An empty view a table draws among its rows. Notifying it draws the table again, as the hover
/// light on its rows needs, without notifying the table, which would build every row again.
struct Pulse;

impl Render for Pulse {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// The head of a table drawn as a cached view of its own. While the head sticks to the top of
/// the viewport a scroll leaves it where it stands, so it replays instead of building every
/// column again. The table draws it without its cache whenever its look changed.
struct TableHead<S: TableSource> {
    table: WeakEntity<TableState<S>>,
    look: HeadLook,
}

/// Everything the head shows that can change while its table's generation stays, compared by
/// the table each frame.
#[derive(Clone, Default, PartialEq)]
struct HeadLook {
    generation: u64,
    head: Pixels,
    top: Corners<Pixels>,
    /// Each column's width and the width of its contents.
    widths: Vec<(Pixels, Pixels)>,
    /// The measured width of each column's title.
    titles: Vec<Pixels>,
    moving: Option<(usize, usize)>,
    frosted: bool,
}

impl<S: TableSource> Render for TableHead<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(table) = self.table.upgrade() else {
            return Empty.into_any_element();
        };
        let (head, top) = (self.look.head, self.look.top);
        table
            .update(cx, |table, cx| table.header(head, top, window, cx))
            .into_any_element()
    }
}

/// What the thumbnails prefetched past the drawn rows depend on. A row whose covers were all
/// ready under one of these finds them ready again under the same one.
#[derive(Clone, PartialEq)]
struct Upcoming {
    count: usize,
    row_height: Pixels,
    widths: Vec<Pixels>,
    revision: u64,
    generation: u64,
    epoch: u64,
}

/// The displayed rows a table found its covers ready for, and the cache they held under.
#[derive(Default)]
struct Prefetched {
    under: Option<Upcoming>,
    ready: HashSet<usize>,
}

/// One row of a table drawn as a cached view of its own, so a scroll moves the rows it drew
/// before instead of building them again. It builds its row from its table, which has it render
/// whenever what the row shows changed. The row paints its own ground, its
/// fill and rule, while its hover light is dark, so the ground moves with it. While the light is
/// on or fading the table paints the ground just before the view instead, so a fading hover
/// redraws the table alone.
pub struct TableRow<S: TableSource> {
    table: WeakEntity<TableState<S>>,
    look: RowLook,
    /// The hover light of the row, which the row hears and the table paints.
    glow: Entity<Glow>,
}

/// Everything a row shows that can change while its data stays, compared by its table each
/// frame to tell a row that only moved from one that has to be built again.
#[derive(Clone, PartialEq)]
struct RowLook {
    slot: usize,
    display: usize,
    row: usize,
    head: Pixels,
    row_height: Pixels,
    selected: bool,
    caret: bool,
    /// Whether the row wears the keyboard's ring, as the one the keyboard came onto.
    ringed: bool,
    playing: bool,
    tail: bool,
    /// The table's bottom corners, which round the last row.
    corners: (Pixels, Pixels),
    ruled: bool,
    marker: Option<Edge>,
    moves: RowMoves,
    /// Whether the row paints its own ground, which it does while its hover light is dark.
    grounded: bool,
    revision: u64,
    generation: u64,
    /// The inner width of each column, shared by every row of a frame.
    widths: Rc<[Pixels]>,
}

impl<S: TableSource> Render for TableRow<S> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(table) = self.table.upgrade() else {
            return Empty.into_any_element();
        };
        let look = self.look.clone();
        let glow = self.glow.clone();
        table.update(cx, |table, cx| table.row(&look, glow, cx))
    }
}

impl<S: TableSource> EventEmitter<TableEvent> for TableState<S> {}

impl<S: TableSource> Focusable for TableState<S> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl<S: TableSource> TableState<S> {
    pub fn new(delegate: TableDelegate<S>, cx: &mut Context<Self>) -> Self {
        cx.observe_self(|this, _| this.generation += 1).detach();
        let table = cx.entity().downgrade();
        Self {
            delegate,
            viewport: Viewport::default(),
            corners: Corners::default(),
            stuck: Corners::default(),
            name: None,
            // a stop for Tab on every page, entered on its picked row or the first in view
            focus: cx.focus_handle().tab_stop(true),
            held: false,
            entry: None,
            scroll: None,
            bar: None,
            context_menu: None,
            drawn_at: Rc::default(),
            moving: None,
            pressed: None,
            sizing: None,
            column_menu: None,
            drop_gap: None,
            held_pick: None,
            drag_rows: None,
            drawn_rows: HashMap::new(),
            turn: 0,
            generation: 0,
            prefetched: Rc::default(),
            pulse: cx.new(|_| Pulse),
            head: cx.new(|_| TableHead {
                table,
                look: HeadLook::default(),
            }),
        }
    }

    /// What a drag between rows does now. A sorted, searched or filtered table shows rows out
    /// of the source's order, so it moves nothing.
    fn row_moves(&self, cx: &App) -> RowMoves {
        let delegate = &self.delegate;
        let natural =
            delegate.sort.is_none() && delegate.query.is_empty() && !delegate.source.filtered(cx);
        match natural {
            true => delegate.source.row_moves(cx),
            false => RowMoves::Off,
        }
    }

    /// Hands a drag from source row `row` the selection it carries: every picked row with a pin
    /// when the press left a wider selection alone and the row is still part of it, and only
    /// the row otherwise.
    fn begin_drag(&mut self, row: usize, dragged: &DraggedPin, cx: &App) {
        let current = self
            .delegate
            .source
            .drag_pin(row, cx)
            .filter(|pin| pin.same(&dragged.pin));
        let group = self.held_pick.take() == Some(row)
            && current.is_some()
            && self.delegate.marked.len() > 1
            && self.delegate.holds(row);
        self.drag_rows = None;
        let pins: Rc<[Pin]> = match group {
            true => {
                let picked = self.delegate.picked();
                let pins = self.delegate.source.drag_pins(&picked, cx);
                match pins.len() {
                    0 | 1 => current.into_iter().collect(),
                    // only a selection whose every row travels can move within the table
                    count => {
                        let pins: Rc<[Pin]> = pins.into();
                        if count == picked.len() {
                            self.drag_rows = Some((pins.clone(), picked));
                        }
                        pins
                    }
                }
            }
            false => current.into_iter().collect(),
        };
        dragged.carry(pins);
    }

    /// The rows `dragged` carries when it is a selection drag this table started.
    fn carried_rows(&self, dragged: &DraggedPin) -> Option<&[usize]> {
        let (pins, rows) = self.drag_rows.as_ref()?;
        (dragged.is_group() && Rc::ptr_eq(pins, &dragged.pins())).then_some(rows.as_slice())
    }

    /// Picks source row `row` as a mouse press with `modifiers` does.
    fn press(
        &mut self,
        row: usize,
        display: usize,
        modifiers: Modifiers,
        clicks: usize,
        cx: &mut Context<Self>,
    ) {
        self.delegate.pick(
            row,
            modifiers.shift,
            modifiers.secondary(cx) && !modifiers.shift,
        );
        if clicks >= 2 {
            cx.emit(TableEvent::DoubleClicked(display));
        }
        cx.notify();
    }

    /// Marks the gap a row dragged over displayed row `target` would land in, leaving out the
    /// two gaps beside the dragged row, or one a picked run already sits in. A selection this
    /// table cannot move is offered no gap.
    fn hover_gap(
        &mut self,
        event: &DragMoveEvent<DraggedPin>,
        target: usize,
        cx: &mut Context<Self>,
    ) {
        // Rows touch, so only the one under the pointer answers.
        if !event.bounds.contains(&event.event.position) {
            return;
        }
        let dragged = event.drag(cx);
        let Some(held) = dragged.spot(ROWS) else {
            return;
        };
        let picked = match dragged.is_group() {
            true => match self.carried_rows(dragged) {
                Some(rows) => {
                    let mut rows = rows.to_vec();
                    rows.sort_unstable();
                    Some(rows)
                }
                None => return,
            },
            false => None,
        };
        let gap = drop_gap(event.bounds, event.event.position, target).filter(|gap| {
            match &picked {
                // picked rows that sit apart still move at the gaps between them
                Some(rows) => !picked_gap_sits(rows, *gap),
                None => *gap != held.index && *gap != held.index + 1,
            }
        });
        if self.drop_gap != gap {
            self.drop_gap = gap;
            cx.notify();
        }
    }

    /// Answers a pin dropped on displayed row `target`. Only a row of this table counts, known
    /// by the pin it carries still being the one its row gives, and a selection moves only the
    /// rows the drag captured as it started, while each of them still gives the pin it carries.
    fn land(&mut self, dragged: &DraggedPin, target: usize, cx: &mut Context<Self>) {
        let gap = self.drop_gap.take();
        let rows = self.carried_rows(dragged).map(<[usize]>::to_vec);
        self.drag_rows = None;
        cx.notify();
        let Some(held) = dragged.spot(ROWS) else {
            return;
        };
        let ours = self
            .delegate
            .source
            .pin(held.index, cx)
            .is_some_and(|pin| pin.same(&dragged.pin));
        if !ours {
            return;
        }
        match (self.row_moves(cx), gap) {
            (RowMoves::On, Some(gap)) if dragged.is_group() => {
                // the rows may have changed under the drag, so a snapshot whose rows no longer
                // give the pins it carries moves nothing
                let carries = dragged.pins();
                let Some(rows) = rows else {
                    return;
                };
                let sound = rows.len() > 1
                    && rows.len() == carries.len()
                    && rows.iter().zip(carries.iter()).all(|(&row, pin)| {
                        self.delegate
                            .source
                            .pin(row, cx)
                            .is_some_and(|held| held.same(pin))
                    });
                if sound {
                    cx.emit(TableEvent::MovedMany { rows, gap });
                }
            }
            (RowMoves::On, Some(gap)) => {
                let from = held.index;
                let to = match gap > from {
                    true => gap - 1,
                    false => gap,
                };
                if to != from && to < self.delegate.row_count() {
                    cx.emit(TableEvent::Moved { from, to });
                }
            }
            (RowMoves::Refused, _) if target != held.index => cx.emit(TableEvent::MoveRefused),
            _ => {}
        }
    }

    /// Hands the table the scrolling region it sits in, so a keyboard walk brings the row it
    /// reaches into view and a page key glides there.
    pub fn follow(mut self, bar: &Entity<Scrollbar>, cx: &App) -> Self {
        self.scroll = Some(bar.read(cx).scroll().clone());
        self.bar = Some(bar.clone());
        self
    }

    /// Brings the row a keyboard walk would start from into view, for a table the focus has
    /// just come back to from what follows it: the picked row or a playing one in view, and
    /// failing those the last row, the one nearest where the focus was.
    pub fn show_caret(&self, window: &mut Window, cx: &mut App) {
        let count = self.delegate.row_count();
        if count == 0 {
            return;
        }
        let display = self.caret(Pixels::ZERO, window, cx).unwrap_or(count - 1);
        self.reveal(display, true, window, cx);
    }

    pub fn set_viewport(&mut self, viewport: Viewport) {
        self.viewport = viewport;
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.step(1, window, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, window, cx);
    }

    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        self.page(1, window, cx);
    }

    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.page(-1, window, cx);
    }

    fn select_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.end(false, window, cx);
    }

    fn select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.end(true, window, cx);
    }

    fn select_all_rows(&mut self, _: &SelectAllRows, _: &mut Window, cx: &mut Context<Self>) {
        if self.delegate.pick_every() {
            cx.notify();
        }
    }

    /// Answers the platform's own select-all, which the Edit menu sends to whatever holds the
    /// focus. Only the table itself standing focused counts: a text field of its own answers
    /// first and the action carries on up to here, where its rows are not what was meant.
    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus.is_focused(window) && self.delegate.pick_every() {
            cx.notify();
        }
    }

    /// Opens the context menu of the row the keyboard is on, or of every picked row when it is
    /// one of them, hanging from that row rather than from the pointer. The menu hands the
    /// keyboard back to the table when it closes.
    fn show_context_menu(
        &mut self,
        _: &ShowContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(display) = self.caret(Pixels::ZERO, window, cx) else {
            return;
        };
        let Some(at) = self.row_foot(display, window, cx) else {
            return;
        };
        let row = self.delegate.row(display);
        if !self.delegate.holds(row) {
            self.delegate.pick(row, false, false);
        }
        let rows = self.delegate.picked();
        let visible = self.delegate.visible();
        if self
            .delegate
            .source
            .context_menu(&rows, &visible, cx)
            .is_none()
        {
            return;
        }
        self.delegate.source.context_menu_will_open(&rows, cx);
        self.column_menu = None;
        let mut open = OpenMenu::new(rows, at, &self.delegate.source, cx);
        open.by_keys = true;
        self.context_menu = Some(open);
        cx.notify();
    }

    /// The window point at the bottom left of displayed row `display`, a little in from the
    /// table's edge, as the table was last drawn.
    fn row_foot(&self, display: usize, window: &Window, cx: &App) -> Option<Point<Pixels>> {
        let bounds = self.drawn_at.get()?;
        let metrics = cx.theme().metrics;
        let row = snapped(self.delegate.row_height(metrics), window);
        let head = snapped(metrics.header, window);
        let slot = self.delegate.slot_of(display) as f32;
        Some(point(
            bounds.left() + snapped(metrics.pad, window),
            bounds.top() + head + row * (slot + 1.),
        ))
    }

    fn deselect(&mut self, _: &Deselect, _: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.entry.take().is_some() {
            cx.notify();
        }
        if self.delegate.selected.is_none() && self.delegate.marked.is_empty() {
            return;
        }
        self.delegate.clear_selection();
        cx.notify();
    }

    fn activate(&mut self, _: &Activate, _: &mut Window, cx: &mut Context<Self>) {
        // Enter on the row the keyboard came onto picks it and opens it, as it would once picked
        if self.delegate.selected.is_none()
            && let Some(row) = self.entry.take()
        {
            self.delegate.pick(row, false, false);
            cx.notify();
        }
        self.fire_activate(cx);
    }

    fn remove(&mut self, _: &Remove, _: &mut Window, cx: &mut Context<Self>) {
        self.fire_remove(cx);
    }

    fn move_row_up(&mut self, _: &MoveRowUp, window: &mut Window, cx: &mut Context<Self>) {
        self.shift_row(-1, window, cx);
    }

    fn move_row_down(&mut self, _: &MoveRowDown, window: &mut Window, cx: &mut Context<Self>) {
        self.shift_row(1, window, cx);
    }

    /// Moves the one picked row a place up or down, the way a drag would, for the keyboard and
    /// the context menu. Only the view knows whether the move started, so it moves the pick.
    fn shift_row(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let moves = self.row_moves(cx);
        if moves == RowMoves::Off || self.delegate.picked().len() != 1 {
            return;
        }
        let Some(from) = self.delegate.selected else {
            return;
        };
        if moves == RowMoves::Refused {
            cx.emit(TableEvent::MoveRefused);
            return;
        }
        let Some(to) = from
            .checked_add_signed(delta)
            .filter(|to| *to < self.delegate.row_count())
        else {
            return;
        };
        cx.emit(TableEvent::Moved { from, to });
        self.reveal(to, false, window, cx);
    }

    fn fire_activate(&mut self, cx: &mut Context<Self>) {
        if self.delegate.picked().len() != 1 {
            return;
        }
        let Some(row) = self.delegate.selected else {
            return;
        };
        let Some(display) = self.delegate.display_of(row) else {
            return;
        };
        cx.emit(TableEvent::Activated(display));
    }

    fn fire_remove(&mut self, cx: &mut Context<Self>) {
        if self.delegate.picked().is_empty() {
            return;
        }
        cx.emit(TableEvent::Removed);
    }

    fn step(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.delegate.row_count();
        if count == 0 {
            return;
        }

        let display = match self.caret(Pixels::ZERO, window, cx) {
            Some(current) => current.saturating_add_signed(delta).min(count - 1),
            None if delta < 0 => count - 1,
            None => 0,
        };

        self.walk(display, false, window, cx);
    }

    /// Walks the pick a screenful of rows at a time, for the page keys. The rows glide past
    /// rather than being cut to, since the whole view changes at once.
    fn page(&mut self, pages: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.delegate.row_count();
        if count == 0 {
            return;
        }

        let ahead = self.ahead(true, cx);
        let reach = pages.saturating_mul(self.page_rows(ahead, window, cx) as isize);
        // Nothing picked and nothing playing: the page starts at the edge of what the reader is
        // looking at, so the first press walks a screen from there rather than landing on a
        // row they can already see.
        let from = self
            .caret(ahead, window, cx)
            .or_else(|| self.edge(pages, ahead, window, cx));
        let display = match from {
            Some(current) => current.saturating_add_signed(reach).min(count - 1),
            None if pages < 0 => count - 1,
            None => 0,
        };

        self.walk(display, true, window, cx);
    }

    /// Walks the pick to one end of the list, for the home and end keys. The trip glides, long
    /// as it may be, so the rows the list holds are still read on the way past.
    fn end(&mut self, last: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.delegate.row_count();
        if count == 0 {
            return;
        }

        let display = match last {
            true => count - 1,
            false => 0,
        };

        self.walk(display, true, window, cx);
    }

    /// The displayed row a keyboard walk starts from: the one picked, or, while nothing is
    /// picked, the row the keyboard came onto, or else the row that is playing, since that row
    /// already stands marked and a walk from
    /// anywhere else reads as a jump. Only a playing row in view counts, both because a walk
    /// from one the reader cannot see is a jump of its own, and because asking every row of a
    /// long list what it plays costs as much as drawing one.
    fn caret(&self, ahead: Pixels, window: &Window, cx: &App) -> Option<usize> {
        if let Some(display) = self
            .delegate
            .selected
            .and_then(|row| self.delegate.display_of(row))
        {
            return Some(display);
        }
        if let Some(display) = self.entry.and_then(|row| self.delegate.display_of(row)) {
            return Some(display);
        }

        self.in_view(ahead, window, cx)?
            .find_map(|slot| match self.delegate.at_slot(slot) {
                Slot::Row(display) => self
                    .delegate
                    .source
                    .playing(self.delegate.row(display), cx)
                    .then_some(display),
                Slot::Heading(_) => None,
            })
    }

    /// Rings a row for the keyboard as Tab comes onto a table with none picked: the one playing
    /// in view, or else the first row in view, so the arrows and Enter start from what the
    /// reader can see. The row is not picked: only a key that walks or opens picks, so Tab on
    /// through the table leaves the pick as it was. A table the pointer focused rings nothing,
    /// and the ring goes once the focus leaves or anything is picked.
    fn enter(&mut self, window: &Window, cx: &App) {
        let focused = self.focus.is_focused(window);
        let came = focused && !self.held;
        self.held = focused;
        if !focused || self.delegate.selected.is_some() {
            self.entry = None;
        }
        if !came || !window.last_input_was_keyboard() || self.delegate.selected.is_some() {
            return;
        }
        self.entry = self
            .caret(Pixels::ZERO, window, cx)
            .or_else(|| self.edge(1, Pixels::ZERO, window, cx))
            .map(|display| self.delegate.row(display));
    }

    /// How many rows a page key walks: the rows seen through the viewport, less one kept as the
    /// landmark the reader carries over, and never fewer than one.
    fn page_rows(&self, ahead: Pixels, window: &Window, cx: &App) -> usize {
        let metrics = cx.theme().metrics;
        let row = snapped(self.delegate.row_height(metrics), window);
        let seen = self.seen(snapped(metrics.header, window), ahead);
        let band = seen.end - seen.start;

        ((band / row).floor() as usize).saturating_sub(1).max(1)
    }

    /// The displayed row at the near edge of what is on screen: the first row fully in view
    /// walking down, the last one walking up, and none while no row is in view at all.
    fn edge(&self, pages: isize, ahead: Pixels, window: &Window, cx: &App) -> Option<usize> {
        let mut slots = self.in_view(ahead, window, cx)?;
        let found = |slot| match self.delegate.at_slot(slot) {
            Slot::Row(display) => Some(display),
            Slot::Heading(_) => None,
        };

        match pages < 0 {
            true => slots.rev().find_map(found),
            false => slots.find_map(found),
        }
    }

    /// The slots standing in view: the first row fully under the head through the last one fully
    /// clear of the covered band, headings among them, and none while no row is in view at all.
    fn in_view(&self, ahead: Pixels, window: &Window, cx: &App) -> Option<RangeInclusive<usize>> {
        let metrics = cx.theme().metrics;
        let row = snapped(self.delegate.row_height(metrics), window);
        let head = snapped(metrics.header, window);
        let seen = self.seen(head, ahead);
        if seen.end <= seen.start {
            return None;
        }

        let first = ((seen.start - head) / row).ceil().max(0.) as usize;
        let last = (((seen.end - head) / row).floor() as usize)
            .min(self.delegate.slots())
            .checked_sub(1)?;

        (first <= last).then_some(first..=last)
    }

    /// The stretch of the table's own content the rows are seen through: from under the head
    /// down to the chrome the viewport's bottom is covered by. `ahead` carries the viewport
    /// along by as far as a glide under way still has to travel, which the measurement it was
    /// taken from has yet to follow.
    fn seen(&self, head: Pixels, ahead: Pixels) -> Range<Pixels> {
        // Only one of the two can stand: the table has either reached the top edge, leaving
        // `top` of its rows above it, or the page above it still takes `lead` of the viewport.
        let reach = self.viewport.top - self.viewport.lead + ahead;
        let under_head = reach.max(Pixels::ZERO) + head;

        under_head..(reach + self.viewport.height - self.viewport.covered)
    }

    /// How far a glide under way still has to travel. A walk that will glide counts from where
    /// the scroll is headed rather than where it stands, so a page key pressed again mid-flight
    /// carries on from the page it was already going to.
    fn ahead(&self, glided: bool, cx: &App) -> Pixels {
        let Some((bar, scroll)) = self
            .bar
            .as_ref()
            .zip(self.scroll.as_ref())
            .filter(|_| glided)
        else {
            return Pixels::ZERO;
        };

        scroll.offset().y - bar.read(cx).goal()
    }

    /// Picks displayed row `display` and brings it into view, as a keyboard walk does. `shift`
    /// held extends the pick, the way a shift-click would.
    fn walk(&mut self, display: usize, glided: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.entry = None;
        self.delegate
            .pick(self.delegate.row(display), window.modifiers().shift, false);
        self.reveal(display, glided, window, cx);
        cx.notify();
    }

    /// Brings displayed row `display` into view, moving the region as little as that takes.
    fn reveal(&self, display: usize, glided: bool, window: &mut Window, cx: &mut App) {
        let Some(scroll) = &self.scroll else {
            return;
        };

        let metrics = cx.theme().metrics;
        let row = snapped(self.delegate.row_height(metrics), window);
        let head = snapped(metrics.header, window);
        let top = head + row * self.delegate.slot_of(display) as f32;
        let ahead = self.ahead(glided, cx);
        let seen = self.seen(head, ahead);

        let delta = if top < seen.start {
            top - seen.start
        } else if top + row > seen.end {
            top + row - seen.end
        } else {
            return;
        };

        let offset = scroll.offset();
        // Where the scroll is headed, which is where it stands unless a glide is under way.
        let at = offset.y - ahead;
        match self.bar.as_ref().filter(|_| glided) {
            Some(bar) => bar.update(cx, |bar, _| bar.aim(at - delta, window)),
            None => scroll.set_offset(point(offset.x, at - delta)),
        }
    }

    /// Scrolls the selected row back into view once after a search was cleared. The owner
    /// measured the viewport and the scrollbar synced its glide before this render, so both
    /// follow the jump by hand or the rows draw from the old spot and the next wheel tick
    /// snaps back to it.
    fn reveal_after_clear(&mut self, window: &mut Window, cx: &mut App) {
        let Some(scroll) = self.scroll.clone() else {
            return;
        };
        if !std::mem::take(&mut self.delegate.pending_reveal) {
            return;
        }
        let Some(display) = self
            .delegate
            .selected
            .and_then(|row| self.delegate.display_of(row))
        else {
            return;
        };
        let before = scroll.offset().y;
        self.reveal(display, false, window, cx);
        let reach = self.viewport.top - self.viewport.lead + before - scroll.offset().y;
        self.viewport.top = reach.max(Pixels::ZERO);
        self.viewport.lead = (-reach).max(Pixels::ZERO);
        if let Some(bar) = &self.bar {
            bar.read(cx).sync();
        }
        // The page around the table placed its own chrome, a pinned header among it, from the
        // scroll before the jump, so it draws again from where the jump landed.
        if scroll.offset().y != before {
            window.request_animation_frame();
        }
    }

    fn height(&self, head: Pixels, row: Pixels, count: usize) -> Pixels {
        head + row * count as f32
    }

    /// How many skeleton rows stand in for a source still loading its first rows, and zero
    /// once it has rows or asks for none.
    fn placeholders(&self, row: Pixels, cx: &App) -> usize {
        if self.delegate.row_count() > 0 {
            return 0;
        }
        match self.delegate.source.pending(cx) {
            None => 0,
            Some(Pending::Rows(count)) => count,
            Some(Pending::Screen) => (self.viewport.height / row).ceil().max(0.) as usize,
        }
    }

    /// The skeleton rows in the virtualised window, one bar per column, laid out like the
    /// rows that will replace them.
    fn skeletons(
        &self,
        head: Pixels,
        row_height: Pixels,
        count: usize,
        cx: &App,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let first = self.viewport.first(head, row_height);
        let last = (first + self.viewport.rows(row_height)).min(count);
        let bar = theme.metrics.table_row * SKELETON_BAR;
        let text = theme.text(Text::Body) * SKELETON_TEXT;

        (first..last)
            .map(|display| {
                div()
                    .id(("skeleton", display))
                    .absolute()
                    .top(head + row_height * display as f32)
                    .left_0()
                    .w_full()
                    .h(row_height)
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.table_row_border)
                    .children(
                        self.delegate
                            .columns
                            .iter()
                            .enumerate()
                            .map(|(ix, column)| {
                                let inner = self.delegate.inner_width(ix);
                                let reach = inner.min(text)
                                    * SKELETON_REACH[(display + ix) % SKELETON_REACH.len()];
                                let skeleton = match (column.spec.width, column.carries) {
                                    (Width::Thumb, _) => Skeleton::new()
                                        .size(theme.metrics.table_thumb)
                                        .into_any_element(),
                                    (_, Some(_)) => stacked_skeleton(reach, cx),
                                    _ => Skeleton::new().w(reach).h(bar).into_any_element(),
                                };
                                div()
                                    .w(inner + PADDING * 2.)
                                    .flex_none()
                                    .h_full()
                                    .px(PADDING)
                                    .flex()
                                    .items_center()
                                    .map(|this| match column.spec.align {
                                        TextAlign::Right => this.justify_end(),
                                        TextAlign::Center => this.justify_center(),
                                        _ => this,
                                    })
                                    .child(skeleton)
                            }),
                    )
                    .into_any_element()
            })
            .collect()
    }

    pub fn delegate(&self) -> &TableDelegate<S> {
        &self.delegate
    }

    pub fn delegate_mut(&mut self) -> &mut TableDelegate<S> {
        &mut self.delegate
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// Reads the rows again after the source changed. An open context menu follows its items
    /// to their new rows, and closes when the source names no rows or one of the items left.
    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.delegate.rebuild(cx);
        self.context_menu = self
            .context_menu
            .take()
            .and_then(|open| open.kept(&self.delegate.source, cx));
        cx.notify();
    }

    fn toggle_sort(&mut self, col_ix: usize, cx: &mut Context<Self>) {
        let Some(column) = self.delegate.columns.get(col_ix) else {
            return;
        };
        if !column.spec.sortable {
            return;
        }

        let key = column.spec.key;
        self.delegate.cycle(key, cx);
        cx.emit(TableEvent::SortChanged);
        cx.notify();
    }

    fn resize(&mut self, resize: &ColumnResize, to: Pixels, cx: &mut Context<Self>) {
        let start = match &self.sizing {
            Some(sizing) if sizing.column == resize.column => sizing.widths.clone(),
            _ => {
                let widths: Vec<Pixels> = self.delegate.columns.iter().map(|it| it.width).collect();
                self.sizing = Some(Sizing {
                    column: resize.column,
                    widths: widths.clone(),
                });
                widths
            }
        };
        if start.len() != self.delegate.columns.len() {
            return;
        }

        let anchor: Vec<Resolved<S::Field>> = self
            .delegate
            .columns
            .iter()
            .zip(&start)
            .map(|(column, width)| Resolved {
                spec: column.spec,
                width: *width,
                floor: column.floor,
                carries: column.carries,
            })
            .collect();
        let Some(widths) = stretch(&anchor, resize.column, to - resize.origin.get()) else {
            return;
        };

        let mut layout = self.delegate.layout.clone();
        layout.widths.extend(widths);
        self.delegate.set_layout(layout, cx);
        cx.emit(TableEvent::LayoutChanged);
        cx.notify();
    }

    fn move_column(&mut self, moved: &ColumnMove, to: Pixels, cx: &mut Context<Self>) {
        let target = shifted(
            &self.delegate.columns,
            moved.column,
            to - moved.origin.get(),
        );
        if self.moving == Some((moved.column, target)) {
            return;
        }
        self.moving = Some((moved.column, target));
        cx.notify();
    }

    fn toggle_column(&mut self, key: &str, cx: &mut Context<Self>) {
        let columns = self.delegate.source.columns();
        let Some(spec) = columns.iter().find(|spec| spec.key == key) else {
            return;
        };
        let mut layout = self.delegate.layout.clone();
        layout.toggle(spec, cx.theme().metrics.stacks);
        self.delegate.set_layout(layout, cx);
        cx.emit(TableEvent::LayoutChanged);
        cx.notify();
    }

    fn column_menu(&self, at: Point<Pixels>, cx: &mut Context<Self>) -> Popup {
        let items: Vec<MenuItem> = self
            .delegate
            .choices(cx)
            .into_iter()
            .map(|toggle| {
                let key = toggle.key;
                MenuItem::new(key, toggle.label)
                    .selected(toggle.visible)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_column(key, cx)))
            })
            .collect();

        Popup::new(at, Menu::new("table-columns").items(items))
            .sticky()
            .on_close(cx.listener(|this, _, _, cx| {
                this.column_menu = None;
                cx.notify();
            }))
    }

    fn finish_column_drag(&mut self, cx: &mut Context<Self>) {
        self.sizing = None;
        self.pressed = None;
        let Some((from, to)) = self.moving.take() else {
            return;
        };
        if from == to {
            cx.notify();
            return;
        }

        let mut layout = self.delegate.layout.clone();
        layout.order = reordered(&self.delegate.columns, from, to);
        self.delegate.set_layout(layout, cx);
        cx.emit(TableEvent::LayoutChanged);
        cx.notify();
    }

    fn header(
        &self,
        head: Pixels,
        top: Corners<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = *cx.theme();
        let table = cx.entity().downgrade();
        let last = self.delegate.columns.len().saturating_sub(1);
        let heads: Vec<_> = self
            .delegate
            .columns
            .iter()
            .enumerate()
            .map(|(ix, column)| {
                let sortable = column.spec.sortable;
                let room = match sortable {
                    true => SORT_ROOM,
                    false => Pixels::ZERO,
                };
                let inner = self.delegate.inner_width(ix);
                let head = self
                    .delegate
                    .source
                    .columns()
                    .iter()
                    .position(|spec| std::ptr::eq(spec, column.spec))
                    .and_then(|at| self.delegate.heads.get(at).copied())
                    .unwrap_or_default();
                (
                    ix,
                    column.width,
                    inner,
                    arrow_at(column.spec.align, column.width, inner, room, head),
                    centred_shift(column.width, inner, head),
                    column.spec.align,
                    column.spec.label(),
                    column.spec.icon,
                    sortable,
                    self.delegate.direction(column.spec.field),
                    !column.spec.anchored,
                )
            })
            .collect();
        let marker = self.moving.and_then(|(from, to)| {
            let column = self.delegate.columns.get(to)?;
            (from != to).then(|| match to > from {
                true => self.delegate.offset(to) + column.width,
                false => self.delegate.offset(to),
            })
        });
        let handles: Vec<(usize, Pixels)> = self
            .delegate
            .columns
            .iter()
            .enumerate()
            .take(last)
            .filter(|(_, column)| !column.spec.anchored)
            .map(|(ix, _)| (ix, self.delegate.offset(ix + 1)))
            .collect();

        div()
            // The column headers sit in the table beside its rows, so the head is a row of its
            // own that keeps them from announcing the table's row count.
            .id("table-head")
            .role(gpui::accesskit::Role::Row)
            .aria_label(t!("table-columns"))
            .outside_set()
            .relative()
            .flex()
            .flex_none()
            .w_full()
            .h(head)
            .when_else(
                blurring(cx),
                |this| this.pinned_glass(cx),
                |this| this.bg(theme.table_head),
            )
            .rounded_tl(top.top_left)
            .rounded_tr(top.top_right)
            .border_b_1()
            .border_color(theme.table_row_border)
            .text_color(theme.table_head_foreground)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if this.delegate.choices(cx).is_empty() {
                        return;
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                    this.context_menu = None;
                    this.column_menu = Some(event.position);
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.finish_column_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.finish_column_drag(cx)),
            )
            .children(heads.into_iter().map(
                |(
                    ix,
                    width,
                    inner,
                    arrow,
                    shift,
                    align,
                    header,
                    icon,
                    sortable,
                    direction,
                    movable,
                )| {
                    let dragged = self.moving.is_some_and(|(from, _)| from == ix);
                    div()
                        .id(("head", ix))
                        .group(HEAD_GROUP)
                        .role(gpui::accesskit::Role::ColumnHeader)
                        .aria_label(header.clone())
                        .when_some(direction, |this, direction| {
                            this.aria_description(match direction {
                                Sort::Ascending => t!("table-sorted-ascending"),
                                Sort::Descending => t!("table-sorted-descending"),
                            })
                        })
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .w(width)
                        .h_full()
                        .px(PADDING)
                        .overflow_hidden()
                        .when(dragged, |this| this.bg(theme.table_active))
                        .when(sortable, |this| {
                            this.cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _, _| {
                                        this.pressed = Some(ix);
                                    }),
                                )
                                .glow_text(
                                    theme.table_head_foreground,
                                    theme.foreground,
                                    window,
                                    cx,
                                )
                                .on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                                        if this.pressed.take() != Some(ix)
                                            || this.moving.is_some()
                                            || this.sizing.is_some()
                                        {
                                            return;
                                        }
                                        this.toggle_sort(ix, cx);
                                    }),
                                )
                                // the header sorts on mouse up rather than on click, so it
                                // offers screen readers no click action unless it adds one
                                .on_a11y_action(gpui::accesskit::Action::Click, {
                                    let table = table.clone();
                                    move |_, _, cx| {
                                        table.update(cx, |this, cx| this.toggle_sort(ix, cx)).ok();
                                    }
                                })
                        })
                        .when(movable, |this| {
                            this.on_drag_move(cx.listener(
                                move |this, event: &DragMoveEvent<ColumnMove>, _, cx| {
                                    let moved = event.drag(cx).clone();
                                    if moved.column != ix {
                                        return;
                                    }
                                    this.move_column(&moved, event.event.position.x, cx);
                                },
                            ))
                            .on_drag(
                                ColumnMove {
                                    column: ix,
                                    origin: StdCell::new(Pixels::ZERO),
                                },
                                |moved, _, window, cx| {
                                    moved.origin.set(window.mouse_position().x);
                                    cx.new(|_| Empty)
                                },
                            )
                        })
                        .child(match icon {
                            Some(icon) => frame(inner, align)
                                .map(|this| reserve(this, align, sortable, shift))
                                .flex()
                                .map(|this| match align {
                                    TextAlign::Right => this.justify_end(),
                                    TextAlign::Center => this.justify_center(),
                                    _ => this,
                                })
                                .child(
                                    svg()
                                        .path(icons::path(icon))
                                        .size(theme.text(Text::Body))
                                        .flex_none()
                                        .text_color(theme.table_head_foreground),
                                ),
                            None => frame(inner, align)
                                .map(|this| reserve(this, align, sortable, shift))
                                .child(header),
                        })
                        .when(sortable, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left(arrow)
                                    .flex()
                                    .items_center()
                                    .child(
                                        svg()
                                            .path(icons::path(sort_icon(direction)))
                                            .size(SORT_ARROW)
                                            .flex_none()
                                            .text_color(match direction {
                                                Some(_) => theme.foreground,
                                                None => theme.table_head_foreground,
                                            })
                                            .when(direction.is_none(), |this| {
                                                this.invisible().group_hover(HEAD_GROUP, |style| {
                                                    style.visible()
                                                })
                                            }),
                                    ),
                            )
                        })
                },
            ))
            .children(
                handles
                    .into_iter()
                    .map(|(ix, edge)| resize_handle(ix, edge, cx)),
            )
            .when_some(marker, |this, marker| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(marker - px(1.))
                        .w(px(2.))
                        .bg(theme.foreground),
                )
            })
    }

    /// The head through its [`TableHead`], drawn without its cache on the frame its look
    /// changed.
    fn head_view(
        &self,
        head: Pixels,
        top: Corners<Pixels>,
        frosted: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let look = HeadLook {
            generation: self.generation,
            head,
            top,
            widths: (0..self.delegate.columns.len())
                .map(|ix| {
                    (
                        self.delegate.columns[ix].width,
                        self.delegate.inner_width(ix),
                    )
                })
                .collect(),
            titles: self.delegate.heads.clone(),
            moving: self.moving,
            frosted,
        };
        let changed = self.head.update(cx, |view, _| {
            let changed = view.look != look;
            view.look = look;
            changed
        });
        match changed {
            true => self.head.clone().into_any_element(),
            // The head scrolls with the page until it pins to the top, and replays moved there.
            false => self
                .head
                .clone()
                .cached(StyleRefinement::default().w_full().h(head))
                .movable()
                .into_any_element(),
        }
    }

    /// The rows and headings on screen, each row through a [`TableRow`] that replays moved
    /// while its look holds and renders when it changed.
    fn rows(
        &mut self,
        head: Pixels,
        row_height: Pixels,
        playing: Playing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let count = self.delegate.order.len();
        let first = self.viewport.first(head, row_height);
        let last = (first + self.viewport.rows(row_height)).min(self.delegate.slots());
        let bottom = self.corners.bottom_left.max(self.corners.bottom_right);
        // Focus stays on the table while the arrow keys walk its rows, so the row they reached
        // claims the focus a screen reader reports, as does the row the keyboard came onto
        let caret = self.delegate.selected.or(self.entry);
        // that row wears the keyboard's ring until a key picks it
        let ringed = self
            .entry
            .filter(|_| self.focus.is_focused(window) && window.last_input_was_keyboard());
        let moves = self.row_moves(cx);
        let gap = self
            .drop_gap
            .filter(|_| moves == RowMoves::On && cx.has_active_drag());
        let revision = self.delegate.revision();
        let generation = self.generation;
        let widths: Rc<[Pixels]> = (0..self.delegate.columns.len())
            .map(|ix| self.delegate.inner_width(ix))
            .collect();
        let turn = self.turn;
        let table = cx.entity().downgrade();
        let plain = crate::prefetching();
        let mut fading = false;

        let mut rows = Vec::with_capacity(last.saturating_sub(first) + 1);
        // The rows of each section sit in a group of their own that carries the table's row
        // count, and the headings between them sit outside every group, so only rows read it.
        let mut run = Vec::new();
        let mut run_from = first;
        for slot in first..last {
            let display = match self.delegate.at_slot(slot) {
                Slot::Row(display) => display,
                Slot::Heading(ix) => {
                    let place = RunPlace::new(run_from..slot, head, row_height);
                    rows.extend(self.row_group(ix, place, mem::take(&mut run)));
                    rows.push(self.heading(ix, slot, head, row_height, cx));
                    run_from = slot + 1;
                    continue;
                }
            };
            let row = self.delegate.row(display);
            let tail = display + 1 == count;
            let selected = self.delegate.marked.contains(&row);
            // A row back on screen or new to the table starts with its light off.
            let grounded = selected
                || self.drawn_rows.get(&row).is_none_or(|(view, drawn)| {
                    *drawn == turn || view.read(cx).glow.read(cx).dark()
                });
            let look = RowLook {
                slot,
                display,
                row,
                head,
                row_height,
                selected,
                caret: caret == Some(row),
                ringed: ringed == Some(row),
                playing: playing.has(row, &self.delegate.source, cx),
                tail,
                corners: (self.corners.bottom_left, self.corners.bottom_right),
                ruled: !tail || bottom == Pixels::ZERO,
                marker: match gap {
                    Some(gap) if gap == display => Some(Edge::Above),
                    Some(gap) if gap == display + 1 && tail => Some(Edge::Below),
                    _ => None,
                },
                moves,
                grounded,
                revision,
                generation,
                widths: widths.clone(),
            };
            let place = StyleRefinement::default()
                .absolute()
                .top(head + row_height * slot as f32)
                .left_0()
                .w_full()
                .h(row_height);
            let (view, changed) = match self.drawn_rows.get_mut(&row) {
                Some((view, drawn)) if *drawn != turn => {
                    *drawn = turn;
                    let changed = view.read(cx).look != look;
                    if changed {
                        view.update(cx, |view, _| view.look = look);
                    }
                    (view.clone(), changed)
                }
                _ => {
                    let view = cx.new(|cx| TableRow {
                        table: table.clone(),
                        look,
                        glow: cx.new(|_| Glow::default()),
                    });
                    self.drawn_rows.insert(row, (view.clone(), turn));
                    (view, false)
                }
            };
            let ground = match grounded {
                true => None,
                false => {
                    let (ground, fades) = Self::ground(&view, place.clone(), cx);
                    fading |= fades;
                    Some(ground)
                }
            };
            let row = match plain || changed {
                true => {
                    let mut wrapper = div();
                    *wrapper.style() = place;
                    wrapper.child(view).into_any_element()
                }
                false => view.cached(place).movable().into_any_element(),
            };
            run.extend(ground);
            run.push(row);
        }
        let section = self.delegate.section_at(last.saturating_sub(1));
        let place = RunPlace::new(run_from..last, head, row_height);
        rows.extend(self.row_group(section, place, run));
        rows.extend(
            self.upcoming(
                self.delegate.display_at(first)..self.delegate.display_at(last),
                row_height,
                cx,
            )
            .map(IntoElement::into_any_element),
        );
        self.drawn_rows.retain(|_, (_, drawn)| *drawn == turn);
        self.turn += 1;
        if fading {
            let pulse = self.pulse.clone();
            window.on_next_frame(move |_, cx| pulse.update(cx, |_, cx| cx.notify()));
        }
        rows
    }

    /// The rows of section `section` drawn this frame, as a group that tells each row how many
    /// the table holds. The group covers only the slots of its own rows, at `place`, since a
    /// screen reader pointing at the table asks the later groups first and a group's own bounds
    /// answer once its rows miss: one reaching over another section would take its points. The
    /// rows inside keep the places the table gives them. None when the section has no row on
    /// screen.
    fn row_group(
        &self,
        section: usize,
        place: RunPlace,
        rows: Vec<AnyElement>,
    ) -> Option<AnyElement> {
        if rows.is_empty() {
            return None;
        }
        let group = div()
            .id(("table-rows", section))
            .role(gpui::accesskit::Role::RowGroup)
            .set_size(self.delegate.row_count())
            .absolute()
            .top(place.top)
            .left_0()
            .right_0()
            .h(place.height)
            .child(
                div()
                    .absolute()
                    .top(-place.top)
                    .left_0()
                    .right_0()
                    .h(place.top + place.height)
                    .children(rows),
            );
        Some(group.into_any_element())
    }

    /// What the row `view` stands on at `place`: its fill, the light the pointer leaves on it,
    /// its rule and the rounded corners of the last row, and whether the light is still fading.
    /// While the light is on or fading it is painted just before the row and outside its cache,
    /// so the light fades without building the row again.
    fn ground(
        view: &Entity<TableRow<S>>,
        place: StyleRefinement,
        cx: &mut App,
    ) -> (AnyElement, bool) {
        let theme = *cx.theme();
        let (look, glow) = {
            let row = view.read(cx);
            (row.look.clone(), row.glow.clone())
        };
        let mut ground = div();
        *ground.style() = place;
        let mut ground = Self::lay_ground(ground, &look, &theme, false);
        if look.selected {
            return (ground.into_any_element(), false);
        }
        let (level, fading) = match glow.read(cx).dark() {
            true => (0., false),
            false => glow.update(cx, |glow, cx| glow.fading_level(false, cx)),
        };
        let ground = match glow_fill(solid_fill(ground.style()), theme.table_hover, level) {
            Some(color) => ground.bg(color),
            None => ground,
        };
        (ground.into_any_element(), fading)
    }

    /// Styles `ground` as the ground of the row `look` describes with its light dark: the
    /// rounded corners of the last row, the rule and the fill. Inside its row, a ground with no
    /// fill draws its rule as filled strips of its own, since gpui clips a quad that has only a
    /// border to the border, and a clip that narrow keeps the row from replaying moved where the
    /// table's clip cuts it.
    fn lay_ground(ground: Div, look: &RowLook, theme: &Theme, inside: bool) -> Div {
        let strip = inside && look.ruled && !look.playing && !look.selected;
        ground
            .when(look.tail, |this| {
                this.rounded_bl(look.corners.0).rounded_br(look.corners.1)
            })
            .when(look.ruled && !strip, |this| {
                this.border_b_1().border_color(theme.table_row_border)
            })
            .when(strip, |this| {
                let rule = || {
                    div()
                        .absolute()
                        .bottom_0()
                        .h(ROW_RULE)
                        .bg(theme.table_row_border)
                };
                this.child(rule().left_0().right(RULE_END))
                    .child(rule().right_0().w(RULE_END))
            })
            .when(look.playing, |this| this.bg(theme.muted))
            .when(look.selected, |this| this.bg(theme.table_active))
    }

    /// The row `look` describes, filling the row view that draws it. A grounded row paints its
    /// own ground under its cells, otherwise [`Self::ground`] paints it, and the row hears the
    /// pointer for the light there through `glow`.
    fn row(&self, look: &RowLook, glow: Entity<Glow>, cx: &mut Context<Self>) -> AnyElement {
        let RowLook {
            display,
            row,
            row_height,
            selected,
            caret,
            ringed,
            ruled,
            marker,
            moves,
            ..
        } = look.clone();
        let keyed = crate::button::ring(cx.theme().primary, crate::button::FOCUS_RING, true);
        if selected {
            glow.update(cx, |glow, _| glow.cancel_fade());
        }
        let sectioned = !self.delegate.headings.is_empty();
        // A ruled row keeps its last pixel for the rule, so its cells centre their text on
        // what is left above it.
        let inner = match ruled {
            true => row_height - ROW_RULE,
            false => row_height,
        };
        let stacked = self.delegate.stacked();
        let tip = self.delegate.source.tip(row, cx);
        let pin = self.delegate.source.pin(row, cx);
        // Only songs travel as a dragged selection, so anything else picks on press as usual.
        let groupable = pin.as_ref().is_some_and(|pin| pin.kind == PinKind::Song);
        let cells: Vec<AnyElement> = (0..self.delegate.columns.len())
            .map(|ix| {
                let column = &self.delegate.columns[ix];
                let cell = Cell {
                    field: column.spec.field,
                    width: self.delegate.inner_width(ix),
                    height: inner,
                    align: column.spec.align,
                    display,
                    row,
                    carries: column.carries.map(|spec| spec.field),
                    tipped: tip.is_some(),
                    stacked,
                    sectioned,
                    place: self.delegate.place(display),
                };
                self.delegate.source.cell(cell, cx)
            })
            .collect();

        div()
            .id(("row", row))
            .role(gpui::accesskit::Role::Row)
            .when_some(self.delegate.source.name(row, cx), |this, name| {
                this.aria_label(name)
            })
            .when(caret, |this| this.aria_active_descendant())
            .when(ringed, |this| this.shadow(vec![keyed]))
            .aria_selected(selected)
            .aria_row_index(display)
            .set_index(display)
            .group(ROW_GROUP)
            .size_full()
            .flex()
            .items_center()
            // The ground under the row draws its rule, so the row keeps the rule's room.
            .when(ruled, |this| this.pb(ROW_RULE))
            .map(|this| {
                let pulse = self.pulse.clone();
                this.glow_for(glow, move |_, _, cx| {
                    if !selected {
                        pulse.update(cx, |_, cx| cx.notify());
                    }
                })
            })
            .when_some(pin, |this, pin| {
                // Rows only move in the source's order, where a displayed row is its source
                // row.
                let spot = (moves != RowMoves::Off).then(|| Spot::new(ROWS, row));
                let table = cx.weak_entity();
                this.on_drag(
                    DraggedPin::new(pin, spot),
                    move |dragged, position, _, cx| {
                        table
                            .update(cx, |table, cx| table.begin_drag(row, dragged, cx))
                            .ok();
                        cx.new(|_| dragged.clone().at(position))
                    },
                )
                .when(spot.is_some(), |this| {
                    this.on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                            this.hover_gap(event, display, cx)
                        },
                    ))
                    .on_drop(cx.listener(
                        move |this, dragged: &DraggedPin, _, cx| this.land(dragged, display, cx),
                    ))
                })
            })
            .when_some(tip, |this, text| this.tip_label(text, Perch::Follow))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus.clone(), cx);
                    let wider = this.delegate.marked.len() > 1 && this.delegate.holds(row);
                    this.held_pick = (groupable && wider).then_some(row);
                    if this.held_pick.is_none() {
                        this.press(row, display, event.modifiers, event.click_count, cx);
                    }
                }),
            )
            .when(groupable, |this| {
                this.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if let ClickEvent::Mouse(event) = event
                        && this.held_pick.take() == Some(row)
                    {
                        let down = &event.down;
                        this.press(row, display, down.modifiers, down.click_count, cx);
                    }
                }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if !this.delegate.holds(row) {
                        this.delegate.pick(row, false, false);
                    }
                    let rows = this.delegate.picked();
                    let visible = this.delegate.visible();
                    if this
                        .delegate
                        .source
                        .context_menu(&rows, &visible, cx)
                        .is_some()
                    {
                        this.delegate.source.context_menu_will_open(&rows, cx);
                        window.focus(&this.focus.clone(), cx);
                        window.prevent_default();
                        cx.stop_propagation();
                        this.column_menu = None;
                        this.context_menu = Some(OpenMenu::new(
                            rows,
                            event.position,
                            &this.delegate.source,
                            cx,
                        ));
                        cx.notify();
                    }
                }),
            )
            .when(look.grounded, |this| {
                let theme = *cx.theme();
                this.child(Self::lay_ground(
                    div().absolute().inset_0(),
                    look,
                    &theme,
                    true,
                ))
            })
            .children(cells)
            .children(marker.map(|edge| drop_marker(edge, cx)))
            .into_any_element()
    }

    /// The heading at index `ix` of the delegate's headings, laid in `slot` like a row and
    /// announced to screen readers as a heading. When the first column is an anchored one such
    /// as the row number, the source's heading icon sits in it and the text lines up with the
    /// next column. Otherwise the icon leads the text.
    fn heading(
        &self,
        ix: usize,
        slot: usize,
        head: Pixels,
        row_height: Pixels,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let section = self.delegate.headings[ix].section;
        let label = self.delegate.source.heading(section, cx);
        let glyph = self.delegate.source.heading_icon(section, cx).map(|icon| {
            svg()
                .path(icons::path(icon))
                .flex_none()
                .size(theme.text(Text::Body))
                .text_color(theme.muted_foreground)
        });
        let lead = self
            .delegate
            .columns
            .first()
            .filter(|column| column.spec.anchored && self.delegate.columns.len() > 1)
            .map(|column| (column.width, column.spec.align));
        let (lead_glyph, inline_glyph) = match lead {
            Some(_) => (glyph, None),
            None => (None, glyph),
        };
        div()
            .id(("heading", ix))
            .role(gpui::accesskit::Role::Heading)
            .aria_label(label.clone())
            .absolute()
            .top(head + row_height * slot as f32)
            .left_0()
            .w_full()
            .h(row_height)
            .flex()
            .items_center()
            .pt(row_height * HEADING_LIFT)
            .text_size(theme.text(Text::Body))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .when_some(lead, |this, (width, align)| {
                this.child(
                    div()
                        .w(width)
                        .flex_none()
                        .px(PADDING)
                        .flex()
                        .map(|this| match align {
                            TextAlign::Right => this.justify_end(),
                            TextAlign::Center => this.justify_center(),
                            _ => this,
                        })
                        .children(lead_glyph),
                )
            })
            .child(
                div()
                    .min_w_0()
                    .px(PADDING)
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(inline_glyph)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(ClippedText::new("label", label)),
                    ),
            )
            .into_any_element()
    }

    /// The thumbnail cells of the rows within `PREFETCH_REACH` of the drawn ones, laid out
    /// unseen so their covers are loading before they scroll in. None when the last of them
    /// found every cover ready and neither the rows nor the cover cache changed since.
    fn upcoming(&self, drawn: Range<usize>, row_height: Pixels, cx: &mut App) -> Option<Prefetch> {
        let count = self.delegate.order.len();
        let reach = (self.viewport.height * PREFETCH_REACH / row_height)
            .ceil()
            .max(0.) as usize;
        let before = drawn.start.saturating_sub(reach)..drawn.start;
        let after = drawn.end..(drawn.end + reach).min(count);
        let key = Upcoming {
            count,
            row_height,
            widths: (0..self.delegate.columns.len())
                .map(|ix| self.delegate.inner_width(ix))
                .collect(),
            revision: self.delegate.revision(),
            generation: self.generation,
            epoch: artwork_epoch(),
        };
        let wanted: Vec<usize> = {
            let mut prefetched = self.prefetched.borrow_mut();
            if prefetched.under.as_ref() != Some(&key) {
                prefetched.under = Some(key.clone());
                prefetched.ready.clear();
            }
            before
                .chain(after)
                .filter(|display| !prefetched.ready.contains(display))
                .collect()
        };
        if wanted.is_empty() {
            return None;
        }

        let mut cells = Vec::new();
        let mut owners = Vec::new();
        for &display in &wanted {
            let row = self.delegate.row(display);
            for (ix, column) in self.delegate.columns.iter().enumerate() {
                if !matches!(column.spec.width, Width::Thumb) {
                    continue;
                }
                let cell = Cell {
                    field: column.spec.field,
                    width: self.delegate.inner_width(ix),
                    height: row_height,
                    align: column.spec.align,
                    display,
                    row,
                    carries: None,
                    tipped: false,
                    stacked: false,
                    sectioned: false,
                    place: self.delegate.place(display),
                };
                cells.push(self.delegate.source.cell(cell, cx));
                owners.push(display);
            }
        }
        let prefetched = self.prefetched.clone();
        Some(Prefetch::new(cells).on_settled(move |ready| {
            let mut prefetched = prefetched.borrow_mut();
            if prefetched.under.as_ref() != Some(&key) {
                return;
            }
            let missed: HashSet<usize> = owners
                .iter()
                .zip(ready)
                .filter(|(_, ready)| !**ready)
                .map(|(display, _)| *display)
                .collect();
            prefetched.ready.extend(
                wanted
                    .into_iter()
                    .filter(|display| !missed.contains(display)),
            );
        }))
    }
}

fn resize_handle<S: TableSource>(
    ix: usize,
    edge: Pixels,
    cx: &mut Context<TableState<S>>,
) -> Stateful<Div> {
    div()
        .id(("grip", ix))
        .block_mouse_except_scroll()
        .absolute()
        .top_0()
        .bottom_0()
        .left(edge - GRIP / 2.)
        .w(GRIP)
        .cursor_col_resize()
        .on_drag_move(cx.listener(
            move |this, event: &DragMoveEvent<ColumnResize>, _, cx: &mut Context<TableState<S>>| {
                let resize = event.drag(cx).clone();
                if resize.column != ix {
                    return;
                }
                this.resize(&resize, event.event.position.x, cx);
            },
        ))
        .on_drag(
            ColumnResize {
                column: ix,
                origin: StdCell::new(Pixels::ZERO),
            },
            |resize, _, window, cx| {
                resize.origin.set(window.mouse_position().x);
                cx.new(|_| Empty)
            },
        )
}

fn unpinned(corners: Corners<Pixels>, pinned: Pixels) -> Corners<Pixels> {
    Corners {
        top_left: (corners.top_left - pinned).max(Pixels::ZERO),
        top_right: (corners.top_right - pinned).max(Pixels::ZERO),
        ..Corners::default()
    }
}

/// Takes the rounder of each top corner of `a` and `b`.
fn rounder(a: Corners<Pixels>, b: Corners<Pixels>) -> Corners<Pixels> {
    Corners {
        top_left: a.top_left.max(b.top_left),
        top_right: a.top_right.max(b.top_right),
        ..Corners::default()
    }
}

fn radii(style: &StyleRefinement, rem: Pixels) -> Corners<Pixels> {
    let resolve = |length: Option<AbsoluteLength>| {
        length
            .map(|length| length.to_pixels(rem))
            .unwrap_or_default()
            .max(Pixels::ZERO)
    };

    Corners {
        top_left: resolve(style.corner_radii.top_left),
        top_right: resolve(style.corner_radii.top_right),
        bottom_right: resolve(style.corner_radii.bottom_right),
        bottom_left: resolve(style.corner_radii.bottom_left),
    }
}

/// A loading stand-in for a title with a folded line under it: two bars in lines as tall as the
/// real ones, so the bars sit where the text will land.
fn stacked_skeleton(reach: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let under = theme.text(Text::Small) * STACKED_LEADING;
    let line = |height: AbsoluteLength, bar: AbsoluteLength, width: Pixels| {
        div()
            .h(height)
            .flex()
            .items_center()
            .child(Skeleton::new().w(width).h(bar))
    };
    div()
        .flex()
        .flex_col()
        .justify_center()
        .gap_1p5()
        .child(line(
            rems(STACKED_LEADING).into(),
            rems(STACKED_LEADING * SKELETON_LINE).into(),
            reach,
        ))
        .child(line(
            under.into(),
            (under * SKELETON_LINE).into(),
            reach * SKELETON_UNDER,
        ))
        .into_any_element()
}

fn sort_icon(direction: Option<Sort>) -> &'static str {
    match direction {
        Some(Sort::Ascending) => "icons/chevron-up.svg",
        Some(Sort::Descending) => "icons/chevron-down.svg",
        None => "icons/chevrons-up-down.svg",
    }
}

/// The headings of rows shown in `order`: one over every row whose section differs from the
/// row above it, and none over a row outside any section.
fn headings<S: TableSource>(source: &S, order: &[usize], cx: &App) -> Vec<Heading> {
    let mut headings = Vec::new();
    let mut last = None;
    for (display, &row) in order.iter().enumerate() {
        let section = source.section(row, cx);
        if let Some(section) = section.filter(|_| section != last) {
            headings.push(Heading {
                display,
                slot: display + headings.len(),
                section,
            });
        }
        last = section;
    }
    headings
}

impl<S: TableSource> Render for TableState<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.delegate.measure(window, cx);
        self.reveal_after_clear(window, cx);
        self.enter(window, cx);

        let metrics = cx.theme().metrics;
        let row = snapped(self.delegate.row_height(metrics), window);
        let head = snapped(metrics.header, window);
        let placeholders = self.placeholders(row, cx);
        let height = self.height(head, row, self.delegate.slots().max(placeholders));
        let pinned = snapped(self.viewport.top.clamp(Pixels::ZERO, height - head), window);
        // The head takes the page's corners only once it sticks to the top of the viewport,
        // since anywhere lower it sits square in the middle of the page.
        let top = match self.viewport.top > Pixels::ZERO {
            true => rounder(unpinned(self.corners, pinned), self.stuck),
            false => unpinned(self.corners, pinned),
        };
        // With Blur UI on the rows pass behind the head and it frosts them, in the material of a
        // context menu on an opaque window and the player bar's thin glass on a see-through one.
        // Without it nothing passes behind the head, so it needs nothing behind it
        // either: on a see-through window it is the page plus its own tint, the same glass as
        // the rest. An opaque window keeps the page painted under it, which is what the
        // head's own alpha has always been mixed against.
        let frosted = blurring(cx);
        let backdrop = (!frosted && !cx.theme().transparent).then(|| cx.theme().background);
        // A content mask is a plain rectangle, so rows frosted behind a rounded head would show
        // past its curve. They pass behind it only below the band its corners round across.
        let masked = match frosted {
            true => pinned + top.top_left.max(top.top_right).min(head),
            false => pinned + head,
        };
        let column_menu = self.column_menu.map(|at| self.column_menu(at, cx));
        let playing = self.delegate.source.playing_rows(cx);
        let playing_slot = match playing {
            Playing::One(row) => row.and_then(|row| self.delegate.display_of(row)),
            Playing::Each => self
                .delegate
                .order
                .iter()
                .position(|row| self.delegate.source.playing(*row, cx)),
        }
        .map(|display| self.delegate.slot_of(display));
        let context_menu = self.context_menu.clone().and_then(|open| {
            let visible = self.delegate.visible();
            self.delegate
                .source
                .context_menu(&open.rows, &visible, cx)
                .map(|menu| {
                    let popup = Popup::new(open.at, menu);
                    match open.by_keys {
                        true => popup.by_keys(),
                        false => popup,
                    }
                    .on_close(cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }))
                })
        });

        div()
            .when_some(self.bar.clone(), |this, bar| {
                let scroll = bar.read(cx).scroll().clone();
                let covered_top = head + self.viewport.covered_top;
                let covered_bottom = self.viewport.covered;
                this.on_children_prepainted(move |bounds, _, cx| {
                    let marker = playing_slot.and_then(|slot| {
                        bounds.first().map(|bounds| {
                            let top =
                                bounds.top() - masked - scroll.bounds().top() - scroll.offset().y;
                            crate::RowMarker {
                                center: top + head + row * (slot as f32 + 0.5),
                                covered_top,
                                covered_bottom,
                            }
                        })
                    });
                    bar.update(cx, |bar, cx| bar.set_table_marker(marker, cx));
                })
            })
            // The table has to be a node for the row the arrow keys reached to claim focus.
            .id("table")
            .role(gpui::accesskit::Role::Table)
            .aria_label(self.name.clone().unwrap_or_else(|| t!("table-songs")))
            .aria_row_count(self.delegate.row_count())
            .aria_column_count(self.delegate.columns.len())
            .key_context(TABLE_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::select_all_rows))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::deselect))
            .on_action(cx.listener(Self::activate))
            .on_action(cx.listener(Self::remove))
            .on_action(cx.listener(Self::move_row_up))
            .on_action(cx.listener(Self::move_row_down))
            .on_action(cx.listener(Self::show_context_menu))
            // A row dragged out of the table no longer has a gap to land in.
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DraggedPin>, _, cx| {
                    let inside = event.bounds.contains(&event.event.position);
                    let dragged = event.drag(cx);
                    if this.carried_rows(dragged).is_some() {
                        dragged.mark_moving(inside && this.row_moves(cx) == RowMoves::On);
                    }
                    if this.drop_gap.is_some() && !inside {
                        this.drop_gap = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                if this.context_menu.is_some() {
                    return;
                }
                if this.delegate.selected.is_none() && this.delegate.marked.is_empty() {
                    return;
                }
                // A click into the page filter, or on its clear button, keeps what the search
                // found picked, so clearing the search can scroll back to it.
                if !this.delegate.query.is_empty() {
                    return;
                }
                this.held_pick = None;
                this.delegate.clear_selection();
                cx.notify();
            }))
            .relative()
            .w_full()
            .h(height)
            // Rows sit below the head rather than behind it: the band the head occupies
            // is masked out of them, so a see-through head hides what it covers as
            // completely as an opaque one ever did — no ghost of artwork, no glyph the
            // text system culled while the quad beside it survived — and a row under
            // there cannot be clicked either, because a content mask clips hitboxes
            // too. The inner block is offset back up by the same amount, so every row
            // keeps the position the virtualiser gave it.
            .child(
                div()
                    .absolute()
                    .top(masked)
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(-masked)
                            .left_0()
                            .right_0()
                            .h(height)
                            .children(match placeholders {
                                0 => self.rows(head, row, playing, window, cx),
                                count => self.skeletons(head, row, count, cx),
                            }),
                    ),
            )
            // The head blocks the pointer from the scroller behind it, so it starts the
            // scroller's middle-button auto-scroll itself.
            .child(
                div()
                    .block_mouse_except_scroll()
                    .when_some(self.bar.clone(), |this, bar| this.middle_scroll(&bar))
                    .absolute()
                    .top(pinned)
                    .left_0()
                    .w_full()
                    .when_some(backdrop, |this, backdrop| this.bg(backdrop))
                    .rounded_tl(top.top_left)
                    .rounded_tr(top.top_right)
                    .child(self.head_view(head, top, frosted, cx)),
            )
            .child({
                let drawn_at = self.drawn_at.clone();
                canvas(
                    move |bounds, _, _| drawn_at.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0()
            })
            .when_some(context_menu, |this, menu| this.child(menu))
            .when_some(column_menu, |this, menu| this.child(menu))
            .child(self.pulse.clone())
    }
}

#[derive(IntoElement)]
pub struct Table<S: TableSource> {
    base: Div,
    state: Entity<TableState<S>>,
    stuck: Corners<Pixels>,
    name: Option<SharedString>,
}

impl<S: TableSource> Table<S> {
    /// Names the table for screen readers after the playlist, album or section it lists. A
    /// table left unnamed is called "Songs".
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Rounds the head's top corners while it is stuck to the top of the viewport, for a
    /// table that fills a page whose own top corners are rounded.
    pub fn stuck_corners(mut self, corners: Corners<Pixels>) -> Self {
        self.stuck = corners;
        self
    }
}

impl<S: TableSource> Styled for Table<S> {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl<S: TableSource> InteractiveElement for Table<S> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl<S: TableSource> RenderOnce for Table<S> {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let corners = radii(self.base.style(), window.rem_size());
        let stuck = self.stuck;
        let name = self.name.take();
        self.state.update(cx, |state, _| {
            state.corners = corners;
            state.stuck = stuck;
            state.name = name;
        });

        self.base.child(self.state)
    }
}

pub fn table<S: TableSource>(state: &Entity<TableState<S>>) -> Table<S> {
    Table {
        base: div(),
        state: state.clone(),
        stuck: Corners::default(),
        name: None,
    }
}

#[derive(Default)]
struct Shown(Option<Box<dyn Listing>>);

impl Global for Shown {}

pub fn show_listing(table: Box<dyn Listing>, cx: &mut App) {
    cx.default_global::<Shown>().0 = Some(table);
}

pub fn clear_listing(cx: &mut App) {
    if cx.has_global::<Shown>() {
        cx.global_mut::<Shown>().0 = None;
    }
}

pub fn shown_listing(cx: &App) -> Option<Box<dyn Listing>> {
    Some(cx.try_global::<Shown>()?.0.as_ref()?.boxed())
}

pub trait Listing {
    fn layout(&self, cx: &App) -> Layout;
    fn set_layout(&self, layout: Layout, cx: &mut App);
    fn sorting(&self, cx: &App) -> Option<Sorting>;
    fn set_sorting(&self, sorting: Option<Sorting>, cx: &mut App);
    fn sortables(&self, cx: &App) -> Vec<SortAxis>;
    fn cycle_sort(&self, column: &str, cx: &mut App);
    fn row_count(&self, cx: &App) -> usize;
    fn filters(&self, cx: &App) -> Vec<Filter>;
    fn filter(&self, change: FilterChange, cx: &mut App);
    fn filtering(&self, cx: &App) -> bool;
    fn narrowed(&self, cx: &App) -> bool;
    fn toggles(&self, cx: &App) -> Vec<Toggle>;
    /// Fits the columns to `width`. A change under half a pixel does nothing, so a page may
    /// call it every frame.
    fn set_width(&self, width: Pixels, cx: &mut App);
    fn set_query(&self, query: &str, cx: &mut App);
    fn set_viewport(&self, viewport: Viewport, cx: &mut App);
    fn rebuild(&self, cx: &mut App);
    fn refresh(&self, cx: &mut App);
    fn element(&self) -> AnyElement;
    fn boxed(&self) -> Box<dyn Listing>;
    fn claim(&self, cx: &mut App) {
        show_listing(self.boxed(), cx);
    }
    /// Hands the rows the keyboard focus, so they answer the keys themselves from here on. A
    /// walk does not take it on its own: a filter field walks the list while the query is still
    /// being typed, and the field has to keep it.
    fn focus(&self, window: &mut Window, cx: &mut App);
    fn select_next(&self, window: &mut Window, cx: &mut App);
    fn select_previous(&self, window: &mut Window, cx: &mut App);
    fn page_down(&self, window: &mut Window, cx: &mut App);
    fn page_up(&self, window: &mut Window, cx: &mut App);
    fn select_first(&self, window: &mut Window, cx: &mut App);
    fn select_last(&self, window: &mut Window, cx: &mut App);
    fn select_all(&self, window: &mut Window, cx: &mut App);
    fn deselect(&self, cx: &mut App);
    fn activate(&self, cx: &mut App);
    fn remove(&self, cx: &mut App);
}

impl<S: TableSource> Listing for Entity<TableState<S>> {
    fn layout(&self, cx: &App) -> Layout {
        self.read(cx).delegate().layout().clone()
    }

    fn set_layout(&self, layout: Layout, cx: &mut App) {
        self.update(cx, |table, cx| {
            table.delegate_mut().set_layout(layout, cx);
            table.refresh(cx);
        });
    }

    fn sorting(&self, cx: &App) -> Option<Sorting> {
        self.read(cx).delegate().sorting()
    }

    fn set_sorting(&self, sorting: Option<Sorting>, cx: &mut App) {
        self.update(cx, |table, cx| {
            table.delegate_mut().set_sorting(sorting, cx);
            table.refresh(cx);
        });
    }

    fn sortables(&self, cx: &App) -> Vec<SortAxis> {
        self.read(cx).delegate().sortables(cx)
    }

    fn cycle_sort(&self, column: &str, cx: &mut App) {
        let column = column.to_owned();
        self.update(cx, |table, cx| {
            table.delegate_mut().cycle(&column, cx);
            table.refresh(cx);
            cx.emit(TableEvent::SortChanged);
        });
    }

    fn toggles(&self, cx: &App) -> Vec<Toggle> {
        self.read(cx).delegate().toggles(cx)
    }

    fn row_count(&self, cx: &App) -> usize {
        self.read(cx).delegate().row_count()
    }

    fn filters(&self, cx: &App) -> Vec<Filter> {
        self.read(cx).delegate().source().filter_axes(cx)
    }

    fn filter(&self, change: FilterChange, cx: &mut App) {
        self.update(cx, |table, cx| {
            if table.delegate_mut().source_mut().filter(change, cx) {
                table.delegate_mut().reorder(cx);
                table.refresh(cx);
            }
        });
    }

    fn filtering(&self, cx: &App) -> bool {
        let delegate = self.read(cx).delegate();
        !delegate.query().is_empty() || delegate.source().filtered(cx)
    }

    fn narrowed(&self, cx: &App) -> bool {
        self.read(cx).delegate().source().filtered(cx)
    }

    fn set_width(&self, width: Pixels, cx: &mut App) {
        self.update(cx, |table, cx| {
            if table.delegate_mut().set_width(width, cx) {
                table.refresh(cx);
            }
        });
    }

    fn set_query(&self, query: &str, cx: &mut App) {
        self.update(cx, |table, cx| {
            table.delegate_mut().set_query(query, cx);
            table.refresh(cx);
        });
    }

    fn set_viewport(&self, viewport: Viewport, cx: &mut App) {
        self.update(cx, |table, _| table.set_viewport(viewport));
    }

    fn rebuild(&self, cx: &mut App) {
        self.update(cx, |table, cx| table.rebuild(cx));
    }

    fn refresh(&self, cx: &mut App) {
        self.update(cx, |table, cx| table.refresh(cx));
    }

    fn element(&self) -> AnyElement {
        table(self).into_any_element()
    }

    fn boxed(&self) -> Box<dyn Listing> {
        Box::new(self.clone())
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| window.focus(&table.focus.clone(), cx));
    }

    fn select_next(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.step(1, window, cx));
    }

    fn select_previous(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.step(-1, window, cx));
    }

    fn page_down(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.page(1, window, cx));
    }

    fn page_up(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.page(-1, window, cx));
    }

    fn select_first(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.end(false, window, cx));
    }

    fn select_last(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| table.end(true, window, cx));
    }

    fn select_all(&self, _: &mut Window, cx: &mut App) {
        self.update(cx, |table, cx| {
            if table.delegate.pick_every() {
                cx.notify();
            }
        });
    }

    fn deselect(&self, cx: &mut App) {
        self.update(cx, |table, cx| {
            table.delegate.clear_selection();
            table.context_menu = None;
            cx.notify();
        });
    }

    fn activate(&self, cx: &mut App) {
        self.update(cx, |table, cx| table.fire_activate(cx));
    }

    fn remove(&self, cx: &mut App) {
        self.update(cx, |table, cx| table.fire_remove(cx));
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ScrollHandle, TestAppContext, VisualTestContext};

    use crate::pin::DragOrigin;

    use super::*;
    use crate::theme::Theme;

    #[derive(Clone, Copy, PartialEq)]
    struct Name;

    /// A bare list of movable rows, each a song pin named by its index, where any search keeps
    /// only the odd ones.
    #[derive(Default)]
    struct Rows {
        cells: std::cell::Cell<usize>,
    }

    static COLUMNS: &[ColumnSpec<Name>] = &[ColumnSpec {
        key: "title",
        sortable: true,
        ..ColumnSpec::filling(Name)
    }];

    impl TableSource for Rows {
        type Field = Name;

        fn columns(&self) -> &'static [ColumnSpec<Self::Field>] {
            COLUMNS
        }

        fn rows(&self, _cx: &App) -> usize {
            1000
        }

        fn cell(&self, _cell: Cell<Self::Field>, _cx: &mut App) -> AnyElement {
            self.cells.set(self.cells.get() + 1);
            div().into_any_element()
        }

        fn matches(&self, row: usize, query: &str, _cx: &App) -> bool {
            query.is_empty() || row % 2 == 1
        }

        fn compare(&self, _field: Self::Field, a: usize, b: usize, _cx: &App) -> Ordering {
            a.cmp(&b)
        }

        fn picking(&self) -> bool {
            true
        }

        fn pin(&self, row: usize, _cx: &App) -> Option<Pin> {
            Some(Pin::new(PinKind::Song, row.to_string(), row.to_string()))
        }

        fn row_moves(&self, _cx: &App) -> RowMoves {
            RowMoves::On
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Part {
        Title,
        Note,
    }

    /// Rows where only the even ones carry a note and any search keeps only the odd ones.
    struct Notes;

    static NOTED: &[ColumnSpec<Part>] = &[
        ColumnSpec {
            key: "title",
            ..ColumnSpec::filling(Part::Title)
        },
        ColumnSpec {
            key: "note",
            ..ColumnSpec::filling(Part::Note)
        },
    ];

    impl TableSource for Notes {
        type Field = Part;

        fn columns(&self) -> &'static [ColumnSpec<Self::Field>] {
            NOTED
        }

        fn rows(&self, _cx: &App) -> usize {
            10
        }

        fn cell(&self, _cell: Cell<Self::Field>, _cx: &mut App) -> AnyElement {
            div().into_any_element()
        }

        fn matches(&self, row: usize, query: &str, _cx: &App) -> bool {
            query.is_empty() || row % 2 == 1
        }

        fn populated(&self, field: Part, rows: &[usize], _cx: &App) -> bool {
            field == Part::Title || rows.iter().any(|row| row % 2 == 0)
        }
    }

    /// A table of 1000 rows seen through 400px from its top, following a scroll handle the test
    /// reads back, with the row and head heights it draws at.
    fn table(
        cx: &mut TestAppContext,
    ) -> (
        Entity<TableState<Rows>>,
        ScrollHandle,
        &mut VisualTestContext,
        Pixels,
        Pixels,
    ) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let scroll = ScrollHandle::new();
        let followed = scroll.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            let bar = cx.new(|_| Scrollbar::new(followed));
            let mut table = TableState::new(TableDelegate::new(Rows::default(), px(800.), cx), cx)
                .follow(&bar, cx);
            table.set_viewport(seen_from(px(0.)));
            table
        });
        let (row, head) = view.update_in(cx, |table, window, cx| {
            let metrics = cx.theme().metrics;
            (
                snapped(table.delegate.row_height(metrics), window),
                snapped(metrics.header, window),
            )
        });
        (view, scroll, cx, row, head)
    }

    #[gpui::test]
    async fn leaving_a_selected_row_does_not_replay_the_hover(cx: &mut TestAppContext) {
        let (view, _, cx, row, head) = table(cx);
        let second = point(px(20.), head + row * 1.5);
        let first = point(second.x, second.y - row);
        let plain = Modifiers::default();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_mouse_move(second, None, plain);
        let glow = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let glow = view.read(cx).drawn_rows[&1].0.read(cx).glow.clone();
            assert!(!glow.read(cx).dark());
            view.update(cx, |state, cx| {
                state.delegate.pick(1, false, false);
                cx.notify();
            });
            window.draw(cx).clear(cx);
            glow
        });
        cx.simulate_mouse_move(first, None, plain);
        cx.update(|_, cx| assert!(glow.read(cx).dark()));
    }

    #[gpui::test]
    async fn a_fading_hover_reuses_the_cells_but_a_refresh_rebuilds_them(cx: &mut TestAppContext) {
        let (view, _, cx, _, _) = table(cx);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let state = view.read(cx);
            let glow = state.drawn_rows[&1].0.read(cx).glow.clone();
            glow.update(cx, |glow, _| glow.hover(true));
            // Move the highlight outside the row, then let its cells settle in the cache.
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            view.read(cx).delegate.source.cells.set(0);
            glow.update(cx, |glow, _| glow.hover(false));
            window.draw(cx).clear(cx);
            assert_eq!(view.read(cx).delegate.source.cells.get(), 0);
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(view.read(cx).delegate.source.cells.get() > 0);
        });
    }

    /// Searches, picks source row `pick` and clears the search, all before the next render.
    fn search_pick_clear(view: &Entity<TableState<Rows>>, pick: usize, cx: &mut VisualTestContext) {
        view.update(cx, |table, cx| {
            table.delegate.set_query("odd", cx);
            table.delegate.pick(pick, false, false);
            table.delegate.set_query("", cx);
            cx.notify();
        });
    }

    #[gpui::test]
    async fn only_a_new_search_drops_a_pending_reveal(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            let mut table = TableDelegate::new(Rows::default(), px(800.), cx);
            table.set_query("", cx);
            assert!(!table.pending_reveal);
            table.set_query("odd", cx);
            table.set_query("", cx);
            table.set_query("", cx);
            assert!(table.pending_reveal);
            table.set_query("ev", cx);
            assert!(!table.pending_reveal);
        });
    }

    #[gpui::test]
    async fn a_search_narrows_the_shown_rows_but_not_the_kept_ones(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            let mut table = TableDelegate::new(Rows::default(), px(800.), cx);
            table.set_query("odd", cx);
            assert_eq!(table.row_count(), 500);
            assert_eq!(table.kept().len(), 1000);
            assert_eq!(table.kept()[..3], [0, 1, 2]);
        });
    }

    #[gpui::test]
    async fn a_hidden_column_still_offers_its_active_sort(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            let mut table = TableDelegate::new(Notes, px(800.), cx);
            table.cycle("note", cx);
            table.set_query("odd", cx);
            assert!(
                table
                    .sortables(cx)
                    .iter()
                    .any(|axis| axis.key == "note" && axis.order.is_some())
            );
            table.set_sorting(None, cx);
            assert!(!table.sortables(cx).iter().any(|axis| axis.key == "note"));
        });
    }

    #[gpui::test]
    async fn a_column_only_searched_out_rows_fill_leaves(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            let mut table = TableDelegate::new(Notes, px(800.), cx);
            let keys = |table: &TableDelegate<Notes>| {
                table
                    .columns
                    .iter()
                    .map(|column| column.spec.key)
                    .collect::<Vec<_>>()
            };
            assert_eq!(keys(&table), ["title", "note"]);
            assert_eq!(table.toggles(cx).len(), 2);
            table.select(3);
            table.set_query("odd", cx);
            assert_eq!(keys(&table), ["title"]);
            assert_eq!(table.toggles(cx).len(), 1);
            // The rows shown and the pick still name the same source rows.
            assert_eq!(table.row(1), 3);
            assert_eq!(table.selected(), Some(3));
            assert_eq!(table.kept().len(), 10);
            table.set_query("", cx);
            assert_eq!(keys(&table), ["title", "note"]);
            assert_eq!(table.selected(), Some(3));
        });
    }

    #[gpui::test]
    async fn a_cleared_search_scrolls_down_to_a_hidden_selection(cx: &mut TestAppContext) {
        let (view, scroll, cx, row, head) = table(cx);
        let hero = px(200.);
        view.update(cx, |table, _| {
            table.set_viewport(Viewport {
                lead: hero,
                ..seen_from(px(0.))
            })
        });
        search_pick_clear(&view, 999, cx);
        cx.run_until_parked();

        let shown = -scroll.offset().y - hero;
        let top = head + row * 999.;
        assert!(
            shown + head <= top && top + row <= shown + px(400.),
            "row 999 at {top:?} is outside {shown:?}..{:?}",
            shown + px(400.)
        );
        let viewport = view.read_with(cx, |table, _| table.viewport);
        assert_eq!((viewport.top, viewport.lead), (shown, px(0.)));
    }

    #[gpui::test]
    async fn a_cleared_search_scrolls_up_once(cx: &mut TestAppContext) {
        let (view, scroll, cx, row, _) = table(cx);
        scroll.set_offset(point(px(0.), -row * 20.));
        view.update(cx, |table, _| table.set_viewport(seen_from(row * 20.)));
        search_pick_clear(&view, 1, cx);
        cx.run_until_parked();
        assert_eq!(scroll.offset().y, -row);

        scroll.set_offset(point(px(0.), px(0.)));
        view.update(cx, |table, cx| {
            table.set_viewport(seen_from(px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(scroll.offset().y, px(0.));
    }

    #[gpui::test]
    async fn a_cleared_search_leaves_a_visible_selection_alone(cx: &mut TestAppContext) {
        let (view, scroll, cx, _, _) = table(cx);
        search_pick_clear(&view, 1, cx);
        cx.run_until_parked();
        assert_eq!(scroll.offset().y, px(0.));
    }

    #[gpui::test]
    async fn a_pick_after_the_clear_moves_the_reveal(cx: &mut TestAppContext) {
        let (view, scroll, cx, row, head) = table(cx);
        view.update(cx, |table, cx| {
            table.delegate.set_query("odd", cx);
            table.delegate.pick(999, false, false);
            table.delegate.set_query("", cx);
            table.delegate.pick(500, false, false);
            cx.notify();
        });
        cx.run_until_parked();

        let shown = -scroll.offset().y;
        let top = head + row * 500.;
        assert!(
            shown + head <= top && top + row <= shown + px(400.),
            "row 500 at {top:?} is outside {shown:?}..{:?}",
            shown + px(400.)
        );
    }

    /// A table with a drop target over its right side that keeps what lands on it.
    struct DropProbe<S: TableSource> {
        table: Entity<TableState<S>>,
        dropped: Rc<RefCell<Option<DraggedPin>>>,
    }

    impl<S: TableSource> Render for DropProbe<S> {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let dropped = self.dropped.clone();
            div()
                .relative()
                .size_full()
                .child(self.table.clone())
                .child(
                    div()
                        .id("drop-probe")
                        .absolute()
                        .top_0()
                        .left(px(100.))
                        .size(px(50.))
                        .on_drop(move |pin: &DraggedPin, _, _| {
                            *dropped.borrow_mut() = Some(pin.clone())
                        }),
                )
        }
    }

    #[gpui::test]
    async fn a_press_on_a_selection_drags_all_of_it(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let dropped = Rc::new(RefCell::new(None));
        let kept = dropped.clone();
        let (probe, cx) = cx.add_window_view(move |_, cx| DropProbe {
            table: cx.new(|cx| {
                let mut table =
                    TableState::new(TableDelegate::new(Rows::default(), px(800.), cx), cx);
                table.set_viewport(seen_from(px(0.)));
                table
            }),
            dropped: kept,
        });
        let view = probe.read_with(cx, |probe, _| probe.table.clone());
        let (row, head) = view.update_in(cx, |table, window, cx| {
            let metrics = cx.theme().metrics;
            (
                snapped(table.delegate.row_height(metrics), window),
                snapped(metrics.header, window),
            )
        });
        let first = point(px(20.), head + row / 2.);
        let second = point(first.x, first.y + row);
        let third = point(first.x, first.y + row * 2.);
        let target = point(px(125.), px(20.));
        let outside = point(px(300.), px(300.));
        let (plain, left) = (Modifiers::default(), MouseButton::Left);
        let secondary = Modifiers {
            control: true,
            platform: true,
            ..Modifiers::default()
        };
        let picked =
            |cx: &mut VisualTestContext| view.read_with(cx, |table, _| table.delegate.picked());
        let drag = |from, cx: &mut VisualTestContext| {
            cx.simulate_mouse_move(from, None, plain);
            cx.simulate_mouse_down(from, left, plain);
            cx.simulate_mouse_move(target, left, plain);
            cx.simulate_mouse_up(target, left, plain);
            let dropped = dropped
                .borrow_mut()
                .take()
                .expect("the probe takes the drop");
            let ids = dropped
                .pins()
                .iter()
                .map(|pin| pin.id.clone())
                .collect::<Vec<_>>();
            (ids, dropped.spot(ROWS).map(|spot| spot.index))
        };
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });

        assert_eq!(
            drag(first, cx),
            (vec!["0".into(), "2".into()], Some(0)),
            "a selection drags from the row it was pressed on"
        );
        assert_eq!(picked(cx), [0, 2], "a drag leaves the selection alone");

        // Cancelling a drag outside any drop target keeps the selection intact.
        cx.simulate_mouse_move(first, None, plain);
        cx.simulate_mouse_down(first, left, plain);
        cx.simulate_mouse_move(outside, left, plain);
        cx.simulate_mouse_up(outside, left, plain);
        assert!(dropped.borrow().is_none());
        assert_eq!(picked(cx), [0, 2], "a cancelled drag keeps the selection");

        // A modifier click on a selected row toggles it out instead of collapsing to it.
        cx.simulate_click(third, secondary);
        assert_eq!(picked(cx), [0], "a secondary click toggles the row out");

        view.update(cx, |table, cx| {
            table.delegate.pick(2, false, true);
            cx.notify();
        });
        cx.simulate_click(first, plain);
        assert_eq!(picked(cx), [0], "a click narrows the selection to its row");

        assert_eq!(drag(second, cx), (vec!["1".into()], Some(1)));
        assert_eq!(picked(cx), [1]);
    }

    /// A list of album rows, which drag alone rather than as a group.
    struct AlbumRows;

    impl TableSource for AlbumRows {
        type Field = Name;

        fn columns(&self) -> &'static [ColumnSpec<Self::Field>] {
            COLUMNS
        }

        fn rows(&self, _cx: &App) -> usize {
            5
        }

        fn cell(&self, _cell: Cell<Self::Field>, _cx: &mut App) -> AnyElement {
            div().into_any_element()
        }

        fn picking(&self) -> bool {
            true
        }

        fn pin(&self, row: usize, _cx: &App) -> Option<Pin> {
            Some(Pin::new(PinKind::Album, row.to_string(), row.to_string()))
        }
    }

    #[gpui::test]
    async fn dragging_an_album_narrows_a_multi_selection_to_that_album(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let dropped = Rc::new(RefCell::new(None));
        let kept = dropped.clone();
        let (probe, cx) = cx.add_window_view(move |_, cx| DropProbe {
            table: cx.new(|cx| {
                let mut table = TableState::new(TableDelegate::new(AlbumRows, px(800.), cx), cx);
                table.set_viewport(seen_from(px(0.)));
                table
            }),
            dropped: kept,
        });
        let view = probe.read_with(cx, |probe, _| probe.table.clone());
        let (row, head) = view.update_in(cx, |table, window, cx| {
            let metrics = cx.theme().metrics;
            (
                snapped(table.delegate.row_height(metrics), window),
                snapped(metrics.header, window),
            )
        });
        let first = point(px(20.), head + row / 2.);
        let target = point(px(125.), px(20.));
        let (plain, left) = (Modifiers::default(), MouseButton::Left);

        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });

        cx.simulate_mouse_move(first, None, plain);
        cx.simulate_mouse_down(first, left, plain);
        cx.simulate_mouse_move(target, left, plain);
        cx.simulate_mouse_up(target, left, plain);

        let pin = dropped
            .borrow_mut()
            .take()
            .expect("the probe takes the drop");
        assert!(!pin.is_group());
        let ids: Vec<_> = pin.pins().iter().map(|pin| pin.id.clone()).collect();
        assert_eq!(ids, vec!["0".to_string()]);
        let picked = view.read_with(cx, |table, _| table.delegate.picked());
        assert_eq!(
            picked,
            [0],
            "dragging one album from a selection leaves only that album selected"
        );
    }

    #[gpui::test]
    async fn a_dragged_selection_keeps_sorted_and_filtered_order(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let dropped = Rc::new(RefCell::new(None));
        let kept = dropped.clone();
        let (probe, cx) = cx.add_window_view(move |_, cx| DropProbe {
            table: cx.new(|cx| {
                let mut delegate = TableDelegate::new(Rows::default(), px(800.), cx).with_sort(
                    Name,
                    Sort::Descending,
                    cx,
                );
                delegate.set_query("odd", cx);
                let mut table = TableState::new(delegate, cx);
                table.set_viewport(seen_from(px(0.)));
                table
            }),
            dropped: kept,
        });
        let view = probe.read_with(cx, |probe, _| probe.table.clone());
        let (row, head) = view.update_in(cx, |table, window, cx| {
            let metrics = cx.theme().metrics;
            (
                snapped(table.delegate.row_height(metrics), window),
                snapped(metrics.header, window),
            )
        });
        let first = point(px(20.), head + row / 2.);
        let target = point(px(125.), px(20.));
        let (plain, left) = (Modifiers::default(), MouseButton::Left);

        // Pick in reverse of displayed order (995 then 999); displayed order is [999, 997, 995, ...].
        view.update(cx, |table, cx| {
            table.delegate.pick(995, false, false);
            table.delegate.pick(999, false, true);
            cx.notify();
        });
        cx.simulate_mouse_move(first, None, plain);
        cx.simulate_mouse_down(first, left, plain);
        cx.simulate_mouse_move(target, left, plain);
        cx.simulate_mouse_up(target, left, plain);

        let dropped = dropped
            .borrow_mut()
            .take()
            .expect("the probe takes the drop");
        let ids: Vec<_> = dropped.pins().iter().map(|pin| pin.id.clone()).collect();
        assert_eq!(ids, vec!["999".to_string(), "995".to_string()]);
        assert!(dropped.is_group());
    }

    #[gpui::test]
    async fn a_drag_does_not_carry_a_group_after_selection_leaves_the_pressed_row(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let dropped = Rc::new(RefCell::new(None));
        let kept = dropped.clone();
        let (probe, cx) = cx.add_window_view(move |_, cx| DropProbe {
            table: cx.new(|cx| {
                let mut table =
                    TableState::new(TableDelegate::new(Rows::default(), px(800.), cx), cx);
                table.set_viewport(seen_from(px(0.)));
                table
            }),
            dropped: kept,
        });
        let view = probe.read_with(cx, |probe, _| probe.table.clone());
        let (row, head) = view.update_in(cx, |table, window, cx| {
            let metrics = cx.theme().metrics;
            (
                snapped(table.delegate.row_height(metrics), window),
                snapped(metrics.header, window),
            )
        });
        let first = point(px(20.), head + row / 2.);
        let target = point(px(125.), px(20.));
        let (plain, left) = (Modifiers::default(), MouseButton::Left);

        // Press row 0 while {0, 2} are selected, then move the selection via keyboard away from 0.
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });
        cx.simulate_mouse_move(first, None, plain);
        cx.simulate_mouse_down(first, left, plain);
        view.update_in(cx, |table, window, cx| {
            table.select_next(&SelectNext, window, cx);
        });
        cx.simulate_mouse_move(target, left, plain);
        cx.simulate_mouse_up(target, left, plain);
        let pin = dropped
            .borrow_mut()
            .take()
            .expect("the probe takes the drop");
        let ids: Vec<_> = pin.pins().iter().map(|pin| pin.id.clone()).collect();
        assert_eq!(ids, vec!["0".to_string()]);
        assert!(pin.spot(ROWS).is_some());

        // Press row 0 while {0, 2} are selected, then switch to another multi-selection {1, 2}.
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });
        cx.simulate_mouse_move(first, None, plain);
        cx.simulate_mouse_down(first, left, plain);
        view.update(cx, |table, cx| {
            table.delegate.pick(1, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });
        cx.simulate_mouse_move(target, left, plain);
        cx.simulate_mouse_up(target, left, plain);
        let pin = dropped
            .borrow_mut()
            .take()
            .expect("the probe takes the drop");
        let ids: Vec<_> = pin.pins().iter().map(|pin| pin.id.clone()).collect();
        assert_eq!(ids, vec!["0".to_string()]);
        assert!(pin.spot(ROWS).is_some());

        // If the pressed row no longer matches the dragged pin, do not carry the selection group.
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            table.held_pick = Some(0);
            let stale = DraggedPin::new(
                Pin::new(PinKind::Song, "stale", "stale"),
                Some(Spot::new(ROWS, 0)),
            );
            table.begin_drag(0, &stale, cx);
            assert!(!stale.is_group());
            let ids: Vec<_> = stale.pins().iter().map(|pin| pin.id.clone()).collect();
            assert_eq!(ids, vec!["stale".to_string()]);
        });
    }

    /// A table source that records per-row `drag_pin` vs batch `drag_pins` calls, omits row 3
    /// from pins, and attaches a move origin only on `drag_pin`.
    struct CountedDragRows {
        single_calls: Rc<StdCell<usize>>,
        group_calls: Rc<RefCell<Vec<Vec<usize>>>>,
    }

    impl TableSource for CountedDragRows {
        type Field = Name;

        fn columns(&self) -> &'static [ColumnSpec<Self::Field>] {
            COLUMNS
        }

        fn rows(&self, _cx: &App) -> usize {
            5
        }

        fn cell(&self, _cell: Cell<Self::Field>, _cx: &mut App) -> AnyElement {
            div().into_any_element()
        }

        fn picking(&self) -> bool {
            true
        }

        fn pin(&self, row: usize, _cx: &App) -> Option<Pin> {
            (row != 3).then(|| {
                Pin::new(PinKind::Song, row.to_string(), row.to_string())
                    .origin(Some(DragOrigin::new("playlist")))
            })
        }

        fn drag_pin(&self, row: usize, cx: &App) -> Option<Pin> {
            self.single_calls.set(self.single_calls.get() + 1);
            self.pin(row, cx)
        }

        fn drag_pins(&self, rows: &[usize], _cx: &App) -> Vec<Pin> {
            self.group_calls.borrow_mut().push(rows.to_vec());
            rows.iter()
                .filter(|&&row| row != 3)
                .map(|&row| Pin::new(PinKind::Song, row.to_string(), row.to_string()))
                .collect()
        }
    }

    #[gpui::test]
    async fn a_group_drag_uses_drag_pins_and_preserves_singleton_origin(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            let single_calls = Rc::new(StdCell::new(0));
            let group_calls = Rc::new(RefCell::new(Vec::new()));
            let source = CountedDragRows {
                single_calls: single_calls.clone(),
                group_calls: group_calls.clone(),
            };
            let table = cx.new(|cx| TableState::new(TableDelegate::new(source, px(800.), cx), cx));

            // Multi-row group drag calls drag_pin once (pressed row) and drag_pins once with all picked rows.
            table.update(cx, |table, cx| {
                table.delegate.pick(4, false, false);
                table.delegate.pick(1, false, true);
                table.delegate.pick(0, false, true);
                table.held_pick = Some(1);
                let pin = table.delegate.source.pin(1, cx).unwrap();
                let dragged = DraggedPin::new(pin, Some(Spot::new(ROWS, 1)));
                table.begin_drag(1, &dragged, cx);

                assert!(dragged.is_group());
                let ids: Vec<_> = dragged.pins().iter().map(|pin| pin.id.clone()).collect();
                assert_eq!(ids, vec!["0".to_string(), "1".to_string(), "4".to_string()]);
                assert_eq!(single_calls.get(), 1);
                assert_eq!(*group_calls.borrow(), vec![vec![0, 1, 4]]);
            });

            // Singleton drag skips drag_pins and keeps move origin for Shift-drops.
            single_calls.set(0);
            group_calls.borrow_mut().clear();
            table.update(cx, |table, cx| {
                table.delegate.pick(2, false, false);
                let pin = table.delegate.source.pin(2, cx).unwrap();
                let dragged = DraggedPin::new(pin, Some(Spot::new(ROWS, 2)));
                table.begin_drag(2, &dragged, cx);

                assert!(!dragged.is_group());
                let pins = dragged.pins();
                assert_eq!(pins.len(), 1);
                assert_eq!(pins[0].id, "2");
                assert!(pins[0].origin.is_some());
                assert_eq!(single_calls.get(), 1);
                assert!(group_calls.borrow().is_empty());
            });

            // A multi-row selection with only one pinnable row falls back to the pressed row's pin with origin.
            single_calls.set(0);
            group_calls.borrow_mut().clear();
            table.update(cx, |table, cx| {
                table.delegate.pick(2, false, false);
                table.delegate.pick(3, false, true);
                table.held_pick = Some(2);
                let pin = table.delegate.source.pin(2, cx).unwrap();
                let dragged = DraggedPin::new(pin, Some(Spot::new(ROWS, 2)));
                table.begin_drag(2, &dragged, cx);

                assert!(!dragged.is_group());
                let pins = dragged.pins();
                assert_eq!(pins.len(), 1);
                assert_eq!(pins[0].id, "2");
                assert!(pins[0].origin.is_some());
                assert_eq!(single_calls.get(), 1);
                assert_eq!(*group_calls.borrow(), vec![vec![2, 3]]);
            });
        });
    }

    /// Drags from the first row to `to` and lets go there, answering the gap the table marked on
    /// the way and every move of several rows it asked for.
    fn drag_selection(
        view: &Entity<TableState<Rows>>,
        cx: &mut VisualTestContext,
        (from, to): (Point<Pixels>, Point<Pixels>),
        midway: impl FnOnce(&mut VisualTestContext),
    ) -> (Option<usize>, Vec<(Vec<usize>, usize)>) {
        let moved = Rc::new(RefCell::new(Vec::new()));
        let kept = moved.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(view, move |_, event: &TableEvent, _| {
                if let TableEvent::MovedMany { rows, gap } = event {
                    kept.borrow_mut().push((rows.clone(), *gap));
                }
            })
        });
        let (plain, left) = (Modifiers::default(), MouseButton::Left);
        cx.simulate_mouse_move(from, None, plain);
        cx.simulate_mouse_down(from, left, plain);
        midway(cx);
        cx.simulate_mouse_move(to, left, plain);
        cx.simulate_mouse_move(to, left, plain);
        let marked = view.read_with(cx, |table, _| table.drop_gap);
        cx.simulate_mouse_up(to, left, plain);
        let moved = moved.borrow().clone();
        (marked, moved)
    }

    /// Dropping a picked selection between rows asks the view to move all of it.
    #[gpui::test]
    async fn a_selection_dropped_between_rows_asks_to_move_all_of_it(cx: &mut TestAppContext) {
        let (view, _, cx, row, head) = table(cx);
        let first = point(px(20.), head + row / 2.);
        // the top quarter of the fifth row is the gap before it
        let target = point(px(20.), head + row * 4. + row / 4.);
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });

        let (marked, moved) = drag_selection(&view, cx, (first, target), |_| {});

        assert_eq!(marked, Some(4), "the gap before the fifth row is marked");
        assert_eq!(moved, vec![(vec![0, 2], 4)]);
    }

    /// Picked rows that sit apart still move at a gap between them, which pulls them together.
    #[gpui::test]
    async fn a_selection_apart_moves_at_a_gap_between_its_rows(cx: &mut TestAppContext) {
        let (view, _, cx, row, head) = table(cx);
        let first = point(px(20.), head + row / 2.);
        let between = point(px(20.), head + row + row / 4.);
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });

        let (marked, moved) = drag_selection(&view, cx, (first, between), |_| {});

        assert_eq!(marked, Some(1), "the gap between the picked rows is marked");
        assert_eq!(moved, vec![(vec![0, 2], 1)]);
    }

    /// A run picked side by side offers no gap it already sits in, so dropping there moves
    /// nothing.
    #[gpui::test]
    async fn a_run_dropped_where_it_sits_moves_nothing(cx: &mut TestAppContext) {
        let (view, _, cx, row, head) = table(cx);
        let first = point(px(20.), head + row / 2.);
        let inside = point(px(20.), head + row + row / 4.);
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(1, true, false);
            cx.notify();
        });

        let (marked, moved) = drag_selection(&view, cx, (first, inside), |_| {});

        assert_eq!(marked, None);
        assert!(moved.is_empty());
    }

    /// A selection a key changes while the drag runs still moves the rows the drag captured.
    #[gpui::test]
    async fn a_selection_changed_mid_drag_moves_the_rows_the_drag_captured(
        cx: &mut TestAppContext,
    ) {
        let (view, _, cx, row, head) = table(cx);
        let first = point(px(20.), head + row / 2.);
        let gap_two = point(px(20.), head + row * 2. + row / 4.);
        let target = point(px(20.), head + row * 4. + row / 4.);
        view.update(cx, |table, cx| {
            table.delegate.pick(0, false, false);
            table.delegate.pick(2, false, true);
            cx.notify();
        });

        let (marked, moved) = drag_selection(&view, cx, (first, target), |cx| {
            let plain = Modifiers::default();
            // the first move starts the drag, which captures the picked rows
            cx.simulate_mouse_move(gap_two, MouseButton::Left, plain);
            cx.simulate_mouse_move(gap_two, MouseButton::Left, plain);
            view.update(cx, |table, cx| {
                table.delegate.pick(3, false, false);
                cx.notify();
            });
        });

        assert_eq!(marked, Some(4));
        assert_eq!(
            moved,
            vec![(vec![0, 2], 4)],
            "the rows the drag captured move, not the rows picked since"
        );
    }

    /// Ten named rows on three discs of four, four and two rows.
    struct Discs;

    impl TableSource for Discs {
        type Field = Name;

        fn columns(&self) -> &'static [ColumnSpec<Self::Field>] {
            COLUMNS
        }

        fn rows(&self, _cx: &App) -> usize {
            10
        }

        fn cell(&self, _cell: Cell<Self::Field>, _cx: &mut App) -> AnyElement {
            div().into_any_element()
        }

        fn compare(&self, _field: Self::Field, a: usize, b: usize, _cx: &App) -> Ordering {
            a.cmp(&b)
        }

        fn name(&self, row: usize, _cx: &App) -> Option<SharedString> {
            Some(format!("Row {row}").into())
        }

        fn section(&self, row: usize, _cx: &App) -> Option<u32> {
            Some(row as u32 / 4)
        }

        fn heading(&self, section: u32, _cx: &App) -> SharedString {
            format!("Disc {section}").into()
        }
    }

    /// The place and the set size each named node reports on Windows and Linux: the size is
    /// AccessKit's `size_of_set_from_container`, the first size met above the node, generic
    /// containers skipped, with 0 read as none.
    fn reported_sizes(cx: &mut VisualTestContext) -> Vec<(String, Option<u64>, Option<u64>)> {
        let json = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("a frame drawn with a screen reader connected sends its tree");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("the tree is JSON");
        let nodes = tree["nodes"].as_object().expect("the tree lists its nodes");
        let mut parents = HashMap::new();
        for (key, node) in nodes {
            for child in node["children"].as_array().into_iter().flatten() {
                if let Some(child) = child.as_str() {
                    parents.insert(child.to_owned(), key.clone());
                }
            }
        }
        nodes
            .iter()
            .filter_map(|(key, node)| {
                let label = node["aria"]["label"].as_str()?.to_owned();
                let mut size = None;
                let mut at = parents.get(key);
                while let Some(parent) = at {
                    let above = &nodes[parent.as_str()]["aria"];
                    if above["role"] != "GenericContainer"
                        && let Some(found) = above["size_of_set"].as_u64()
                    {
                        size = Some(found);
                        break;
                    }
                    at = parents.get(parent);
                }
                let place = node["aria"]["position_in_set"].as_u64();
                Some((label, place, size.filter(|size| *size > 0)))
            })
            .collect()
    }

    #[gpui::test]
    async fn only_the_rows_read_the_row_count(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let (_view, cx) = cx.add_window_view(|_, cx| {
            let mut table = TableState::new(TableDelegate::new(Discs, px(800.), cx), cx);
            // tall enough to draw every row and heading
            table.set_viewport(Viewport {
                height: px(2000.),
                ..seen_from(px(0.))
            });
            table
        });
        cx.update(|window, _| {
            window.set_a11y_active_for_test(true);
            window.refresh();
        });
        cx.run_until_parked();
        let sizes = reported_sizes(cx);
        let of = |label: &str| {
            sizes
                .iter()
                .find(|(name, _, _)| name == label)
                .map(|(_, place, size)| (*place, *size))
                .unwrap_or_else(|| panic!("no node named {label}: {sizes:?}"))
        };
        // the rows run on across the discs, 1 to 10 of 10
        assert_eq!(of("Row 0"), (Some(0), Some(10)), "{sizes:?}");
        assert_eq!(of("Row 4"), (Some(4), Some(10)), "{sizes:?}");
        assert_eq!(of("Row 9"), (Some(9), Some(10)), "{sizes:?}");
        // the head, the column headers and the disc headings are not rows
        assert_eq!(of("Disc 1"), (None, None), "{sizes:?}");
        assert_eq!(of(&t!("table-columns")), (None, None), "{sizes:?}");
        // whatever is not a row reads no count at all
        let stray: Vec<_> = sizes
            .iter()
            .filter(|(_, place, size)| place.is_none() && size.is_some())
            .collect();
        assert!(
            stray.is_empty(),
            "nodes that are not rows read a count: {stray:?}"
        );

        // a screen reader pointing at a row or a heading finds it, not a group over it
        let json = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("a tree");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("the tree is JSON");
        let groups: Vec<[f64; 4]> = nodes_with(&tree, "RowGroup")
            .into_iter()
            .map(|node| bounds(node).expect("a group has bounds"))
            .collect();
        assert_eq!(groups.len(), 3, "a group for each disc: {groups:?}");
        for (ix, a) in groups.iter().enumerate() {
            for b in &groups[ix + 1..] {
                assert!(
                    a[3] <= b[1] || b[3] <= a[1],
                    "two groups overlap: {a:?} and {b:?}"
                );
            }
        }
        for label in ["Row 1", "Disc 1", "Row 5", "Disc 2"] {
            let node = labelled(&tree, label);
            let at = bounds(node).expect("a labelled node has bounds");
            let point = ((at[0] + at[2]) / 2., (at[1] + at[3]) / 2.);
            assert_eq!(
                hit(&tree, point).and_then(|node| node["aria"]["label"].as_str()),
                Some(label),
                "a point on {label} finds another node"
            );
        }
    }

    /// The nodes of `tree` whose role is `role`.
    fn nodes_with<'a>(tree: &'a serde_json::Value, role: &str) -> Vec<&'a serde_json::Value> {
        tree["nodes"]
            .as_object()
            .expect("the tree lists its nodes")
            .values()
            .filter(|node| node["aria"]["role"] == role)
            .collect()
    }

    /// The node of `tree` named `label`.
    fn labelled<'a>(tree: &'a serde_json::Value, label: &str) -> &'a serde_json::Value {
        tree["nodes"]
            .as_object()
            .expect("the tree lists its nodes")
            .values()
            .find(|node| node["aria"]["label"] == label)
            .unwrap_or_else(|| panic!("no node named {label}"))
    }

    /// A node's bounds as left, top, right and bottom.
    fn bounds(node: &serde_json::Value) -> Option<[f64; 4]> {
        let edges: Vec<f64> = node["bounds"]
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_f64)
            .collect();
        edges.try_into().ok()
    }

    /// The node a screen reader finds at `point`, as AccessKit's `hit_test` searches: from the
    /// top, the children last to first, and a node's own bounds only once all of its
    /// descendants missed.
    fn hit(tree: &serde_json::Value, point: (f64, f64)) -> Option<&serde_json::Value> {
        fn visit<'a>(
            nodes: &'a serde_json::Map<String, serde_json::Value>,
            key: &str,
            point: (f64, f64),
        ) -> Option<&'a serde_json::Value> {
            let node = &nodes[key];
            for child in node["children"].as_array().into_iter().flatten().rev() {
                if let Some(found) = child.as_str().and_then(|child| visit(nodes, child, point)) {
                    return Some(found);
                }
            }
            bounds(node)
                .filter(|at| {
                    at[0] <= point.0 && point.0 < at[2] && at[1] <= point.1 && point.1 < at[3]
                })
                .map(|_| node)
        }
        let nodes = tree["nodes"].as_object().expect("the tree lists its nodes");
        let children: HashSet<&str> = nodes
            .values()
            .flat_map(|node| node["children"].as_array().into_iter().flatten())
            .filter_map(serde_json::Value::as_str)
            .collect();
        nodes
            .keys()
            .filter(|key| !children.contains(key.as_str()))
            .find_map(|root| visit(nodes, root, point))
    }

    fn seen_from(top: Pixels) -> Viewport {
        Viewport {
            top,
            height: px(400.),
            ..Viewport::default()
        }
    }

    /// A window laid out as the shell lays it out, drawn out of order: the player bar first, a
    /// page with a toolbar button over a song table, a sidebar button and a title bar button.
    struct Shell {
        main: FocusHandle,
        table: Entity<TableState<Rows>>,
        back: FocusHandle,
        nav: FocusHandle,
        sort: FocusHandle,
        play: FocusHandle,
    }

    impl Render for Shell {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            use crate::{JumpsRegions as _, Region, Regioned as _, TabThroughWindow as _};
            let stop = |handle: &FocusHandle| div().track_focus(handle);
            div()
                .key_context("Shell")
                .track_focus(&self.main)
                .tabs_through_window()
                .jumps_regions()
                .child(div().region(Region::PlayerBar).child(stop(&self.play)))
                .child(
                    div()
                        .region(Region::Page)
                        .child(stop(&self.sort))
                        .child(self.table.clone()),
                )
                .child(div().region(Region::Sidebar).child(stop(&self.nav)))
                .child(div().region(Region::TitleBar).child(stop(&self.back)))
        }
    }

    #[gpui::test]
    async fn tab_stops_on_a_song_table_in_page_order_and_enters_on_its_first_row_in_view(
        cx: &mut TestAppContext,
    ) {
        use gpui::KeyBinding;
        cx.update(|cx| {
            cx.set_global(Theme::dark());
            cx.bind_keys([
                KeyBinding::new("tab", crate::NextField, Some("Shell")),
                KeyBinding::new("shift-tab", crate::PreviousField, Some("Shell")),
                KeyBinding::new("f6", crate::NextRegion, Some("Shell")),
                KeyBinding::new("down", crate::SelectNext, Some(TABLE_CONTEXT)),
            ])
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let bar = cx.new(|_| Scrollbar::new(ScrollHandle::new()));
            let table = cx.new(|cx| {
                let mut table =
                    TableState::new(TableDelegate::new(Rows::default(), px(800.), cx), cx)
                        .follow(&bar, cx);
                table.set_viewport(seen_from(px(0.)));
                table
            });
            Shell {
                main: cx.focus_handle(),
                table,
                back: cx.focus_handle().tab_stop(true),
                nav: cx.focus_handle().tab_stop(true),
                sort: cx.focus_handle().tab_stop(true),
                play: cx.focus_handle().tab_stop(true),
            }
        });
        let main = shell.read_with(cx, |shell, _| shell.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        let table = shell.read_with(cx, |shell, _| shell.table.clone());
        let focused = |cx: &mut VisualTestContext, pick: fn(&Shell) -> FocusHandle| {
            let handle = shell.read_with(cx, |shell, _| pick(shell));
            cx.update(|window, _| handle.is_focused(window))
        };
        let on_table = |cx: &mut VisualTestContext| {
            let handle = table.read_with(cx, |table, _| table.focus.clone());
            cx.update(|window, _| handle.is_focused(window))
        };

        // title bar, sidebar, the page's toolbar, then the table, then the player bar
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |shell| shell.back.clone()));
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |shell| shell.nav.clone()));
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |shell| shell.sort.clone()));
        assert_eq!(
            table.read_with(cx, |table, _| table.delegate.selected),
            None
        );
        cx.simulate_keystrokes("tab");
        assert!(on_table(cx));
        cx.run_until_parked();
        // coming on from the keyboard rings the first row in view without picking it
        let picks = |cx: &mut VisualTestContext| {
            table.read_with(cx, |table, _| {
                (
                    table.delegate.selected,
                    table.delegate.marked.len(),
                    table.entry,
                )
            })
        };
        assert_eq!(picks(cx), (None, 0, Some(0)));
        // and passing on through the table leaves nothing picked behind
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |shell| shell.play.clone()));
        cx.run_until_parked();
        assert_eq!(picks(cx), (None, 0, None));
        cx.simulate_keystrokes("shift-tab");
        assert!(on_table(cx));
        cx.run_until_parked();
        assert_eq!(picks(cx), (None, 0, Some(0)));
        // the arrows go on from the ringed row and pick as they always have
        cx.simulate_keystrokes("down");
        assert_eq!(
            table.read_with(cx, |table, _| table.delegate.selected),
            Some(1)
        );
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |shell| shell.play.clone()));
        // back onto the table, the picked row stays where the keys left it
        cx.simulate_keystrokes("shift-tab");
        assert!(on_table(cx));
        cx.run_until_parked();
        assert_eq!(
            table.read_with(cx, |table, _| table.delegate.selected),
            Some(1)
        );
    }
}
