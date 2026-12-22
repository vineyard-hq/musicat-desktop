use std::path::PathBuf;
use std::time::Duration;

use gpui::accesskit::{Role, Toggled};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, FontWeight, Hsla, Pixels, SharedString,
    Window, div, px, relative, svg,
};
use i18n::t;
use music::ScanDepth;
use router::{Destination, SettingsPage, navigate};
use state::{Failure, Musicat, Scan, SessionState};
use ui::InSet as _;
use ui::{
    ActiveTheme as _, Avatar, Button, ClippedText, HoverFade, Initials, LEADING, Label, Skeleton,
    Switch, Text, mix,
};

use super::rows::{DashedOutline, Row};
use super::{Group, SettingsView, Slot};
use crate::shared::confirm::Confirm;
use crate::shared::local;
use crate::shared::row_button::RowButton as _;
use crate::shared::text;

/// The Musicat account's own settings page, where its email and password are changed.
const ACCOUNT_SETTINGS_URL: &str = "https://account.vinn.network/ui/console/users/me";
/// The icon beside a provider's sign-in error.
const ERROR_ICON: Pixels = px(14.);
/// How large a provider's mark draws on its card, and how long it takes to turn to its brand
/// colour under the pointer.
const MARK: Pixels = px(24.);
const MARK_FADE: Duration = Duration::from_millis(160);
/// How many list rows tall a provider's card stands, before an error adds to it.
const CARD_HEIGHT: f32 = 1.25;
/// How strongly the theme's primary colour takes the border of the provider in use.
const ACTIVE_EDGE: f32 = 0.55;
/// How faint the mark of a provider with no account stands on its card.
const FAINT_MARK: f32 = 0.45;
/// What a row does when it is clicked.
pub(super) type Press = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

impl SettingsView {
    /// The Account category, under the profile card: the way to the Musicat account's own
    /// settings, playback sync while the session runs on Musicat, then the log out, and under
    /// them the YouTube account that can be connected beside a Musicat account.
    pub(super) fn account_groups(&self, cx: &App) -> Vec<Group> {
        let session = self.session.read(cx);
        let rows = account_slots(session.on_identity(), session.on_musicat());
        std::iter::once(Group::new("settings-group-account").rows(rows))
            .chain(self.linked_group(cx))
            .collect()
    }

    /// Logs out of the active account and comes back to the welcome screen, as the account
    /// button's Log Out does. On a Musicat account, asks to confirm first since signing out
    /// deletes that account's downloads, cached audio and saved pages from this device.
    pub(super) fn sign_out_row(&self, cx: &App) -> AnyElement {
        let detail = match self.session.read(cx).on_musicat() {
            true => t!("settings-account-log-out-musicat-detail"),
            false => t!("settings-account-log-out-detail"),
        };
        Row::new(
            t!("settings-account-log-out"),
            Button::new("account-sign-out")
                .reachable()
                .outline()
                .small()
                .icon("icons/log-out.svg")
                .label(t!("account-log-out"))
                .on_click(|_, _, cx| Confirm::sign_out(cx)),
        )
        .detail(detail)
        .into_any_element()
    }

    /// Opens the Musicat account's settings page in the system browser, where its email,
    /// password and sign-in methods are changed.
    pub(super) fn manage_account_row(&self) -> AnyElement {
        Row::new(
            t!("settings-account-manage"),
            Button::new("account-manage")
                .reachable()
                .outline()
                .small()
                .label(t!("settings-account-manage-open"))
                .trailing("icons/external-link.svg")
                .name(t!("settings-account-manage"))
                .on_click(|_, _, cx| cx.open_url(ACCOUNT_SETTINGS_URL)),
        )
        .detail(t!("settings-account-manage-detail"))
        .into_any_element()
    }

    /// Turns Musicat playback history and queue continuation sync on or off for this device.
    pub(super) fn playback_sync_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).playback_sync();
        Row::switch(
            t!("settings-account-playback-sync"),
            Switch::new("account-playback-sync", on).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_playback_sync(!on, cx));
                },
            )),
        )
        .detail(t!("settings-account-playback-sync-detail"))
        .into_any_element()
    }

    /// The Library section in General.
    pub(super) fn library_groups(&self) -> Vec<Group> {
        vec![Group::untitled().rows([Slot::IncludeSoundCloud, Slot::LocalFolder])]
    }

    /// Includes the guest SoundCloud catalogue in ordinary searches.
    pub(super) fn include_soundcloud_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).include_soundcloud();
        Row::switch(
            t!("settings-include-soundcloud"),
            Switch::new("include-soundcloud", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_include_soundcloud(!on, cx));
            })),
        )
        .detail(t!("settings-include-soundcloud-detail"))
        .into_any_element()
    }

    pub(super) fn music_folders_groups(&self) -> Vec<Group> {
        vec![Group::untitled().rows([Slot::Folders])]
    }

    pub(super) fn profile(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let offline = self.session.read(cx).local_only();

        div()
            .flex()
            .items_center()
            .gap_4()
            .child(match self.session.read(cx).state() {
                SessionState::SignedIn(profile) => match &profile.avatar {
                    Some(avatar) => Avatar::new(Some(avatar.clone()))
                        .size(px(64.))
                        .into_any_element(),
                    None => Initials::new(profile.display_name.clone(), px(64.))
                        .when(offline, |this| this.icon(crate::shared::blend::LOCAL_MARK))
                        .into_any_element(),
                },
                _ => Skeleton::new().size(px(64.)).circle().into_any_element(),
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(match self.session.read(cx).state() {
                        SessionState::SignedIn(profile) => Label::new(profile.display_name.clone())
                            .spoken("settings-profile-name")
                            .text_size(theme.text(Text::Large))
                            .font_weight(FontWeight::SEMIBOLD)
                            .into_any_element(),
                        _ => Skeleton::new().w(px(140.)).h(px(14.)).into_any_element(),
                    })
                    .min_w_0(),
            )
    }

    /// The row that opens the music folders page, saying how many folders it watches.
    pub(super) fn local_folder_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let paths = self.session.read(cx).local_paths().len();
        let value = match paths {
            0 => t!("settings-local-folder-empty"),
            count => t!("settings-local-folder-count", count = count),
        };

        Button::new("music-folders")
            .reachable()
            .drill_with_status(t!("settings-local-music-folders"), value, cx)
            .on_click(|_, _, cx| navigate(Destination::Settings(SettingsPage::MusicFolders), cx))
            .into_any_element()
    }

    /// The music folders page's list: one row per watched folder with its remove button, then
    /// the row that adds a folder or scans them again, with how the last scan went.
    pub(super) fn folders(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let paths = self.session.read(cx).local_paths();

        let add = local::choose_button("add-local-folder")
            .label(t!("settings-add-folder"))
            .icon("icons/folder-plus.svg")
            .small()
            .primary();

        let scan = Scan::global(cx).read(cx);
        let scanning = scan.progress();
        // Until the walk is over there is no total to be a fraction of, and on a network share
        // that is the longest part, so it says so rather than showing nothing.
        let note = match (scanning, scan.done()) {
            (Some(progress), _) => Some(match progress.percent() {
                Some(percent) => t!("unit-percent", value = percent),
                None => t!("settings-scan-walking"),
            }),
            (None, Some(took)) => Some(t!("settings-scan-done", seconds = text::lapsed(took))),
            (None, None) => None,
        };

        let rescan = (!paths.is_empty()).then(|| {
            [
                Button::new("update-local-metadata")
                    .reachable()
                    .label(t!("settings-update-metadata"))
                    .icon("icons/file-music.svg")
                    .tooltip("settings-update-metadata-tooltip")
                    .small()
                    .outline()
                    .disabled(scanning.is_some())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.rescan_local_folder(ScanDepth::Changed, cx)
                    })),
                Button::new("rescan-local-folder")
                    .reachable()
                    .label(t!("settings-rescan"))
                    .icon("icons/refresh-cw.svg")
                    .tooltip("settings-rescan-tooltip")
                    .small()
                    .outline()
                    .disabled(scanning.is_some())
                    .on_click(
                        cx.listener(|this, _, _, cx| this.rescan_local_folder(ScanDepth::Full, cx)),
                    ),
            ]
        });

        let count = paths.len();
        let items = paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| Self::local_folder_item(index, path, cx))
            .collect::<Vec<_>>();
        let list = (!items.is_empty()).then(|| {
            div()
                .id("local-folders")
                .role(Role::List)
                .aria_label(t!("settings-local-music-folders"))
                .set_size(count)
                .flex()
                .flex_col()
                .children(items)
        });
        let empty = list.is_none().then(|| {
            Label::new(t!("settings-local-folder-none"))
                .spoken("local-folders-empty")
                .flex()
                .items_center()
                .h(theme.metrics.list_row)
                .text_color(theme.muted_foreground)
        });

        div()
            .flex()
            .flex_col()
            .children(list)
            .children(empty)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .min_h(theme.metrics.list_row)
                    .child(add)
                    .children(rescan.into_iter().flatten())
                    .child(div().flex_1())
                    .children(note.map(|note| {
                        Label::new(note)
                            .spoken("local-folders-scan")
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .text_size(theme.text(Text::Label))
                    })),
            )
            .into_any_element()
    }

    /// One watched folder, placed by its index in the list: its path with a button that opens it
    /// in the file manager, and the button that stops watching it.
    fn local_folder_item(index: usize, path: String, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();

        div()
            .id(SharedString::from(format!("local-folder-item-{path}")))
            .role(Role::ListItem)
            .aria_label(path.clone())
            .set_index(index)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .h(theme.metrics.list_row)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(ClippedText::new("path", path.clone())),
                    )
                    .child(
                        Button::new(SharedString::from(format!("open-local-folder-{path}")))
                            .reachable()
                            .ghost()
                            .icon("icons/folder-open.svg")
                            .size_8()
                            .px_0()
                            .flex_none()
                            .tooltip("settings-open-folder")
                            .tint(theme.muted_foreground)
                            .on_click({
                                let path = path.clone();
                                move |_, _, _| {
                                    if let Err(error) = open::that_detached(&path) {
                                        log::warn!("settings: cannot open {path}: {error}");
                                    }
                                }
                            }),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("remove-local-folder-{path}")))
                    .reachable()
                    .ghost()
                    .icon("icons/trash-2.svg")
                    .size_8()
                    .px_0()
                    .tooltip("settings-remove-folder")
                    .tint(theme.muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_local_folder(path.clone(), cx)
                    })),
            )
            .into_any_element()
    }

    /// Scans the music folders again at `depth`, a scan the user asked for and whose time the
    /// page reports.
    pub(super) fn rescan_local_folder(&mut self, depth: ScanDepth, cx: &mut Context<Self>) {
        Scan::global(cx).update(cx, |scan, _| scan.asked());
        Musicat::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.rescan_local(depth, cx));
    }

    pub(super) fn remove_local_folder(&mut self, path: String, cx: &mut Context<Self>) {
        Musicat::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| {
                library.remove_local_folder(PathBuf::from(path), cx)
            });
    }

    /// Closes the topmost settings prompt and reports whether there was one to close.
    pub(super) fn close_dialog(&mut self, cx: &mut Context<Self>) -> bool {
        if self.deleting_theme.is_some() {
            self.close_theme_delete(cx);
            return true;
        }
        if self.scrobble_prompt.is_some() {
            self.close_scrobble(cx);
            return true;
        }
        if self.linked_dialog(cx).is_some() {
            self.cancel_linked(cx);
            return true;
        }
        false
    }
}

/// The trailing action on a scrobbling service card.
pub(super) enum Offer {
    /// A quiet word, as "Sign in", for a service with no account yet. The card's own click
    /// answers it.
    SignIn(SharedString),
    /// The button that stops a sign-in in flight.
    Cancel(AnyElement),
    /// Controls of the caller's own, as a linked scrobbler's switch and disconnect button.
    Control(AnyElement),
}

/// A scrobbling service with its connection status, available action and any sign-in error.
#[derive(IntoElement)]
pub(super) struct ProviderCard {
    pub(super) id: SharedString,
    pub(super) logo: Option<&'static str>,
    pub(super) brand: Hsla,
    pub(super) active: bool,
    pub(super) stored: bool,
    pub(super) name: SharedString,
    pub(super) status: Option<SharedString>,
    pub(super) alert: bool,
    pub(super) offer: Offer,
    pub(super) press: Option<Press>,
    pub(super) error: Option<Failure>,
    /// Whether the service is picked as a source, for a card that toggles its pick. Such a card
    /// is announced as a checkbox rather than by its offer.
    pub(super) pick: Option<bool>,
    /// The card's index in its list, from 0.
    pub(super) place: usize,
}

impl RenderOnce for ProviderCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ProviderCard {
            id,
            logo,
            brand,
            active,
            stored,
            name,
            status,
            alert,
            offer,
            press,
            error,
            pick,
            place: position,
        } = self;
        let theme = *cx.theme();
        let role = match (pick, &offer) {
            (Some(_), _) => Role::CheckBox,
            (None, Offer::SignIn(_)) => Role::Button,
            (None, Offer::Cancel(_) | Offer::Control(_)) => Role::Group,
        };
        let hint = match &offer {
            Offer::SignIn(hint) => Some(hint.clone()),
            _ => None,
        };
        let description = status
            .iter()
            .chain(hint.iter())
            .cloned()
            .chain(error.as_ref().map(crate::shared::trouble::short))
            .map(|part| part.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let fade = window.use_keyed_state((ElementId::from(id.clone()), "mark"), cx, |_, _| {
            HoverFade::new(MARK_FADE)
        });
        let hover = fade.update(cx, |fade, cx| fade.level(window, cx));
        let hover = match press.is_some() {
            true => hover,
            false => 0.,
        };
        let rest = match stored {
            true => theme.muted_foreground,
            false => theme.muted_foreground.opacity(FAINT_MARK),
        };
        let mark = match active {
            true => brand,
            false => mix(rest, brand, hover),
        };
        let (fill, edge) = match (active, stored) {
            (true, _) => (theme.secondary, theme.primary.opacity(ACTIVE_EDGE)),
            (false, true) => (mix(theme.secondary, theme.muted, hover), theme.border),
            (false, false) => (theme.secondary.opacity(hover), theme.border),
        };
        let trailing = match offer {
            Offer::SignIn(hint) => div()
                .text_size(theme.text(Text::Label))
                .text_color(mix(theme.muted_foreground, theme.foreground, hover))
                .child(hint)
                .into_any_element(),
            Offer::Cancel(control) | Offer::Control(control) => control,
        };

        div()
            .id(id)
            .role(role)
            .aria_label(name.clone())
            .when(role == Role::RadioButton, |this| {
                this.aria_toggled(Toggled::from(active))
            })
            .when_some(pick, |this, picked| {
                this.aria_toggled(Toggled::from(picked))
            })
            .when(!description.is_empty(), |this| {
                this.aria_description(description)
            })
            .set_index(position)
            .flex()
            .flex_col()
            .justify_center()
            .min_h(theme.metrics.list_row * CARD_HEIGHT)
            .px_5()
            .relative()
            .rounded(theme.radius)
            // a card with no account keeps its border's room, drawn as an outline of long
            // dashes instead
            .border_1()
            .border_color(match stored {
                true => edge,
                false => edge.opacity(0.),
            })
            .when(!stored, |this| {
                this.child(DashedOutline::new(edge, theme.radius))
            })
            .bg(fill)
            .on_hover(move |hovered, window, cx| {
                fade.update(cx, |fade, _| fade.set(*hovered));
                window.refresh();
            })
            .when_some(press, |this, press| {
                this.cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| style.border_color(theme.primary))
                    .on_click(move |event, window, cx| press(event, window, cx))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .children(logo.map(|logo| {
                        svg()
                            .path(icons::path(logo))
                            .flex_none()
                            .size(MARK)
                            .text_color(mark)
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .line_height(relative(LEADING))
                                    .text_size(theme.text(Text::Body))
                                    .font_weight(FontWeight::MEDIUM)
                                    .when(!stored && !active, |this| {
                                        this.text_color(mix(
                                            theme.muted_foreground,
                                            theme.foreground,
                                            hover,
                                        ))
                                    })
                                    .child(ClippedText::new("name", name)),
                            )
                            .children(status.map(|status| {
                                div()
                                    .truncate()
                                    .line_height(relative(LEADING))
                                    .text_size(theme.text(Text::Small))
                                    .text_color(match (alert, active) {
                                        (true, _) => theme.status_error,
                                        (false, true) => theme.primary,
                                        (false, false) => theme.muted_foreground,
                                    })
                                    .child(ClippedText::new("status", status))
                            })),
                    )
                    .child(div().flex().flex_none().items_center().child(trailing)),
            )
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .flex()
                        .gap_3()
                        .pt_1()
                        .pb_2()
                        .child(div().flex_none().w(MARK))
                        .child(div().flex_1().min_w_0().child(account_error(&error, cx))),
                )
            })
    }
}

/// A provider's sign-in error in one line, for the fixed-height card. The full notice does
/// not fit a measured row.
pub(super) fn account_error(error: &Failure, cx: &App) -> impl IntoElement {
    let theme = *cx.theme();
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(px((theme.text(Text::Small) / px(1.) * LEADING).round()).max(ERROR_ICON))
        .child(
            svg()
                .path(icons::path("icons/circle-alert.svg"))
                .size(ERROR_ICON)
                .flex_none()
                .text_color(theme.danger),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .line_height(relative(LEADING))
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .child(ClippedText::new(
                    "error",
                    crate::shared::trouble::short(error),
                )),
        )
}

/// The rows under Your account: Manage account on an identity session, playback sync only while
/// running on Musicat, and log out.
fn account_slots(on_identity: bool, on_musicat: bool) -> Vec<Slot> {
    on_identity
        .then_some(Slot::ManageAccount)
        .into_iter()
        .chain(on_musicat.then_some(Slot::PlaybackSync))
        .chain([Slot::SignOut])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_sync_row_shows_only_for_musicat() {
        assert_eq!(
            account_slots(true, true),
            vec![Slot::ManageAccount, Slot::PlaybackSync, Slot::SignOut]
        );
        assert_eq!(
            account_slots(true, false),
            vec![Slot::ManageAccount, Slot::SignOut]
        );
        assert_eq!(account_slots(false, false), vec![Slot::SignOut]);
    }
}
