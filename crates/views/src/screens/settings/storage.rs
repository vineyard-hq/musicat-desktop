use gpui::prelude::*;
use gpui::{AnyElement, App, Context, SharedString, div};
use i18n::t;
use music::features::{Keeps, PlainDownloads};
use state::{Musicat, Network, Shelf};
use ui::{ActiveTheme as _, Button, Label, Switch};

use super::Row;
use super::{Group, SettingsView, Slot};
use crate::shared::confirm::{Confirm, Kind};
use crate::shared::row_button::RowButton as _;

/// The bytes in a gigabyte, the unit the cache limit is set in.
const GIGABYTE: u64 = 1 << 30;
const MEGABYTE: u64 = 1 << 20;

impl SettingsView {
    /// The storage section: the cache of played tracks with what it takes and a way to empty
    /// it, offline mode, and what the downloads take. The cache settings show only for a
    /// provider whose played tracks are kept, and the way to the downloads folder only for one
    /// that saves them as plain files. On a Musicat account, the space shown, Clear and Remove
    /// all apply only to that account; on other providers, files stay on disk across providers.
    pub(super) fn storage_groups(&self, cx: &App) -> Vec<Group> {
        let session = self.session.read(cx);
        let features = session.features_of(Shelf::Streaming);
        let mut cache = Vec::new();
        if features.has::<Keeps>() {
            cache.push(Slot::KeepTracks);
            if self.playback.read(cx).keep_tracks() {
                cache.push(Slot::CacheSize);
            }
        }
        cache.push(Slot::CacheUsage);
        if !self.retired_player.is_empty() {
            cache.push(Slot::RetiredPlayer);
        }
        let mut downloads = vec![Slot::OfflineMode];
        if session.downloads() && features.has::<PlainDownloads>() {
            downloads.push(Slot::OpenDownloads);
        }
        downloads.push(Slot::DownloadsUsage);
        vec![
            Group::new("settings-group-cache").rows(cache),
            Group::new("settings-group-downloads").rows(downloads),
        ]
    }

    /// What the cached tracks take on disk, with a button that removes them all, and the pages
    /// kept between runs with them, which take no part in the count. Downloads stay. On a
    /// Musicat account this measures and clears only that account's cache and kept pages.
    pub(super) fn cache_usage_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let used = self.playback.read(cx).usage().map(|(cache, _)| cache);
        let control = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Label::new(size(used))
                    .spoken("cache-used")
                    .text_color(theme.muted_foreground),
            )
            .child(
                Button::new("clear-cache")
                    .reachable()
                    .label(t!("settings-cache-clear"))
                    .small()
                    .outline()
                    .disabled(used.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.playback
                            .update(cx, |playback, cx| playback.clear_cache(cx));
                    })),
            );
        Row::new(t!("settings-space-used"), control).into_any_element()
    }

    /// Selects the folders of removed services that the clean-up at launch could not delete in
    /// the file manager, so the owner can remove them.
    pub(super) fn retired_player_row(&self) -> AnyElement {
        let folders = self.retired_player.clone();
        let reveal = Button::new("show-retired-player")
            .reachable()
            .label(t!("settings-retired-player-show"))
            .outline()
            .small()
            .trailing("icons/external-link.svg")
            .on_click(move |_, _, cx| {
                for folder in &folders {
                    cx.reveal_path(folder);
                }
            });
        Row::new(t!("settings-retired-player"), reveal)
            .detail(t!("settings-retired-player-detail"))
            .into_any_element()
    }

    /// Offline mode, which keeps Musicat to what was downloaded until it is turned off again.
    /// On a Musicat account, cached played tracks of that account play offline as well.
    pub(super) fn offline_mode_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = Network::offline(cx);
        let musicat = self.session.read(cx).on_musicat();
        Row::switch(
            t!("settings-offline-mode"),
            Switch::new("offline-mode", on).on_click(move |_, _, cx| {
                let network = Network::global(cx);
                network.update(cx, |network, cx| network.set_offline(!on, cx));
            }),
        )
        .when(musicat, |row| {
            row.detail(t!("settings-offline-mode-musicat-detail"))
        })
        .into_any_element()
    }

    /// The row that opens the folder the active provider's downloads are saved in as plain
    /// audio files. The folder is made when nothing was downloaded yet.
    pub(super) fn open_downloads_row(&self, cx: &mut Context<Self>) -> AnyElement {
        // every account of a provider keeps its downloads in the provider's own folder
        let provider = self
            .session
            .read(cx)
            .provider_slug()
            .map(music::credentials::kind);
        let vault = self.playback.read(cx).vault().clone();

        Button::new("open-downloads")
            .reachable()
            .label(t!("settings-downloads-open"))
            .outward(cx)
            .disabled(provider.is_none())
            .on_click(move |_, _, _| {
                let Some(provider) = provider else { return };
                let opened = vault
                    .downloads_of(provider)
                    .and_then(|folder| open::that_detached(folder).map_err(Into::into));
                if let Err(error) = opened {
                    log::warn!("settings: cannot open the {provider} downloads: {error:#}");
                }
            })
            .into_any_element()
    }

    /// What the downloads take on disk, with a button that removes them all once confirmed.
    /// On a Musicat account this measures and removes only that account's downloads.
    pub(super) fn downloads_usage_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let used = self
            .playback
            .read(cx)
            .usage()
            .map(|(_, downloads)| downloads);
        let has_downloads = self.session.read(cx).on_musicat()
            && !Musicat::global(cx).downloads.read(cx).is_empty();
        let control = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Label::new(size(used))
                    .spoken("downloads-used")
                    .text_color(theme.muted_foreground),
            )
            .child(
                Button::new("remove-downloads")
                    .reachable()
                    .label(t!("settings-downloads-remove"))
                    .small()
                    .outline()
                    .disabled(used.is_none_or(|used| used == 0) && !has_downloads)
                    .on_click(|_, _, cx| {
                        let kind = match Musicat::global(cx).session.read(cx).on_musicat() {
                            true => Kind::AccountDownloads,
                            false => Kind::Downloads,
                        };
                        Confirm::ask(
                            kind,
                            |cx| {
                                let downloads = Musicat::global(cx).downloads.clone();
                                downloads.update(cx, |downloads, cx| downloads.remove_all(cx));
                            },
                            cx,
                        );
                    }),
            );
        Row::new(t!("settings-space-used"), control).into_any_element()
    }
}

/// A size in bytes as a short label: gigabytes to one decimal from a gigabyte up, whole
/// megabytes below. Nothing measured yet reads as measuring.
fn size(bytes: Option<u64>) -> SharedString {
    let Some(bytes) = bytes else {
        return t!("settings-size-measuring");
    };
    let mut args = i18n::FluentArgs::new();
    match bytes >= GIGABYTE {
        true => {
            args.set("value", format!("{:.1}", bytes as f64 / GIGABYTE as f64));
            i18n::lookup("unit-gb", Some(&args))
        }
        false => {
            args.set("value", (bytes / MEGABYTE) as i64);
            i18n::lookup("unit-mb", Some(&args))
        }
    }
}
