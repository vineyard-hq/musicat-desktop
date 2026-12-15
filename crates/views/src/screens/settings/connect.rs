use gpui::prelude::*;
use gpui::{AnyElement, App, Context};
use i18n::t;
use state::Musicat;
use ui::Switch;

use super::Row;
use super::{Group, SettingsView, Slot};

impl SettingsView {
    /// The Google Cast group, left out while the signed-in provider has no device list.
    pub(super) fn connect_groups(&self, cx: &App) -> Vec<Group> {
        if !Musicat::global(cx).devices.read(cx).supported() {
            return Vec::new();
        }
        vec![Group::new("settings-group-youtube-cast").rows([Slot::YouTubeCast])]
    }

    /// The switch that looks for YouTube Cast devices on the network.
    pub(super) fn youtube_cast_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).youtube_cast();

        Row::switch(
            t!("settings-youtube-cast"),
            Switch::new("youtube-cast", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_youtube_cast(!on, cx));
            })),
        )
        .into_any_element()
    }
}
