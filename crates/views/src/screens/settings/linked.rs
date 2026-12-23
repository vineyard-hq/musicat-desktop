//! The YouTube account connected beside the Musicat account, on the Account page: its card, the
//! switches under it and the dialogs its sign-in raises.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, SharedString, div};
use i18n::t;
use music::SignInPrompt;
use router::SettingsPage;
use state::{Failure, LinkedStatus};
use ui::InSet as _;
use ui::{Button, Modal, Switch};

use super::accounts::{Offer, Press, ProviderCard};
use super::{Group, Row, SettingsView, Slot};
use crate::shared::marks::ProviderMark;
use crate::shared::popups::{AccountPicker, CookiePrompt};

/// How wide the dialog that offers the ways to sign in stands, as on the sign-in screen.
const CHOICE: gpui::Pixels = gpui::px(420.);

/// A dialog the connection's sign-in has up over the page.
pub(super) enum LinkedDialog {
    /// The ways to sign in: the app's own browser window, or pasted cookies.
    Choice,
    /// The field the cookies are pasted into.
    Cookies,
    /// The accounts the pasted or collected cookies are signed in to.
    Accounts(music::AccountChoices),
}

impl SettingsView {
    /// The group for the account connected beside the Musicat account: its card, then whether
    /// its library shows and whether it leaves with the Musicat account. Nothing while the app
    /// runs as a guest or on local files, since a connection belongs to a Musicat account.
    pub(super) fn linked_group(&self, cx: &App) -> Option<Group> {
        self.linked.read(cx).available().then(|| {
            Group::new("settings-group-youtube")
                .cards(Slot::LinkedAccount)
                .rows([Slot::LinkedLibrary, Slot::LinkedSignOut])
        })
    }

    /// What a search finds the card by: the service's name over what its card offers.
    pub(super) fn linked_meta(&self) -> (SharedString, SharedString) {
        (t!("settings-youtube"), t!("settings-youtube-connect"))
    }

    /// The line under the service's name on its card, and whether it reports trouble. A card
    /// with no account connected carries no line at all.
    fn linked_status(&self, cx: &App) -> (Option<SharedString>, bool) {
        let (line, alert) = match self.linked.read(cx).status() {
            LinkedStatus::Off => return (None, false),
            LinkedStatus::Connecting(_) => (t!("settings-youtube-connecting"), false),
            LinkedStatus::Restoring(name) => (
                t!("settings-youtube-restoring", name = name.as_str()),
                false,
            ),
            LinkedStatus::Connected(profile) => (
                t!(
                    "settings-youtube-connected",
                    name = profile.display_name.as_str()
                ),
                false,
            ),
            LinkedStatus::Stale(name) => (t!("settings-youtube-stale", name = name.as_str()), true),
            // being out of reach says nothing against the connection, so it is not drawn as trouble
            LinkedStatus::Unreachable(name) => (
                t!("settings-youtube-unreachable", name = name.as_str()),
                false,
            ),
        };
        (Some(line), alert)
    }

    /// The service's card. Not connected, it is a dashed outline with nothing under the service's
    /// name, and its click starts the sign-in. Signing in, it offers to stop.
    /// Connected, it names the account and carries the button that disconnects it. A connection
    /// YouTube no longer accepts says so in red and offers to sign in again.
    pub(super) fn linked_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let linked = self.linked.read(cx);
        let status = linked.status().clone();
        // A failure the service or the sign-in named is said in the listener's language. One
        // of the app's own, such as a file that cannot be written, is in the log, and the card
        // only says that something went wrong here.
        let error = linked.error().map(|failure| match failure.problem {
            Some(_) => failure.clone(),
            None => Failure {
                problem: None,
                summary: t!("settings-youtube-failed").to_string(),
                detail: None,
            },
        });
        let kind = linked.kind().unwrap_or_default();
        let (line, alert) = self.linked_status(cx);
        let name = t!("settings-youtube");

        let disconnect = |cx: &mut Context<Self>| {
            Button::new("youtube-disconnect")
                .reachable()
                .outline()
                .small()
                .icon("icons/log-out.svg")
                .label(t!("settings-youtube-disconnect"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.linked.update(cx, |linked, cx| linked.disconnect(cx));
                }))
        };
        let (offer, press): (Offer, Option<Press>) = match &status {
            LinkedStatus::Off => (
                Offer::SignIn(t!("settings-youtube-connect")),
                Some(Box::new(cx.listener(|this, _, _, cx| this.open_linked(cx)))),
            ),
            LinkedStatus::Connecting(_) => (
                Offer::Cancel(
                    Button::new("youtube-cancel")
                        .reachable()
                        .label(t!("common-cancel"))
                        .small()
                        .outline()
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_linked(cx)))
                        .into_any_element(),
                ),
                None,
            ),
            LinkedStatus::Restoring(_) | LinkedStatus::Connected(_) => {
                (Offer::Control(disconnect(cx).into_any_element()), None)
            }
            LinkedStatus::Stale(_) | LinkedStatus::Unreachable(_) => {
                let again = match &status {
                    LinkedStatus::Stale(_) => Button::new("youtube-sign-in-again")
                        .label(t!("settings-youtube-sign-in-again"))
                        .on_click(cx.listener(|this, _, _, cx| this.open_linked(cx))),
                    _ => Button::new("youtube-retry")
                        .label(t!("settings-youtube-retry"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.linked.update(cx, |linked, cx| linked.retry(cx));
                        })),
                };
                (
                    Offer::Control(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(again.reachable().primary().small())
                            .child(disconnect(cx))
                            .into_any_element(),
                    ),
                    None,
                )
            }
        };
        let stored = !matches!(status, LinkedStatus::Off);
        let card = ProviderCard {
            id: "youtube-account".into(),
            logo: Some(ProviderMark::of(kind).logo()),
            brand: ProviderMark::of(kind).brand(cx),
            active: matches!(status, LinkedStatus::Connected(_)),
            stored,
            name,
            status: line,
            alert,
            offer,
            press,
            error,
            pick: None,
            place: 0,
        };

        div()
            .id("youtube-accounts")
            .list(t!("settings-group-youtube"), Some(1))
            .child(card)
            .into_any_element()
    }

    /// Shows the connected account's playlists, Liked Music and saved albums in the library, or
    /// keeps them out of it while staying connected.
    pub(super) fn linked_library_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).linked_library();
        Row::switch(
            t!("settings-youtube-library"),
            Switch::new("youtube-library", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_linked_library(!on, cx));
            })),
        )
        .detail(t!("settings-youtube-library-detail"))
        .into_any_element()
    }

    /// Whether logging out of Musicat also signs this device out of YouTube.
    pub(super) fn linked_sign_out_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).linked_sign_out();
        Row::switch(
            t!("settings-youtube-sign-out"),
            Switch::new("youtube-sign-out", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_linked_sign_out(!on, cx));
            })),
        )
        .detail(t!("settings-youtube-sign-out-detail"))
        .into_any_element()
    }

    /// Starts the sign-in the way the service offers it: the choice between the app's browser
    /// window and pasted cookies where a window can open, and the paste alone where none can.
    fn open_linked(&mut self, cx: &mut Context<Self>) {
        match self.linked.read(cx).web_sign_in() {
            true => {
                self.linked_choosing = true;
                cx.notify();
            }
            false => self.paste_linked(cx),
        }
    }

    /// Starts the sign-in the listener asked for from outside Settings, as from a playlist's
    /// page or a toast, once the account page is the one on show. It starts here because this
    /// page alone draws what a sign-in asks for, and opening Settings puts away whatever dialog
    /// was up, which would end a sign-in begun before it.
    pub(super) fn answer_linked_ask(&mut self, cx: &mut Context<Self>) {
        if !self.open || self.page != SettingsPage::Account {
            return;
        }
        if !self.linked.update(cx, |linked, _| linked.take_ask()) {
            return;
        }
        // one already under way has its window or its dialog up
        if !matches!(self.linked.read(cx).status(), LinkedStatus::Connecting(_)) {
            self.open_linked(cx);
        }
    }

    /// Signs in through the app's own browser window, which closes the choice.
    fn browse_linked(&mut self, cx: &mut Context<Self>) {
        self.linked_choosing = false;
        self.linked_pasting = false;
        self.linked.update(cx, |linked, cx| linked.connect(cx));
    }

    /// Signs in from cookies pasted into the dialog that comes up next.
    fn paste_linked(&mut self, cx: &mut Context<Self>) {
        self.linked_choosing = false;
        self.linked_pasting = true;
        self.linked_secret
            .update(cx, |input, cx| input.set_text("", cx));
        self.linked
            .update(cx, |linked, cx| linked.connect_with_cookies(cx));
    }

    fn submit_linked_cookies(&mut self, cx: &mut Context<Self>) {
        let text = self.linked_secret.read(cx).text().to_string();
        if text.trim().is_empty() {
            return;
        }
        self.linked_secret
            .update(cx, |input, cx| input.set_text("", cx));
        self.linked
            .update(cx, |linked, cx| linked.submit_input(text, cx));
    }

    /// Stops the sign-in and puts away whatever dialog it had up.
    pub(super) fn cancel_linked(&mut self, cx: &mut Context<Self>) {
        self.linked_choosing = false;
        self.linked_pasting = false;
        self.linked_secret
            .update(cx, |input, cx| input.set_text("", cx));
        self.linked.update(cx, |linked, cx| linked.cancel(cx));
        cx.notify();
    }

    /// The dialog the connection's sign-in has up now, if any. Only one is ever up: what the
    /// sign-in asks for hides the choice behind it.
    pub(super) fn linked_dialog(&self, cx: &App) -> Option<LinkedDialog> {
        match self.linked.read(cx).status() {
            LinkedStatus::Connecting(Some(SignInPrompt::Accounts(accounts))) => {
                Some(LinkedDialog::Accounts(accounts.clone()))
            }
            LinkedStatus::Connecting(Some(SignInPrompt::Secret)) if self.linked_pasting => {
                Some(LinkedDialog::Cookies)
            }
            _ => self.linked_choosing.then_some(LinkedDialog::Choice),
        }
    }

    pub(super) fn linked_modal(&self, dialog: LinkedDialog, cx: &mut Context<Self>) -> AnyElement {
        let provider = self.linked.read(cx).name().unwrap_or_default();
        match dialog {
            LinkedDialog::Choice => self.linked_choice(provider, cx).into_any_element(),
            LinkedDialog::Cookies => {
                CookiePrompt::new("youtube", provider, self.linked_secret.clone())
                    .on_submit(cx.listener(|this, _, _, cx| this.submit_linked_cookies(cx)))
                    .on_cancel(cx.listener(|this, _, _, cx| this.cancel_linked(cx)))
                    .into_any_element()
            }
            LinkedDialog::Accounts(accounts) => AccountPicker::new(accounts)
                .on_pick(cx.listener(|this, id: &SharedString, _, cx| {
                    let id = id.to_string();
                    this.linked
                        .update(cx, |linked, cx| linked.submit_input(id, cx));
                }))
                .on_cancel(cx.listener(|this, _, _, cx| this.cancel_linked(cx)))
                .into_any_element(),
        }
    }

    /// The choice of ways to sign in, the same two the sign-in screen offers for cookies.
    fn linked_choice(&self, provider: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        Modal::new(
            "youtube-sign-in-prompt",
            t!("login-choose-title", provider = provider),
        )
        .w(CHOICE)
        .close_button()
        .detail(t!("login-choose-detail", provider = provider))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .w_full()
                .child(
                    div().w_full().child(
                        Button::new("youtube-sign-in-window")
                            .reachable()
                            .label(t!("login-sign-in", provider = provider))
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| this.browse_linked(cx))),
                    ),
                )
                .child(
                    div().w_full().child(
                        Button::new("youtube-sign-in-cookies")
                            .reachable()
                            .label(t!("login-connect-cookies"))
                            .secondary()
                            .on_click(cx.listener(|this, _, _, cx| this.paste_linked(cx))),
                    ),
                ),
        )
        .on_dismiss(cx.listener(|this, _, _, cx| this.cancel_linked(cx)))
    }
}
