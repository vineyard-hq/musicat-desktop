//! The shortcuts a user can bind to keys of their own under Settings, Keybinds. Each one names
//! an action, the keys it has out of the box and where it listens. The user's choices are kept
//! as a map from shortcut id to keystrokes, which [`bindings`] turns into key bindings.

use std::{collections::BTreeMap, rc::Rc};

use gpui::{Action, App, KeyBinding, KeyBindingContextPredicate, Keystroke, OperatingSystem};
use ui::{DIALOG_CONTEXT, FORM_CONTEXT, INPUT_CONTEXT, MENU_CONTEXT, TABLE_CONTEXT};

use crate::{
    CycleRepeat, DecreaseFontSize, IncreaseFontSize, MINI_PLAYER_CONTEXT, NavigateBack,
    NavigateForward, OpenAlbums, OpenArtists, OpenFilter, OpenHistory, OpenHome, OpenPlaylists,
    OpenSearch, OpenSettings, OpenSongs, POWERBAR_CONTEXT, Refresh, ResetFontSize, SEARCH_CONTEXT,
    SeekBack, SeekForward, SongNext, SongPrevious, ToggleFullscreen, ToggleLyrics,
    ToggleMiniPlayer, TogglePlayback, TogglePowerbar, ToggleQueue, ToggleShuffle, ToggleSidebar,
    ToggleWindowFullscreen, VolumeDown, VolumeUp, WORKSPACE_CONTEXT,
};

/// The modifiers that make a keystroke a command rather than typing. A key pressed without any
/// of them would type into a field, so it only works away from text.
const COMMAND_MODIFIERS: [&str; 6] = ["ctrl", "alt", "cmd", "super", "win", "fn"];

/// The system keystrokes are spelled for, which decides whether `secondary-` means ⌘ or Ctrl.
const HOST: OperatingSystem = if cfg!(target_os = "macos") {
    OperatingSystem::Mac
} else if cfg!(target_os = "windows") {
    OperatingSystem::Windows
} else if cfg!(target_os = "freebsd") {
    OperatingSystem::FreeBsd
} else {
    OperatingSystem::Linux
};

/// Builds the binding of one keystroke to a shortcut's action in a context, or `None` when the
/// keystroke does not parse.
type Bind = fn(&str, Option<&str>, &App) -> Option<KeyBinding>;

/// The group a shortcut is listed under in settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Playback,
    Navigation,
    View,
}

impl Section {
    pub const ALL: [Self; 3] = [Self::Playback, Self::Navigation, Self::View];

    /// The Fluent key of the group's heading.
    pub fn key(self) -> &'static str {
        match self {
            Self::Playback => "keybinds-group-playback",
            Self::Navigation => "keybinds-group-navigation",
            Self::View => "keybinds-group-view",
        }
    }

    /// The icon before the group's heading.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Playback => "icons/play.svg",
            Self::Navigation => "icons/arrow-right-left.svg",
            Self::View => "icons/monitor.svg",
        }
    }
}

/// Where a shortcut's keys are heard.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Anywhere in the app, while typing in a field too.
    Anywhere,
    /// Anywhere in the workspace except a text field, for keys a field would take as typing.
    AwayFromText,
    /// Available in both player windows, except while editing text.
    PlayerWindows,
    /// Only where no text field, list, menu, form, search or powerbar has the keys, so the page
    /// keeps its own use of arrow keys. Keys a list takes for moving through rows stay with it.
    Browsing,
}

/// One action the user can bind to keys of their own.
pub struct Shortcut {
    /// The id the user's choice is saved under in `settings.toml`.
    pub id: &'static str,
    /// The Fluent key of what the shortcut does.
    pub key: &'static str,
    pub section: Section,
    scope: Scope,
    bind: Bind,
    /// The keys it has out of the box on every platform.
    defaults: &'static [&'static str],
    /// The keys it has out of the box on macOS only, after `defaults`.
    mac: &'static [&'static str],
}

impl Shortcut {
    /// The keys the shortcut has out of the box on this platform.
    pub fn defaults(&self) -> Vec<&'static str> {
        let mut keys = self.defaults.to_vec();
        if cfg!(target_os = "macos") {
            keys.extend(self.mac);
        }
        keys
    }

    /// The keys the shortcut answers to now, the user's own when they chose any.
    pub fn keys(&self, overrides: &BTreeMap<String, Vec<String>>) -> Vec<String> {
        match overrides.get(self.id) {
            Some(keys) => keys.clone(),
            // A new default must never claim a key saved for another shortcut.
            None => self
                .defaults()
                .into_iter()
                .filter(|key| {
                    !overrides.iter().any(|(id, keys)| {
                        shortcut(id).is_some() && keys.iter().any(|saved| same(key, saved))
                    })
                })
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Whether the user changed the shortcut's keys from its defaults.
    pub fn changed(&self, overrides: &BTreeMap<String, Vec<String>>) -> bool {
        overrides.contains_key(self.id)
    }

    /// The context `keystroke` is bound in. A key with no command modifier only works away from
    /// text whatever the shortcut's scope, so binding a letter never stops it from typing, and
    /// away from an open menu, where a letter moves to the row it starts. Under a dialog neither
    /// such a key nor any playback shortcut works, so a key a dialog's control has no use for
    /// never reaches the player behind it.
    fn context(&self, keystroke: &str) -> Option<String> {
        let plain = !keystroke
            .split('-')
            .any(|part| COMMAND_MODIFIERS.contains(&part));
        let context = self.scoped(plain);
        match plain || self.section == Section::Playback {
            true => Some(match context {
                Some(context) => format!("({context}) && !{DIALOG_CONTEXT}"),
                None => format!("!{DIALOG_CONTEXT}"),
            }),
            false => context,
        }
    }

    /// The context the shortcut's scope gives a key, `plain` when it has no command modifier.
    fn scoped(&self, plain: bool) -> Option<String> {
        match (self.scope, plain) {
            (Scope::Anywhere, false) => None,
            (Scope::PlayerWindows, false) => Some(format!(
                "({WORKSPACE_CONTEXT} || {MINI_PLAYER_CONTEXT}) && !{INPUT_CONTEXT}"
            )),
            (Scope::PlayerWindows, true) => Some(format!(
                "({WORKSPACE_CONTEXT} || {MINI_PLAYER_CONTEXT}) && !{INPUT_CONTEXT} && !{MENU_CONTEXT}"
            )),
            (Scope::Browsing, _) => Some(browsing_context()),
            (_, false) => Some(format!("{WORKSPACE_CONTEXT} && !{INPUT_CONTEXT}")),
            (_, true) => Some(format!(
                "{WORKSPACE_CONTEXT} && !{INPUT_CONTEXT} && !{MENU_CONTEXT}"
            )),
        }
    }
}

const SHORTCUTS: &[Shortcut] = &[
    Shortcut {
        id: "toggle-playback",
        key: "keybind-toggle-playback",
        section: Section::Playback,
        scope: Scope::AwayFromText,
        bind: bind::<TogglePlayback>,
        defaults: &["space"],
        mac: &[],
    },
    Shortcut {
        id: "song-previous",
        key: "keybind-song-previous",
        section: Section::Playback,
        scope: Scope::AwayFromText,
        bind: bind::<SongPrevious>,
        defaults: &["ctrl-left"],
        mac: &[],
    },
    Shortcut {
        id: "song-next",
        key: "keybind-song-next",
        section: Section::Playback,
        scope: Scope::AwayFromText,
        bind: bind::<SongNext>,
        defaults: &["ctrl-right"],
        mac: &[],
    },
    Shortcut {
        id: "volume-up",
        key: "keybind-volume-up",
        section: Section::Playback,
        scope: Scope::Browsing,
        bind: bind::<VolumeUp>,
        defaults: &["up"],
        mac: &[],
    },
    Shortcut {
        id: "volume-down",
        key: "keybind-volume-down",
        section: Section::Playback,
        scope: Scope::Browsing,
        bind: bind::<VolumeDown>,
        defaults: &["down"],
        mac: &[],
    },
    Shortcut {
        id: "seek-back",
        key: "keybind-seek-back",
        section: Section::Playback,
        scope: Scope::Browsing,
        bind: bind::<SeekBack>,
        defaults: &["left"],
        mac: &[],
    },
    Shortcut {
        id: "seek-forward",
        key: "keybind-seek-forward",
        section: Section::Playback,
        scope: Scope::Browsing,
        bind: bind::<SeekForward>,
        defaults: &["right"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-shuffle",
        key: "keybind-toggle-shuffle",
        section: Section::Playback,
        scope: Scope::Anywhere,
        bind: bind::<ToggleShuffle>,
        defaults: &[],
        mac: &[],
    },
    Shortcut {
        id: "toggle-repeat",
        key: "keybind-toggle-repeat",
        section: Section::Playback,
        scope: Scope::Anywhere,
        bind: bind::<CycleRepeat>,
        defaults: &[],
        mac: &[],
    },
    Shortcut {
        id: "navigate-back",
        key: "keybind-navigate-back",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<NavigateBack>,
        defaults: &["alt-left", "back"],
        mac: &["cmd-["],
    },
    Shortcut {
        id: "navigate-forward",
        key: "keybind-navigate-forward",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<NavigateForward>,
        defaults: &["alt-right", "forward"],
        mac: &["cmd-]"],
    },
    Shortcut {
        id: "open-home",
        key: "keybind-open-home",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenHome>,
        defaults: &["ctrl-`"],
        mac: &[],
    },
    Shortcut {
        id: "open-search",
        key: "keybind-open-search",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenSearch>,
        defaults: &["cmd-f", "ctrl-f"],
        mac: &[],
    },
    Shortcut {
        id: "open-history",
        key: "keybind-open-history",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenHistory>,
        defaults: &["ctrl-h"],
        mac: &[],
    },
    Shortcut {
        id: "open-songs",
        key: "keybind-open-songs",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenSongs>,
        defaults: &["cmd-1", "ctrl-1"],
        mac: &[],
    },
    Shortcut {
        id: "open-albums",
        key: "keybind-open-albums",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenAlbums>,
        defaults: &["cmd-2", "ctrl-2"],
        mac: &[],
    },
    Shortcut {
        id: "open-artists",
        key: "keybind-open-artists",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenArtists>,
        defaults: &["cmd-3", "ctrl-3"],
        mac: &[],
    },
    Shortcut {
        id: "open-playlists",
        key: "keybind-open-playlists",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenPlaylists>,
        defaults: &["cmd-4", "ctrl-4"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-powerbar",
        key: "keybind-toggle-powerbar",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<TogglePowerbar>,
        defaults: &["cmd-k", "ctrl-k"],
        mac: &[],
    },
    Shortcut {
        id: "open-filter",
        key: "keybind-open-filter",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenFilter>,
        defaults: &["/"],
        mac: &[],
    },
    Shortcut {
        id: "open-settings",
        key: "keybind-open-settings",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<OpenSettings>,
        defaults: &["ctrl-,", "cmd-,"],
        mac: &[],
    },
    Shortcut {
        id: "refresh",
        key: "keybind-refresh",
        section: Section::Navigation,
        scope: Scope::Anywhere,
        bind: bind::<Refresh>,
        defaults: &["cmd-r", "ctrl-r"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-mini-player",
        key: "mini-player-toggle",
        section: Section::View,
        scope: Scope::PlayerWindows,
        bind: bind::<ToggleMiniPlayer>,
        defaults: &["alt-shift-o"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-fullscreen",
        key: "keybind-toggle-fullscreen",
        section: Section::View,
        scope: Scope::AwayFromText,
        bind: bind::<ToggleFullscreen>,
        defaults: &["f"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-queue",
        key: "keybind-toggle-queue",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<ToggleQueue>,
        defaults: &["q"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-lyrics",
        key: "keybind-toggle-lyrics",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<ToggleLyrics>,
        defaults: &["l"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-sidebar",
        key: "keybind-toggle-sidebar",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<ToggleSidebar>,
        defaults: &["cmd-b", "ctrl-b"],
        mac: &[],
    },
    Shortcut {
        id: "toggle-window-fullscreen",
        key: "keybind-toggle-window-fullscreen",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<ToggleWindowFullscreen>,
        defaults: &["f11"],
        mac: &["ctrl-cmd-f"],
    },
    Shortcut {
        id: "increase-font-size",
        key: "keybind-increase-font-size",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<IncreaseFontSize>,
        defaults: &["cmd-=", "ctrl-=", "cmd-+", "ctrl-+"],
        mac: &[],
    },
    Shortcut {
        id: "decrease-font-size",
        key: "keybind-decrease-font-size",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<DecreaseFontSize>,
        defaults: &["cmd--", "ctrl--"],
        mac: &[],
    },
    Shortcut {
        id: "reset-font-size",
        key: "keybind-reset-font-size",
        section: Section::View,
        scope: Scope::Anywhere,
        bind: bind::<ResetFontSize>,
        defaults: &["cmd-0", "ctrl-0"],
        mac: &[],
    },
];

/// Every shortcut, in the order settings lists them.
pub fn shortcuts() -> impl Iterator<Item = &'static Shortcut> {
    SHORTCUTS.iter()
}

/// The shortcut saved under `id`.
pub fn shortcut(id: &str) -> Option<&'static Shortcut> {
    shortcuts().find(|shortcut| shortcut.id == id)
}

/// The keystroke to show for the shortcut `id`: the first of the user's keys, or the default
/// this platform's users know best, which on macOS is the one with ⌘ and elsewhere the one
/// without the Super key. `None` when the shortcut has no key.
pub fn shown(id: &str, overrides: &BTreeMap<String, Vec<String>>) -> Option<String> {
    let shortcut = shortcut(id)?;
    if let Some(keys) = overrides.get(id) {
        return keys.first().cloned();
    }
    let defaults = shortcut.keys(overrides);
    let mac = cfg!(target_os = "macos");
    defaults
        .iter()
        .find(|key| key.split('-').any(|part| part == "cmd") == mac)
        .or_else(|| defaults.first())
        .cloned()
}

/// The bindings of every shortcut, each to the user's keys or to its defaults. A saved key that
/// does not parse, from a hand edit of `settings.toml`, is skipped. Saved overrides take
/// precedence over unedited defaults, so a newly added default never shadows a key the user
/// already bound elsewhere.
pub(crate) fn bindings(overrides: &BTreeMap<String, Vec<String>>, cx: &App) -> Vec<KeyBinding> {
    shortcuts()
        .flat_map(|shortcut| {
            shortcut
                .keys(overrides)
                .into_iter()
                .filter(|key| parse(key).is_some())
                .filter_map(|key| (shortcut.bind)(&key, shortcut.context(&key).as_deref(), cx))
        })
        .collect()
}

/// The keystroke a key press spells, in the form bindings and settings store, or `None` for a
/// press of a modifier on its own.
pub fn keystroke_of(keystroke: &Keystroke) -> Option<String> {
    let modifier = matches!(
        keystroke.key.as_str(),
        "shift" | "control" | "ctrl" | "alt" | "platform" | "cmd" | "super" | "win" | "function"
    );
    (!modifier && !keystroke.key.is_empty()).then(|| keystroke.unparse(HOST))
}

/// Gives the shortcut `id` the key `keystroke` alone, and takes that key from every other
/// shortcut that had it, so one key never does two things. Returns the shortcuts it was taken
/// from. A shortcut whose keys come back to its defaults drops out of `overrides`.
pub fn assign(
    overrides: &mut BTreeMap<String, Vec<String>>,
    id: &str,
    keystroke: &str,
) -> Vec<&'static Shortcut> {
    let before = overrides.clone();
    overrides.insert(id.to_owned(), vec![keystroke.to_owned()]);
    let taken = take(&before, overrides, id, &[keystroke]);
    settle(overrides);
    taken
}

/// Sets the shortcut `id` back to its defaults, taking them from any other shortcut the user
/// gave one of them to since. Returns the shortcuts they were taken from.
pub fn reset(overrides: &mut BTreeMap<String, Vec<String>>, id: &str) -> Vec<&'static Shortcut> {
    let defaults = shortcut(id).map(Shortcut::defaults).unwrap_or_default();
    let before = overrides.clone();
    overrides.remove(id);
    let taken = take(&before, overrides, id, &defaults);
    settle(overrides);
    taken
}

/// Takes every one of `keystrokes` from each shortcut but `id` that answered to it in `before`,
/// resolving each displaced shortcut's remaining keys against `overrides`, and returns those
/// shortcuts.
fn take(
    before: &BTreeMap<String, Vec<String>>,
    overrides: &mut BTreeMap<String, Vec<String>>,
    id: &str,
    keystrokes: &[&str],
) -> Vec<&'static Shortcut> {
    let wanted = |key: &String| keystrokes.iter().any(|keystroke| same(key, keystroke));
    let mut taken = Vec::new();
    for other in shortcuts().filter(|other| other.id != id) {
        if other.keys(before).iter().any(wanted) {
            let left = other
                .keys(overrides)
                .into_iter()
                .filter(|key| !wanted(key))
                .collect();
            overrides.insert(other.id.to_owned(), left);
            taken.push(other);
        }
    }
    taken
}

/// Takes every key from the shortcut `id`, so it does nothing until bound again.
pub fn clear(overrides: &mut BTreeMap<String, Vec<String>>, id: &str) {
    overrides.insert(id.to_owned(), Vec::new());
    settle(overrides);
}

/// Drops every choice that matches its shortcut's defaults again, and any for a shortcut that
/// no longer exists.
fn settle(overrides: &mut BTreeMap<String, Vec<String>>) {
    overrides.retain(|id, keys| {
        let Some(shortcut) = shortcut(id) else {
            return false;
        };
        let defaults = shortcut.defaults();
        let matches = keys.len() == defaults.len()
            && keys
                .iter()
                .all(|key| defaults.iter().any(|default| same(key, default)));
        !matches
    });
}

/// Whether two spelled keystrokes press the same keys, so `secondary-q` and `ctrl-q` match off
/// macOS.
fn same(left: &str, right: &str) -> bool {
    match (parse(left), parse(right)) {
        (Some(left), Some(right)) => left.modifiers == right.modifiers && left.key == right.key,
        _ => left == right,
    }
}

/// The keystroke `key` spells, or `None` when it is not one. A chord of several keystrokes is
/// not a shortcut settings can record, so it is refused too.
fn parse(key: &str) -> Option<Keystroke> {
    match key.contains(' ') {
        true => None,
        false => Keystroke::parse_with_os(key, HOST).ok(),
    }
}

/// Binds `keystroke` to a fresh `A` in `context`, or `None` when the keystroke does not parse.
fn bind<A: Action + Default>(
    keystroke: &str,
    context: Option<&str>,
    cx: &App,
) -> Option<KeyBinding> {
    let predicate = context.map(|context| {
        Rc::new(KeyBindingContextPredicate::parse(context).expect("a valid shortcut context"))
    });
    KeyBinding::load(
        keystroke,
        Box::new(A::default()),
        predicate,
        false,
        None,
        cx,
    )
    .ok()
}

/// The context of a [`Scope::Browsing`] shortcut: the workspace with no text field, list, menu,
/// form, search or powerbar in the focus path.
fn browsing_context() -> String {
    format!(
        "{WORKSPACE_CONTEXT} && !{INPUT_CONTEXT} && !{MENU_CONTEXT} && !{FORM_CONTEXT} && !{TABLE_CONTEXT} && !{SEARCH_CONTEXT} && !{POWERBAR_CONTEXT}"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpui::{KeyContext, TestAppContext};

    use super::*;

    /// The binding the default keymap gives action `A`.
    fn binding_of<A: Action>(cx: &App) -> KeyBinding {
        crate::bindings(&BTreeMap::new(), cx)
            .into_iter()
            .find(|binding| binding.action().as_any().is::<A>())
            .expect("the action has a default binding")
    }

    /// A context stack with one entry per name, as the focus path of a window gives it.
    fn stack(names: &[&str]) -> Vec<KeyContext> {
        names
            .iter()
            .map(|name| KeyContext::parse(name).expect("a valid context name"))
            .collect()
    }

    #[test]
    fn arrow_keys_default_to_volume_and_seek() {
        assert_eq!(
            shortcut("volume-up").map(Shortcut::defaults),
            Some(vec!["up"])
        );
        assert_eq!(
            shortcut("volume-down").map(Shortcut::defaults),
            Some(vec!["down"])
        );
        assert_eq!(
            shortcut("seek-back").map(Shortcut::defaults),
            Some(vec!["left"])
        );
        assert_eq!(
            shortcut("seek-forward").map(Shortcut::defaults),
            Some(vec!["right"])
        );
    }

    #[test]
    fn no_default_key_belongs_to_two_shortcuts() {
        let all: Vec<_> = shortcuts()
            .flat_map(|shortcut| {
                shortcut
                    .defaults()
                    .into_iter()
                    .map(move |key| (shortcut.id, key))
            })
            .collect();
        for (index, (id, key)) in all.iter().enumerate() {
            for (other, other_key) in &all[index + 1..] {
                assert!(
                    !same(key, other_key),
                    "{key} is a default of both {id} and {other}"
                );
            }
        }
    }

    #[test]
    fn page_shortcuts_are_listed_under_navigation() {
        for (id, expected) in [
            ("open-home", vec!["ctrl-`"]),
            ("open-history", vec!["ctrl-h"]),
            ("open-songs", vec!["cmd-1", "ctrl-1"]),
            ("open-albums", vec!["cmd-2", "ctrl-2"]),
            ("open-artists", vec!["cmd-3", "ctrl-3"]),
            ("open-playlists", vec!["cmd-4", "ctrl-4"]),
        ] {
            let entry = shortcut(id).expect("page shortcut exists");
            assert_eq!(entry.section, Section::Navigation);
            assert_eq!(entry.defaults(), expected);
        }
    }

    #[gpui::test]
    fn page_shortcuts_register_before_text_editing_bindings(cx: &mut TestAppContext) {
        let bindings = cx.update(|cx| crate::bindings(&BTreeMap::new(), cx));
        let editing = stack(&[WORKSPACE_CONTEXT, INPUT_CONTEXT]);
        let history = bindings
            .iter()
            .position(|binding| binding.action().as_any().is::<OpenHistory>())
            .expect("OpenHistory has a default binding");
        let backspace = bindings
            .iter()
            .rposition(|binding| {
                binding.action().as_any().is::<ui::Backspace>()
                    && binding
                        .predicate()
                        .is_some_and(|predicate| predicate.eval(&editing))
            })
            .expect("Backspace is bound in text fields");
        assert!(backspace > history);
    }

    #[gpui::test]
    fn saved_overrides_beat_newly_added_defaults_and_preserve_text_editing(
        cx: &mut TestAppContext,
    ) {
        let mut overrides = BTreeMap::new();
        overrides.insert("toggle-shuffle".to_owned(), vec!["ctrl-1".to_owned()]);
        overrides.insert("toggle-repeat".to_owned(), vec!["ctrl-h".to_owned()]);
        assert_eq!(super::shown("open-history", &overrides), None);
        assert_eq!(
            super::shown("open-songs", &overrides).as_deref(),
            Some("cmd-1")
        );

        let bindings = cx.update(|cx| crate::bindings(&overrides, cx));
        let editing = stack(&[WORKSPACE_CONTEXT, INPUT_CONTEXT]);

        let shuffle = bindings
            .iter()
            .position(|binding| binding.action().as_any().is::<ToggleShuffle>())
            .expect("ToggleShuffle keeps its saved ctrl-1 binding");
        let repeat = bindings
            .iter()
            .position(|binding| binding.action().as_any().is::<CycleRepeat>())
            .expect("CycleRepeat keeps its saved ctrl-h binding");
        let songs = bindings
            .iter()
            .filter(|binding| binding.action().as_any().is::<OpenSongs>())
            .count();
        assert_eq!(
            songs, 1,
            "OpenSongs should drop its default ctrl-1 when ToggleShuffle already claims it"
        );
        assert!(
            !bindings
                .iter()
                .any(|binding| binding.action().as_any().is::<OpenHistory>()),
            "OpenHistory should drop its default ctrl-h when CycleRepeat already claims it"
        );

        let backspace = bindings
            .iter()
            .rposition(|binding| {
                binding.action().as_any().is::<ui::Backspace>()
                    && binding
                        .predicate()
                        .is_some_and(|predicate| predicate.eval(&editing))
            })
            .expect("Backspace stays bound in text fields");
        assert!(backspace > shuffle);
        assert!(backspace > repeat);
    }

    #[gpui::test]
    fn a_focused_grid_takes_the_arrows_enter_and_space_from_shortcuts(cx: &mut TestAppContext) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let grid = stack(&[WORKSPACE_CONTEXT, crate::GRID_CONTEXT]);
        let first = |key: &'static str| {
            let keystroke = gpui::Keystroke::parse(key).expect("a valid keystroke");
            keymap
                .bindings_for_input(&[keystroke], &grid)
                .0
                .first()
                .map(|binding| binding.action().name().to_owned())
        };
        // the grid walks its tiles and opens the one reached, rather than seeking, changing the
        // volume or playing and pausing
        let expected = [
            ("down", ui::SelectNext.name()),
            ("up", ui::SelectPrevious.name()),
            ("left", ui::SelectLeft.name()),
            ("right", ui::SelectRight.name()),
            ("home", ui::SelectFirst.name()),
            ("end", ui::SelectLast.name()),
            ("pagedown", ui::PageDown.name()),
            ("pageup", ui::PageUp.name()),
            ("enter", ui::Activate.name()),
            ("space", ui::Space.name()),
        ];
        for (key, action) in expected {
            assert_eq!(first(key).as_deref(), Some(action), "{key}");
        }
    }

    #[gpui::test]
    fn space_a_clicked_grid_passes_on_does_what_the_listener_bound_it_to(cx: &mut TestAppContext) {
        let grid = stack(&[WORKSPACE_CONTEXT, crate::GRID_CONTEXT]);
        let space = |overrides: &BTreeMap<String, Vec<String>>, cx: &mut TestAppContext| {
            let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(overrides, cx)));
            let keystroke = gpui::Keystroke::parse("space").expect("a valid keystroke");
            keymap
                .bindings_for_input(&[keystroke], &grid)
                .0
                .into_iter()
                .map(|binding| binding.action().name().to_owned())
                .collect::<Vec<_>>()
        };
        // the grid's Space comes first, and play and pause after it for a grid that passes it on
        assert_eq!(
            space(&BTreeMap::new(), cx),
            [ui::Space.name(), TogglePlayback.name()]
        );
        // with play and pause taken off Space, nothing follows
        let unbound = BTreeMap::from([("toggle-playback".to_owned(), Vec::new())]);
        assert_eq!(space(&unbound, cx), [ui::Space.name()]);
    }

    #[gpui::test]
    fn a_focused_button_takes_enter_and_space_from_shortcuts_and_forms(cx: &mut TestAppContext) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let bound = |key: &'static str, contexts: &[&str]| {
            let keystroke = gpui::Keystroke::parse(key).expect("a valid keystroke");
            keymap
                .bindings_for_input(&[keystroke], &stack(contexts))
                .0
                .into_iter()
                .map(|binding| binding.action().name().to_owned())
                .collect::<Vec<_>>()
        };
        // away from any control Space plays and pauses
        assert_eq!(
            bound("space", &[WORKSPACE_CONTEXT]),
            [TogglePlayback.name()]
        );
        // a focused button or checkbox leaves both keys unbound, for gpui to press it with, on a
        // page, in a dialog's form and in the review of an import
        for contexts in [
            &[WORKSPACE_CONTEXT, ui::PRESSABLE_CONTEXT][..],
            &[WORKSPACE_CONTEXT, ui::FORM_CONTEXT, ui::PRESSABLE_CONTEXT],
            &[
                WORKSPACE_CONTEXT,
                crate::REVIEW_PAGE_CONTEXT,
                crate::REVIEW_CONTEXT,
                ui::PRESSABLE_CONTEXT,
            ],
        ] {
            assert!(bound("space", contexts).is_empty(), "{contexts:?}");
            assert!(bound("enter", contexts).is_empty(), "{contexts:?}");
        }
        // a row of the review holding the focus itself takes Space from play and pause too, and
        // Down from the song list above it
        let row = [
            WORKSPACE_CONTEXT,
            crate::REVIEW_PAGE_CONTEXT,
            crate::REVIEW_CONTEXT,
            crate::REVIEW_ROW_CONTEXT,
        ];
        assert!(bound("space", &row).is_empty());
        assert_eq!(
            bound("down", &row).first().map(String::as_str),
            Some(ui::SelectNext.name())
        );
        // in the Find another field of a row the arrows, Enter and Space stay with the field
        let field = [
            WORKSPACE_CONTEXT,
            crate::REVIEW_PAGE_CONTEXT,
            crate::REVIEW_CONTEXT,
            crate::REVIEW_ROW_CONTEXT,
            ui::FORM_CONTEXT,
            INPUT_CONTEXT,
        ];
        assert!(bound("up", &field).is_empty(), "{:?}", bound("up", &field));
        assert!(
            bound("down", &field).is_empty(),
            "{:?}",
            bound("down", &field)
        );
        assert_eq!(bound("enter", &field), [ui::Submit.name()]);
        assert_eq!(bound("space", &field), [ui::Space.name()]);
        // and a button in the row is pressed by Enter and Space, not stepped past
        let button = [
            WORKSPACE_CONTEXT,
            crate::REVIEW_PAGE_CONTEXT,
            crate::REVIEW_CONTEXT,
            crate::REVIEW_ROW_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert!(bound("enter", &button).is_empty());
        assert!(bound("space", &button).is_empty());
        // a text field in a dialog still submits it with Enter, and Escape on a button still
        // dismisses the dialog
        let field = [WORKSPACE_CONTEXT, ui::FORM_CONTEXT, INPUT_CONTEXT];
        assert_eq!(bound("enter", &field), [ui::Submit.name()]);
        assert_eq!(
            bound(
                "escape",
                &[WORKSPACE_CONTEXT, ui::FORM_CONTEXT, ui::PRESSABLE_CONTEXT]
            )
            .first()
            .map(String::as_str),
            Some(ui::Dismiss.name())
        );
    }

    #[test]
    fn reassigning_saved_key_releases_other_default_unless_still_claimed() {
        let mut overrides =
            BTreeMap::from([("toggle-shuffle".to_owned(), vec!["ctrl-1".to_owned()])]);

        // Reassigning the same key leaves untouched defaults out of overrides.
        assert!(assign(&mut overrides, "toggle-shuffle", "ctrl-1").is_empty());
        assert!(!overrides.contains_key("open-songs"));

        // Moving Shuffle from ctrl-1 to cmd-1 releases ctrl-1 back to Songs.
        let taken = assign(&mut overrides, "toggle-shuffle", "cmd-1");
        assert_eq!(
            taken.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["open-songs"]
        );
        assert_eq!(
            shortcut("toggle-shuffle").unwrap().keys(&overrides),
            ["cmd-1"]
        );
        assert_eq!(shortcut("open-songs").unwrap().keys(&overrides), ["ctrl-1"]);
        assert_eq!(shown("open-songs", &overrides).as_deref(), Some("ctrl-1"));

        // Another shortcut still owning ctrl-1 keeps priority over Songs's default.
        let mut claimed = BTreeMap::from([("toggle-repeat".to_owned(), vec!["ctrl-1".to_owned()])]);
        let taken = assign(&mut claimed, "toggle-shuffle", "cmd-1");
        assert_eq!(
            taken.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["open-songs"]
        );
        assert!(shortcut("open-songs").unwrap().keys(&claimed).is_empty());
        assert_eq!(
            shortcut("toggle-repeat").unwrap().keys(&claimed),
            ["ctrl-1"]
        );
    }

    #[test]
    fn arrow_shortcuts_are_listed_under_playback() {
        for id in ["volume-up", "volume-down", "seek-back", "seek-forward"] {
            assert_eq!(
                shortcut(id).map(|shortcut| shortcut.section),
                Some(Section::Playback)
            );
        }
    }

    #[gpui::test]
    fn mini_player_toggle_works_in_either_window_except_while_typing(cx: &mut TestAppContext) {
        let binding = cx.update(|cx| binding_of::<ToggleMiniPlayer>(cx));
        let predicate = binding.predicate().unwrap();
        for window in [WORKSPACE_CONTEXT, MINI_PLAYER_CONTEXT] {
            assert!(predicate.eval(&stack(&[window])));
            assert!(!predicate.eval(&stack(&[window, INPUT_CONTEXT])));
        }
        let seek = cx.update(|cx| binding_of::<SeekBack>(cx));
        assert!(
            !seek
                .predicate()
                .unwrap()
                .eval(&stack(&[MINI_PLAYER_CONTEXT]))
        );
    }

    #[gpui::test]
    fn the_sidebar_toggles_while_a_text_field_has_focus(cx: &mut TestAppContext) {
        let binding = cx.update(|cx| binding_of::<ToggleSidebar>(cx));
        assert!(binding.predicate().is_none());
    }

    #[test]
    fn settings_shows_no_sidebar_key_the_user_gave_another_shortcut() {
        let overrides = BTreeMap::from([(
            "toggle-powerbar".to_owned(),
            vec!["cmd-b".to_owned(), "ctrl-b".to_owned()],
        )]);
        assert_eq!(crate::shown("toggle-sidebar", &overrides), None);
        assert!(crate::shown("toggle-sidebar", &BTreeMap::new()).is_some());
    }

    #[gpui::test]
    fn arrow_keys_do_nothing_while_a_text_field_has_focus(cx: &mut TestAppContext) {
        let predicates = cx.update(|cx| {
            [
                binding_of::<VolumeUp>(cx),
                binding_of::<VolumeDown>(cx),
                binding_of::<SeekBack>(cx),
                binding_of::<SeekForward>(cx),
            ]
        });
        for binding in &predicates {
            let predicate = binding.predicate().expect("bound in a context");
            assert!(!predicate.eval(&stack(&["Workspace", INPUT_CONTEXT])));
            assert!(!predicate.eval(&stack(&["Workspace", "Page", INPUT_CONTEXT])));
        }
    }

    #[gpui::test]
    fn arrow_keys_work_on_the_bare_workspace(cx: &mut TestAppContext) {
        let predicates = cx.update(|cx| {
            [
                binding_of::<VolumeUp>(cx),
                binding_of::<VolumeDown>(cx),
                binding_of::<SeekBack>(cx),
                binding_of::<SeekForward>(cx),
            ]
        });
        for binding in &predicates {
            let predicate = binding.predicate().expect("bound in a context");
            assert!(predicate.eval(&stack(&["Workspace"])));
        }
    }

    #[gpui::test]
    fn arrow_keys_yield_to_lists_menus_forms_search_and_the_powerbar(cx: &mut TestAppContext) {
        let predicates = cx.update(|cx| {
            [
                binding_of::<VolumeUp>(cx),
                binding_of::<VolumeDown>(cx),
                binding_of::<SeekBack>(cx),
                binding_of::<SeekForward>(cx),
            ]
        });
        let owners = [
            TABLE_CONTEXT,
            MENU_CONTEXT,
            FORM_CONTEXT,
            SEARCH_CONTEXT,
            POWERBAR_CONTEXT,
        ];
        for binding in &predicates {
            let predicate = binding.predicate().expect("bound in a context");
            for owner in owners {
                assert!(!predicate.eval(&stack(&["Workspace", owner])));
            }
        }
    }

    /// The first action `key` runs with `contexts` focused in the whole keymap, or `None` when it
    /// runs nothing and goes on to gpui, which presses a focused control with Enter and Space.
    fn first(keymap: &gpui::Keymap, key: &'static str, contexts: &[&str]) -> Option<String> {
        let keystroke = gpui::Keystroke::parse(key).expect("a valid keystroke");
        keymap
            .bindings_for_input(&[keystroke], &stack(contexts))
            .0
            .first()
            .map(|binding| binding.action().name().to_owned())
    }

    /// Whether `action` is among the actions `key` falls through to with `contexts` focused.
    fn follows(
        keymap: &gpui::Keymap,
        key: &'static str,
        contexts: &[&str],
        action: &dyn gpui::Action,
    ) -> bool {
        let keystroke = gpui::Keystroke::parse(key).expect("a valid keystroke");
        keymap
            .bindings_for_input(&[keystroke], &stack(contexts))
            .0
            .iter()
            .any(|binding| binding.action().name() == action.name())
    }

    #[gpui::test]
    fn home_end_and_the_page_keys_on_a_lone_button_walk_nothing(cx: &mut TestAppContext) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let page = "Region region=page";
        let keys = [
            "home",
            "end",
            "pageup",
            "pagedown",
            "shift-home",
            "shift-end",
            "shift-pageup",
            "shift-pagedown",
        ];
        // a header button, a link, and a button of the import review beside the song list
        for held in [
            &[WORKSPACE_CONTEXT, page, ui::PRESSABLE_CONTEXT][..],
            &[WORKSPACE_CONTEXT, page, ui::LINK_CONTEXT],
            &[
                WORKSPACE_CONTEXT,
                page,
                crate::REVIEW_CONTEXT,
                crate::REVIEW_ROW_CONTEXT,
                ui::PRESSABLE_CONTEXT,
            ],
        ] {
            for key in keys {
                assert_eq!(first(&keymap, key, held), None, "{key} in {held:?}");
            }
        }
        // a group of buttons that is one stop keeps them
        let strip = [
            WORKSPACE_CONTEXT,
            page,
            ui::TAB_STRIP_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert_eq!(
            first(&keymap, "end", &strip),
            Some(ui::SelectLast.name().to_owned())
        );
        let nav = [
            WORKSPACE_CONTEXT,
            "Region region=sidebar",
            crate::NAV_LIST_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert_eq!(
            first(&keymap, "home", &nav),
            Some(ui::SelectFirst.name().to_owned())
        );
        // and the page itself still walks its list
        assert_eq!(
            first(&keymap, "end", &[WORKSPACE_CONTEXT, page]),
            Some(ui::SelectLast.name().to_owned())
        );
    }

    #[gpui::test]
    fn no_key_a_dialogs_control_leaves_alone_reaches_the_player(cx: &mut TestAppContext) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let playback: [&dyn Action; 7] = [
            &TogglePlayback,
            &VolumeUp,
            &VolumeDown,
            &SeekBack,
            &SeekForward,
            &SongNext,
            &SongPrevious,
        ];
        // a switch, a button, a slider and the dialog's own page, as Settings holds them
        for control in [
            ui::PRESSABLE_CONTEXT,
            ui::SLIDER_CONTEXT,
            ui::CHOICES_CONTEXT,
            ui::REGION_CONTEXT,
        ] {
            let held = [WORKSPACE_CONTEXT, ui::DIALOG_CONTEXT, control];
            for key in [
                "up",
                "down",
                "left",
                "right",
                "space",
                "home",
                "end",
                "pageup",
                "pagedown",
                "ctrl-left",
                "ctrl-right",
            ] {
                for action in playback {
                    assert!(
                        !follows(&keymap, key, &held, action),
                        "{key} on a {control} in a dialog reaches {}",
                        action.name()
                    );
                }
            }
        }
        // the page behind no dialog still has them
        let page = [WORKSPACE_CONTEXT, "Region region=page"];
        assert!(follows(&keymap, "up", &page, &VolumeUp));
        assert!(follows(&keymap, "space", &page, &TogglePlayback));
        assert!(follows(&keymap, "ctrl-right", &page, &SongNext));
    }

    #[gpui::test]
    fn no_key_in_the_sidebar_or_the_panel_walks_the_pages_list(cx: &mut TestAppContext) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let page_walk = [
            ui::SelectNext.name(),
            ui::SelectPrevious.name(),
            ui::SelectFirst.name(),
            ui::SelectLast.name(),
            ui::PageDown.name(),
            ui::PageUp.name(),
            ui::SelectAllRows.name(),
        ];
        // every key that walks or selects in the page's list
        let keys = [
            "up",
            "down",
            "shift-up",
            "shift-down",
            "pageup",
            "pagedown",
            "shift-pageup",
            "shift-pagedown",
            "home",
            "end",
            "shift-home",
            "shift-end",
            "ctrl-a",
        ];
        for region in ["Region region=sidebar", "Region region=panel"] {
            // a button there walks nothing
            let button = [WORKSPACE_CONTEXT, region, ui::PRESSABLE_CONTEXT];
            for key in keys {
                let action = first(&keymap, key, &button);
                assert!(
                    !action
                        .as_deref()
                        .is_some_and(|action| page_walk.contains(&action)),
                    "{key} on a button in {region} walks the page: {action:?}"
                );
            }
            // a set of cards there, as the queue and the pins are, walks only itself: the keys
            // it binds are its own, and Shift with them walks nothing
            let cards = [WORKSPACE_CONTEXT, region, crate::GRID_CONTEXT];
            assert_eq!(
                first(&keymap, "pagedown", &cards),
                Some(ui::PageDown.name().to_owned())
            );
            for key in keys.iter().filter(|key| key.starts_with("shift-")) {
                let action = first(&keymap, key, &cards);
                assert!(
                    !action
                        .as_deref()
                        .is_some_and(|action| page_walk.contains(&action)),
                    "{key} on the cards in {region} walks the page: {action:?}"
                );
            }
            // a row of a list there takes the arrows, Home and End for its own walk, and
            // nothing else
            let row = [
                WORKSPACE_CONTEXT,
                region,
                crate::NAV_LIST_CONTEXT,
                ui::PRESSABLE_CONTEXT,
            ];
            for key in ["pageup", "pagedown", "shift-up", "shift-down", "ctrl-a"] {
                let action = first(&keymap, key, &row);
                assert!(
                    !action
                        .as_deref()
                        .is_some_and(|action| page_walk.contains(&action)),
                    "{key} on a list row in {region} walks the page: {action:?}"
                );
            }
        }
        // the Menu key and Shift-F10 open the menu of the focused row, the marked card or the
        // marked pin wherever it is, and Tab in a menu's own search field closes the menu
        for focused in [
            &[WORKSPACE_CONTEXT, "Region region=page", TABLE_CONTEXT][..],
            &[WORKSPACE_CONTEXT, "Region region=page", crate::GRID_CONTEXT],
            &[
                WORKSPACE_CONTEXT,
                "Region region=panel",
                crate::GRID_CONTEXT,
            ],
            &[
                WORKSPACE_CONTEXT,
                "Region region=sidebar",
                crate::GRID_CONTEXT,
            ],
            &[
                WORKSPACE_CONTEXT,
                "Region region=player-bar",
                ui::LINK_CONTEXT,
            ],
        ] {
            for key in ["menu", "shift-f10"] {
                assert_eq!(
                    first(&keymap, key, focused),
                    Some(ui::ShowContextMenu.name().to_owned()),
                    "{key} in {focused:?}"
                );
            }
        }
        // Delete reaches the queue in the panel, which removes the song it marks
        let queue = [
            WORKSPACE_CONTEXT,
            "Region region=panel",
            crate::GRID_CONTEXT,
        ];
        assert_eq!(
            first(&keymap, "delete", &queue),
            Some(ui::Remove.name().to_owned())
        );
        let field = [
            WORKSPACE_CONTEXT,
            "Region region=page",
            MENU_CONTEXT,
            INPUT_CONTEXT,
        ];
        assert_eq!(
            first(&keymap, "tab", &field),
            Some(ui::NextField.name().to_owned())
        );
        assert_eq!(
            first(&keymap, "shift-tab", &field),
            Some(ui::PreviousField.name().to_owned())
        );
        // the page still walks its own list
        let page = [WORKSPACE_CONTEXT, "Region region=page"];
        for (key, action) in [
            ("pagedown", ui::PageDown.name()),
            ("shift-down", ui::SelectNext.name()),
            ("home", ui::SelectFirst.name()),
        ] {
            assert_eq!(first(&keymap, key, &page), Some(action.to_owned()));
        }
    }

    #[gpui::test]
    fn the_shells_stops_keep_their_keys_and_leave_the_rest_to_the_shortcuts(
        cx: &mut TestAppContext,
    ) {
        let keymap = gpui::Keymap::new(cx.update(|cx| crate::bindings(&BTreeMap::new(), cx)));
        let name = |action: &dyn Action| Some(action.name().to_owned());
        let region = ui::REGION_CONTEXT;
        // the title bar lies outside the workspace: Tab still walks on from its buttons and its
        // fields, and F6 jumps from anywhere
        for contexts in [
            &[region, ui::PRESSABLE_CONTEXT][..],
            &[region, INPUT_CONTEXT],
            &[WORKSPACE_CONTEXT, region, ui::PRESSABLE_CONTEXT],
        ] {
            assert_eq!(first(&keymap, "tab", contexts), name(&ui::NextField));
            assert_eq!(
                first(&keymap, "shift-tab", contexts),
                name(&ui::PreviousField)
            );
            assert_eq!(first(&keymap, "f6", contexts), name(&ui::NextRegion));
            assert_eq!(
                first(&keymap, "shift-f6", contexts),
                name(&ui::PreviousRegion)
            );
        }
        // a menu in a region answers Tab itself, closing and handing the keyboard back
        assert_eq!(
            first(&keymap, "tab", &[WORKSPACE_CONTEXT, region, MENU_CONTEXT]),
            name(&ui::NextField)
        );
        // a transport button takes Space and Enter for itself, while the arrows still seek and
        // change the volume
        let button = [WORKSPACE_CONTEXT, region, ui::PRESSABLE_CONTEXT];
        assert_eq!(first(&keymap, "space", &button), None);
        assert_eq!(first(&keymap, "enter", &button), None);
        assert_eq!(first(&keymap, "left", &button), name(&SeekBack));
        // Up selects in the page first, as it did, and changes the volume when nothing selects
        assert!(follows(&keymap, "up", &button, &VolumeUp));
        // a button or link of the player bar leaves Up and Down alone, while its volume slider
        // and the page change the volume
        let bar = "Region region=player-bar";
        for control in [ui::PRESSABLE_CONTEXT, ui::LINK_CONTEXT] {
            let held = [WORKSPACE_CONTEXT, bar, control];
            assert_eq!(first(&keymap, "up", &held), None, "up on a {control}");
            assert_eq!(first(&keymap, "down", &held), None, "down on a {control}");
        }
        let volume = [WORKSPACE_CONTEXT, bar, ui::SLIDER_CONTEXT];
        assert!(follows(&keymap, "up", &volume, &VolumeUp));
        assert!(follows(&keymap, "down", &volume, &VolumeDown));
        let page = [WORKSPACE_CONTEXT, "Region region=page"];
        assert!(follows(&keymap, "up", &page, &VolumeUp));
        // a slider takes Left, Right, Home and End and leaves Up, Down and Space to the window
        let slider = [WORKSPACE_CONTEXT, region, ui::SLIDER_CONTEXT];
        assert_eq!(first(&keymap, "left", &slider), name(&ui::Left));
        assert_eq!(first(&keymap, "right", &slider), name(&ui::Right));
        assert_eq!(first(&keymap, "home", &slider), name(&ui::Home));
        assert_eq!(first(&keymap, "end", &slider), name(&ui::End));
        assert!(follows(&keymap, "up", &slider, &VolumeUp));
        assert_eq!(first(&keymap, "space", &slider), name(&TogglePlayback));
        // a link takes Enter to follow it, and Space still plays and pauses
        let link = [WORKSPACE_CONTEXT, region, ui::LINK_CONTEXT];
        assert_eq!(first(&keymap, "enter", &link), None);
        assert_eq!(first(&keymap, "space", &link), name(&TogglePlayback));
        // a row of the sidebar's list walks the list with the arrows and is pressed by Enter and
        // Space
        let row = [
            WORKSPACE_CONTEXT,
            region,
            crate::NAV_LIST_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert_eq!(first(&keymap, "down", &row), name(&ui::SelectNext));
        assert_eq!(first(&keymap, "up", &row), name(&ui::SelectPrevious));
        assert_eq!(first(&keymap, "home", &row), name(&ui::SelectFirst));
        assert_eq!(first(&keymap, "end", &row), name(&ui::SelectLast));
        assert_eq!(first(&keymap, "space", &row), None);
        assert_eq!(first(&keymap, "enter", &row), None);
        // a tab of a tab strip walks the strip sideways and is chosen by Enter and Space, while
        // Up and Down keep what they do on the page
        let tab = [
            WORKSPACE_CONTEXT,
            region,
            ui::TAB_STRIP_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert_eq!(first(&keymap, "left", &tab), name(&ui::SelectLeft));
        assert_eq!(first(&keymap, "right", &tab), name(&ui::SelectRight));
        assert_eq!(first(&keymap, "home", &tab), name(&ui::SelectFirst));
        assert_eq!(first(&keymap, "end", &tab), name(&ui::SelectLast));
        assert_eq!(first(&keymap, "space", &tab), None);
        assert_eq!(first(&keymap, "enter", &tab), None);
        assert!(follows(&keymap, "up", &tab, &VolumeUp));
        // in the search page the strip's tabs take the arrows before the results do
        let filter = [
            WORKSPACE_CONTEXT,
            region,
            SEARCH_CONTEXT,
            ui::TAB_STRIP_CONTEXT,
            ui::PRESSABLE_CONTEXT,
        ];
        assert_eq!(first(&keymap, "left", &filter), name(&ui::SelectLeft));
        assert_eq!(first(&keymap, "enter", &filter), None);
        // a rail or deck of cards takes the arrows, Home, End, Enter and Space, as the
        // library's grid does, and so does the song table Tab now stops on
        let rail = [WORKSPACE_CONTEXT, region, crate::GRID_CONTEXT];
        assert_eq!(first(&keymap, "left", &rail), name(&ui::SelectLeft));
        assert_eq!(first(&keymap, "right", &rail), name(&ui::SelectRight));
        assert_eq!(first(&keymap, "home", &rail), name(&ui::SelectFirst));
        assert_eq!(first(&keymap, "enter", &rail), name(&ui::Activate));
        assert_eq!(first(&keymap, "space", &rail), name(&ui::Space));
        let table = [WORKSPACE_CONTEXT, region, TABLE_CONTEXT];
        assert_eq!(first(&keymap, "down", &table), name(&ui::SelectNext));
        assert_eq!(first(&keymap, "enter", &table), name(&ui::Activate));
        assert_eq!(first(&keymap, "tab", &table), name(&ui::NextField));
        // away from all of them the arrows and Space keep playback's meaning
        let page = [WORKSPACE_CONTEXT, region];
        assert_eq!(first(&keymap, "left", &page), name(&SeekBack));
        assert_eq!(first(&keymap, "space", &page), name(&TogglePlayback));
        // a region leaves Escape as it was, and on a toast's button Escape hands the focus back
        assert_eq!(
            first(&keymap, "escape", &[WORKSPACE_CONTEXT, region]),
            first(&keymap, "escape", &[WORKSPACE_CONTEXT])
        );
        assert_eq!(
            first(
                &keymap,
                "escape",
                &[region, crate::TOASTS_CONTEXT, ui::PRESSABLE_CONTEXT]
            ),
            name(&ui::Dismiss)
        );
        // letters never fire from a field, wherever it is
        for contexts in [
            &[region, INPUT_CONTEXT][..],
            &[WORKSPACE_CONTEXT, region, INPUT_CONTEXT],
        ] {
            assert_eq!(first(&keymap, "q", contexts), None, "{contexts:?}");
            assert_eq!(first(&keymap, "f", contexts), None, "{contexts:?}");
        }
    }
}
