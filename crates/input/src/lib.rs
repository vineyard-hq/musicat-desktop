use std::collections::BTreeMap;

use gpui::{App, KeyBinding, NoAction, actions};
use ui::{
    Activate, Backspace, BackspaceToStart, BackspaceWord, CHOICES_CONTEXT, Copy, Cut, Delete,
    DeleteToEnd, DeleteWord, Deselect, Dismiss, Down, End, FORM_CONTEXT, Home, INPUT_CONTEXT,
    LINK_CONTEXT, Left, MENU_CONTEXT, MENU_HEADER_CONTEXT, MoveRowDown, MoveRowUp, NextField,
    NextRegion, PRESSABLE_CONTEXT, PageDown, PageUp, Paste, PreviousField, PreviousRegion,
    REGION_CONTEXT, RedoEdit, Remove, Right, SLIDER_CONTEXT, SelectAll, SelectAllRows, SelectEnd,
    SelectFirst, SelectHome, SelectLast, SelectLeft, SelectNext, SelectPrevious, SelectRight,
    SelectWordLeft, SelectWordRight, ShowCharacterPalette, ShowContextMenu, Space, Submit,
    TAB_STRIP_CONTEXT, TABLE_CONTEXT, UndoEdit, Up, WordLeft, WordRight,
};

mod shortcuts;
mod throttle;

pub use shortcuts::{
    Section, Shortcut, assign, clear, keystroke_of, reset, shortcut, shortcuts, shown,
};
pub use throttle::Throttle;

actions!(
    musicat,
    [
        Quit,
        SignOut,
        Refresh,
        TogglePlayback,
        SongPrevious,
        SongNext,
        VolumeUp,
        VolumeDown,
        SeekBack,
        SeekForward,
        ToggleShuffle,
        ToggleRepeat,
        CycleRepeat,
        NavigateBack,
        NavigateForward,
        OpenFilter,
        OpenSearch,
        OpenSettings,
        OpenHome,
        OpenHistory,
        OpenSongs,
        OpenAlbums,
        OpenArtists,
        OpenPlaylists,
        NextSettingsTab,
        PreviousSettingsTab,
        ToggleFullscreen,
        ToggleMiniPlayer,
        RestorePlayer,
        ToggleQueue,
        ToggleLyrics,
        ToggleSidebar,
        TogglePowerbar,
        PowerbarDetails,
        PowerbarQueue,
        SearchQueue,
        ShowMembers,
        ToggleMembers,
        ShowComments,
        ToggleComments,
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        ToggleWindowFullscreen,
        Hide,
        HideOthers,
        ShowAll,
        IncreaseFontSize,
        DecreaseFontSize,
        ResetFontSize,
        Undo,
        Redo,
        ZoomIn,
        ZoomOut,
        ZoomReset
    ]
);

pub const WORKSPACE_CONTEXT: &str = "Workspace";
/// The context of the cover viewer, open above an album, playlist or artist page.
pub const COVER_VIEWER_CONTEXT: &str = "CoverViewer";
pub const SEARCH_CONTEXT: &str = "Search";
/// The settings dialog, including its search field and the equalizer.
pub const SETTINGS_CONTEXT: &str = "Settings";
pub const POWERBAR_CONTEXT: &str = "Powerbar";
/// The context of an open list of checkboxes, where Space ticks the row under the cursor and
/// Enter keeps what is ticked.
pub const CHECKLIST_CONTEXT: &str = "Checklist";
/// The context of the open page filter, the field `/` drops into. The keys a single-line field
/// has no use for walk the list the page shows, so what the query narrowed can be picked and
/// played without the query being left behind.
pub const FILTER_CONTEXT: &str = "Filter";
/// The context of the Not added yet review of an import under a playlist's songs, where Tab and
/// Shift-Tab walk its controls.
pub const REVIEW_CONTEXT: &str = "ImportReview";
/// The context of a page that shows such a review, where Tab in its song list hands the focus
/// on to the review. Tab anywhere else on the page does what it does on any page.
pub const REVIEW_PAGE_CONTEXT: &str = "ImportReviewPage";
/// The context of one row of that review. While the row itself holds the focus, Enter steps into
/// its first control, Up and Down walk the rows and Space does nothing, rather than
/// playing and pausing or walking the song list above.
pub const REVIEW_ROW_CONTEXT: &str = "ImportReviewRow";

/// The context of a grid of tiles that holds the focus, such as the library's albums. The arrow
/// keys walk its tiles, Home and End go to either end, the page keys a screenful, and Enter and
/// Space open the tile the keys reached. Space arrives as its own action, so a grid the pointer
/// focused can hand it on to play and pause.
pub const GRID_CONTEXT: &str = "CardGrid";

/// The context of a list of navigation rows that is one stop for Tab, such as the sidebar's.
/// Up and Down walk its rows, Home and End go to either end, and Enter and Space press the row
/// the keys reached, as they press any button.
pub const NAV_LIST_CONTEXT: &str = "NavList";

/// The context of the toasts, where Escape hands the focus back from a toast's button to where
/// it was before the keyboard came onto it.
pub const TOASTS_CONTEXT: &str = "Toasts";

/// The floating player owns its close and restore shortcuts only while focused.
pub const MINI_PLAYER_CONTEXT: &str = "MiniPlayer";

/// Every key binding, in precedence order: GPUI prefers the deepest matching context and,
/// within one, the binding registered last, so the macOS set at the end overrides the shared one.
/// The shortcuts come before the shared set so that a key the page takes for a list, such as
/// Up and Down, keeps the list's binding when both match. Once the list lets the key go, GPUI
/// tries the next binding, which is how the arrow keys reach the volume and seek shortcuts.
/// `overrides` holds the keys the user chose for shortcuts under Settings, Keybinds, by
/// shortcut id. A shortcut missing from it keeps its defaults, and an empty list unbinds it.
pub fn bindings(overrides: &BTreeMap<String, Vec<String>>, cx: &App) -> Vec<KeyBinding> {
    let mut bindings = shortcuts::bindings(overrides, cx);
    bindings.extend(shared());
    bindings.extend(regions());
    bindings.extend(choices());
    if cfg!(target_os = "macos") {
        bindings.extend(macos());
    }
    bindings
}

/// Where the keys walk the list a page shows: on the page itself, away from any text field,
/// menu, form, table or search of its own, each of which answers them first, and away from the
/// player bar and the toasts, whose controls never send the keyboard into the page.
fn browsing() -> String {
    let player_bar = ui::Region::PlayerBar.predicate();
    let toasts = ui::Region::Toasts.predicate();
    format!(
        "{WORKSPACE_CONTEXT} && !{INPUT_CONTEXT} && !{MENU_CONTEXT} && !{FORM_CONTEXT} && !{TABLE_CONTEXT} && !{SEARCH_CONTEXT} && !({player_bar}) && !({toasts})"
    )
}

/// Where the keys that walk a page's list apply: as [`browsing`], and away from the sidebar and
/// the panel beside the page too, whose lists keep their own walk, so a key pressed in either
/// never moves through the page's list behind it.
fn walking() -> String {
    let sidebar = ui::Region::Sidebar.predicate();
    let panel = ui::Region::Panel.predicate();
    format!("{} && !({sidebar}) && !({panel})", browsing())
}

/// Where a review row's own keys apply: in the row, but not in a text field or on a button
/// inside it, which keep the arrows, Enter and Space for themselves.
fn review_row() -> String {
    format!("{REVIEW_ROW_CONTEXT} && !{INPUT_CONTEXT} && !{PRESSABLE_CONTEXT}")
}

/// Where Tab and Shift-Tab hand the focus on from a page's song list to the import review under
/// it: in the list's table, on a page that shows a review.
fn review_hand_off() -> String {
    format!("{REVIEW_PAGE_CONTEXT} > {TABLE_CONTEXT}")
}

/// The fixed bindings every platform gets: quitting, equalizer undo, lists, menus, search, forms
/// and text editing, undo included. Both `cmd-` and `ctrl-` are registered for each shortcut.
fn shared() -> Vec<KeyBinding> {
    let editing = Some(INPUT_CONTEXT);
    let away_from_text = format!("{WORKSPACE_CONTEXT} && !{INPUT_CONTEXT}");
    let table = Some(TABLE_CONTEXT);
    let form = Some(FORM_CONTEXT);
    let search = Some(SEARCH_CONTEXT);
    let filter = Some(FILTER_CONTEXT);
    let browsing = browsing();
    let walking = walking();
    let results = format!("{SEARCH_CONTEXT} && !{INPUT_CONTEXT}");
    let settings = format!("{SETTINGS_CONTEXT} && !{MENU_CONTEXT}");
    let review_row = review_row();
    let bar_control = format!(
        "({}) > ({PRESSABLE_CONTEXT} || {LINK_CONTEXT})",
        ui::Region::PlayerBar.predicate()
    );

    vec![
        KeyBinding::new("down", SelectNext, table),
        KeyBinding::new("up", SelectPrevious, table),
        KeyBinding::new("shift-down", SelectNext, table),
        KeyBinding::new("shift-up", SelectPrevious, table),
        KeyBinding::new("pagedown", PageDown, table),
        KeyBinding::new("pageup", PageUp, table),
        KeyBinding::new("shift-pagedown", PageDown, table),
        KeyBinding::new("shift-pageup", PageUp, table),
        KeyBinding::new("home", SelectFirst, table),
        KeyBinding::new("end", SelectLast, table),
        KeyBinding::new("shift-home", SelectFirst, table),
        KeyBinding::new("shift-end", SelectLast, table),
        KeyBinding::new("cmd-a", SelectAllRows, table),
        KeyBinding::new("ctrl-a", SelectAllRows, table),
        KeyBinding::new("enter", Activate, table),
        KeyBinding::new("delete", Remove, table),
        KeyBinding::new("escape", Deselect, table),
        KeyBinding::new("alt-up", MoveRowUp, table),
        KeyBinding::new("alt-down", MoveRowDown, table),
        KeyBinding::new("down", SelectNext, Some(&walking)),
        KeyBinding::new("up", SelectPrevious, Some(&walking)),
        KeyBinding::new("shift-down", SelectNext, Some(&walking)),
        KeyBinding::new("shift-up", SelectPrevious, Some(&walking)),
        KeyBinding::new("pagedown", PageDown, Some(&walking)),
        KeyBinding::new("pageup", PageUp, Some(&walking)),
        KeyBinding::new("shift-pagedown", PageDown, Some(&walking)),
        KeyBinding::new("shift-pageup", PageUp, Some(&walking)),
        KeyBinding::new("home", SelectFirst, Some(&walking)),
        KeyBinding::new("end", SelectLast, Some(&walking)),
        KeyBinding::new("shift-home", SelectFirst, Some(&walking)),
        KeyBinding::new("shift-end", SelectLast, Some(&walking)),
        KeyBinding::new("cmd-a", SelectAllRows, Some(&walking)),
        KeyBinding::new("ctrl-a", SelectAllRows, Some(&walking)),
        KeyBinding::new("enter", Activate, Some(&browsing)),
        KeyBinding::new("delete", Remove, Some(&browsing)),
        KeyBinding::new("escape", Deselect, Some(&browsing)),
        KeyBinding::new("down", SelectNext, Some(GRID_CONTEXT)),
        KeyBinding::new("up", SelectPrevious, Some(GRID_CONTEXT)),
        KeyBinding::new("left", SelectLeft, Some(GRID_CONTEXT)),
        KeyBinding::new("right", SelectRight, Some(GRID_CONTEXT)),
        KeyBinding::new("home", SelectFirst, Some(GRID_CONTEXT)),
        KeyBinding::new("end", SelectLast, Some(GRID_CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(GRID_CONTEXT)),
        KeyBinding::new("pageup", PageUp, Some(GRID_CONTEXT)),
        KeyBinding::new("enter", Activate, Some(GRID_CONTEXT)),
        // Space opens the tile the keys reached, and plays and pauses in a grid a click focused
        KeyBinding::new("space", Space, Some(GRID_CONTEXT)),
        KeyBinding::new("down", SelectNext, filter),
        KeyBinding::new("up", SelectPrevious, filter),
        KeyBinding::new("shift-down", SelectNext, filter),
        KeyBinding::new("shift-up", SelectPrevious, filter),
        KeyBinding::new("pagedown", PageDown, filter),
        KeyBinding::new("pageup", PageUp, filter),
        KeyBinding::new("shift-pagedown", PageDown, filter),
        KeyBinding::new("shift-pageup", PageUp, filter),
        KeyBinding::new("enter", Activate, filter),
        KeyBinding::new("down", SelectNext, search),
        KeyBinding::new("up", SelectPrevious, search),
        KeyBinding::new("left", SelectLeft, Some(&results)),
        KeyBinding::new("right", SelectRight, Some(&results)),
        KeyBinding::new("enter", Activate, Some(&results)),
        KeyBinding::new("shift-enter", SearchQueue, Some(&results)),
        KeyBinding::new("escape", Deselect, Some(&results)),
        KeyBinding::new("ctrl-tab", NextSettingsTab, Some(&settings)),
        KeyBinding::new("ctrl-shift-tab", PreviousSettingsTab, Some(&settings)),
    ]
    .into_iter()
    .chain(menus())
    .chain([
        KeyBinding::new("escape", CloseWindow, Some(MINI_PLAYER_CONTEXT)),
        KeyBinding::new("enter", RestorePlayer, Some(MINI_PLAYER_CONTEXT)),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("down", SelectNext, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("up", SelectPrevious, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("enter", Submit, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("shift-enter", PowerbarQueue, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("ctrl-enter", PowerbarDetails, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("cmd-enter", PowerbarDetails, Some(POWERBAR_CONTEXT)),
        KeyBinding::new("cmd-z", Undo, Some(&away_from_text)),
        KeyBinding::new("ctrl-z", Undo, Some(&away_from_text)),
        KeyBinding::new("shift-cmd-z", Redo, Some(&away_from_text)),
        KeyBinding::new("shift-ctrl-z", Redo, Some(&away_from_text)),
        KeyBinding::new("ctrl-y", Redo, Some(&away_from_text)),
        KeyBinding::new("escape", Dismiss, Some(WORKSPACE_CONTEXT)),
        // Tab walks the window's tab stops from anywhere on the page; a form, a menu or a review
        // nearer the focus answers it first
        KeyBinding::new("tab", NextField, Some(WORKSPACE_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousField, Some(WORKSPACE_CONTEXT)),
        KeyBinding::new("backspace", Backspace, editing),
        KeyBinding::new("ctrl-backspace", BackspaceWord, editing),
        KeyBinding::new("delete", Delete, editing),
        KeyBinding::new("ctrl-delete", DeleteWord, editing),
        KeyBinding::new("left", Left, editing),
        KeyBinding::new("right", Right, editing),
        KeyBinding::new("ctrl-left", WordLeft, editing),
        KeyBinding::new("ctrl-right", WordRight, editing),
        KeyBinding::new("shift-left", SelectLeft, editing),
        KeyBinding::new("shift-right", SelectRight, editing),
        KeyBinding::new("shift-ctrl-left", SelectWordLeft, editing),
        KeyBinding::new("shift-ctrl-right", SelectWordRight, editing),
        KeyBinding::new("home", Home, editing),
        KeyBinding::new("end", End, editing),
        KeyBinding::new("cmd-left", Home, editing),
        KeyBinding::new("cmd-right", End, editing),
        KeyBinding::new("shift-home", SelectHome, editing),
        KeyBinding::new("shift-end", SelectEnd, editing),
        KeyBinding::new("shift-cmd-left", SelectHome, editing),
        KeyBinding::new("shift-cmd-right", SelectEnd, editing),
        KeyBinding::new("cmd-a", SelectAll, editing),
        KeyBinding::new("ctrl-a", SelectAll, editing),
        KeyBinding::new("cmd-v", Paste, editing),
        KeyBinding::new("ctrl-v", Paste, editing),
        KeyBinding::new("cmd-c", Copy, editing),
        KeyBinding::new("ctrl-c", Copy, editing),
        KeyBinding::new("cmd-x", Cut, editing),
        KeyBinding::new("ctrl-x", Cut, editing),
        KeyBinding::new("cmd-z", UndoEdit, editing),
        KeyBinding::new("ctrl-z", UndoEdit, editing),
        KeyBinding::new("shift-cmd-z", RedoEdit, editing),
        KeyBinding::new("shift-ctrl-z", RedoEdit, editing),
        KeyBinding::new("ctrl-y", RedoEdit, editing),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, editing),
        KeyBinding::new("space", Space, editing),
        KeyBinding::new("escape", Dismiss, editing),
        // a focused button or checkbox takes Enter and Space for itself: unbound there, the
        // keys go on to gpui, which presses the control, and never to play and pause or to the
        // Submit of a form round it
        KeyBinding::new("enter", NoAction, Some(PRESSABLE_CONTEXT)),
        KeyBinding::new("space", NoAction, Some(PRESSABLE_CONTEXT)),
        // a button or link of the player bar leaves Up and Down alone rather than letting them
        // through to the volume, which the volume slider and the page still change
        KeyBinding::new("up", NoAction, Some(&bar_control)),
        KeyBinding::new("down", NoAction, Some(&bar_control)),
        KeyBinding::new("enter", Submit, form),
        KeyBinding::new("escape", Dismiss, form),
        KeyBinding::new("tab", NextField, form),
        KeyBinding::new("shift-tab", PreviousField, form),
        KeyBinding::new("tab", NextField, Some(REVIEW_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousField, Some(REVIEW_CONTEXT)),
        KeyBinding::new("tab", NextField, Some(&review_hand_off())),
        KeyBinding::new("shift-tab", PreviousField, Some(&review_hand_off())),
        KeyBinding::new("enter", Activate, Some(&review_row)),
        KeyBinding::new("space", NoAction, Some(&review_row)),
        KeyBinding::new("down", SelectNext, Some(&review_row)),
        KeyBinding::new("up", SelectPrevious, Some(&review_row)),
        KeyBinding::new("space", Activate, Some(CHECKLIST_CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CHECKLIST_CONTEXT)),
        KeyBinding::new("+", ZoomIn, Some(COVER_VIEWER_CONTEXT)),
        KeyBinding::new("=", ZoomIn, Some(COVER_VIEWER_CONTEXT)),
        KeyBinding::new("-", ZoomOut, Some(COVER_VIEWER_CONTEXT)),
        KeyBinding::new("0", ZoomReset, Some(COVER_VIEWER_CONTEXT)),
    ])
    .collect()
}

/// The keys of an open menu, which holds the keyboard while it is open: the arrows walk its
/// rows and its submenus, Enter and Space pick, Escape closes one level and Tab the whole menu.
/// The keys the page under it would take are unbound here, so nothing behind an open menu moves.
/// The Menu key and Shift-F10 open the context menu of whatever holds the focus.
fn menus() -> Vec<KeyBinding> {
    let menu = Some(MENU_CONTEXT);
    let header = Some(MENU_HEADER_CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("menu", ShowContextMenu, None),
        KeyBinding::new("shift-f10", ShowContextMenu, None),
        KeyBinding::new("down", SelectNext, menu),
        KeyBinding::new("up", SelectPrevious, menu),
        KeyBinding::new("home", SelectFirst, menu),
        KeyBinding::new("end", SelectLast, menu),
        KeyBinding::new("right", SelectRight, menu),
        KeyBinding::new("left", SelectLeft, menu),
        KeyBinding::new("enter", Submit, menu),
        KeyBinding::new("space", Submit, menu),
        KeyBinding::new("escape", Dismiss, menu),
        KeyBinding::new("tab", NextField, menu),
        KeyBinding::new("shift-tab", PreviousField, menu),
        KeyBinding::new("down", SelectNext, header),
        KeyBinding::new("up", SelectPrevious, header),
        KeyBinding::new("right", SelectRight, header),
        KeyBinding::new("left", SelectLeft, header),
    ];
    bindings.extend(
        [
            "pageup",
            "pagedown",
            "shift-up",
            "shift-down",
            "shift-home",
            "shift-end",
            "shift-pageup",
            "shift-pagedown",
            "delete",
            "ctrl-a",
            "cmd-a",
            "alt-up",
            "alt-down",
            "shift-enter",
            "ctrl-enter",
            "cmd-enter",
        ]
        .map(|key| KeyBinding::new(key, NoAction, menu)),
    );
    bindings
}

/// How the keyboard moves round the window's regions and the controls in them: Tab and Shift-Tab
/// walk every stop in the title bar and the toasts as they do on the page, F6 and Shift-F6 jump
/// to the next or the previous region, a slider takes Home, End, Left and Right, a link takes
/// Enter, and a list of navigation rows walks its rows with the arrows. A form, a menu or a
/// review nearer the focus still answers Tab first, and a slider that leaves Left and Right to
/// the window lets them go on to seeking.
fn regions() -> Vec<KeyBinding> {
    let region = Some(REGION_CONTEXT);
    // a text field inside keeps its own arrows, Home and End
    let slider = format!("{SLIDER_CONTEXT} && !{INPUT_CONTEXT}");
    let nav = format!("{NAV_LIST_CONTEXT} && !{INPUT_CONTEXT}");
    let strip = format!("{TAB_STRIP_CONTEXT} && !{INPUT_CONTEXT}");
    let (slider, nav, strip) = (
        Some(slider.as_str()),
        Some(nav.as_str()),
        Some(strip.as_str()),
    );
    // a lone button or link has no use for Home, End or the page keys, which would otherwise
    // walk the page's list behind it and take the keyboard there; a group of them that is one
    // stop, a list, a menu or settings keep theirs
    let lone = format!(
        "({PRESSABLE_CONTEXT} || {LINK_CONTEXT}) && !{NAV_LIST_CONTEXT} && !{TAB_STRIP_CONTEXT} && !{CHOICES_CONTEXT} && !{TABLE_CONTEXT} && !{GRID_CONTEXT} && !{MENU_CONTEXT} && !{SETTINGS_CONTEXT} && !{INPUT_CONTEXT}"
    );
    let lone_keys = [
        "home",
        "end",
        "pageup",
        "pagedown",
        "shift-home",
        "shift-end",
        "shift-pageup",
        "shift-pagedown",
    ]
    .map(|key| KeyBinding::new(key, NoAction, Some(lone.as_str())));

    vec![
        KeyBinding::new("tab", NextField, region),
        KeyBinding::new("shift-tab", PreviousField, region),
        // Escape on a toast's button hands the focus back to where it was
        KeyBinding::new("escape", Dismiss, Some(TOASTS_CONTEXT)),
        KeyBinding::new("f6", NextRegion, None),
        KeyBinding::new("shift-f6", PreviousRegion, None),
        KeyBinding::new("left", Left, slider),
        KeyBinding::new("right", Right, slider),
        KeyBinding::new("home", Home, slider),
        KeyBinding::new("end", End, slider),
        // a standing slider steps with Up and Down; one lying down leaves them to the window
        KeyBinding::new("up", Up, slider),
        KeyBinding::new("down", Down, slider),
        KeyBinding::new("enter", NoAction, Some(LINK_CONTEXT)),
        KeyBinding::new("down", SelectNext, nav),
        KeyBinding::new("up", SelectPrevious, nav),
        KeyBinding::new("home", SelectFirst, nav),
        KeyBinding::new("end", SelectLast, nav),
        // a tab strip is one stop, its tabs walked sideways
        KeyBinding::new("left", SelectLeft, strip),
        KeyBinding::new("right", SelectRight, strip),
        KeyBinding::new("home", SelectFirst, strip),
        KeyBinding::new("end", SelectLast, strip),
    ]
    .into_iter()
    .chain(lone_keys)
    .collect()
}

/// How the keyboard walks a group of choices that is one stop, such as a rail of option cards:
/// every arrow moves between them, Home and End go to either end, and Tab inside settings and
/// the mini player walks their own controls.
fn choices() -> Vec<KeyBinding> {
    // a text field inside keeps its own arrows, Home and End
    let choices = format!("{CHOICES_CONTEXT} && !{INPUT_CONTEXT}");
    let choices = Some(choices.as_str());

    vec![
        KeyBinding::new("right", SelectNext, choices),
        KeyBinding::new("down", SelectNext, choices),
        KeyBinding::new("left", SelectPrevious, choices),
        KeyBinding::new("up", SelectPrevious, choices),
        KeyBinding::new("home", SelectFirst, choices),
        KeyBinding::new("end", SelectLast, choices),
        KeyBinding::new("tab", NextField, Some(SETTINGS_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousField, Some(SETTINGS_CONTEXT)),
        KeyBinding::new("tab", NextField, Some(MINI_PLAYER_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousField, Some(MINI_PLAYER_CONTEXT)),
    ]
}

/// What a Mac user expects on top of the shared set: the standard window and application
/// shortcuts, and the Cocoa text-field conventions, `alt` for words, `cmd` for the line and the
/// Emacs control keys.
fn macos() -> Vec<KeyBinding> {
    let editing = Some(INPUT_CONTEXT);
    let table = Some(TABLE_CONTEXT);
    let walking = walking();

    vec![
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("alt-left", WordLeft, editing),
        KeyBinding::new("alt-right", WordRight, editing),
        KeyBinding::new("shift-alt-left", SelectWordLeft, editing),
        KeyBinding::new("shift-alt-right", SelectWordRight, editing),
        KeyBinding::new("alt-backspace", BackspaceWord, editing),
        KeyBinding::new("alt-delete", DeleteWord, editing),
        KeyBinding::new("cmd-backspace", BackspaceToStart, editing),
        KeyBinding::new("cmd-delete", DeleteToEnd, editing),
        KeyBinding::new("cmd-up", Home, editing),
        KeyBinding::new("cmd-down", End, editing),
        KeyBinding::new("shift-cmd-up", SelectHome, editing),
        KeyBinding::new("shift-cmd-down", SelectEnd, editing),
        KeyBinding::new("cmd-up", SelectFirst, table),
        KeyBinding::new("cmd-down", SelectLast, table),
        KeyBinding::new("shift-cmd-up", SelectFirst, table),
        KeyBinding::new("shift-cmd-down", SelectLast, table),
        KeyBinding::new("cmd-up", SelectFirst, Some(&walking)),
        KeyBinding::new("cmd-down", SelectLast, Some(&walking)),
        KeyBinding::new("shift-cmd-up", SelectFirst, Some(&walking)),
        KeyBinding::new("shift-cmd-down", SelectLast, Some(&walking)),
        KeyBinding::new("ctrl-a", Home, editing),
        KeyBinding::new("ctrl-e", End, editing),
        KeyBinding::new("ctrl-b", Left, editing),
        KeyBinding::new("ctrl-f", Right, editing),
        KeyBinding::new("ctrl-h", Backspace, editing),
        KeyBinding::new("ctrl-d", Delete, editing),
        KeyBinding::new("ctrl-k", DeleteToEnd, editing),
    ]
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBindingContextPredicate, KeyContext};

    use super::*;

    fn stack(contexts: &[&str]) -> Vec<KeyContext> {
        contexts
            .iter()
            .map(|context| KeyContext::parse(context).unwrap())
            .collect()
    }

    #[test]
    fn tab_hands_on_to_the_review_only_from_the_song_list_of_a_page_that_shows_one() {
        let hand_off = KeyBindingContextPredicate::parse(&review_hand_off()).unwrap();
        let section = KeyBindingContextPredicate::parse(REVIEW_CONTEXT).unwrap();
        // the song list of a page with a review hands on
        assert!(hand_off.eval(&stack(&[
            WORKSPACE_CONTEXT,
            REVIEW_PAGE_CONTEXT,
            TABLE_CONTEXT
        ])));
        // elsewhere on the same page, and in the list of a page without one, Tab is left alone
        assert!(!hand_off.eval(&stack(&[WORKSPACE_CONTEXT, REVIEW_PAGE_CONTEXT])));
        assert!(!section.eval(&stack(&[WORKSPACE_CONTEXT, REVIEW_PAGE_CONTEXT])));
        assert!(!hand_off.eval(&stack(&[WORKSPACE_CONTEXT, TABLE_CONTEXT])));
        // inside the review, Tab walks its controls
        assert!(section.eval(&stack(&[
            WORKSPACE_CONTEXT,
            REVIEW_PAGE_CONTEXT,
            REVIEW_CONTEXT
        ])));
    }

    #[test]
    fn shift_tab_hands_on_from_the_song_list_as_tab_does() {
        let hand_off = KeyBindingContextPredicate::parse(&review_hand_off()).unwrap();
        let bindings = shared();
        let mut keys: Vec<(bool, &str)> = bindings
            .iter()
            .filter(|binding| binding.predicate().as_deref() == Some(&hand_off))
            .flat_map(|binding| binding.keystrokes())
            .map(|keystroke| (keystroke.modifiers().shift, keystroke.key()))
            .collect();
        keys.sort();
        assert_eq!(keys, [(false, "tab"), (true, "tab")]);
    }

    /// The action `typed` runs with `contexts` focused, or None when nothing or `NoAction` takes it.
    fn runs(typed: &'static str, contexts: &[&str]) -> Option<&'static str> {
        let keymap = gpui::Keymap::new(shared());
        let (bindings, _) =
            keymap.bindings_for_input(&[gpui::Keystroke::parse(typed).unwrap()], &stack(contexts));
        bindings.first().map(|binding| binding.action().name())
    }

    #[test]
    fn a_review_row_takes_enter_space_and_the_arrows_from_the_page() {
        let row = [
            WORKSPACE_CONTEXT,
            REVIEW_PAGE_CONTEXT,
            REVIEW_CONTEXT,
            REVIEW_ROW_CONTEXT,
        ];
        assert_eq!(runs("enter", &row), Some(gpui::Action::name(&Activate)));
        assert_eq!(runs("down", &row), Some(gpui::Action::name(&SelectNext)));
        assert_eq!(runs("up", &row), Some(gpui::Action::name(&SelectPrevious)));
        // Space no longer plays and pauses from a row
        assert_eq!(runs("space", &row), None);
        // a button in the row still takes Enter and Space for itself
        let button = [
            WORKSPACE_CONTEXT,
            REVIEW_PAGE_CONTEXT,
            REVIEW_CONTEXT,
            REVIEW_ROW_CONTEXT,
            PRESSABLE_CONTEXT,
        ];
        assert_eq!(runs("enter", &button), None);
        assert_eq!(runs("space", &button), None);
        // a text field in the row keeps the arrows, Enter and Space from the row
        let field = [
            WORKSPACE_CONTEXT,
            REVIEW_PAGE_CONTEXT,
            REVIEW_CONTEXT,
            REVIEW_ROW_CONTEXT,
            FORM_CONTEXT,
            INPUT_CONTEXT,
        ];
        assert_eq!(runs("up", &field), None);
        assert_eq!(runs("down", &field), None);
        assert_eq!(runs("enter", &field), Some(gpui::Action::name(&Submit)));
        assert_eq!(runs("space", &field), Some(gpui::Action::name(&Space)));
    }

    /// The action Tab or Shift-Tab runs with `contexts` focused, as the keymap resolves it.
    fn tab_in(shift: bool, contexts: &[&str]) -> Option<&'static str> {
        match shift {
            true => runs("shift-tab", contexts),
            false => runs("tab", contexts),
        }
    }

    #[test]
    fn no_key_on_a_player_bar_control_walks_the_page() {
        let bar = "Region region=player-bar";
        for control in [PRESSABLE_CONTEXT, SLIDER_CONTEXT] {
            let held = [WORKSPACE_CONTEXT, bar, control];
            for key in [
                "up", "down", "home", "end", "pageup", "pagedown", "enter", "escape",
            ] {
                let walked = runs(key, &held).is_some_and(|action| {
                    [
                        gpui::Action::name(&SelectNext),
                        gpui::Action::name(&SelectPrevious),
                        gpui::Action::name(&SelectFirst),
                        gpui::Action::name(&SelectLast),
                        gpui::Action::name(&PageUp),
                        gpui::Action::name(&PageDown),
                        gpui::Action::name(&Activate),
                        gpui::Action::name(&Deselect),
                    ]
                    .contains(&action)
                });
                assert!(
                    !walked,
                    "{key} on a {control} in the player bar walks the page"
                );
            }
        }
        // the page itself still walks its list
        let page = [WORKSPACE_CONTEXT, "Region region=page"];
        assert_eq!(runs("down", &page), Some(gpui::Action::name(&SelectNext)));
        assert_eq!(
            runs("down", &[WORKSPACE_CONTEXT]),
            Some(gpui::Action::name(&SelectNext))
        );
    }

    #[test]
    fn a_text_field_inside_a_walked_group_keeps_its_own_arrows_home_and_end() {
        let mut bindings = shared();
        bindings.extend(regions());
        bindings.extend(choices());
        let keymap = gpui::Keymap::new(bindings);
        let runs = |typed: &'static str, contexts: &[&str]| -> Option<&'static str> {
            let (found, _) = keymap
                .bindings_for_input(&[gpui::Keystroke::parse(typed).unwrap()], &stack(contexts));
            found.first().map(|binding| binding.action().name())
        };
        for group in [
            NAV_LIST_CONTEXT,
            TAB_STRIP_CONTEXT,
            CHOICES_CONTEXT,
            SLIDER_CONTEXT,
        ] {
            let field = [WORKSPACE_CONTEXT, group, INPUT_CONTEXT];
            for key in ["up", "down"] {
                assert_eq!(runs(key, &field), None, "{key} in {group}");
            }
            for (key, action) in [
                ("left", gpui::Action::name(&Left)),
                ("right", gpui::Action::name(&Right)),
                ("home", gpui::Action::name(&Home)),
                ("end", gpui::Action::name(&End)),
            ] {
                assert_eq!(runs(key, &field), Some(action), "{key} in {group}");
            }
        }
        // the group itself still walks
        assert_eq!(
            runs("down", &[WORKSPACE_CONTEXT, NAV_LIST_CONTEXT]),
            Some(gpui::Action::name(&SelectNext))
        );
        assert_eq!(
            runs("right", &[WORKSPACE_CONTEXT, CHOICES_CONTEXT]),
            Some(gpui::Action::name(&SelectNext))
        );
    }

    #[test]
    fn tab_walks_the_page_from_the_workspace_and_leaves_forms_and_menus_their_own() {
        assert_eq!(tab_in(false, &[WORKSPACE_CONTEXT]), Some("form::NextField"));
        assert_eq!(
            tab_in(true, &[WORKSPACE_CONTEXT]),
            Some("form::PreviousField")
        );
        // a grid or a list on the page hands Tab on to the page
        assert_eq!(
            tab_in(false, &[WORKSPACE_CONTEXT, GRID_CONTEXT]),
            Some("form::NextField")
        );
        // a menu answers Tab itself, closing rather than walking the page under it
        assert_eq!(
            tab_in(false, &[WORKSPACE_CONTEXT, MENU_CONTEXT]),
            Some("form::NextField")
        );
        assert_eq!(
            tab_in(false, &[WORKSPACE_CONTEXT, FORM_CONTEXT]),
            Some("form::NextField")
        );
    }

    #[test]
    fn an_open_menu_keeps_the_page_keys_from_the_table_under_it() {
        let menu = [WORKSPACE_CONTEXT, TABLE_CONTEXT, MENU_CONTEXT];
        assert_eq!(runs("down", &menu), Some(gpui::Action::name(&SelectNext)));
        assert_eq!(runs("home", &menu), Some(gpui::Action::name(&SelectFirst)));
        assert_eq!(runs("right", &menu), Some(gpui::Action::name(&SelectRight)));
        assert_eq!(runs("left", &menu), Some(gpui::Action::name(&SelectLeft)));
        assert_eq!(runs("enter", &menu), Some(gpui::Action::name(&Submit)));
        assert_eq!(runs("space", &menu), Some(gpui::Action::name(&Submit)));
        assert_eq!(runs("escape", &menu), Some(gpui::Action::name(&Dismiss)));
        // the table's own keys go nowhere while its menu is open
        for key in ["pagedown", "delete", "ctrl-a", "alt-up", "shift-down"] {
            assert_eq!(runs(key, &menu), None, "{key}");
        }
        // a search field in the menu keeps its own keys
        let field = [WORKSPACE_CONTEXT, MENU_CONTEXT, INPUT_CONTEXT];
        assert_eq!(runs("left", &field), Some(gpui::Action::name(&Left)));
        assert_eq!(runs("space", &field), Some(gpui::Action::name(&Space)));
        // the buttons above a menu's items walk with Left and Right
        let header = [WORKSPACE_CONTEXT, MENU_CONTEXT, MENU_HEADER_CONTEXT];
        assert_eq!(
            runs("right", &header),
            Some(gpui::Action::name(&SelectRight))
        );
    }

    #[test]
    fn the_menu_key_and_shift_f10_ask_for_a_context_menu() {
        for key in ["menu", "shift-f10"] {
            assert_eq!(
                runs(key, &[WORKSPACE_CONTEXT, TABLE_CONTEXT]),
                Some(gpui::Action::name(&ShowContextMenu)),
                "{key}"
            );
        }
    }
}
