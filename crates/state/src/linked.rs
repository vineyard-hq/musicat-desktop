//! The account connected beside the Musicat account, such as a YouTube account: whether one is
//! connected, the sign-in that connects it, and what lets go of it or ends it. The connection
//! never replaces the session and never plays anything; songs keep streaming as they did.

use std::mem::DropGuard;
use std::sync::Arc;

use anyhow::{Error, Result};
use gpui::{Context, Entity, Task};
use i18n::t;
use music::linked::{Link, LinkedLibrary, Stored};
use music::{PromptSink, SignIn, SignInPrompt, UserProfile};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

use crate::sign_in_window::{self, CookieWindow, SecretInput};
use crate::{Failure, Io, Network, Reconnected, Session, SessionEvent, join};

/// The account a provider offers to connect beside the Musicat account.
#[derive(Clone)]
pub(crate) struct Source {
    /// What the provider is called, as the card and the sign-in window name it.
    pub(crate) name: &'static str,
    /// The provider's kind, which picks its mark.
    pub(crate) kind: &'static str,
    pub(crate) library: Arc<dyn LinkedLibrary>,
}

/// Where the connection stands for the Musicat account signed in now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkedStatus {
    /// Nothing is connected.
    Off,
    /// The stored connection, made as this name, is being tried.
    Restoring(String),
    /// A sign-in is under way, and this is what it asks for now.
    Connecting(Option<SignInPrompt>),
    Connected(UserProfile),
    /// The service no longer accepts the connection made as this name, so the listener has to
    /// sign in again. What is stored stays until they do or disconnect.
    Stale(String),
    /// The connection made as this name is stored, but the service could not be reached.
    Unreachable(String),
}

/// What a newly signed-in Musicat account does with the connection it finds stored.
#[derive(Debug, PartialEq, Eq)]
enum Adopt {
    Nothing,
    /// Another Musicat account made it, so it is removed and never shown to this one.
    Discard,
    /// This account made it, as this name.
    Restore(String),
}

pub struct Linked {
    io: Io,
    source: Option<Source>,
    /// The Musicat account signed in now, which every connection is made for and kept under.
    /// `None` while the app runs as a guest, on local files or signed out.
    owner: Option<String>,
    status: LinkedStatus,
    /// Why the last sign-in did not connect, until the next one starts.
    error: Option<Failure>,
    /// The status a sign-in started from, which a cancelled or failed one goes back to.
    resume: Option<LinkedStatus>,
    task: Option<Task<()>>,
    prompt_task: Option<Task<()>>,
    input: Option<UnboundedSender<String>>,
    /// The browser window a `SignInPrompt::Secret` opened, while it is up.
    window: Option<webview::Page>,
    window_task: Option<Task<()>>,
}

impl CookieWindow for Linked {
    fn window(&mut self) -> &mut Option<webview::Page> {
        &mut self.window
    }

    fn window_closed(&mut self, cx: &mut Context<Self>) {
        self.cancel(cx);
    }

    fn window_cookies(&mut self, header: String, cx: &mut Context<Self>) {
        self.submit_input(header, cx);
    }
}

impl Linked {
    pub fn new(
        session: &Entity<Session>,
        network: &Entity<Network>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(session, |this, session, event, cx| match event {
            SessionEvent::SignedIn => {
                let owner = session.read(cx).linked_owner();
                this.attach(owner, cx);
            }
            // A sign-out event also fires on switches, restores and cancelled sign-ins, so it
            // only lets go of what is in memory. What is stored leaves with an explicit
            // disconnect or sign-out alone.
            SessionEvent::SignedOut | SessionEvent::WentOffline => this.detach(cx),
            SessionEvent::Reconnected | SessionEvent::LocalChanged => {}
        })
        .detach();
        cx.subscribe(network, |this, _, _: &Reconnected, cx| this.retry(cx))
            .detach();
        let owner = session.read(cx).linked_owner();
        let mut this = Self::over(session.read(cx).linked(), io);
        this.attach(owner, cx);
        this
    }

    fn over(source: Option<Source>, io: Io) -> Self {
        Self {
            io,
            source,
            owner: None,
            status: LinkedStatus::Off,
            error: None,
            resume: None,
            task: None,
            prompt_task: None,
            input: None,
            window: None,
            window_task: None,
        }
    }

    /// Whether an account can be connected right now: a provider offers one and the app runs on
    /// a signed-in Musicat account.
    pub fn available(&self) -> bool {
        self.source.is_some() && self.owner.is_some()
    }

    /// What the service is called, as its card names it.
    pub fn name(&self) -> Option<&'static str> {
        self.source.as_ref().map(|source| source.name)
    }

    /// The kind of the provider that offers the account, which picks its mark.
    pub fn kind(&self) -> Option<&'static str> {
        self.source.as_ref().map(|source| source.kind)
    }

    pub fn status(&self) -> &LinkedStatus {
        &self.status
    }

    /// Why the last sign-in did not connect.
    pub fn error(&self) -> Option<&Failure> {
        self.error.as_ref()
    }

    /// Whether the sign-in can run in the app's own browser window, rather than by pasting
    /// cookies alone.
    pub fn web_sign_in(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.library.web_sign_in().is_some())
            && webview::supported()
    }

    /// Connects an account through the app's own browser window.
    pub fn connect(&mut self, cx: &mut Context<Self>) {
        self.start(SecretInput::Browser, cx);
    }

    /// Connects an account from cookies the listener pastes into the prompt.
    pub fn connect_with_cookies(&mut self, cx: &mut Context<Self>) {
        self.start(SecretInput::Manual, cx);
    }

    /// Answers what the sign-in is asking for: pasted cookies, or the id of a picked account.
    pub fn submit_input(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(input) = &self.input else {
            return;
        };
        self.window = None;
        input.send(text).ok();
        if let LinkedStatus::Connecting(Some(SignInPrompt::Secret | SignInPrompt::Accounts(..))) =
            &self.status
        {
            self.status = LinkedStatus::Connecting(None);
            cx.notify();
        }
    }

    /// Stops the sign-in under way and goes back to how things stood before it. A connection
    /// that was there stays.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, LinkedStatus::Connecting(_)) {
            return;
        }
        if let Some(source) = &self.source {
            source.library.abandon();
        }
        self.settle();
        self.status = self.resume.take().unwrap_or(LinkedStatus::Off);
        self.error = None;
        cx.notify();
    }

    /// Ends the connection and removes everything it stored on this device. Nothing changes on
    /// the service or in the Musicat account.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        let Some(source) = &self.source else {
            return;
        };
        if self.owner.is_none() {
            return;
        }
        source.library.disconnect();
        self.settle();
        self.resume = None;
        self.error = None;
        self.status = LinkedStatus::Off;
        cx.notify();
    }

    /// Tries a stored connection again after the service could not be reached.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        if let LinkedStatus::Unreachable(name) = &self.status {
            let name = name.clone();
            self.restore(name, cx);
        }
    }

    /// Takes up the connection of the Musicat account that has just signed in, or lets go when
    /// the app no longer runs on one.
    fn attach(&mut self, owner: Option<String>, cx: &mut Context<Self>) {
        let Some(owner) = owner else {
            return self.detach(cx);
        };
        let Some(source) = self.source.clone() else {
            return;
        };
        // the same account signing in again leaves a connection that is live or on its way
        let busy = matches!(
            self.status,
            LinkedStatus::Connected(_) | LinkedStatus::Connecting(_) | LinkedStatus::Restoring(_)
        );
        if busy && self.owner.as_deref() == Some(owner.as_str()) {
            return;
        }
        self.settle();
        self.resume = None;
        self.error = None;
        self.status = LinkedStatus::Off;
        self.owner = Some(owner.clone());
        match adopt(source.library.stored(), &owner) {
            Adopt::Nothing => {}
            Adopt::Discard => {
                log::info!("linked: discarding the connection another account made");
                source.library.disconnect();
            }
            Adopt::Restore(name) => self.restore(name, cx),
        }
        cx.notify();
    }

    /// Lets go of the live connection and of everything held in memory. What is stored stays.
    fn detach(&mut self, cx: &mut Context<Self>) {
        if let Some(source) = &self.source {
            if matches!(self.status, LinkedStatus::Connecting(_)) {
                source.library.abandon();
            }
            source.library.release();
        }
        self.settle();
        self.owner = None;
        self.resume = None;
        self.error = None;
        self.status = LinkedStatus::Off;
        cx.notify();
    }

    /// Tries the stored connection made as `name` for the account signed in now.
    fn restore(&mut self, name: String, cx: &mut Context<Self>) {
        let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) else {
            return;
        };
        self.status = LinkedStatus::Restoring(name.clone());
        cx.notify();
        let asked = owner.clone();
        self.task = Some(self.io.load(
            async move { source.library.restore(&asked).await },
            move |this: &mut Self, link, cx| {
                let waiting = matches!(this.status, LinkedStatus::Restoring(_));
                if !waiting || this.owner.as_deref() != Some(owner.as_str()) {
                    return;
                }
                this.status = settled(name, link);
                cx.notify();
            },
            cx,
        ));
    }

    fn start(&mut self, secret_input: SecretInput, cx: &mut Context<Self>) {
        let (Some(source), Some(owner)) = (self.source.clone(), self.owner.clone()) else {
            return;
        };
        if matches!(
            self.status,
            LinkedStatus::Connecting(_) | LinkedStatus::Restoring(_)
        ) {
            return;
        }
        self.settle();
        self.error = None;
        self.resume = Some(std::mem::replace(
            &mut self.status,
            LinkedStatus::Connecting(None),
        ));
        cx.notify();

        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        self.input = Some(input_tx);
        let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<SignInPrompt>();
        self.prompt_task = Some(cx.spawn(async move |this, cx| {
            while let Some(prompt) = prompt_rx.recv().await {
                this.update(cx, |this, cx| {
                    if !matches!(this.status, LinkedStatus::Connecting(_)) {
                        return;
                    }
                    let secret = matches!(prompt, SignInPrompt::Secret);
                    // the window has done its part once anything else is asked
                    this.window = None;
                    this.window_task = None;
                    this.status = LinkedStatus::Connecting(Some(prompt));
                    cx.notify();
                    if secret && matches!(secret_input, SecretInput::Browser) {
                        this.open_window(cx);
                    }
                })
                .ok();
            }
        }));
        let prompt: PromptSink = Arc::new(move |prompt| {
            prompt_tx.send(prompt).ok();
        });

        let request = self.io.spawn(async move {
            source
                .library
                .connect(&owner, SignIn::Secret, prompt, input_rx)
                .await
        });
        let abort = DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
        self.task = Some(cx.spawn(async move |this, cx| {
            let _abort = abort;
            let connected = join(request).await;

            this.update(cx, |this, cx| {
                this.prompt_task = None;
                this.input = None;
                this.window = None;
                this.window_task = None;
                match connected {
                    Ok(profile) => {
                        this.resume = None;
                        this.status = LinkedStatus::Connected(profile);
                    }
                    Err(error) => {
                        log::warn!(
                            "linked: cannot connect the account: {}",
                            music::trouble::log_category(&error)
                        );
                        this.status = this.resume.take().unwrap_or(LinkedStatus::Off);
                        this.error = Some(Failure::new(&error));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Opens the browser window for the secret prompt now showing. The window answers the prompt
    /// itself once the listener is through, and closing it cancels the sign-in.
    fn open_window(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.status,
            LinkedStatus::Connecting(Some(SignInPrompt::Secret))
        ) || self.window.is_some()
        {
            return;
        }
        let Some(source) = &self.source else {
            return;
        };
        let Some(sign_in) = source.library.web_sign_in() else {
            return;
        };
        let title = t!("login-choose-title", provider = source.name).to_string();
        match sign_in_window::open(sign_in, title) {
            Ok(page) => self.window = Some(page),
            Err(error) => {
                log::warn!("linked: cannot open the sign-in window: {error:#}");
                return self.failed(&error, cx);
            }
        }
        self.window_task = Some(sign_in_window::watch(cx));
    }

    /// Ends the sign-in under way on an error of the app's own, as when no window opens.
    fn failed(&mut self, error: &Error, cx: &mut Context<Self>) {
        if let Some(source) = &self.source {
            source.library.abandon();
        }
        // Dropping the request closes its prompt channel, which ends the prompt task on its own.
        // This runs inside that task, so it must not drop it here.
        self.task = None;
        self.input = None;
        self.status = self.resume.take().unwrap_or(LinkedStatus::Off);
        self.error = Some(Failure::new(error));
        cx.notify();
    }

    /// Drops whatever is in flight: a restore or sign-in, its prompts and its window.
    fn settle(&mut self) {
        self.task = None;
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
    }
}

/// What the account `owner` does with what is stored. A connection is bound to the Musicat
/// account that made it, so another account on the same device never sees it.
fn adopt(stored: Option<Stored>, owner: &str) -> Adopt {
    match stored {
        None => Adopt::Nothing,
        Some(stored) if stored.owner == owner => Adopt::Restore(stored.name),
        Some(_) => Adopt::Discard,
    }
}

/// Where the connection made as `name` stands once it has been tried. A service that could not
/// be reached says nothing about the connection, which stays as it is.
fn settled(name: String, link: Result<Link>) -> LinkedStatus {
    match link {
        Ok(Link::Connected(profile)) => LinkedStatus::Connected(profile),
        Ok(Link::Stale) => LinkedStatus::Stale(name),
        Ok(Link::Absent) => LinkedStatus::Off,
        Err(error) => {
            log::warn!(
                "linked: cannot reach the connected account: {}",
                music::trouble::log_category(&error)
            );
            LinkedStatus::Unreachable(name)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use gpui::{AppContext as _, TestAppContext};
    use music::InputSource;

    use super::*;

    /// A connection that never answers, counting what is asked of it.
    #[derive(Default)]
    struct Fake {
        stored: Mutex<Option<Stored>>,
        abandoned: AtomicUsize,
        released: AtomicUsize,
        disconnected: AtomicUsize,
    }

    impl Fake {
        fn owned_by(owner: &str) -> Arc<Self> {
            let fake = Self::default();
            *fake.stored.lock().unwrap() = Some(Stored {
                owner: owner.to_owned(),
                name: "A channel".to_owned(),
            });
            Arc::new(fake)
        }
    }

    #[async_trait]
    impl LinkedLibrary for Fake {
        fn sign_in_options(&self) -> Vec<SignIn> {
            vec![SignIn::Secret]
        }

        async fn connect(
            &self,
            _owner: &str,
            _method: SignIn,
            prompt: PromptSink,
            _input: InputSource,
        ) -> Result<UserProfile> {
            prompt(SignInPrompt::Secret);
            std::future::pending().await
        }

        fn abandon(&self) {
            self.abandoned.fetch_add(1, Ordering::Relaxed);
        }

        async fn restore(&self, _owner: &str) -> Result<Link> {
            std::future::pending().await
        }

        fn release(&self) {
            self.released.fetch_add(1, Ordering::Relaxed);
        }

        fn disconnect(&self) {
            self.disconnected.fetch_add(1, Ordering::Relaxed);
            *self.stored.lock().unwrap() = None;
        }

        fn stored(&self) -> Option<Stored> {
            self.stored.lock().unwrap().clone()
        }
    }

    fn linked(fake: &Arc<Fake>, cx: &mut TestAppContext) -> Entity<Linked> {
        let source = Source {
            name: "YouTube Music",
            kind: "youtube",
            library: fake.clone(),
        };
        cx.new(|_| Linked::over(Some(source), Io::new().unwrap()))
    }

    #[gpui::test]
    fn signing_out_lets_go_of_the_connection_and_keeps_it_stored(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            assert!(!linked.available());
            linked.attach(Some("musicat-a".to_owned()), cx);
            assert!(linked.available());
            assert_eq!(
                linked.status(),
                &LinkedStatus::Restoring("A channel".to_owned())
            );

            linked.detach(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
            assert!(!linked.available());
        });
        assert!(fake.released.load(Ordering::Relaxed) > 0);
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 0);
        assert!(fake.stored().is_some());
    }

    #[gpui::test]
    fn another_musicat_account_discards_the_connection(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            linked.attach(Some("musicat-b".to_owned()), cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);
        assert_eq!(fake.stored(), None);
    }

    #[gpui::test]
    fn disconnecting_removes_what_is_stored(cx: &mut TestAppContext) {
        let fake = Fake::owned_by("musicat-a");
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            // nothing is removed for an app that runs on no Musicat account
            linked.disconnect(cx);
            assert!(fake.stored().is_some());

            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.disconnect(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);
        });
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 1);
        assert_eq!(fake.stored(), None);
    }

    #[gpui::test]
    fn a_cancelled_sign_in_goes_back_to_where_it_started(cx: &mut TestAppContext) {
        let fake = Arc::new(Fake::default());
        let linked = linked(&fake, cx);
        linked.update(cx, |linked, cx| {
            // without a Musicat account there is nothing to connect for
            linked.connect_with_cookies(cx);
            assert_eq!(linked.status(), &LinkedStatus::Off);

            linked.attach(Some("musicat-a".to_owned()), cx);
            linked.status = LinkedStatus::Stale("A channel".to_owned());
            linked.connect_with_cookies(cx);
            assert!(matches!(linked.status(), LinkedStatus::Connecting(_)));

            linked.cancel(cx);
            assert_eq!(
                linked.status(),
                &LinkedStatus::Stale("A channel".to_owned())
            );
            assert!(linked.error().is_none());
        });
        assert_eq!(fake.abandoned.load(Ordering::Relaxed), 1);
        assert_eq!(fake.disconnected.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_stored_connection_belongs_to_the_account_that_made_it() {
        let stored = Stored {
            owner: "musicat-a".to_owned(),
            name: "A channel".to_owned(),
        };
        assert_eq!(adopt(None, "musicat-a"), Adopt::Nothing);
        assert_eq!(
            adopt(Some(stored.clone()), "musicat-a"),
            Adopt::Restore("A channel".to_owned())
        );
        assert_eq!(adopt(Some(stored), "musicat-b"), Adopt::Discard);
    }

    #[test]
    fn only_an_answer_from_the_service_changes_where_the_connection_stands() {
        let name = || "A channel".to_owned();
        let profile = UserProfile {
            id: "@channel".to_owned(),
            display_name: "A channel".to_owned(),
            avatar: None,
        };
        assert_eq!(
            settled(name(), Ok(Link::Connected(profile.clone()))),
            LinkedStatus::Connected(profile)
        );
        assert_eq!(
            settled(name(), Ok(Link::Stale)),
            LinkedStatus::Stale(name())
        );
        assert_eq!(settled(name(), Ok(Link::Absent)), LinkedStatus::Off);
        // offline keeps the connection as it is
        assert_eq!(
            settled(name(), Err(anyhow::anyhow!("no route to host"))),
            LinkedStatus::Unreachable(name())
        );
    }
}
