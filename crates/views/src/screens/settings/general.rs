use gpui::prelude::*;
use gpui::{AnyElement, Context, SharedString};
use i18n::{Language, t};
use router::{Screen, SettingsPage};
use ui::{MenuItem, Picker, Switch};

use super::Row;
use super::{Group, LANGUAGES, SettingsView, Slot};
use crate::shared::popups::matches_query;

const STARTUP: &str = "startup";

impl SettingsView {
    /// The General page: how Musicat starts, how its window lives on the desktop, and how its
    /// menus behave. How things look is on the Appearance tab.
    pub(super) fn general_groups(&self) -> Vec<Group> {
        vec![
            Group::new("settings-group-startup").rows([
                Slot::LaunchAtLogin,
                Slot::Startup,
                Slot::Language,
            ]),
            Group::new("settings-group-window")
                .rows([Slot::Tray, Slot::TrayIcon, Slot::NowPlayingOnFileOpen])
                .rows(taskbar_slots()),
            Group::new("settings-group-context-menus").rows([Slot::AdaptiveMenu]),
            Group::new("settings-group-browsing").rows([Slot::ReadAhead]),
            Group::untitled().rows([
                Slot::Subpage(SettingsPage::Library),
                Slot::Subpage(SettingsPage::About),
            ]),
        ]
    }

    pub(super) fn startup_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let chosen = Screen::from_id(self.settings.read(cx).startup()).unwrap_or(Screen::Home);
        let current = i18n::lookup(chosen.key(), None);

        let picker = Picker::new(STARTUP, &self.popovers, current)
            .width(Picker::NARROW)
            .items(Screen::ALL.map(|screen| {
                MenuItem::new(screen.id(), i18n::lookup(screen.key(), None))
                    .selected(screen == chosen)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings
                            .update(cx, |settings, cx| settings.set_startup(screen.id(), cx));
                        cx.notify();
                    }))
            }));

        Row::picker(t!("settings-startup"), picker).into_any_element()
    }

    pub(super) fn language_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.settings.read(cx).language().to_owned();
        let current = match Language::from_id(&chosen) {
            Some(language) => SharedString::from(language.label()),
            None => t!("settings-language-system"),
        };

        let asked = self.languages.query();
        let entries = std::iter::once((i18n::AUTO, t!("settings-language-system")))
            .chain(
                Language::ALL
                    .into_iter()
                    .map(|language| (language.id(), SharedString::from(language.label()))),
            )
            .filter(|(id, label)| matches_query(id, label, &asked))
            .collect::<Vec<_>>();
        let barren = entries.is_empty();
        let count = entries.len();
        let cursor = self.languages.cursor(count);
        let submitted = entries.clone();

        let picker = Picker::new(LANGUAGES, &self.popovers, current)
            .name(t!("settings-language"))
            .width(Picker::WIDE)
            .menu(self.languages.menu("languages-menu", Picker::WIDE))
            .items(entries.into_iter().enumerate().map(|(place, (id, label))| {
                MenuItem::new(id, label)
                    .highlighted(place == cursor)
                    .checked(chosen == id)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings
                            .update(cx, |settings, cx| settings.set_language(id, cx));
                        this.popovers.close();
                        cx.notify();
                    }))
            }))
            .when(barren, |picker| {
                picker
                    .item(MenuItem::new("language-empty", t!("settings-language-none")).disabled())
            });
        let picker = self.languages.controls(
            picker,
            count,
            move |this, place, _, cx| {
                let Some((id, _)) = submitted.get(place) else {
                    return;
                };
                this.settings
                    .update(cx, |settings, cx| settings.set_language(*id, cx));
                this.popovers.close();
                cx.notify();
            },
            cx,
        );

        Row::new(t!("settings-language"), picker).into_any_element()
    }

    pub(super) fn adaptive_menu_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).adaptive_menu();

        Row::switch(
            t!("settings-adaptive-menu"),
            Switch::new("adaptive-menu", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_adaptive_menu(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn read_ahead_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).read_ahead();

        Row::switch(
            t!("settings-read-ahead"),
            Switch::new("read-ahead", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_read_ahead(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn launch_at_login_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).launch_at_login();

        Row::switch(
            t!("settings-launch-at-login"),
            Switch::new("launch-at-login", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_launch_at_login(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn tray_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let (on, icon) = (settings.close_to_tray(), settings.tray_icon());

        // Musicat stays in the background only where its tray icon brings it back, so with the
        // icon off the row says the option does nothing, though it can still be set for later
        Row::switch(
            t!("settings-close-to-tray"),
            Switch::new("close-to-tray", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_close_to_tray(!on, cx));
            })),
        )
        .when(on && !icon, |row| {
            row.status(t!("settings-close-to-tray-needs-icon"))
        })
        .into_any_element()
    }

    pub(super) fn tray_icon_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).tray_icon();

        Row::switch(
            t!("settings-tray-icon"),
            Switch::new("tray-icon", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_tray_icon(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn now_playing_on_file_open_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).now_playing_on_file_open();

        Row::switch(
            t!("settings-now-playing-on-file-open"),
            Switch::new("now-playing-on-file-open", on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_now_playing_on_file_open(!on, cx)
                    });
                },
            )),
        )
        .into_any_element()
    }

    pub(super) fn taskbar_progress_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).taskbar_progress();

        Row::switch(
            t!("settings-taskbar-progress"),
            Switch::new("taskbar-progress", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_taskbar_progress(!on, cx));
            })),
        )
        .into_any_element()
    }
}

/// The rows about the Windows taskbar button. Only Windows has that button, so the list is
/// empty everywhere else and the row is left off the page.
fn taskbar_slots() -> Vec<Slot> {
    match cfg!(target_os = "windows") {
        true => vec![Slot::TaskbarProgress],
        false => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taskbar_progress_row_is_listed_only_on_windows() {
        let slots = taskbar_slots();
        assert_eq!(
            slots.contains(&Slot::TaskbarProgress),
            cfg!(target_os = "windows")
        );
        assert_eq!(slots.is_empty(), !cfg!(target_os = "windows"));
    }
}
