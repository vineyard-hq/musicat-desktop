//! The inhibitor Linux holds for `Wake`, taken from the desktop portal or, when the portal holds
//! none, from the session manager.
//!
//! Every inhibitor is taken over a bus connection of its own, which is closed when the inhibitor
//! is let go and whenever a call leaves it unclear whether one is held: a release that failed, a
//! reply that never came or could not be read. Both the portal and the session manager drop what
//! a connection took once it closes, so nothing can stay held with no handle left to release it.

use std::time::Duration;

use ashpd::{
    desktop::{
        Request,
        inhibit::{InhibitFlags, InhibitOptions, InhibitProxy},
    },
    enumflags2::BitFlags,
    zbus,
};
use tokio::sync::watch;

use super::Want;

/// How long the inhibitor waits before it asks again after a failed request.
const RETRY: Duration = Duration::from_secs(30);

/// How long one call on a bus may take before it counts as failed. zbus sets no deadline of its
/// own, and a call that never returned would keep the inhibitor from seeing a pause.
const DEADLINE: Duration = Duration::from_secs(10);

/// The session manager GTK applications inhibit through outside a sandbox. GNOME, Cinnamon and
/// MATE all answer to this name.
const SESSION_MANAGER: &str = "org.gnome.SessionManager";

const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";

/// The application id the session manager lists the inhibitor under. A Flatpak cannot reach the
/// session manager, so this is always the unsandboxed id.
const SESSION_APP_ID: &str = "musicat";

/// The errors the bus answers a call with for a reason that may pass, rather than the session
/// manager's own refusal or there being no session manager to ask.
const PASSING: [&str; 7] = [
    "org.freedesktop.DBus.Error.NoReply",
    "org.freedesktop.DBus.Error.Timeout",
    "org.freedesktop.DBus.Error.TimedOut",
    "org.freedesktop.DBus.Error.LimitsExceeded",
    "org.freedesktop.DBus.Error.NoMemory",
    "org.freedesktop.DBus.Error.Disconnected",
    "org.freedesktop.DBus.Error.IOError",
];

/// Why no inhibitor is held after a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotHeld {
    /// The request was turned down, as a GNOME portal without gnome-session does for anything
    /// but idle. Asking again for the same `Want` gets the same answer.
    Refused,
    /// The bus could not be reached, or the call failed or went unanswered, which may pass.
    Failed,
}

/// A call that took no inhibitor: whether asking again may help, and what was said, for the log.
type Miss = (NotHeld, String);

/// The calls the inhibitor makes on the session bus. `Keeper` decides what to hold and what to
/// close from their answers, so that part runs in tests without a bus.
trait Desktop {
    /// A connection to the session bus. What was taken over it is dropped when it closes.
    type Bus;
    /// A portal request, which holds its inhibitor until it is closed.
    type Request;

    async fn connect(&mut self) -> Result<Self::Bus, Miss>;

    /// Asks the portal for an inhibitor with `flags`.
    async fn ask_portal(
        &mut self,
        bus: &Self::Bus,
        flags: BitFlags<InhibitFlags>,
        reason: &str,
    ) -> Result<Self::Request, Miss>;

    async fn close_request(&mut self, request: Self::Request) -> Result<(), Miss>;

    /// Asks the session manager for an inhibitor with the portal's `flags`, which share its bit
    /// values, and returns the cookie that releases it.
    async fn inhibit(&mut self, bus: &Self::Bus, flags: u32, reason: &str) -> Result<u32, Miss>;

    async fn uninhibit(&mut self, bus: &Self::Bus, cookie: u32) -> Result<(), Miss>;

    async fn disconnect(&mut self, bus: Self::Bus);
}

/// An inhibitor that is held, with the connection it was taken over.
enum Lock<D: Desktop> {
    Portal(D::Bus, D::Request),
    /// A session manager cookie, taken when the portal holds nothing. Cinnamon's xapp backend
    /// refuses everything but idle once it has fallen back to `org.freedesktop.ScreenSaver`,
    /// while cinnamon-session still honours suspend.
    Session(D::Bus, u32),
}

/// Holds the inhibitor that matches what was last wanted. It asks a release politely and then
/// closes the inhibitor's connection whatever the answer, so a release that failed still ends.
struct Keeper<D: Desktop> {
    desktop: D,
    held: Option<Lock<D>>,
    deadline: Duration,
}

/// The session bus as the running app reaches it.
struct SessionBus;

impl<D: Desktop> Keeper<D> {
    fn new(desktop: D, deadline: Duration) -> Self {
        Self {
            desktop,
            held: None,
            deadline,
        }
    }

    /// Brings what is held in line with `want`, and says whether to ask again after `RETRY`. The
    /// new inhibitor is taken before the old one is released. After a failed or refused request
    /// the old one stays held.
    async fn hold(&mut self, want: Want) -> bool {
        match want.system || want.display {
            true => match self.acquire(want).await {
                Ok(lock) => {
                    let old = self.held.replace(lock);
                    self.release(old).await;
                    false
                }
                Err(NotHeld::Refused) => false,
                Err(NotHeld::Failed) => true,
            },
            false => {
                let old = self.held.take();
                self.release(old).await;
                false
            }
        }
    }

    /// Takes an inhibitor matching `want` from the portal, or from the session manager when the
    /// portal does not hold one. A failure is logged only when both sources failed, and counts
    /// as refused only when both turned the request down.
    async fn acquire(&mut self, want: Want) -> Result<Lock<D>, NotHeld> {
        let mut flags = BitFlags::<InhibitFlags>::empty();
        if want.system {
            flags.insert(InhibitFlags::Suspend);
        }
        if want.display {
            flags.insert(InhibitFlags::Idle);
        }
        let reason = i18n::t!("wake-reason");
        let reason: &str = reason.as_ref();
        let (portal_why, portal) = match self.portal(flags, reason).await {
            Ok(lock) => return Ok(lock),
            Err(miss) => miss,
        };
        match self.session(flags.bits(), reason).await {
            Ok(lock) => {
                log::debug!(
                    "wake: the portal would not inhibit {flags:?} ({portal}), the session manager did"
                );
                Ok(lock)
            }
            Err((session_why, session)) => {
                log::warn!(
                    "wake: cannot inhibit {flags:?}: the portal answered {portal}, the session manager {session}"
                );
                match (portal_why, session_why) {
                    (NotHeld::Refused, NotHeld::Refused) => Err(NotHeld::Refused),
                    _ => Err(NotHeld::Failed),
                }
            }
        }
    }

    /// Asks the portal over a connection of its own, which is closed unless the portal now holds
    /// an inhibitor on it. A request the portal made without its answer arriving ends with it.
    async fn portal(
        &mut self,
        flags: BitFlags<InhibitFlags>,
        reason: &str,
    ) -> Result<Lock<D>, Miss> {
        let bus = within(self.deadline, self.desktop.connect()).await?;
        let asked = within(self.deadline, self.desktop.ask_portal(&bus, flags, reason)).await;
        match asked {
            Ok(request) => Ok(Lock::Portal(bus, request)),
            Err(miss) => {
                self.disconnect(bus).await;
                Err(miss)
            }
        }
    }

    /// Asks the session manager over a connection of its own, which is closed unless a cookie
    /// came back. An inhibitor the session manager made without its reply arriving ends with it.
    async fn session(&mut self, flags: u32, reason: &str) -> Result<Lock<D>, Miss> {
        let bus = within(self.deadline, self.desktop.connect()).await?;
        let asked = within(self.deadline, self.desktop.inhibit(&bus, flags, reason)).await;
        match asked {
            Ok(cookie) => Ok(Lock::Session(bus, cookie)),
            Err(miss) => {
                self.disconnect(bus).await;
                Err(miss)
            }
        }
    }

    /// Lets `lock` go the way it was taken, then closes its connection. The close is what ends
    /// an inhibitor whose release failed or went unanswered.
    async fn release(&mut self, lock: Option<Lock<D>>) {
        let bus = match lock {
            None => return,
            Some(Lock::Portal(bus, request)) => {
                let closed = within(self.deadline, self.desktop.close_request(request)).await;
                if let Err((_, said)) = closed {
                    log::warn!("wake: cannot release the portal inhibitor: {said}");
                }
                bus
            }
            Some(Lock::Session(bus, cookie)) => {
                let released = within(self.deadline, self.desktop.uninhibit(&bus, cookie)).await;
                if let Err((_, said)) = released {
                    log::warn!("wake: cannot release the session manager inhibitor: {said}");
                }
                bus
            }
        };
        self.disconnect(bus).await;
    }

    /// Closes `bus`. One that will not close in time is dropped, which closes it as well.
    async fn disconnect(&mut self, bus: D::Bus) {
        let closing = self.desktop.disconnect(bus);
        if tokio::time::timeout(self.deadline, closing).await.is_err() {
            log::warn!("wake: a bus connection did not close in time");
        }
    }
}

impl Desktop for SessionBus {
    type Bus = zbus::Connection;
    type Request = Request<()>;

    async fn connect(&mut self) -> Result<zbus::Connection, Miss> {
        zbus::Connection::session().await.map_err(failed)
    }

    /// The portal reports a refusal in the response signal rather than as a call error, so the
    /// response is checked too.
    async fn ask_portal(
        &mut self,
        bus: &zbus::Connection,
        flags: BitFlags<InhibitFlags>,
        reason: &str,
    ) -> Result<Request<()>, Miss> {
        let proxy = InhibitProxy::with_connection(bus.clone())
            .await
            .map_err(failed)?;
        let options = InhibitOptions::default().set_reason(reason);
        let request = proxy.inhibit(None, flags, options).await.map_err(failed)?;
        match request.response() {
            Ok(()) => Ok(request),
            Err(error) => Err((NotHeld::Refused, error.to_string())),
        }
    }

    async fn close_request(&mut self, request: Request<()>) -> Result<(), Miss> {
        request.close().await.map_err(failed)
    }

    async fn inhibit(
        &mut self,
        bus: &zbus::Connection,
        flags: u32,
        reason: &str,
    ) -> Result<u32, Miss> {
        let reply = bus
            .call_method(
                Some(SESSION_MANAGER),
                SESSION_MANAGER_PATH,
                Some(SESSION_MANAGER),
                "Inhibit",
                &(SESSION_APP_ID, 0u32, reason, flags),
            )
            .await
            .map_err(|error| (session_answer(&error), error.to_string()))?;
        reply.body().deserialize().map_err(failed)
    }

    async fn uninhibit(&mut self, bus: &zbus::Connection, cookie: u32) -> Result<(), Miss> {
        bus.call_method(
            Some(SESSION_MANAGER),
            SESSION_MANAGER_PATH,
            Some(SESSION_MANAGER),
            "Uninhibit",
            &cookie,
        )
        .await
        .map(drop)
        .map_err(failed)
    }

    async fn disconnect(&mut self, bus: zbus::Connection) {
        if let Err(error) = bus.close().await {
            log::debug!("wake: a bus connection did not close cleanly: {error}");
        }
    }
}

/// Holds the inhibitor that matches the latest `Want` until the sender drops. A failed request is
/// retried every `RETRY`, and a refused one waits for the next `Want`.
pub(super) async fn run(mut receiver: watch::Receiver<Want>) {
    let mut keeper = Keeper::new(SessionBus, DEADLINE);
    loop {
        let want = *receiver.borrow_and_update();
        let changed = match keeper.hold(want).await {
            true => tokio::select! {
                changed = receiver.changed() => changed,
                _ = tokio::time::sleep(RETRY) => Ok(()),
            },
            false => receiver.changed().await,
        };
        if changed.is_err() {
            break;
        }
    }
    keeper.hold(Want::default()).await;
}

/// `call`, given up as failed when it has no answer within `deadline`.
async fn within<T>(
    deadline: Duration,
    call: impl Future<Output = Result<T, Miss>>,
) -> Result<T, Miss> {
    match tokio::time::timeout(deadline, call).await {
        Ok(answer) => answer,
        Err(_) => Err((
            NotHeld::Failed,
            format!("nothing within {} s", deadline.as_secs_f32()),
        )),
    }
}

/// A call that went wrong in a way that may pass.
fn failed(error: impl std::fmt::Display) -> Miss {
    (NotHeld::Failed, error.to_string())
}

/// Whether asking the session manager again may help after `error`. An error of its own stands
/// until something changes, and so does there being no session manager. A lost connection or a
/// bus too busy to deliver the call may pass.
fn session_answer(error: &zbus::Error) -> NotHeld {
    match error {
        zbus::Error::MethodError(name, ..) if !PASSING.contains(&name.as_str()) => NotHeld::Refused,
        _ => NotHeld::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: Want = Want {
        system: true,
        display: false,
    };
    const BOTH: Want = Want {
        system: true,
        display: true,
    };
    const COOKIE: u32 = 77;

    /// A session bus that answers as told and writes down every call. Each connection is a
    /// number, so the ones left open can be told from the log.
    struct Fake {
        calls: Vec<String>,
        connections: u32,
        connect: Result<(), Miss>,
        portal: Result<(), Miss>,
        close_request: Result<(), Miss>,
        inhibit: Result<u32, Miss>,
        uninhibit: Result<(), Miss>,
        /// Calls that never answer, by name.
        stalled: Vec<&'static str>,
    }

    impl Fake {
        /// A desktop whose portal holds whatever it is asked for.
        fn with_portal() -> Self {
            Self {
                calls: Vec::new(),
                connections: 0,
                connect: Ok(()),
                portal: Ok(()),
                close_request: Ok(()),
                inhibit: Ok(COOKIE),
                uninhibit: Ok(()),
                stalled: Vec::new(),
            }
        }

        /// A desktop like Linux Mint's, whose portal refuses and whose session manager holds.
        fn with_session_manager() -> Self {
            Self {
                portal: Err(refused()),
                ..Self::with_portal()
            }
        }

        async fn call(&mut self, name: &'static str, bus: u32) {
            self.calls.push(format!("{name} {bus}"));
            if self.stalled.contains(&name) {
                std::future::pending::<()>().await;
            }
        }

        /// The connections that were opened and not closed, lowest first.
        fn open(&self) -> Vec<u32> {
            (1..=self.connections)
                .filter(|bus| !self.calls.contains(&format!("disconnect {bus}")))
                .collect()
        }
    }

    impl Desktop for Fake {
        type Bus = u32;
        type Request = ();

        async fn connect(&mut self) -> Result<u32, Miss> {
            self.connect.clone()?;
            self.connections += 1;
            Ok(self.connections)
        }

        async fn ask_portal(
            &mut self,
            bus: &u32,
            flags: BitFlags<InhibitFlags>,
            _reason: &str,
        ) -> Result<(), Miss> {
            self.calls.push(format!("flags {}", flags.bits()));
            self.call("portal", *bus).await;
            self.portal.clone()
        }

        async fn close_request(&mut self, _request: ()) -> Result<(), Miss> {
            self.call("close", 0).await;
            self.close_request.clone()
        }

        async fn inhibit(&mut self, bus: &u32, _flags: u32, _reason: &str) -> Result<u32, Miss> {
            self.call("inhibit", *bus).await;
            self.inhibit.clone()
        }

        async fn uninhibit(&mut self, bus: &u32, cookie: u32) -> Result<(), Miss> {
            assert_eq!(cookie, COOKIE);
            self.call("uninhibit", *bus).await;
            self.uninhibit.clone()
        }

        async fn disconnect(&mut self, bus: u32) {
            self.call("disconnect", bus).await;
        }
    }

    fn keeper(desktop: Fake) -> Keeper<Fake> {
        Keeper::new(desktop, Duration::from_millis(30))
    }

    fn refused() -> Miss {
        (NotHeld::Refused, "refused".to_owned())
    }

    fn broken() -> Miss {
        (NotHeld::Failed, "broken".to_owned())
    }

    /// The session manager is handed the portal's bits as they are, so the two flags asked for
    /// have to keep the values `org.gnome.SessionManager.Inhibit` gives suspend and idle.
    #[test]
    fn portal_flags_carry_the_session_manager_bits() {
        assert_eq!(BitFlags::from(InhibitFlags::Suspend).bits(), 4);
        assert_eq!(BitFlags::from(InhibitFlags::Idle).bits(), 8);
    }

    #[tokio::test]
    async fn a_portal_lock_is_held_on_its_own_connection_and_closed_on_pause() {
        let mut keeper = keeper(Fake::with_portal());
        assert!(!keeper.hold(SYSTEM).await);
        assert!(matches!(keeper.held, Some(Lock::Portal(1, ()))));
        assert_eq!(keeper.desktop.calls, ["flags 4", "portal 1"]);

        assert!(!keeper.hold(Want::default()).await);
        assert!(keeper.held.is_none());
        assert_eq!(keeper.desktop.calls[2..], ["close 0", "disconnect 1"]);
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn the_session_manager_holds_when_the_portal_refuses() {
        let mut keeper = keeper(Fake::with_session_manager());
        assert!(!keeper.hold(SYSTEM).await);
        assert!(matches!(keeper.held, Some(Lock::Session(2, COOKIE))));
        // the connection the portal refused on is not kept
        assert_eq!(keeper.desktop.open(), [2]);

        assert!(!keeper.hold(Want::default()).await);
        assert_eq!(keeper.desktop.calls[4..], ["uninhibit 2", "disconnect 2"]);
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn a_failed_release_on_pause_closes_the_connection() {
        let mut keeper = keeper(Fake::with_session_manager());
        keeper.hold(SYSTEM).await;
        keeper.desktop.uninhibit = Err(broken());

        assert!(!keeper.hold(Want::default()).await);
        assert!(keeper.held.is_none());
        assert_eq!(keeper.desktop.calls[4..], ["uninhibit 2", "disconnect 2"]);
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn a_failed_release_on_replacement_by_a_portal_lock_closes_the_connection() {
        let mut keeper = keeper(Fake::with_session_manager());
        keeper.hold(SYSTEM).await;
        keeper.desktop.portal = Ok(());
        keeper.desktop.uninhibit = Err(broken());

        assert!(!keeper.hold(BOTH).await);
        assert!(matches!(keeper.held, Some(Lock::Portal(3, ()))));
        // the new lock is taken before the old one is let go
        assert_eq!(
            keeper.desktop.calls[4..],
            ["flags 12", "portal 3", "uninhibit 2", "disconnect 2"]
        );
        assert_eq!(keeper.desktop.open(), [3]);
    }

    #[tokio::test]
    async fn a_release_that_never_answers_closes_the_connection() {
        let mut keeper = keeper(Fake::with_session_manager());
        keeper.hold(SYSTEM).await;
        keeper.desktop.stalled = vec!["uninhibit"];

        assert!(!keeper.hold(Want::default()).await);
        assert!(keeper.held.is_none());
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn a_failed_portal_release_closes_the_connection() {
        let mut keeper = keeper(Fake::with_portal());
        keeper.hold(SYSTEM).await;
        keeper.desktop.close_request = Err(broken());

        assert!(!keeper.hold(Want::default()).await);
        assert!(keeper.held.is_none());
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn an_inhibit_whose_reply_is_lost_closes_the_connection_and_is_retried() {
        let mut desktop = Fake::with_session_manager();
        desktop.inhibit = Err(broken());
        let mut keeper = keeper(desktop);

        assert!(keeper.hold(SYSTEM).await);
        assert!(keeper.held.is_none());
        assert_eq!(keeper.desktop.calls[3..], ["inhibit 2", "disconnect 2"]);
        assert!(keeper.desktop.open().is_empty());
    }

    #[tokio::test]
    async fn a_portal_that_never_answers_gives_way_to_the_session_manager() {
        let mut desktop = Fake::with_portal();
        desktop.stalled = vec!["portal"];
        let mut keeper = keeper(desktop);

        assert!(!keeper.hold(SYSTEM).await);
        assert!(matches!(keeper.held, Some(Lock::Session(2, COOKIE))));
        // whatever the portal made of the unanswered request ends with its connection
        assert_eq!(keeper.desktop.open(), [2]);
    }

    #[tokio::test]
    async fn only_two_refusals_wait_for_the_next_want() {
        let answers = [
            (refused(), refused(), false),
            (refused(), broken(), true),
            (broken(), refused(), true),
            (broken(), broken(), true),
        ];
        for (portal, session, retried) in answers {
            let mut desktop = Fake::with_portal();
            desktop.portal = Err(portal);
            desktop.inhibit = Err(session);
            let mut keeper = keeper(desktop);
            assert_eq!(keeper.hold(SYSTEM).await, retried);
            assert!(keeper.desktop.open().is_empty());
        }
    }

    #[tokio::test]
    async fn no_bus_at_all_is_retried() {
        let mut desktop = Fake::with_portal();
        desktop.connect = Err(broken());
        let mut keeper = keeper(desktop);

        assert!(keeper.hold(SYSTEM).await);
        assert!(keeper.held.is_none());
        assert!(keeper.desktop.calls.is_empty());
    }

    #[tokio::test]
    async fn a_request_that_takes_nothing_keeps_the_lock_already_held() {
        let mut keeper = keeper(Fake::with_portal());
        keeper.hold(SYSTEM).await;
        keeper.desktop.portal = Err(refused());
        keeper.desktop.inhibit = Err(refused());

        assert!(!keeper.hold(BOTH).await);
        assert!(matches!(keeper.held, Some(Lock::Portal(1, ()))));
        assert_eq!(keeper.desktop.open(), [1]);
    }

    #[test]
    fn the_session_managers_own_errors_and_its_absence_are_refusals() {
        let answered = |name: &str| {
            let call = zbus::message::Message::method_call(SESSION_MANAGER_PATH, "Inhibit")
                .unwrap()
                .build(&())
                .unwrap();
            let name = zbus::names::OwnedErrorName::try_from(name).unwrap();
            session_answer(&zbus::Error::MethodError(name, None, call))
        };
        for name in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.gnome.SessionManager.GeneralError",
        ] {
            assert_eq!(answered(name), NotHeld::Refused, "{name}");
        }
        for name in PASSING {
            assert_eq!(answered(name), NotHeld::Failed, "{name}");
        }
        let lost = zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::other("gone")));
        assert_eq!(session_answer(&lost), NotHeld::Failed);
    }
}
