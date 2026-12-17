use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Keystroke, SharedString, Window, div};
use i18n::t;
use input::{NAV_LIST_CONTEXT, Section, Shortcut};
use state::{Outcome, Toasts};
use ui::{
    ActiveTheme as _, Button, Kbd, SelectFirst, SelectLast, SelectNext, SelectPrevious, Step,
};

use super::Row;
use super::{Group, SettingsView, Slot};

/// One button of the shortcuts' list for the keyboard, which walks them all as one stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum KeyStop {
    /// The button that sets the shortcut at this index back to its defaults.
    Reset(usize),
    /// The button that shows the shortcut's key and records a new one.
    Key(usize),
}

impl SettingsView {
    /// Lays out the shortcuts' buttons for the keyboard in the order they are drawn: each row's
    /// reset button, while it has one, then its key.
    pub(super) fn arrange_keybinds(&mut self, window: &Window, cx: &mut Context<Self>) {
        let keybinds = self.settings.read(cx).keybinds().clone();
        let order = input::shortcuts()
            .enumerate()
            .flat_map(|(index, shortcut)| {
                let reset = shortcut.changed(&keybinds).then_some(KeyStop::Reset(index));
                reset.into_iter().chain([KeyStop::Key(index)])
            })
            .collect();
        self.keybind_rows
            .update(cx, |rows, _| rows.arrange(order, None, window));
    }

    /// Moves the keyboard `step` along the shortcuts' buttons.
    fn step_keybinds(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        let walked = self
            .keybind_rows
            .update(cx, |rows, cx| rows.step(step, window, cx));
        match walked {
            // the row the keys reached scrolls into view as the page builds again
            true => cx.notify(),
            false => cx.propagate(),
        }
    }

    /// One group per section of shortcuts, then the row that resets them all under no heading.
    pub(super) fn keybinds_groups(&self) -> Vec<Group> {
        let shortcuts: Vec<&Shortcut> = input::shortcuts().collect();
        Section::ALL
            .into_iter()
            .filter_map(|section| {
                let slots: Vec<Slot> = shortcuts
                    .iter()
                    .enumerate()
                    .filter(|(_, shortcut)| shortcut.section == section)
                    .map(|(index, _)| Slot::Keybind(index))
                    .collect();
                (!slots.is_empty()).then(|| Group::new(section.key()).rows(slots))
            })
            .chain(std::iter::once(
                Group::untitled().rows([Slot::KeybindsReset]),
            ))
            .collect()
    }

    /// The row of the shortcut at `index`: what it does, a button to set it back to its
    /// defaults once changed, and its key, which a click starts recording anew.
    pub(super) fn keybind_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(shortcut) = input::shortcuts().nth(index) else {
            return div().into_any_element();
        };
        let id = shortcut.id;
        let title = i18n::lookup(shortcut.key, None);
        let settings = self.settings.read(cx);
        let changed = shortcut.changed(settings.keybinds());
        let shown = input::shown(id, settings.keybinds());
        let recording = self.recording == Some(id);

        let muted = cx.theme().muted_foreground;
        let (key_focus, reset_focus) = self.keybind_rows.update(cx, |rows, cx| {
            (
                rows.focus(&KeyStop::Key(index), cx),
                rows.focus(&KeyStop::Reset(index), cx),
            )
        });
        let key = Button::new(("keybind", index))
            .reachable()
            .focus(&key_focus)
            .small()
            .ghost()
            .selected(recording)
            .name(t!("keybinds-change", action = title.as_ref()))
            .map(|button| match (recording, shown) {
                (true, _) => button.label(t!("keybinds-recording")),
                (false, Some(keystroke)) => {
                    button.leading(Kbd::new(keystroke).large().spoken(("keybind-keys", index)))
                }
                (false, None) => button.label(t!("keybinds-none")).tint(muted),
            })
            .on_click(cx.listener(
                move |this, _, window, cx| match this.recording == Some(id) {
                    true => this.stop_recording(cx),
                    false => this.record(id, window, cx),
                },
            ));
        let reset = changed.then(|| {
            Button::new(("keybind-reset", index))
                .reachable()
                .focus(&reset_focus)
                .small()
                .ghost()
                .icon("icons/undo-2.svg")
                .tooltip("keybinds-reset")
                .on_click(cx.listener(move |this, _, window, cx| {
                    // the button goes with the change, so the keyboard on it moves to the row's
                    // own key first and the arrows go on from there
                    let held = this
                        .keybind_rows
                        .read(cx)
                        .holds(&KeyStop::Reset(index), window);
                    if held {
                        this.keybind_rows.update(cx, |rows, cx| {
                            rows.focus_on(KeyStop::Key(index), window, cx)
                        });
                    }
                    this.reset_keybind(id, cx)
                }))
        });

        Row::new(
            title,
            // the arrows walk every shortcut's buttons, Tab leaves the list
            div()
                .key_context(NAV_LIST_CONTEXT)
                .on_action(cx.listener(|this, _: &SelectNext, window, cx| {
                    this.step_keybinds(Step::Next, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
                    this.step_keybinds(Step::Previous, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectFirst, window, cx| {
                    this.step_keybinds(Step::First, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectLast, window, cx| {
                    this.step_keybinds(Step::Last, window, cx)
                }))
                .flex()
                .items_center()
                .gap_1()
                .children(reset)
                .child(key),
        )
        .into_any_element()
    }

    /// The row that sets every shortcut back to its defaults.
    pub(super) fn keybinds_reset_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let changed = !self.settings.read(cx).keybinds().is_empty();
        Row::new(
            t!("keybinds-reset-all"),
            Button::new("keybinds-reset-all")
                .reachable()
                .small()
                .secondary()
                .label(t!("keybinds-reset-all-button"))
                .disabled(!changed)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.stop_recording(cx);
                    this.settings.update(cx, |settings, cx| {
                        settings.set_keybinds(Default::default(), cx)
                    });
                })),
        )
        .into_any_element()
    }

    /// Starts listening for the next key pressed anywhere in the app, which becomes the key of
    /// the shortcut `id`. The press goes nowhere else, so it never fires what it was bound to.
    /// A recording the keyboard started on the shortcut's own button, which keeps the focus,
    /// stops without a change on Tab or Shift-Tab, which then move on as they always do, so the
    /// keyboard can always leave the row. One the pointer started records Tab like any other
    /// key. Escape stops either without a change.
    fn record(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        // no field may keep the focus, or the press would type into it as well; a shortcut's own
        // button the keyboard pressed keeps it, so the keys stay on the row
        let on_row = input::shortcuts()
            .position(|shortcut| shortcut.id == id)
            .is_some_and(|index| {
                self.keybind_rows
                    .update(cx, |rows, cx| rows.focus(&KeyStop::Key(index), cx))
                    .is_focused(window)
            });
        if !on_row {
            window.focus(&self.focus, cx);
        }
        let keyed = on_row && window.last_input_was_keyboard();
        self.recording = Some(id);
        let view = cx.entity().downgrade();
        self.recorder = Some(cx.intercept_keystrokes(move |event, _, cx| {
            let keystroke = event.keystroke.clone();
            if keyed && leaves_recording(&keystroke) {
                view.update(cx, |this, cx| this.stop_recording(cx)).ok();
                return;
            }
            cx.stop_propagation();
            view.update(cx, |this, cx| this.recorded(&keystroke, cx))
                .ok();
        }));
        cx.notify();
    }

    /// Stops listening for a new key, leaving the shortcut as it was.
    pub(super) fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            self.recorder = None;
            cx.notify();
        }
    }

    /// Takes a key pressed while recording. Escape stops without a change, Backspace leaves the
    /// shortcut without a key, and any other press becomes its key. A modifier pressed alone
    /// keeps the recording going, since it starts a combination.
    fn recorded(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        let Some(id) = self.recording else {
            return;
        };
        let bare = !keystroke.modifiers.modified();
        if bare && keystroke.key == "escape" {
            self.stop_recording(cx);
            return;
        }
        if bare && keystroke.key == "backspace" {
            self.stop_recording(cx);
            self.change_keybinds(cx, |keybinds| {
                input::clear(keybinds, id);
                Vec::new()
            });
            return;
        }
        let Some(spelled) = input::keystroke_of(keystroke) else {
            return;
        };
        self.stop_recording(cx);
        self.change_keybinds(cx, |keybinds| input::assign(keybinds, id, &spelled));
    }

    /// Sets the shortcut `id` back to the keys it has out of the box.
    fn reset_keybind(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.stop_recording(cx);
        self.change_keybinds(cx, |keybinds| input::reset(keybinds, id));
    }

    /// Saves the shortcuts as `change` leaves them, and says which shortcuts lost a key to the
    /// change, since they stop answering to it.
    fn change_keybinds(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut BTreeMap<String, Vec<String>>) -> Vec<&'static Shortcut>,
    ) {
        let mut keybinds = self.settings.read(cx).keybinds().clone();
        let taken = change(&mut keybinds);
        self.settings
            .update(cx, |settings, cx| settings.set_keybinds(keybinds, cx));
        for shortcut in taken {
            Toasts::about(
                Outcome::Info,
                "toast-keybind-taken",
                i18n::lookup(shortcut.key, None),
                cx,
            );
        }
    }

    /// The name a search finds the shortcut at `index` by, with its current key as the detail.
    pub(super) fn keybind_meta(
        &self,
        index: usize,
        cx: &App,
    ) -> Option<(SharedString, SharedString)> {
        let shortcut = input::shortcuts().nth(index)?;
        let shown =
            input::shown(shortcut.id, self.settings.read(cx).keybinds()).unwrap_or_default();
        Some((i18n::lookup(shortcut.key, None), SharedString::from(shown)))
    }
}

/// Whether `keystroke` is Tab or Shift-Tab, which leave a recording the keyboard started rather
/// than becoming the shortcut's key.
fn leaves_recording(keystroke: &Keystroke) -> bool {
    let modifiers = keystroke.modifiers;
    keystroke.key == "tab"
        && !(modifiers.control || modifiers.alt || modifiers.platform || modifiers.function)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_and_shift_tab_leave_a_recording_while_other_tabs_are_keys() {
        let key = |spelled: &'static str| Keystroke::parse(spelled).expect("a keystroke");
        assert!(leaves_recording(&key("tab")));
        assert!(leaves_recording(&key("shift-tab")));
        assert!(!leaves_recording(&key("ctrl-tab")));
        assert!(!leaves_recording(&key("alt-tab")));
        assert!(!leaves_recording(&key("escape")));
        assert!(!leaves_recording(&key("t")));
    }
}
