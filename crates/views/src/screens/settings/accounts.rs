use std::path::PathBuf;
use std::time::Duration;

use gpui::accesskit::{Role, Toggled};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, FontWeight, Hsla, Pixels, SharedString,
    Window, div, px, relative, svg,
};
use i18n::t;
use music::{AccountChoices, ScanDepth, SignIn, SignInPrompt};
use router::{Destination, SettingsPage, navigate};
use state::{Failure, MUSICAT_SOURCE, Scan, SessionState, Sonora, Source, YOUTUBE_SOURCE};
use ui::{
    ActiveTheme as _, Avatar, Button, ClippedText, HoverFade, Initials, LEADING, Label, MenuItem,
    Modal, Picker, Room, Skeleton, Switch, Text, Theme, mix,
};

use super::rows::{DashedOutline, Row};
use super::{Group, SettingsView, Slot};
use crate::shared::confirm::{Confirm, Kind};
use crate::shared::device_code::device_code;
use crate::shared::local;
use crate::shared::marks::ProviderMark;
use crate::shared::popups::{AccountPicker, CookiePrompt};
use crate::shared::row_button::RowButton as _;
use crate::shared::sign_in::SignInChoice as _;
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
/// How large a service's mark draws in the row that opens the streaming services page, and
/// how faint it stands there while it has no account.
const STRIP_MARK: Pixels = px(16.);
const UNUSED_MARK: f32 = 0.3;
/// How many buttons tall the sign-in choice stands, however few it lists.
const CHOICES: f32 = 3.;
/// What the offline card answers to, where a provider card answers to its slug.
const OFFLINE: &str = "offline";

/// What a row does when it is clicked.
pub(super) type Press = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// One provider's card on the streaming services page.
pub(super) struct Account {
    slug: &'static str,
    name: &'static str,
    options: Vec<SignIn>,
    /// Whether this account is the browser-signed Musicat account.
    browser: bool,
    web_sign_in: bool,
    stored: bool,
    /// Whether what is stored is the provider's guest session rather than an account.
    guest: bool,
    active: bool,
    cancel: bool,
    error: Option<Failure>,
}

/// One card of the streaming services page, in the order `Session::sources` lists them.
pub(super) enum Card {
    Account(Box<Account>),
    /// The guest SoundCloud source.
    SoundCloud,
    /// The offline card, with whether it is in use or the one just picked while it loads.
    Offline {
        active: bool,
    },
}

impl SettingsView {
    pub(super) fn accounts_groups(&self) -> Vec<Group> {
        vec![Group::new("settings-group-library").rows([Slot::AccountsLink, Slot::LocalFolder])]
    }

    /// The streaming services page: a card per provider and offline mode. The Musicat account
    /// itself lives in the Account category, apart from the services.
    pub(super) fn accounts_page_groups(&self) -> Vec<Group> {
        vec![Group::untitled().cards(Slot::Accounts)]
    }

    /// The Account category, under the profile card: the way to the Musicat account's own
    /// settings, playback sync while the session runs on Musicat, then the log out.
    pub(super) fn account_groups(&self, cx: &App) -> Vec<Group> {
        let session = self.session.read(cx);
        let rows = account_slots(session.on_identity(), session.on_musicat());
        vec![Group::new("settings-group-account").rows(rows)]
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

    /// The row that opens the streaming services page. It ends in the mark of every service:
    /// the one in use in its brand colour, the others with an account in the foreground, and
    /// the rest faint. A tight column leaves the faint marks out, so the strip never runs over
    /// the row's name. Screen readers hear the service in use, or guest mode when that is what
    /// plays, as the row's description.
    pub(super) fn accounts_link_row(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let cards = self.account_cards(cx);
        let faint = theme.muted_foreground.opacity(UNUSED_MARK);
        let tight = !super::Layout::of(window, cx).room().fits(Room::Snug);
        let current = cards.iter().find_map(|card| match card {
            Card::Offline { active: true } => Some(t!("login-offline-title")),
            Card::Account(account) if account.active => Some(match account.guest {
                true => t!("login-guest-title"),
                false => SharedString::from(account.name),
            }),
            _ => None,
        });
        let marks = cards
            .iter()
            .filter(|card| {
                !tight
                    || match card {
                        Card::Account(account) => account.active || account.stored,
                        Card::Offline { active } => *active,
                        Card::SoundCloud => true,
                    }
            })
            .map(|card| match card {
                Card::SoundCloud => (ProviderMark::Other.logo(), theme.foreground),
                Card::Account(account) => {
                    let color = match (account.active, account.stored) {
                        (true, _) => ProviderMark::of(account.slug).brand(cx),
                        (false, true) => theme.foreground,
                        (false, false) => faint,
                    };
                    (ProviderMark::of(account.slug).logo(), color)
                }
                Card::Offline { active } => {
                    let color = match active {
                        true => theme.foreground,
                        false => faint,
                    };
                    (crate::shared::blend::LOCAL_MARK, color)
                }
            })
            .map(|(logo, color)| {
                svg()
                    .path(icons::path(logo))
                    .size(STRIP_MARK)
                    .flex_none()
                    .text_color(color)
            })
            .collect::<Vec<_>>();

        Button::new("accounts")
            .label(t!("settings-accounts"))
            .drill(cx)
            .aside(div().flex().items_center().gap_2().children(marks))
            .when_some(current, |row, current| row.aria_description(current))
            .on_click(|_, _, cx| navigate(Destination::Settings(SettingsPage::Accounts), cx))
            .into_any_element()
    }

    pub(super) fn music_folders_groups(&self) -> Vec<Group> {
        vec![Group::untitled().rows([Slot::Folders])]
    }

    pub(super) fn profile(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let muted = theme.muted_foreground;
        // The service the account belongs to, named next to the region so the card says which
        // provider it is rather than a bare country code.
        let provider = self
            .session
            .read(cx)
            .providers()
            .find(|info| info.active)
            .map(|info| info.name.to_string());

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
                    .min_w_0()
                    .child(match self.session.read(cx).state() {
                        SessionState::SignedIn(profile) => {
                            let account = match &provider {
                                Some(provider) => t!(
                                    "settings-profile-account",
                                    provider = provider,
                                    account = &profile.id
                                ),
                                // an offline run names the folders it plays rather than an id
                                None if self.session.read(cx).local_only() => SharedString::from(
                                    self.session.read(cx).local_paths().join(", "),
                                ),
                                None => SharedString::from(profile.id.clone()),
                            };
                            div()
                                .id("settings-profile-account")
                                .role(Role::Label)
                                .aria_value(account.clone())
                                .child(ClippedText::new("account", account))
                                .min_w_0()
                                .truncate()
                                .text_color(muted)
                                .text_size(theme.text(Text::Small))
                                .into_any_element()
                        }
                        _ => Skeleton::new().w(px(90.)).h(px(10.)).into_any_element(),
                    }),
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
            .drill_with_status(t!("settings-music-folders"), value, cx)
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
            .map(|(index, path)| Self::local_folder_item((index, count), path, cx))
            .collect::<Vec<_>>();
        let list = (!items.is_empty()).then(|| {
            div()
                .id("local-folders")
                .role(Role::List)
                .aria_label(t!("settings-music-folders"))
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

    /// One watched folder, placed by its index and the list's length: its path with a button that
    /// opens it in the file manager, and the button that stops watching it.
    fn local_folder_item(
        (index, count): (usize, usize),
        path: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();

        div()
            .id(SharedString::from(format!("local-folder-item-{path}")))
            .role(Role::ListItem)
            .aria_label(path.clone())
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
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
        Sonora::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.rescan_local(depth, cx));
    }

    pub(super) fn remove_local_folder(&mut self, path: String, cx: &mut Context<Self>) {
        Sonora::global(cx)
            .library
            .clone()
            .update(cx, |library, cx| {
                library.remove_local_folder(PathBuf::from(path), cx)
            });
    }

    /// The cards as plain data, shared by the row and its search entry, so the two never disagree
    /// about what is shown.
    pub(super) fn account_cards(&self, cx: &App) -> Vec<Card> {
        let session = self.session.read(cx);
        let signed_out = matches!(session.state(), SessionState::SignedOut);
        let offline = session.local_only();
        let waiting = match session.state() {
            SessionState::Authorizing(prompt) => {
                !matches!(prompt, Some(SignInPrompt::Accounts(..)))
            }
            _ => false,
        };
        let loading = session.is_pending();
        let chosen = self.chosen.filter(|_| loading);
        // a session on its way up reports no account yet, so while it loads the card it belongs
        // to keeps the radio rather than leaving the list blank
        let active = |info: &state::ProviderInfo| match chosen {
            Some(picked) => picked == info.slug,
            None if loading => info.active,
            None => info.active && !signed_out && !offline,
        };
        let mut accounts: Vec<state::ProviderInfo> = Vec::new();
        let mut local = None;
        for source in session.sources() {
            match source {
                Source::Account(info) => accounts.push(info),
                Source::Offline { active, .. } => {
                    local = Some(Card::Offline {
                        active: match chosen {
                            Some(picked) => picked == OFFLINE,
                            None => active,
                        },
                    });
                }
            }
        }
        // list Musicat first, followed by the guest sources
        accounts.sort_by_key(|info| match (info.browser, info.kind) {
            (true, _) => 0,
            (_, YOUTUBE_SOURCE) => 1,
            _ => 2,
        });
        accounts
            .into_iter()
            .map(|info| {
                let is_active = active(&info);
                let cancel = waiting && info.pending;
                Card::Account(Box::new(Account {
                    slug: info.slug,
                    name: info.name,
                    active: is_active,
                    options: info.options,
                    browser: info.browser,
                    web_sign_in: info.web_sign_in,
                    stored: info.stored,
                    guest: info.guest,
                    cancel,
                    error: info.error,
                }))
            })
            .chain([Card::SoundCloud])
            .chain(local)
            .collect()
    }

    /// The words the accounts row answers a search with: every provider name, offline and
    /// guest mode.
    pub(super) fn account_words(&self, cx: &App) -> String {
        let mut names: Vec<String> = self
            .account_cards(cx)
            .iter()
            .map(|card| match card {
                Card::Account(account) => account.name.to_string(),
                Card::SoundCloud => t!("settings-source-soundcloud").to_string(),
                Card::Offline { .. } => t!("login-offline-title").to_string(),
            })
            .collect();
        names.push(t!("login-guest-title").to_string());
        names.join(" ")
    }

    /// One card per provider, then the offline card, two to a line, or one where the page is
    /// tight.
    pub(super) fn accounts_cards(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let pending = self.session.read(cx).is_pending();
        let cards = self.account_cards(cx);
        let count = cards.len();
        let cards: Vec<AnyElement> = cards
            .into_iter()
            .enumerate()
            .map(|(place, card)| match card {
                Card::Account(account) => self.account_card(*account, pending, (place, count), cx),
                Card::SoundCloud => self.source_card(
                    "soundcloud",
                    t!("settings-source-soundcloud"),
                    Vec::new(),
                    (place, count),
                    cx,
                ),
                Card::Offline { active } => self.offline_card(active, pending, (place, count), cx),
            })
            .collect();
        let columns = match super::Layout::of(window, cx).room() {
            Room::Tight => 1,
            _ => 2,
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(cx.theme().text(Text::Label))
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("settings-source-disclosure")),
            )
            .child(div().grid().grid_cols(columns).gap_2().children(cards))
            .into_any_element()
    }

    /// A provider's card at `place`, its index and the length of the list. Clicking a provider
    /// that is signed in but not in use switches to it, clicking one signed out starts its
    /// sign-in, and one being signed in offers to stop.
    pub(super) fn account_card(
        &self,
        account: Account,
        pending: bool,
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Account {
            slug,
            name,
            options,
            browser,
            web_sign_in,
            stored,
            guest,
            active,
            cancel,
            error,
        } = account;
        let kind = music::credentials::kind(slug);
        // every other service is only picked as a source here: no sign-in, no switch, nothing
        // fetched, unless the session already plays from it
        if kind != MUSICAT_SOURCE && !active {
            let tools = (stored && !guest)
                .then(|| {
                    let item = MenuItem::new(
                        SharedString::from(format!("forget-{slug}")),
                        t!("settings-source-forget-account", account = name),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.popovers.close();
                        this.session
                            .update(cx, |session, cx| session.forget(slug, cx));
                    }));
                    Picker::icon(kind, &self.popovers, "icons/chevron-down.svg")
                        .tooltip("settings-provider-accounts")
                        .name(t!("settings-provider-accounts"))
                        .disabled(pending)
                        .items([item])
                        .into_any_element()
                })
                .into_iter()
                .collect();
            return self.source_card(slug, name.into(), tools, place, cx);
        }
        // the account in use whose plan streams nothing says so in red
        let unplayable = active && self.playback.read(cx).plan_refused();
        // Musicat in use is the default source, always on
        let default = kind == MUSICAT_SOURCE && stored && active && !guest;
        let status = match (active, stored, guest) {
            (_, true, true) => Some(t!("login-guest-title")),
            (true, ..) if default && !unplayable => Some(t!("settings-source-musicat")),
            (true, ..) if unplayable => Some(t!("settings-provider-plan-refused")),
            (true, ..) => Some(t!("settings-provider-current")),
            (false, true, false) => Some(t!("settings-provider-signed-in")),
            (false, false, _) => None,
        };
        let offer = match (cancel, stored) {
            (true, _) => Offer::Cancel(self.cancel_button(slug, cx)),
            (false, true) => Offer::Choice {
                tools: Vec::new(),
                leave: Some(self.sign_out_button(slug, slug, browser, pending, cx)),
            },
            (false, false) => Offer::SignIn(SignIn::offer(&options)),
        };
        // a guest already in use signs in to an account from its own card
        let press: Option<Press> = match (cancel, stored, active) {
            (true, ..) => None,
            (false, true, true) if !guest => None,
            (false, true, false) => Some(Box::new(cx.listener(move |this, _, _, cx| {
                this.chosen = Some(slug);
                this.session
                    .update(cx, |session, cx| session.switch(slug, cx));
            }))),
            (false, ..) => Some(Box::new(cx.listener(move |this, _, _, cx| {
                this.chosen = None;
                this.start_sign_in(slug, name, &options, web_sign_in, guest, cx);
            }))),
        };

        ProviderCard {
            id: SharedString::from(format!("account-{kind}")),
            logo: Some(ProviderMark::of(slug).logo()),
            brand: ProviderMark::of(slug).brand(cx),
            active,
            stored,
            name: name.into(),
            status: status.filter(|_| kind != MUSICAT_SOURCE && kind != YOUTUBE_SOURCE),
            alert: unplayable,
            offer,
            press: press.filter(|_| !pending),
            error,
            pick: default.then_some(true),
            place,
        }
        .into_any_element()
    }

    /// Guest sources need no account or configuration.
    fn source_card(
        &self,
        slug: &'static str,
        name: SharedString,
        tools: Vec<AnyElement>,
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = music::credentials::kind(slug);
        ProviderCard {
            id: SharedString::from(format!("account-{kind}")),
            logo: Some(ProviderMark::of(slug).logo()),
            brand: ProviderMark::of(slug).brand(cx),
            active: true,
            stored: true,
            name,
            status: Some(t!("settings-source-youtube")),
            alert: false,
            offer: Offer::Choice { tools, leave: None },
            press: None,
            error: None,
            pick: None,
            place,
        }
        .into_any_element()
    }

    /// The offline card, which plays only the music folders and keeps every account stored.
    /// Picking it with no folder chosen asks for one first, and its sign out button leaves it
    /// for the sign-in screen.
    pub(super) fn offline_card(
        &self,
        active: bool,
        pending: bool,
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status = active.then(|| t!("settings-provider-current"));
        let leave = active.then(|| {
            let slug = self.session.read(cx).local_slug();
            self.sign_out_button(OFFLINE, slug, false, pending, cx)
        });
        let press: Option<Press> = (!active).then(|| -> Press {
            Box::new(cx.listener(|this, _, _, cx| {
                match this.session.read(cx).local_paths().is_empty() {
                    true => {
                        this.chosen = None;
                        local::choose_offline_folder(|_| {}, cx);
                    }
                    false => {
                        this.chosen = Some(OFFLINE);
                        this.session.update(cx, |session, cx| session.use_local(cx));
                    }
                }
            }))
        });

        ProviderCard {
            id: SharedString::from("account-offline"),
            logo: Some(crate::shared::blend::LOCAL_MARK),
            brand: cx.theme().foreground,
            active,
            stored: true,
            name: t!("login-offline-title"),
            status,
            alert: false,
            offer: Offer::Choice {
                tools: Vec::new(),
                leave,
            },
            press: press.filter(|_| !pending),
            error: None,
            pick: None,
            place,
        }
        .into_any_element()
    }

    /// The button that stops a sign-in in flight.
    fn cancel_button(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        Button::new(SharedString::from(format!("cancel-{id}")))
            .label(t!("common-cancel"))
            .small()
            .outline()
            .on_click(cx.listener(|this, _, _, cx| this.abandon(cx)))
            .into_any_element()
    }

    /// The button that signs `slug` out, carrying `id` so the offline card's never clashes
    /// with a provider's own. When `confirm` is true (a Musicat account), asks first since
    /// signing out deletes that account's downloads, cached audio and saved pages from this
    /// device.
    fn sign_out_button(
        &self,
        id: &'static str,
        slug: &'static str,
        confirm: bool,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();

        Button::new(SharedString::from(format!("sign-out-{id}")))
            .ghost()
            .icon("icons/log-out.svg")
            .tooltip("settings-sign-out")
            .tint(theme.muted_foreground)
            .size(theme.metrics.control_small)
            .px_0()
            .disabled(pending)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !confirm {
                    this.chosen = None;
                    this.session
                        .update(cx, |session, cx| session.forget(slug, cx));
                    return;
                }
                let settings = cx.entity().downgrade();
                let session = this.session.clone();
                Confirm::ask(
                    Kind::SignOut,
                    move |cx| {
                        settings.update(cx, |this, _| this.chosen = None).ok();
                        session.update(cx, |session, cx| session.forget(slug, cx));
                    },
                    cx,
                );
            }))
            .into_any_element()
    }

    /// Starts a sign-in the way the provider asks for it. One method goes straight through,
    /// and anything with a choice to make puts the choice up in a dialog.
    pub(super) fn start_sign_in(
        &mut self,
        slug: &'static str,
        provider: &'static str,
        options: &[SignIn],
        web_sign_in: bool,
        guest: bool,
        cx: &mut Context<Self>,
    ) {
        let methods = SignIn::offered(options, guest);
        let buttons: usize = methods
            .iter()
            .map(|method| method.buttons(web_sign_in))
            .sum();
        match methods.as_slice() {
            [SignIn::Secret] if buttons == 1 => self.start_manual(slug, provider, cx),
            [method] if buttons == 1 => {
                let method = method.clone();
                self.session
                    .update(cx, |session, cx| session.sign_in(slug, method, cx));
            }
            [] => {}
            _ => {
                self.sign_in_for = Some((slug, provider));
                cx.notify();
            }
        }
    }

    /// Closes the dialog that is up, topmost first, the way clicking outside it does. A
    /// prompt a sign-in raised takes the sign-in down with it. Returns false when no dialog
    /// was up.
    pub(super) fn close_dialog(&mut self, cx: &mut Context<Self>) -> bool {
        if self.deleting_theme.is_some() {
            self.close_theme_delete(cx);
            return true;
        }
        if self.scrobble_prompt.is_some() {
            self.close_scrobble(cx);
            return true;
        }
        let prompted = matches!(
            self.session.read(cx).state(),
            SessionState::Authorizing(Some(_))
        );
        if prompted {
            self.abandon(cx);
            return true;
        }
        if self.sign_in_for.is_some() {
            self.close_sign_in(cx);
            return true;
        }
        false
    }

    pub(super) fn close_sign_in(&mut self, cx: &mut Context<Self>) {
        self.sign_in_for = None;
        self.sign_in_running = false;
        cx.notify();
    }

    /// The choice of sign-in methods, for a provider that has more than one. The buttons are
    /// the same ones the card used to carry.
    pub(super) fn sign_in_prompt(
        &self,
        slug: &'static str,
        provider: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = *cx.theme();
        let pending = self.session.read(cx).is_pending();
        let info = self
            .session
            .read(cx)
            .providers()
            .find(|info| info.slug == slug);
        let web_sign_in = info.as_ref().is_some_and(|info| info.web_sign_in);
        let methods = info
            .map(|info| SignIn::offered(&info.options, info.guest))
            .unwrap_or_default();
        let buttons = methods.into_iter().flat_map(|method| {
            self.method_buttons(slug, provider, method, web_sign_in, pending, cx)
        });

        Modal::new(
            "settings-sign-in-prompt",
            t!("login-choose-title", provider = provider),
        )
        .w(px(420.))
        .close_button()
        .detail(t!("login-choose-detail", provider = provider))
        .child(
            div()
                .flex()
                .flex_col()
                .justify_center()
                .gap_3()
                .w_full()
                .min_h(theme.metrics.control * CHOICES)
                .children(buttons.map(|button| div().w_full().child(button))),
        )
        .on_dismiss(cx.listener(|this, _, _, cx| this.close_sign_in(cx)))
    }

    pub(super) fn abandon(&mut self, cx: &mut Context<Self>) {
        self.clear_secret(cx);
        self.session
            .update(cx, |session, cx| session.cancel_sign_in(cx));
    }

    pub(super) fn start_manual(
        &mut self,
        slug: &'static str,
        provider: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.manual_secret = Some((slug, provider));
        let hint = CookiePrompt::hint(slug);
        self.secret.update(cx, |input, cx| input.set_hint(hint, cx));
        self.session
            .update(cx, |session, cx| session.sign_in_with_cookies(slug, cx));
    }

    pub(super) fn clear_secret(&mut self, cx: &mut Context<Self>) {
        self.manual_secret = None;
        self.secret.update(cx, |input, cx| input.set_text("", cx));
    }

    pub(super) fn submit_secret(&mut self, cx: &mut Context<Self>) {
        let text = self.secret.read(cx).text().to_string();
        if text.trim().is_empty() {
            return;
        }
        self.clear_secret(cx);
        self.session
            .update(cx, |session, cx| session.submit_input(text, cx));
    }

    /// The code a device sign-in is waiting on. Closing the dialog cancels the sign-in.
    pub(super) fn code_prompt(
        &self,
        code: String,
        url: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        Modal::new("settings-code-prompt", t!("login-device-code", url = &url))
            .w(px(420.))
            .close_button()
            .detail(t!("login-authorizing"))
            .child(device_code(code, cx))
            .action(
                Button::new("settings-cancel-code")
                    .ghost()
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, _, cx| this.abandon(cx))),
            )
            .on_dismiss(cx.listener(|this, _, _, cx| this.abandon(cx)))
    }

    pub(super) fn secret_prompt(
        &self,
        slug: &'static str,
        provider: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        CookiePrompt::new(slug, provider, self.secret.clone())
            .on_submit(cx.listener(|this, _, _, cx| this.submit_secret(cx)))
            .on_cancel(cx.listener(|this, _, _, cx| this.abandon(cx)))
    }

    /// The buttons that start one sign-in method. A cookie sign-in yields the browser window
    /// only where a backend can draw one, and always the manual paste beside it.
    pub(super) fn method_buttons(
        &self,
        slug: &'static str,
        provider: &'static str,
        method: SignIn,
        web_sign_in: bool,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut buttons = Vec::new();
        let manual = matches!(method, SignIn::Secret);
        if !manual || web_sign_in {
            buttons.push(
                self.method_button(slug, provider, method, pending, cx)
                    .into_any_element(),
            );
        }
        if manual {
            buttons.push(
                Button::new(SharedString::from(format!("connect-{slug}-cookies-manual")))
                    .label(t!("login-connect-cookies"))
                    .secondary()
                    .disabled(pending)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sign_in_running = true;
                        this.start_manual(slug, provider, cx);
                    }))
                    .into_any_element(),
            );
        }
        buttons
    }

    pub(super) fn method_button(
        &self,
        slug: &'static str,
        provider: &'static str,
        method: SignIn,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let (id, label) = match &method {
            SignIn::Anonymous => (format!("connect-{slug}-guest"), t!("login-guest-use")),
            SignIn::Secret => (
                format!("connect-{slug}-cookies"),
                t!("login-sign-in", provider = provider),
            ),
            SignIn::Path(_) => (
                format!("connect-{slug}-path"),
                t!("login-sign-in", provider = provider),
            ),
            _ => (
                format!("connect-{slug}"),
                t!("login-sign-in", provider = provider),
            ),
        };

        let guest = matches!(method, SignIn::Anonymous);
        Button::new(SharedString::from(id))
            .label(label)
            .map(|button| match guest {
                true => button.icon("icons/hat-glasses.svg").outline(),
                false => button.primary(),
            })
            .disabled(pending)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.sign_in_running = true;
                let method = method.clone();
                this.session
                    .update(cx, |session, cx| session.sign_in(slug, method, cx));
            }))
    }

    pub(super) fn account_modal(
        &self,
        accounts: AccountChoices,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        AccountPicker::new(accounts)
            .on_pick(cx.listener(|this, id: &SharedString, _, cx| {
                let id = id.to_string();
                this.session
                    .update(cx, |session, cx| session.submit_input(id, cx));
            }))
            .on_cancel(cx.listener(|this, _, _, cx| {
                this.session
                    .update(cx, |session, cx| session.cancel_sign_in(cx));
            }))
    }
}

/// How tall one line of `step` text stands at the leading every label is set in.
fn line(theme: &Theme, step: Text) -> Pixels {
    px((theme.text(step) / px(1.) * LEADING).round())
}

/// What a service card ends with.
pub(super) enum Offer {
    /// The card is a choice between accounts. The sign out button shows on hover when there is
    /// an account to leave, and the `tools` after it always show, at the card's very end.
    Choice {
        tools: Vec<AnyElement>,
        leave: Option<AnyElement>,
    },
    /// A quiet word, as "Sign in", for a service with no account yet. The card's own click
    /// answers it.
    SignIn(SharedString),
    /// The button that stops a sign-in in flight.
    Cancel(AnyElement),
    /// Controls of the caller's own, as a linked scrobbler's switch and disconnect button.
    Control(AnyElement),
}

/// One service as a card: its mark when it has one, the name over a muted status, and the
/// `offer` at the end. A streaming provider and a scrobbler both draw as one. The service in use
/// (`active`) has its mark in its `brand` colour, and its status and border in the theme's
/// primary colour. One with an account (`stored`) shares its secondary fill with a muted mark,
/// and one without has only a dashed outline and a faint mark. Under the pointer the mark warms to its colour and the fill
/// lightens. The sign out button keeps a slot of its own, shown on hover and always on the
/// active card, so nothing moves as it comes and goes. A sign-in error wraps under the name on a
/// line of its own, and a status that reports trouble (`alert`) is red. Screen readers hear the
/// card as one node named after the service, a radio button for an account to switch to, a
/// button for one to sign in to, a checkbox for a service picked as a source and a group around
/// controls of its own, with the status, hint and error as its description.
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
    /// The card's index in the list and the list's length.
    pub(super) place: (usize, usize),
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
            place: (position, count),
        } = self;
        let theme = *cx.theme();
        let role = match (pick, &offer) {
            (Some(_), _) => Role::CheckBox,
            (None, Offer::Choice { .. }) if press.is_none() => Role::Group,
            (None, Offer::Choice { .. }) => Role::RadioButton,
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
            Offer::Choice { tools, leave } => div()
                .flex()
                .items_center()
                .child(
                    div()
                        .flex()
                        .justify_center()
                        .w(theme.metrics.control_small)
                        .opacity(match active {
                            true => 1.,
                            false => hover,
                        })
                        .children(leave.filter(|_| active || hover > 0.)),
                )
                .children(tools)
                .into_any_element(),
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
            .aria_position_in_set(position + 1)
            .aria_size_of_set(count)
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
        .h(line(&theme, Text::Small).max(ERROR_ICON))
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
