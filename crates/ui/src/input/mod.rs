use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::actions;
use gpui::{
    Action, App, Bounds, ClipboardItem, Context, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, Global, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, ShapedLine,
    SharedString, UTF16Selection, Window, point, px,
};
use unicode_segmentation::UnicodeSegmentation;

mod element;
mod history;

use history::{History, Snapshot};

actions!(
    input,
    [
        Backspace,
        BackspaceWord,
        BackspaceToStart,
        Delete,
        DeleteWord,
        DeleteToEnd,
        Left,
        Right,
        Up,
        Down,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        Paste,
        Dismiss,
        Cut,
        Copy,
        UndoEdit,
        RedoEdit,
        Space,
        ShowCharacterPalette
    ]
);

pub const INPUT_CONTEXT: &str = "Input";

const CARET: Pixels = px(2.);
const CARET_LINES: f32 = 1.25;
/// The characters DirectWrite starts a new line at.
const LINE_BREAKS: [char; 7] = [
    '\n', '\u{b}', '\u{c}', '\r', '\u{85}', '\u{2028}', '\u{2029}',
];
/// Whether the platform has an X11 or Wayland primary selection, which GPUI exposes only on
/// Linux and FreeBSD.
const PRIMARY_SELECTION: bool = cfg!(any(target_os = "linux", target_os = "freebsd"));

/// Whether the desktop lets a middle click paste the primary selection. GNOME can switch it off,
/// and `refresh_primary_paste` keeps this in step with that switch.
static PRIMARY_PASTE: AtomicBool = AtomicBool::new(true);

type Motion = fn(&str, usize) -> usize;

/// Set while a press that `keep_focus` claimed for a field is dispatched, so the field it landed
/// outside of does not let go of the focus.
#[derive(Default)]
struct Kept(bool);

impl Global for Kept {}

/// Where the keyboard goes when a field or menu lets go of it with nothing earlier to hand it
/// back to. A window without focus sends shortcuts and the actions buttons dispatch only to its
/// root element, so an app points this at the view that handles them.
pub struct FocusFallback(Option<FocusHandle>);

impl Global for FocusFallback {}

/// Re-reads GNOME's middle-click paste switch through the settings portal and repaints every
/// window when it changed. A desktop that does not expose the switch keeps middle-click paste on.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn refresh_primary_paste(cx: &mut App) {
    use gpui::AppContext as _;

    cx.spawn(async move |cx| {
        let enabled = cx
            .background_spawn(async {
                let settings = ashpd::desktop::settings::Settings::new().await.ok()?;
                settings
                    .read::<bool>("org.gnome.desktop.interface", "gtk-enable-primary-paste")
                    .await
                    .ok()
            })
            .await
            .unwrap_or(true);
        if PRIMARY_PASTE.swap(enabled, Ordering::Relaxed) != enabled {
            cx.update(|cx| cx.refresh_windows());
        }
    })
    .detach();
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub fn refresh_primary_paste(_cx: &mut App) {}

/// Keeps the focused field focused through the press being dispatched now. A panel that hangs
/// off a field, such as a `Dropdown` under it, calls this from a capture listener.
pub(crate) fn keep_focus(window: &mut Window, cx: &mut App) {
    cx.set_global(Kept(true));
    // The field decides in a call deferred before this one, and the hold outlives it by one more
    // deferral whichever of the two listeners ran first.
    window.defer(cx, |window, cx| {
        window.defer(cx, |_, cx| cx.set_global(Kept(false)))
    });
}

impl FocusFallback {
    /// Makes `fallback` the place `release` hands the keyboard to. `None` leaves the window
    /// without focus instead.
    pub fn set(fallback: Option<FocusHandle>, cx: &mut App) {
        if cx.try_global::<Self>().map(|kept| &kept.0) == Some(&fallback) {
            return;
        }
        cx.set_global(Self(fallback));
    }

    pub fn get(cx: &App) -> Option<FocusHandle> {
        cx.try_global::<Self>()
            .and_then(|fallback| fallback.0.clone())
    }

    /// Takes the keyboard from whatever holds it and gives it to the focus fallback at once, so
    /// an action dispatched before the next frame still finds its handler.
    pub fn release(window: &mut Window, cx: &mut App) {
        match Self::get(cx) {
            Some(fallback) => window.focus(&fallback, cx),
            None => window.blur(cx),
        }
    }
}

/// Moving focus from code that runs while a frame draws.
pub trait FocusAfterFrame {
    /// Moves focus here once the frame being drawn has finished. Code that runs while a frame
    /// draws calls this rather than `Window::focus`, because moving focus mid-frame reports two
    /// focused nodes to the accessibility tree and a debug build panics on that.
    fn focus_after_frame(&self, window: &mut Window, cx: &mut App);
}

impl FocusAfterFrame for FocusHandle {
    fn focus_after_frame(&self, window: &mut Window, cx: &mut App) {
        let focus = self.clone();
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
    }
}

/// Whether a middle click in a field pastes the primary selection right now.
fn primary_paste() -> bool {
    PRIMARY_SELECTION && PRIMARY_PASTE.load(Ordering::Relaxed)
}

/// `text` on one line: every line break becomes one space, `\r\n` included. A field holds one
/// line, and GPUI on Windows draws nothing for a line with more than four line breaks.
pub fn single_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(LINE_BREAKS, " ")
}

fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn clamp_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = clamp_offset(text, range.start);
    start..clamp_offset(text, range.end).max(start)
}

/// The stretch of `bounds` between the carets at `range.start` and `range.end` of a `line` drawn
/// from `left`. In right-to-left text the caret at the start sits right of the one at the end, so
/// the two are taken in whichever order they fall.
fn span(
    line: &ShapedLine,
    range: Range<usize>,
    left: Pixels,
    bounds: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let start = left + line.x_for_index(range.start);
    let end = left + line.x_for_index(range.end);
    Bounds::from_corners(
        point(start.min(end), bounds.top()),
        point(start.max(end), bounds.bottom()),
    )
}

const MASK: &str = "•";

fn mask_map(content: &str) -> Vec<usize> {
    let mut map = vec![0usize; content.len() + 1];
    let mut display = 0usize;
    for (start, grapheme) in content.grapheme_indices(true) {
        map[start..start + grapheme.len()].fill(display);
        display += MASK.len();
    }
    map[content.len()] = display;
    map
}

pub(crate) fn masked_text(content: &str) -> (SharedString, Vec<usize>) {
    let mut text = String::with_capacity(content.len());
    for _ in content.graphemes(true) {
        text.push_str(MASK);
    }
    (text.into(), mask_map(content))
}

fn content_at(content: &str, display: usize) -> usize {
    let map = mask_map(content);
    let at = map.partition_point(|&offset| offset < display);
    at.min(content.len())
}

fn previous_boundary(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text.grapheme_indices(true)
        .map(|(index, _)| index)
        .rev()
        .find(|&index| index < offset)
        .unwrap_or(0)
}

fn next_boundary(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    text.grapheme_indices(true)
        .map(|(index, _)| index)
        .find(|&index| index > offset)
        .unwrap_or(text.len())
}

/// What a stretch of text between two word boundaries holds, which decides where word motion
/// stops.
#[derive(Clone, Copy, PartialEq)]
enum Piece {
    Word,
    Space,
    Punctuation,
}

impl Piece {
    fn of(segment: &str) -> Self {
        match (
            segment.chars().any(char::is_alphanumeric),
            segment.chars().all(char::is_whitespace),
        ) {
            (true, _) => Self::Word,
            (false, true) => Self::Space,
            (false, false) => Self::Punctuation,
        }
    }
}

/// The stretches of `text` between its Unicode word boundaries, by their byte range.
fn pieces(text: &str) -> impl DoubleEndedIterator<Item = (Range<usize>, Piece)> + '_ {
    text.split_word_bound_indices()
        .map(|(start, segment)| (start..start + segment.len(), Piece::of(segment)))
}

/// Where word motion towards the start stops: past any spaces, at the start of the word before
/// the caret, or of the run of punctuation before it.
fn previous_word(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    let mut stop = offset;
    let mut kind = None;
    for (range, piece) in pieces(text).rev().filter(|(range, _)| range.start < offset) {
        match (kind, piece) {
            (None, Piece::Space) => {}
            (None, piece) => kind = Some(piece),
            (Some(Piece::Punctuation), Piece::Punctuation) => {}
            (Some(_), _) => break,
        }
        stop = range.start;
    }
    stop
}

/// Where word motion towards the end stops: past any spaces, at the end of the word after the
/// caret, or of the run of punctuation after it.
fn next_word(text: &str, offset: usize) -> usize {
    let offset = clamp_offset(text, offset);
    let mut stop = offset;
    let mut kind = None;
    for (range, piece) in pieces(text).filter(|(range, _)| range.end > offset) {
        match (kind, piece) {
            (None, Piece::Space) => {}
            (None, piece) => kind = Some(piece),
            (Some(Piece::Punctuation), Piece::Punctuation) => {}
            (Some(_), _) => break,
        }
        stop = range.end;
    }
    stop
}

/// The word, run of spaces or punctuation mark a double click at `offset` selects. Between a word
/// and a space the word wins.
fn word_at(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_offset(text, offset);
    let after = pieces(text).find(|(range, _)| range.contains(&offset));
    let before = pieces(text).find(|(range, _)| range.start < offset && offset <= range.end);
    after
        .clone()
        .filter(|(_, piece)| *piece != Piece::Space)
        .or(before)
        .or(after)
        .map_or(offset..offset, |(range, _)| range)
}

/// The text of `range` a copy or cut may put on a clipboard: none for an empty selection or for a
/// masked field, whose text never leaves it.
fn shareable(content: &str, range: &Range<usize>, masked: bool) -> Option<String> {
    let range = clamp_range(content, range);
    (!masked && !range.is_empty()).then(|| content[range].to_owned())
}

fn offset_from_utf16(text: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for character in text.chars() {
        if utf16 >= offset {
            break;
        }
        utf16 += character.len_utf16();
        utf8 += character.len_utf8();
    }
    utf8
}

fn offset_to_utf16(text: &str, offset: usize) -> usize {
    let mut utf16 = 0;
    let mut utf8 = 0;
    for character in text.chars() {
        if utf8 >= offset {
            break;
        }
        utf8 += character.len_utf8();
        utf16 += character.len_utf16();
    }
    utf16
}

/// Which metric sets a bordered field's height.
#[derive(Clone, Copy)]
enum Height {
    Field,
    Control,
    Compact,
}

/// What an [`Input`] emits once pasted text went in, from the clipboard or a middle click, so a
/// caller can tell a paste from typing without guessing it from the edit. The field's text is
/// already the one with the paste in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pasted;

pub struct Input {
    focus_handle: FocusHandle,
    hint: SharedString,
    /// The Fluent key of what a screen reader calls the field, when that differs from its hint.
    name: Option<SharedString>,
    icon: Option<SharedString>,
    height: Height,
    tucked: bool,
    /// What Left asks of what holds the field once the caret cannot move further left, see
    /// [`Input::left_at_start`].
    left_at_start: Option<Box<dyn Action>>,
    blurred: bool,
    /// Whether the field draws no fill or border of its own, for one that is the whole surface
    /// it sits on.
    bare: bool,
    clearable: bool,
    masked: bool,
    /// Whether the text keeps to the field's end rather than its start, as a column of numbers.
    end: bool,
    /// Whether the field holds something that was turned down, which its border shows in the
    /// danger colour until it is cleared.
    invalid: bool,
    /// The Fluent key of the muted unit drawn after the text inside the field.
    suffix: Option<SharedString>,
    /// The keystroke that focuses the field, drawn as keys at its end while it is empty.
    shortcut: Option<SharedString>,
    content: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    /// How far the text is scrolled left under the field, so the caret stays in sight when the
    /// text is wider than the field.
    scroll: Pixels,
    selecting: bool,
    selected_word: Option<Range<usize>>,
    context_menu: Option<Point<Pixels>>,
    /// A press landed outside the field while its context menu was open, during this frame. If
    /// the menu closes on that press without an item picked, the press dismissed it and the field
    /// lets go of the focus.
    pressed_out: bool,
    /// When the focus ring last came or went, so the render can fade it between the two.
    ring: crate::motion::Movement,
    /// The edits undo and redo step through.
    history: History,
    /// What the field held before the input method began the composition still under way, so the
    /// whole composition undoes as one edit. A delete that selects what it removes leaves the
    /// state before that selection here too.
    composing: Option<Snapshot>,
}

impl Input {
    pub fn new(hint: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            // a text field is a stop for Tab wherever it stands
            focus_handle: cx.focus_handle().tab_stop(true),
            hint: hint.into(),
            name: None,
            icon: None,
            height: Height::Field,
            tucked: false,
            left_at_start: None,
            blurred: false,
            bare: false,
            clearable: false,
            masked: false,
            end: false,
            invalid: false,
            suffix: None,
            shortcut: None,
            content: SharedString::default(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll: Pixels::ZERO,
            selecting: false,
            selected_word: None,
            context_menu: None,
            pressed_out: false,
            ring: crate::motion::Movement::new(false),
            history: History::default(),
            composing: None,
        }
    }

    pub fn icon(mut self, path: impl Into<SharedString>) -> Self {
        self.icon = Some(path.into());
        self
    }

    /// Includes this field in the window's Tab order outside a form.
    pub fn tab_stop(mut self) -> Self {
        self.focus_handle = self.focus_handle.tab_stop(true);
        self
    }

    pub fn compact(mut self) -> Self {
        self.height = Height::Compact;
        self
    }

    /// Matches the height of a regular button in a row of controls.
    pub fn control(mut self) -> Self {
        self.height = Height::Control;
        self
    }

    pub fn tucked(mut self) -> Self {
        self.tucked = true;
        self
    }

    /// Dispatches `action` for Left while the field is empty, or the caret sits at its start
    /// with nothing selected, as a menu's search does so Left closes its submenu.
    pub(crate) fn left_at_start(mut self, action: impl Action) -> Self {
        self.left_at_start = Some(Box::new(action));
        self
    }

    /// Marks a field that floats over content, the settings header say. It always casts a
    /// soft shadow, and draws as frosted glass rather than the flat secondary fill while
    /// `blurring` is on. The flag is usually set once at construction, so the field asks
    /// `blurring` itself at render.
    pub fn blurred(mut self) -> Self {
        self.blurred = true;
        self
    }

    /// Drops the field's fill and border and gives it a list row's height and a larger icon,
    /// for a field that fills the surface around it, such as the line atop the quick search.
    pub fn bare(mut self) -> Self {
        self.bare = true;
        self
    }

    pub fn clearable(mut self) -> Self {
        self.clearable = true;
        self
    }

    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

    /// Names the field for screen readers with the Fluent message `key`, for a field whose hint is
    /// an example rather than what it asks for. The hint is then read as the placeholder.
    pub fn name(mut self, key: impl Into<SharedString>) -> Self {
        self.name = Some(key.into());
        self
    }

    /// Keeps the text against the field's end, so numbers in fields stacked or set side by side
    /// line up by their last digit. Text too long for the field starts at its start as usual.
    pub fn align_end(mut self) -> Self {
        self.end = true;
        self
    }

    /// Draws the Fluent message `key` muted after the text inside the field, as a unit.
    pub fn suffix(mut self, key: impl Into<SharedString>) -> Self {
        self.suffix = Some(key.into());
        self
    }

    /// Changes the Fluent key of the unit drawn after the text, redrawing only when it differs.
    pub fn set_suffix(&mut self, key: Option<SharedString>, cx: &mut Context<Self>) {
        if self.suffix != key {
            self.suffix = key;
            cx.notify();
        }
    }

    /// Shows `keystroke`, the shortcut that focuses the field, as a row of keys at its end while
    /// the field is empty. It is spelled as key bindings are, such as `"secondary-f"`.
    pub fn shortcut(mut self, keystroke: impl Into<SharedString>) -> Self {
        self.shortcut = Some(keystroke.into());
        self
    }

    /// Changes the keystroke drawn at the field's end, for a shortcut the user rebinds. `None`
    /// draws none.
    pub fn set_shortcut(&mut self, keystroke: Option<SharedString>, cx: &mut Context<Self>) {
        if self.shortcut != keystroke {
            self.shortcut = keystroke;
            cx.notify();
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn set_hint(&mut self, hint: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.hint = hint.into();
        cx.notify();
    }

    /// Marks the field as holding something that was turned down, or clears the mark.
    pub fn set_invalid(&mut self, invalid: bool, cx: &mut Context<Self>) {
        if self.invalid != invalid {
            self.invalid = invalid;
            cx.notify();
        }
    }

    /// Draws the content as dots, or stops. Offsets stay content offsets either way, so the
    /// caret and the selection survive the flip.
    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        cx.notify();
    }

    fn placeholder(&self) -> SharedString {
        match self.hint.is_empty() {
            true => SharedString::default(),
            false => i18n::lookup(&self.hint, None),
        }
    }

    /// Replaces the text from outside the field, with the caret at its end. The edit history is
    /// forgotten, so an undo never brings back text from before the replacement.
    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.content = text.into();
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.composing = None;
        self.history.clear();
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    /// Empties the field from its clear button, as an edit undo can take back.
    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        self.edit_from_here();
        self.selected_range = 0..self.content.len();
        self.replace_text_in_range(None, "", window, cx);
        self.focus(window, cx);
    }

    /// Makes the next edit undo to the caret and selection as they stand now, for an edit that
    /// first selects what it removes.
    fn edit_from_here(&mut self) {
        if self.composing.is_none() {
            self.composing = Some(self.snapshot());
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn restore(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.content = snapshot.content;
        self.selected_range = clamp_range(&self.content, &snapshot.selected_range);
        self.selection_reversed = snapshot.selection_reversed;
        self.composing = None;
        // a selection an undo brings back is not offered as the primary selection again
        cx.notify();
    }

    /// Takes back the last edit. Nothing happens while the input method is composing.
    fn undo_edit(&mut self, _: &UndoEdit, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            return;
        }
        if let Some(previous) = self.history.undo(self.snapshot()) {
            self.restore(previous, cx);
        }
    }

    /// Puts back the last edit undo took back.
    fn redo_edit(&mut self, _: &RedoEdit, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            return;
        }
        if let Some(next) = self.history.redo(self.snapshot()) {
            self.restore(next, cx);
        }
    }

    fn cursor(&self) -> usize {
        match self.selection_reversed {
            true => self.selected_range.start,
            false => self.selected_range.end,
        }
    }

    /// The motion to the word before the caret. A masked field is one word throughout, so where
    /// its hidden text has spaces or punctuation never shows in where the caret stops.
    fn word_back(&self) -> Motion {
        match self.masked {
            true => |_, _| 0,
            false => previous_word,
        }
    }

    /// The motion past the word after the caret, or to the end of a masked field.
    fn word_forward(&self) -> Motion {
        match self.masked {
            true => |text, _| text.len(),
            false => next_word,
        }
    }

    /// The word a double click at `offset` selects, or everything in a masked field.
    fn word(&self, offset: usize) -> Range<usize> {
        match self.masked {
            true => 0..self.content.len(),
            false => word_at(&self.content, offset),
        }
    }

    fn step(&mut self, motion: Motion, backward: bool, cx: &mut Context<Self>) {
        let offset = match (self.selected_range.is_empty(), backward) {
            (true, _) => motion(&self.content, self.cursor()),
            (false, true) => self.selected_range.start,
            (false, false) => self.selected_range.end,
        };
        self.move_to(offset, cx);
    }

    fn extend(&mut self, motion: Motion, cx: &mut Context<Self>) {
        self.select_to(motion(&self.content, self.cursor()), cx);
    }

    fn erase(&mut self, motion: Motion, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.edit_from_here();
            self.extend(motion, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// Whether the text reads right to left, going by its first letter that has a direction. The
    /// arrow keys then move the other way through it, so the caret still goes where they point.
    fn right_to_left(&self) -> bool {
        unicode_bidi::get_base_direction(&*self.content) == unicode_bidi::Direction::Rtl
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        let start = match self.right_to_left() {
            true => self.content.len(),
            false => 0,
        };
        if let Some(action) = self.left_at_start.as_ref()
            && self.selected_range.is_empty()
            && self.cursor() == start
        {
            window.dispatch_action(action.boxed_clone(), cx);
            return;
        }
        match self.right_to_left() {
            true => self.forward(window, cx),
            false => self.back(window, cx),
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        match self.right_to_left() {
            true => self.back(window, cx),
            false => self.forward(window, cx),
        }
    }

    /// Moves the caret one character towards the start of the text.
    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = previous_boundary(&self.content, self.cursor());
            if prev == self.cursor() {
                window.play_system_bell();
                return;
            }
            self.move_to(prev, cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    /// Moves the caret one character towards the end of the text.
    fn forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = next_boundary(&self.content, self.cursor());
            if next == self.cursor() {
                window.play_system_bell();
                return;
            }
            self.move_to(next, cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        match self.right_to_left() {
            true => self.step(self.word_forward(), false, cx),
            false => self.step(self.word_back(), true, cx),
        }
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        match self.right_to_left() {
            true => self.step(self.word_back(), true, cx),
            false => self.step(self.word_forward(), false, cx),
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        let motion: Motion = match self.right_to_left() {
            true => next_boundary,
            false => previous_boundary,
        };
        self.extend(motion, cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        let motion: Motion = match self.right_to_left() {
            true => previous_boundary,
            false => next_boundary,
        };
        self.extend(motion, cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let motion: Motion = match self.right_to_left() {
            true => self.word_forward(),
            false => self.word_back(),
        };
        self.extend(motion, cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        let motion: Motion = match self.right_to_left() {
            true => self.word_back(),
            false => self.word_forward(),
        };
        self.extend(motion, cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn space(&mut self, _: &Space, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, " ", window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = previous_boundary(&self.content, self.cursor());
            if prev == self.cursor() {
                window.play_system_bell();
                return;
            }
        }
        self.erase(previous_boundary, window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = next_boundary(&self.content, self.cursor());
            if next == self.cursor() {
                window.play_system_bell();
                return;
            }
        }
        self.erase(next_boundary, window, cx);
    }

    fn backspace_word(&mut self, _: &BackspaceWord, window: &mut Window, cx: &mut Context<Self>) {
        self.erase(self.word_back(), window, cx);
    }

    fn delete_word(&mut self, _: &DeleteWord, window: &mut Window, cx: &mut Context<Self>) {
        self.erase(self.word_forward(), window, cx);
    }

    /// Erases from the caret back to the start of the field (`cmd-backspace` on macOS).
    fn backspace_to_start(
        &mut self,
        _: &BackspaceToStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.erase(|_, _| 0, window, cx);
    }

    /// Erases from the caret to the end of the field (`cmd-delete` and `ctrl-k` on macOS).
    fn delete_to_end(&mut self, _: &DeleteToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.erase(|text, _| text.len(), window, cx);
    }

    /// Puts the selected text on the clipboard, answering whether it did. A masked field never
    /// gives its text away, so copy and cut do nothing there.
    fn write_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(text) = shareable(&self.content, &self.selected_range, self.masked) else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.write_selection(cx);
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.write_selection(cx) {
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.insert_pasted(&pasted, window, cx);
    }

    /// Inserts the primary selection where a middle click landed, as X11 and Wayland apps do.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn paste_primary(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pasted) = cx.read_from_primary().and_then(|item| item.text()) else {
            return;
        };
        self.selected_word = None;
        self.move_to(self.offset_for(position), cx);
        self.insert_pasted(&pasted, window, cx);
    }

    /// Inserts pasted `text` over the selection, on one line.
    fn insert_pasted(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.history.seal();
        self.replace_text_in_range(None, &single_line(text), window, cx);
        self.history.seal();
        cx.emit(Pasted);
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn select_word(&mut self, offset: usize, cx: &mut Context<Self>) {
        let word = self.word(offset);
        self.selected_word = Some(word.clone());
        self.move_to(word.start, cx);
        self.select_to(word.end, cx);
    }

    fn select_words(&mut self, anchor: Range<usize>, offset: usize, cx: &mut Context<Self>) {
        let hovered = self.word(offset);
        self.selected_range = hovered.start.min(anchor.start)..hovered.end.max(anchor.end);
        self.selection_reversed = offset < anchor.start;
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        self.publish_selection(cx);
        cx.notify();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.pressed_out = false;
        self.focus(window, cx);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if event.button == MouseButton::Middle {
            self.context_menu = None;
            self.paste_primary(event.position, window, cx);
            return;
        }
        if event.button == MouseButton::Right {
            self.context_menu = Some(event.position);
            window.prevent_default();
            cx.notify();
            return;
        }
        self.context_menu = None;
        self.selecting = true;
        let offset = self.offset_for(event.position);
        match (event.click_count, event.modifiers.shift) {
            (0 | 1, true) => {
                self.selected_word = None;
                self.select_to(offset, cx);
            }
            (0 | 1, false) => {
                self.selected_word = None;
                self.move_to(offset, cx);
            }
            (2, _) => self.select_word(self.character_for(event.position), cx),
            _ => {
                self.selected_word = None;
                self.select_all(&SelectAll, window, cx);
            }
        }
    }

    /// Lets go of the focus when a press lands outside the field, so a click on the page around
    /// it stops the typing. The decision waits until the press has been dispatched, so whatever
    /// focusable thing it hit keeps the focus and a panel hanging off the field can hold it with
    /// `keep_focus`. With the context menu open the press may pick one of its items, so the
    /// decision waits for `context_menu_closed`. A press the menu takes without closing, as on
    /// its padding, is forgotten by the next frame, so a later Escape keeps the focus.
    fn on_mouse_down_out(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context_menu.is_some() {
            self.pressed_out = true;
            cx.on_next_frame(window, |this, _, _| this.pressed_out = false);
            return;
        }
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let field = cx.entity().downgrade();
        let focus = self.focus_handle.clone();
        window.defer(cx, move |window, cx| {
            let kept = cx.try_global::<Kept>().is_some_and(|kept| kept.0);
            if kept || !focus.is_focused(window) {
                return;
            }
            FocusFallback::release(window, cx);
            field
                .update(cx, |this, cx| {
                    this.selecting = false;
                    cx.notify();
                })
                .ok();
        });
    }

    /// Closes the context menu. A pick clears the menu before this runs, so a menu still open
    /// here was dismissed, and one dismissed by a press outside takes the focus with it. Escape
    /// leaves the focus in the field.
    fn context_menu_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dismissed = self.context_menu.take().is_some();
        let pressed_out = std::mem::take(&mut self.pressed_out);
        if dismissed && pressed_out && self.focus_handle.is_focused(window) {
            self.selecting = false;
            FocusFallback::release(window, cx);
        }
        cx.notify();
    }

    /// Extends a drag selection to the text under `position`, which may lie outside the field.
    /// Past either edge it reaches into the text scrolled out of sight there, and the caret then
    /// scrolls that text into view, so every move beyond the edge reveals more of it.
    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        match self.selected_word.clone() {
            Some(anchor) => self.select_words(anchor, self.character_for(position), cx),
            None => self.select_to(self.offset_for(position), cx),
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
        self.selected_word = None;
    }

    /// The caret position nearest to `position`.
    fn offset_for(&self, position: Point<Pixels>) -> usize {
        self.offset_at(position, false)
    }

    /// Where the character under `position` starts, so a double click picks the word it landed
    /// on rather than the one past the nearest caret position.
    fn character_for(&self, position: Point<Pixels>) -> usize {
        self.offset_at(position, true)
    }

    /// The text offset at `position`. A point left of the line takes its visual start, which is
    /// the logical end of right-to-left text.
    fn offset_at(&self, position: Point<Pixels>, under: bool) -> usize {
        let Some((bounds, line)) = self.last_bounds.as_ref().zip(self.last_layout.as_ref()) else {
            return 0;
        };
        let x = position.x - bounds.left();
        let offset = under
            .then(|| line.index_for_x(x))
            .flatten()
            .unwrap_or_else(|| line.closest_index_for_x(x));
        match self.masked && !self.content.is_empty() {
            true => content_at(&self.content, offset),
            false => clamp_offset(&self.content, offset),
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.history.seal();
        let offset = clamp_offset(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.history.seal();
        let offset = clamp_offset(&self.content, offset);
        match self.selection_reversed {
            true => self.selected_range.start = offset,
            false => self.selected_range.end = offset,
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        self.publish_selection(cx);
        cx.notify();
    }

    /// Offers the selected text as the primary selection, so a middle click pastes it in other
    /// apps. A masked field never offers its text.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn publish_selection(&self, cx: &mut Context<Self>) {
        let Some(text) = shareable(&self.content, &self.selected_range, self.masked) else {
            return;
        };
        cx.write_to_primary(ClipboardItem::new_string(text));
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let range = clamp_range(&self.content, range);
        offset_to_utf16(&self.content, range.start)..offset_to_utf16(&self.content, range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = offset_from_utf16(&self.content, range.start);
        start..offset_from_utf16(&self.content, range.end).max(start)
    }

    fn edited_range(&self, range_utf16: Option<&Range<usize>>) -> Range<usize> {
        let range = range_utf16
            .map(|range| self.range_from_utf16(range))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        clamp_range(&self.content, &range)
    }

    fn splice(&mut self, range: &Range<usize>, text: &str) {
        self.content =
            (self.content[..range.start].to_owned() + text + &self.content[range.end..]).into();
    }
}

impl EventEmitter<Pasted> for Input {}

impl Focusable for Input {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = clamp_range(&self.content, &self.range_from_utf16(&range_utf16));
        actual.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
        // An input method can end a composition by keeping the marked text as it stands.
        if let Some(before) = self.composing.take()
            && before.content != self.content
        {
            self.history.record(before, None);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.composing.take().unwrap_or_else(|| self.snapshot());
        let range = self.edited_range(range_utf16.as_ref());
        self.splice(&range, text);

        let caret = range.start + text.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range.take();
        if before.content != self.content {
            let typed = (range.is_empty() && !text.is_empty()).then_some(caret);
            self.history.record(before, typed);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.marked_range.is_none() && self.composing.is_none() {
            // a composition the input method later drops must not leave the typing run open
            self.history.seal();
            self.composing = Some(self.snapshot());
        }
        let range = self.edited_range(range_utf16.as_ref());
        self.splice(&range, text);

        let caret = range.start + text.len();
        self.marked_range = (!text.is_empty()).then_some(range.start..caret);
        let selected = selected
            .map(|utf16| {
                range.start + offset_from_utf16(text, utf16.start)
                    ..range.start + offset_from_utf16(text, utf16.end)
            })
            .unwrap_or(caret..caret);
        self.selected_range = clamp_range(&self.content, &selected);
        self.selection_reversed = false;
        // A composition emptied to nothing is over, so whatever it changed is one edit.
        if self.marked_range.is_none()
            && let Some(before) = self.composing.take()
            && before.content != self.content
        {
            self.history.record(before, None);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let range = clamp_range(&self.content, &self.range_from_utf16(&range_utf16));
        let at = |offset: usize| match self.masked && !self.content.is_empty() {
            true => mask_map(&self.content)[offset],
            false => offset,
        };
        Some(span(
            line,
            at(range.start)..at(range.end),
            bounds.left() - self.scroll,
            bounds,
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        let line = self.last_layout.as_ref()?;
        let index = line.index_for_x(position.x - bounds.left())?;
        let index = match self.masked && !self.content.is_empty() {
            true => content_at(&self.content, index),
            false => clamp_offset(&self.content, index),
        };
        Some(offset_to_utf16(&self.content, index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MULTI: &str = "héllo wörld";

    #[gpui::test]
    async fn dragging_outside_extends_selection_until_release(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::Theme::dark()));
        let (field, cx) = cx.add_window_view(|_, cx| {
            let mut input = Input::new("common-search", cx);
            input.set_text(MULTI, cx);
            input
        });
        let bounds = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            field.read(cx).last_bounds.expect("field laid out")
        });
        let start = point(bounds.left(), bounds.center().y);
        let outside = point(bounds.right(), bounds.bottom() + bounds.size.height);
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(outside, MouseButton::Left, Default::default());
        let selected = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| field.read(cx).selected_range.clone())
        };
        assert_eq!(selected(cx), 0..MULTI.len());
        cx.simulate_mouse_up(outside, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(start, MouseButton::Left, Default::default());
        assert_eq!(selected(cx), 0..MULTI.len());
    }

    #[test]
    fn flattens_every_line_break() {
        assert_eq!(single_line("a\r\nb\rc\nd"), "a b c d");
        assert_eq!(single_line("a\r\n\r\nb"), "a  b");
        assert_eq!(
            single_line("a\u{2028}b\u{85}c\u{b}d\u{c}e\u{2029}f"),
            "a b c d e f"
        );
    }

    #[test]
    fn clamps_past_the_end() {
        assert_eq!(clamp_offset("", 25), 0);
        assert_eq!(clamp_offset("abc", 25), 3);
        assert_eq!(clamp_offset("abc", 2), 2);
    }

    #[test]
    fn clamps_to_char_boundaries() {
        assert_eq!(clamp_offset(MULTI, 2), 1);
        assert_eq!(clamp_offset(MULTI, 3), 3);
        assert_eq!(clamp_offset("😀", 1), 0);
        assert_eq!(clamp_offset("😀", 3), 0);
        assert_eq!(clamp_offset("😀", 4), 4);
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn clamps_ranges_in_order() {
        assert_eq!(clamp_range("abc", &(9..12)), 3..3);
        assert_eq!(clamp_range("abc", &(2..1)), 2..2);
        assert_eq!(clamp_range(MULTI, &(2..7)), 1..7);
        assert_eq!(clamp_range("", &(4..25)), 0..0);
    }

    #[test]
    fn walks_char_boundaries() {
        assert_eq!(previous_boundary("", 25), 0);
        assert_eq!(next_boundary("", 25), 0);
        assert_eq!(previous_boundary(MULTI, 3), 1);
        assert_eq!(next_boundary(MULTI, 1), 3);
        assert_eq!(next_boundary("abc", 99), 3);
        assert_eq!(previous_boundary("abc", 99), 2);
    }

    #[test]
    fn walks_words_backwards() {
        assert_eq!(previous_word("", 25), 0);
        assert_eq!(previous_word("hello world", 11), 6);
        assert_eq!(previous_word("hello world", 6), 0);
        assert_eq!(previous_word("hello world   ", 14), 6);
        assert_eq!(previous_word("  ", 2), 0);
        assert_eq!(previous_word(MULTI, 13), 7);
    }

    #[test]
    fn walks_words_forwards() {
        assert_eq!(next_word("", 25), 0);
        assert_eq!(next_word("hello world", 0), 5);
        assert_eq!(next_word("hello world", 5), 11);
        assert_eq!(next_word("hello   world", 5), 13);
        assert_eq!(next_word("hello world", 99), 11);
        assert_eq!(next_word(MULTI, 0), 6);
    }

    #[test]
    fn stops_words_at_punctuation() {
        let title = "AC/DC - Live";
        assert_eq!(previous_word(title, 12), 8);
        assert_eq!(previous_word(title, 8), 6);
        assert_eq!(previous_word(title, 6), 3);
        assert_eq!(previous_word(title, 3), 2);
        assert_eq!(previous_word(title, 2), 0);
        assert_eq!(next_word(title, 0), 2);
        assert_eq!(next_word(title, 5), 7);
        assert_eq!(previous_word("wait...", 7), 4);
        assert_eq!(previous_word("don't", 5), 0);
    }

    #[test]
    fn double_click_selects_one_word() {
        let title = "AC/DC - Live";
        assert_eq!(word_at(title, 1), 0..2);
        assert_eq!(word_at(title, 2), 2..3);
        assert_eq!(word_at(title, 5), 3..5);
        assert_eq!(word_at(title, 6), 6..7);
        assert_eq!(word_at("a  b", 2), 1..3);
        assert_eq!(word_at("hello world", 5), 0..5);
        assert_eq!(word_at("", 0), 0..0);
    }

    #[test]
    fn masked_text_never_reaches_a_clipboard() {
        assert_eq!(shareable("secret", &(0..6), true), None);
        assert_eq!(
            shareable("secret", &(0..6), false).as_deref(),
            Some("secret")
        );
        assert_eq!(shareable("secret", &(3..3), false), None);
    }

    #[test]
    fn converts_utf16_offsets() {
        assert_eq!(offset_from_utf16("😀a", 2), 4);
        assert_eq!(offset_from_utf16("😀a", 99), 5);
        assert_eq!(offset_to_utf16("😀a", 4), 2);
        assert_eq!(offset_to_utf16("😀a", 99), 3);
        assert_eq!(offset_from_utf16("", 25), 0);
        assert_eq!(offset_to_utf16("", 25), 0);
    }
}
