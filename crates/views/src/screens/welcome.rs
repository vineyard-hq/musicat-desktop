//! Musicat's front door: the screen that stands in for the whole app while no Musicat account is
//! signed in, after Musicat Desktop's sign-in page. The dithered cat fills the left half and the
//! right half holds a heading and Continue in browser, which signs in to the Musicat account
//! through the system browser and opens it on the address the sign-in asks for. The sign-in itself
//! is the session's, the same one every provider goes through, so a kept session opens straight
//! into the library and signing out comes back here. The account it opens is the provider's that
//! signs in through the browser, so the view never names a provider.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, ObjectFit, Pixels, Render,
    ScrollHandle, SharedString, Window, div, img, px, relative,
};
use i18n::t;
use music::{SignIn, SignInProblem, SignInPrompt};
use state::{Failure, Session, SessionEvent, SessionState};
use ui::ActiveTheme as _;
use ui::{Button, LEADING, Room, Scrollbar, Scroller, Text};

use super::login::LoginView;
use crate::chrome::Chrome;

/// The dithered cat, one for dark themes (light dots) and one for light themes (dark dots),
/// registered by the binary's asset source.
const ART_DARK: &str = "brand/musicat-welcome-dark.png";
const ART_LIGHT: &str = "brand/musicat-welcome-light.png";
/// The share of the window's width the artwork takes, as on Musicat Desktop (1.05 to 1).
const ART_SHARE: f32 = 1.05 / 2.05;
/// How wide the form's column stands.
const COLUMN: Pixels = px(360.);

pub struct WelcomeView {
    session: Entity<Session>,
    /// The provider the welcome signs in to: the Musicat account signed in through the browser.
    /// With none, the welcome is Musicat's own sign-in screen.
    slug: Option<&'static str>,
    /// The address the browser was last opened on, so a prompt redrawn is not opened twice.
    opened: Option<String>,
    /// Musicat's own sign-in screen, shown only when no provider signs in through the browser.
    /// With Musicat there, no other provider or the music folders open the app without its
    /// account.
    others: Entity<LoginView>,
    /// Whether the session's sign-in failure belongs to the sign-in this screen started, so a
    /// failure from another screen never shows here.
    signed_here: bool,
    /// The bar of the form's column, which scrolls on a window too short for it.
    scrollbar: Entity<Scrollbar>,
    /// What the screen tracks as a whole, so the keyboard has a place in the window before the
    /// first click and Tab walks on from there to the screen's buttons.
    focus: FocusHandle,
}

impl WelcomeView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let id = cx.entity_id();
        cx.observe(&session, |this, _, cx| {
            this.open_browser(cx);
            cx.notify();
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let slug = session
            .read(cx)
            .providers()
            .find(|info| info.browser)
            .map(|info| info.slug);
        let others = cx.new(|cx| LoginView::new(session.clone(), cx));
        // a signed-in account spends the last attempt, so a sign-out never comes back to its error
        cx.subscribe(&session, |this, _, event, _| {
            if matches!(event, SessionEvent::SignedIn) {
                this.signed_here = false;
            }
        })
        .detach();
        Self {
            session,
            slug,
            opened: None,
            others,
            signed_here: false,
            focus: cx.focus_handle(),
            scrollbar: cx.new(|_| {
                Scrollbar::new(ScrollHandle::new())
                    .watching(id)
                    .labelled("welcome-scroll")
            }),
        }
    }

    /// The keyboard's place on the screen while nothing on it is focused.
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Whether a sign-in is under way, so another does not start while it runs.
    fn busy(&self, cx: &App) -> bool {
        self.session.read(cx).is_pending()
    }

    /// Opens the system browser on the address the browser sign-in asks for, once per address.
    fn open_browser(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let ours = session
            .providers()
            .any(|info| info.pending && Some(info.slug) == self.slug);
        let url = match session.state() {
            SessionState::Authorizing(Some(SignInPrompt::Url(url))) if ours => url.clone(),
            _ => return,
        };
        if self.opened.as_ref() == Some(&url) {
            return;
        }
        cx.open_url(&url);
        self.opened = Some(url);
    }

    /// Signs in to the Musicat account through the system browser, through the session.
    fn continue_in_browser(&mut self, cx: &mut Context<Self>) {
        let Some(slug) = self.slug else {
            return;
        };
        if self.busy(cx) {
            return;
        }
        self.signed_here = true;
        self.opened = None;
        self.session
            .update(cx, |session, cx| session.sign_in(slug, SignIn::Default, cx));
    }

    /// Why the last browser sign-in failed, in the welcome's words.
    fn failure(&self, cx: &App) -> Option<AnyElement> {
        if !self.signed_here {
            return None;
        }
        let slug = self.slug?;
        let failure: Failure = self
            .session
            .read(cx)
            .providers()
            .find(|info| info.slug == slug)?
            .error?;
        Some(alert("welcome-failure", browser_problem(&failure), cx))
    }

    /// The heading.
    fn heading(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let title = t!("welcome-title");
        div().flex().flex_col().gap_2().mb_5().child(
            div()
                .id("welcome-title")
                .role(Role::Heading)
                .aria_level(1)
                .aria_label(title.clone())
                .text_size(theme.text(Text::Title))
                .font_weight(FontWeight::SEMIBOLD)
                .line_height(relative(1.15))
                .child(title),
        )
    }

    /// Continue in browser and what stands under it: what the browser is waiting on with a way
    /// to cancel, or why the last attempt failed with a way to try again.
    fn browser(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tint = cx.theme().muted_foreground;
        let busy = self.busy(cx);
        let waiting = matches!(self.session.read(cx).state(), SessionState::Authorizing(_));
        let failure = self.failure(cx);
        let label = match (busy, failure.is_some()) {
            (true, _) => t!("welcome-browser-waiting"),
            (false, true) => t!("welcome-browser-retry"),
            (false, false) => t!("welcome-browser"),
        };
        let note = t!("welcome-browser-note");
        div()
            .flex()
            .flex_col()
            .gap_3()
            .children(failure.filter(|_| !busy))
            .child(
                Button::new("welcome-browser")
                    .primary()
                    .large()
                    .w_full()
                    .icon("icons/external-link.svg")
                    .label(label)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.continue_in_browser(cx))),
            )
            .when(waiting, |this| {
                this.child(
                    div()
                        .id("welcome-browser-note")
                        .role(Role::Status)
                        .aria_label(note.clone())
                        .text_size(cx.theme().text(Text::Small))
                        .line_height(relative(LEADING))
                        .text_color(tint)
                        .child(note),
                )
                .child(
                    Button::new("welcome-browser-cancel")
                        .ghost()
                        .small()
                        .tint(tint)
                        .label(t!("common-cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.session
                                .update(cx, |session, cx| session.cancel_sign_in(cx));
                        })),
                )
            })
    }
}

impl Render for WelcomeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        if self.slug.is_none() {
            return div()
                .id("welcome")
                .size_full()
                .track_focus(&self.focus)
                .child(self.others.clone())
                .into_any_element();
        }
        // on a narrow window the artwork steps aside and the form has the window alone
        let wide = Chrome::room(window, cx).fits(Room::Wide);
        let art = match theme.background.l < 0.5 {
            true => ART_DARK,
            false => ART_LIGHT,
        };
        div()
            .id("welcome")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .when(wide, |this| {
                this.child(
                    div()
                        .relative()
                        .h_full()
                        .w(relative(ART_SHARE))
                        .flex_none()
                        .overflow_hidden()
                        .child(
                            img(art)
                                .absolute()
                                .inset_0()
                                .size_full()
                                .object_fit(ObjectFit::Cover),
                        ),
                )
            })
            .child(
                // A window too short for the form scrolls it the way every page scrolls.
                div().flex_1().h_full().min_w_0().child(
                    Scroller::new("welcome-form", &self.scrollbar).child(
                        // it never shrinks below its content, so a form taller than the window
                        // scrolls from its top rather than being clipped around its middle
                        div()
                            .min_h_full()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .p(theme.metrics.inset)
                            .pt(theme.metrics.title_bar)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .w_full()
                                    .max_w(COLUMN)
                                    .child(self.heading(cx))
                                    .child(self.browser(cx)),
                            ),
                    ),
                ),
            )
            .into_any_element()
    }
}

/// An error under the form, read out as soon as it shows.
fn alert(id: &'static str, words: SharedString, cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .id(id)
        .role(Role::Alert)
        .aria_label(words.clone())
        .text_size(theme.text(Text::Small))
        .line_height(relative(LEADING))
        // the theme's danger, lifted toward the text so it reads on a dark page as well
        .text_color(ui::mix(theme.danger, theme.foreground, 0.3))
        .child(words)
        .into_any_element()
}

/// What to tell the person about a browser sign-in that ended without an account.
fn browser_problem(failure: &Failure) -> SharedString {
    if failure.offline() {
        return t!("welcome-browser-unreachable");
    }
    match failure.problem {
        Some(SignInProblem::Cancelled) => t!("welcome-browser-declined"),
        Some(SignInProblem::Refused) => t!("welcome-browser-refused"),
        Some(SignInProblem::Network) => t!("welcome-browser-unreachable"),
        Some(SignInProblem::Credentials) => t!("welcome-browser-rejected"),
        _ => t!("welcome-browser-failed"),
    }
}
