//! The browser window a cookie sign-in runs in, shared by the session's own sign-in and by the
//! account connected beside it.

use std::time::Duration;

use anyhow::Result;
use gpui::{Context, Task};
use music::WebSignIn;

/// How often a sign-in window is asked whether the user is through.
pub(crate) const POLL: Duration = Duration::from_millis(300);

/// Where the answer to a `SignInPrompt::Secret` comes from.
#[derive(Clone, Copy)]
pub(crate) enum SecretInput {
    /// The app's own browser window, which answers once the user is through.
    Browser,
    /// The user, who pastes the cookies into the prompt.
    Manual,
}

/// An entity that runs a cookie sign-in in a browser window: where it keeps the window, and
/// what it does once the window has an answer.
pub(crate) trait CookieWindow: Sized + 'static {
    /// The window while it is up. Emptying it closes the window.
    fn window(&mut self) -> &mut Option<webview::Page>;

    /// The user closed the window before signing in.
    fn window_closed(&mut self, cx: &mut Context<Self>);

    /// The user is through, and `header` is the `Cookie` header of the sign-in's domain.
    fn window_cookies(&mut self, header: String, cx: &mut Context<Self>);
}

/// Opens the browser window for `sign_in` under `title`. Must run on the main thread.
pub(crate) fn open(sign_in: WebSignIn, title: String) -> Result<webview::Page> {
    webview::Page::open(webview::Target {
        url: sign_in.url.to_string(),
        landing: sign_in.landing.to_string(),
        domain: sign_in.domain.to_string(),
        proof: sign_in.proof.iter().map(ToString::to_string).collect(),
        title,
        agent: sign_in.agent.map(str::to_owned),
        script: None,
    })
}

/// Asks the entity's window whether the user is through, every [`POLL`], and hands the answer
/// to the entity. It ends once the window has answered or is gone. The caller keeps the task.
pub(crate) fn watch<E: CookieWindow>(cx: &mut Context<E>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(POLL).await;
            let open = this.update(cx, |this, cx| {
                let Some(page) = this.window().as_mut() else {
                    return false;
                };
                match page.poll() {
                    webview::Poll::Pending => true,
                    webview::Poll::Closed => {
                        *this.window() = None;
                        this.window_closed(cx);
                        false
                    }
                    webview::Poll::Cookies(header) => {
                        *this.window() = None;
                        this.window_cookies(header, cx);
                        false
                    }
                }
            });
            if !open.unwrap_or(false) {
                break;
            }
        }
    })
}
