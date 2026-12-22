use gpui::{Context, Entity};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use tokio::sync::watch;

use crate::{AppSettings, Io, Playback, PlaybackState};

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod inhibit;

/// What the platform is asked to keep awake. The display is only wanted along with the system.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Want {
    system: bool,
    display: bool,
}

/// Keeps the system awake while music plays, and the display on while it plays in the focused
/// fullscreen view. Linux asks the desktop portal, or the session manager when the portal
/// refuses, from tokio, so the lock lands a moment later.
pub struct Wake {
    settings: Entity<AppSettings>,
    playback: Entity<Playback>,
    fullscreen: bool,
    focused: bool,
    applied: Want,
    #[cfg(target_os = "macos")]
    assertions: Assertions,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    sender: watch::Sender<Want>,
}

impl Wake {
    pub fn new(
        settings: Entity<AppSettings>,
        playback: Entity<Playback>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&settings, |this, _, cx| this.apply(cx)).detach();
        cx.observe(&playback, |this, _, cx| this.apply(cx)).detach();

        let this = cx.weak_entity();
        cx.on_window_closed(move |cx, _| {
            if !cx.windows().is_empty() {
                return;
            }
            this.update(cx, |this, cx| {
                this.fullscreen = false;
                this.focused = false;
                this.apply(cx);
            })
            .ok();
        })
        .detach();

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let sender = {
            let (sender, receiver) = watch::channel(Want::default());
            io.spawn(inhibit::run(receiver));
            sender
        };
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let _ = io;

        Self {
            settings,
            playback,
            fullscreen: false,
            focused: false,
            applied: Want::default(),
            #[cfg(target_os = "macos")]
            assertions: Assertions::default(),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            sender,
        }
    }

    /// Records whether the window shows the fullscreen view, which the display lock needs.
    pub fn set_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        self.fullscreen = on;
        self.apply(cx);
    }

    /// Records whether the window has focus, which the display lock needs.
    pub fn set_focused(&mut self, on: bool, cx: &mut Context<Self>) {
        self.focused = on;
        self.apply(cx);
    }

    /// Works out what should be held now and hands it to the platform when it changed. Loading
    /// counts as playing only when play was asked for, so a track change or a rebuffer keeps
    /// the lock while a restored track loading paused at launch never takes it.
    fn apply(&mut self, cx: &mut Context<Self>) {
        let playback = self.playback.read(cx);
        let playing = self.settings.read(cx).stay_awake()
            && match playback.state() {
                PlaybackState::Playing => true,
                PlaybackState::Loading => playback.wants_playing(),
                _ => false,
            };
        let want = Want {
            system: playing,
            display: playing && self.fullscreen && self.focused,
        };
        if want == self.applied {
            return;
        }
        self.applied = want;
        self.hold(want);
    }

    /// Hands `want` to the platform. Windows ties the execution state to the calling thread, so
    /// this runs on the main thread.
    fn hold(&mut self, want: Want) {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };

            let mut flags = ES_CONTINUOUS;
            if want.system {
                flags |= ES_SYSTEM_REQUIRED;
            }
            if want.display {
                flags |= ES_DISPLAY_REQUIRED;
            }
            // SAFETY: called only on the main thread and only the documented request flags are passed.
            if unsafe { SetThreadExecutionState(flags) } == 0 {
                log::warn!("wake: cannot set the execution state");
            }
        }

        #[cfg(target_os = "macos")]
        self.assertions.set(want);

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        self.sender.send_replace(want);

        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "freebsd"
        )))]
        let _ = want;
    }
}

/// The two power assertions on macOS, each held by its id while it is on.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Assertions {
    system: Option<objc2_io_kit::IOPMAssertionID>,
    display: Option<objc2_io_kit::IOPMAssertionID>,
}

#[cfg(target_os = "macos")]
impl Assertions {
    fn set(&mut self, want: Want) {
        hold_one(&mut self.system, want.system, "PreventUserIdleSystemSleep");
        hold_one(
            &mut self.display,
            want.display,
            "PreventUserIdleDisplaySleep",
        );
    }
}

/// Creates or releases one assertion of `kind` so that it is held exactly when `on` is true.
#[cfg(target_os = "macos")]
fn hold_one(held: &mut Option<objc2_io_kit::IOPMAssertionID>, on: bool, kind: &str) {
    use objc2_core_foundation::CFString;
    use objc2_io_kit::{
        IOPMAssertionCreateWithName, IOPMAssertionRelease, kIOPMAssertionLevelOn, kIOReturnSuccess,
    };

    if on == held.is_some() {
        return;
    }
    if on {
        let kind = CFString::from_str(kind);
        let name = CFString::from_str(&i18n::t!("wake-reason"));
        let mut id = 0;
        // SAFETY: both strings outlive the call and `id` is a valid out pointer.
        let result = unsafe {
            IOPMAssertionCreateWithName(Some(&kind), kIOPMAssertionLevelOn, Some(&name), &mut id)
        };
        match result == kIOReturnSuccess {
            true => *held = Some(id),
            false => log::warn!("wake: cannot hold a power assertion: {result}"),
        }
    } else if let Some(id) = held.take() {
        let _ = IOPMAssertionRelease(id);
    }
}
