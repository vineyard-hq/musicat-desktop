use gpui::prelude::*;
use gpui::{AnyElement, App, Context, SharedString, div};
use i18n::t;
use music::WritingSystem;
use state::AppSettings;
use ui::{Label, MAX_LYRICS_SCALE, MIN_LYRICS_SCALE, MenuItem, Picker, Switch};

use crate::shared::format::percent;

use super::Row;
use super::rows::Stepper;
use super::{Group, SettingsView, Slot};

impl SettingsView {
    pub(super) fn lyrics_groups(&self, cx: &App) -> Vec<Group> {
        let mut groups = vec![Group::untitled().rows([Slot::Lyrics])];
        if !self.settings.read(cx).lyrics_enabled() {
            return groups;
        }
        groups.push(Group::new("settings-group-display").rows([
            Slot::Karaoke,
            Slot::BlurLyrics,
            Slot::ScrollPlainLyrics,
            Slot::Romanized,
            Slot::PanelLyricsSize,
            Slot::FullscreenLyricsSize,
        ]));
        groups.push(
            Group::new("settings-group-sources")
                .rows([Slot::WordSyncedFirst, Slot::LyricsForLocal]),
        );
        groups
    }

    pub(super) fn lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).lyrics_enabled();

        Row::switch(
            t!("settings-lyrics"),
            Switch::new("lyrics-enabled", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_lyrics_enabled(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn word_synced_first_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).lyrics_word_synced_first();

        Row::switch(
            t!("settings-lyrics-word-synced-first"),
            Switch::new("lyrics-word-synced-first", on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_lyrics_word_synced_first(!on, cx)
                    });
                },
            )),
        )
        .into_any_element()
    }

    pub(super) fn panel_lyrics_size_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let scale = self.settings.read(cx).panel_lyrics_scale();

        self.lyrics_size_row(
            "panel-lyrics-size",
            "settings-panel-lyrics-size",
            scale,
            |settings, scale, cx| settings.set_panel_lyrics_scale(scale, cx),
            cx,
        )
    }

    pub(super) fn fullscreen_lyrics_size_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let scale = self.settings.read(cx).fullscreen_lyrics_scale();

        self.lyrics_size_row(
            "fullscreen-lyrics-size",
            "settings-fullscreen-lyrics-size",
            scale,
            |settings, scale, cx| settings.set_fullscreen_lyrics_scale(scale, cx),
            cx,
        )
    }

    /// A lyrics text size, stepped a tenth at a time between its limits.
    pub(super) fn lyrics_size_row(
        &self,
        id: &'static str,
        title: &'static str,
        scale: f32,
        apply: fn(&mut AppSettings, f32, &mut Context<AppSettings>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let step = |delta: f32| {
            let wanted = (scale + delta).clamp(MIN_LYRICS_SCALE, MAX_LYRICS_SCALE);
            (wanted != scale).then_some(wanted)
        };

        let actions = Stepper::new(
            Label::new(percent(scale))
                .steady([percent(MIN_LYRICS_SCALE), percent(MAX_LYRICS_SCALE)])
                .spoken(SharedString::from(format!("{id}-value"))),
            [
                (
                    SharedString::from(format!("{id}-smaller")),
                    t!("settings-font-smaller"),
                    step(-0.1),
                ),
                (
                    SharedString::from(format!("{id}-larger")),
                    t!("settings-font-larger"),
                    step(0.1),
                ),
            ],
        )
        .on_step(cx.listener(move |this, wanted: &f32, _, cx| {
            this.settings
                .update(cx, |settings, cx| apply(settings, *wanted, cx));
            cx.notify();
        }));

        Row::new(i18n::lookup(title, None), actions).into_any_element()
    }

    pub(super) fn lyrics_for_local_files_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).lyrics_for_local_files();

        Row::switch(
            t!("settings-lyrics-for-local-files"),
            Switch::new("lyrics-for-local-files", on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_lyrics_for_local_files(!on, cx)
                    });
                },
            )),
        )
        .into_any_element()
    }

    pub(super) fn karaoke_lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).karaoke_lyrics();

        Row::switch(
            t!("settings-karaoke-lyrics"),
            Switch::new("karaoke-lyrics", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_karaoke_lyrics(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn blur_lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).blur_lyrics();

        Row::switch(
            t!("settings-blur-lyrics"),
            Switch::new("blur-lyrics", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_blur_lyrics(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn scroll_plain_lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).scroll_plain_lyrics();

        Row::switch(
            t!("settings-scroll-plain-lyrics"),
            Switch::new("scroll-plain-lyrics", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_scroll_plain_lyrics(!on, cx));
            })),
        )
        .into_any_element()
    }

    pub(super) fn romanized_lyrics_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = self.settings.read(cx);
        let on = settings.romanized_lyrics();
        let scripts = settings.romanization_scripts();
        let picker = Picker::new(
            "romanization-scripts",
            &self.popovers,
            t!("settings-romanization-writing-systems"),
        )
        .width(Picker::REGULAR)
        .sticky()
        .items(WritingSystem::ALL.map(|writing_system| {
            let (id, label) = romanization_script_copy(writing_system);
            let selected = scripts.contains(writing_system);
            MenuItem::new(id, i18n::lookup(label, None))
                .selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.update(cx, |settings, cx| {
                        settings.set_romanization_script(writing_system, !selected, cx);
                    });
                }))
        }));
        let action = div()
            .flex()
            .items_center()
            .gap_2()
            .when(on, |this| this.child(picker))
            .child(
                Switch::new("romanized-lyrics", on)
                    .name(t!("settings-romanized-lyrics"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.update(cx, |settings, cx| {
                            settings.set_romanized_lyrics(!on, cx);
                        });
                    })),
            );

        Row::new(t!("settings-romanized-lyrics"), action).into_any_element()
    }
}

pub(super) fn romanization_script_copy(
    writing_system: WritingSystem,
) -> (&'static str, &'static str) {
    match writing_system {
        WritingSystem::Japanese => ("romanization-japanese", "language-ja"),
        WritingSystem::Chinese => ("romanization-chinese", "language-zh"),
        WritingSystem::Korean => ("romanization-korean", "language-ko"),
        WritingSystem::Cyrillic => ("romanization-cyrillic", "settings-romanization-cyrillic"),
        WritingSystem::Greek => ("romanization-greek", "settings-romanization-greek"),
        WritingSystem::Arabic => ("romanization-arabic", "language-ar"),
        WritingSystem::Other => ("romanization-other", "settings-romanization-other"),
    }
}
