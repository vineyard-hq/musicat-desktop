use std::ffi::c_void;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gpui::App;
use music::Track;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use tokio::sync::mpsc;

use super::{BUS_NAME, Command, DISPLAY_NAME, Widget};
use crate::{PlaybackState, Repeat};

const SEEK_STEP: Duration = Duration::from_secs(5);

/// The macOS Now Playing center or the Windows transport controls, through `souvlaki`, which
/// has no shuffle, repeat or volume there. Windows gets its shuffle and repeat from here.
pub struct Controls {
    controls: MediaControls,
    /// The same Windows transport controls `souvlaki` drives, for what it leaves out: it keeps
    /// the last cover when a track arrives without one, and it neither shows shuffle and repeat
    /// nor hears a widget ask for them.
    #[cfg(target_os = "windows")]
    transport: Option<windows::Media::SystemMediaTransportControls>,
    #[cfg(target_os = "windows")]
    shuffle: Written,
    #[cfg(target_os = "windows")]
    repeat: Written,
}

/// Whether the last write of one switch to the Windows widgets failed. `Remote` tries a failed
/// write again on every publish, which is every position report, so a failure that lasts is
/// logged once, when it starts.
#[cfg(target_os = "windows")]
#[derive(Default)]
struct Written {
    failing: bool,
}

#[cfg(target_os = "windows")]
impl Written {
    /// Whether `result`, the write of `switch`, went through.
    fn took(&mut self, switch: &str, result: windows::core::Result<()>) -> bool {
        if let Err(error) = &result
            && !self.failing
        {
            log::warn!("remote: cannot publish {switch}: {error}");
        }
        self.failing = result.is_err();
        !self.failing
    }
}

impl Controls {
    pub fn new(
        hwnd: Option<*mut c_void>,
        commands: mpsc::UnboundedSender<Command>,
        _cx: &mut App,
    ) -> Result<Self> {
        let config = PlatformConfig {
            dbus_name: BUS_NAME,
            display_name: DISPLAY_NAME,
            hwnd,
        };
        let mut controls = MediaControls::new(config).map_err(|error| anyhow!("{error:?}"))?;
        #[cfg(target_os = "windows")]
        let transport = hwnd.and_then(|hwnd| match transport(hwnd, &commands) {
            Ok(transport) => Some(transport),
            Err(error) => {
                log::warn!("remote: cannot reach the transport controls: {error}");
                None
            }
        });
        if let Err(error) = controls.attach(move |event| {
            if let Some(command) = command(event) {
                commands.send(command).ok();
            }
        }) {
            log::warn!("remote: cannot listen for media keys: {error:?}");
        }
        Ok(Self {
            controls,
            #[cfg(target_os = "windows")]
            transport,
            #[cfg(target_os = "windows")]
            shuffle: Written::default(),
            #[cfg(target_os = "windows")]
            repeat: Written::default(),
        })
    }

    /// Publishes `track` with `cover`, a `file://` path or a url. Without a cover the widget shows
    /// none rather than the previous track's.
    pub fn describe(&mut self, track: Option<&Track>, cover: Option<&str>, _cx: &App) {
        let metadata = match track {
            Some(track) => MediaMetadata {
                title: Some(&track.name),
                artist: Some(&track.artists),
                album: Some(&track.album),
                duration: Some(track.duration),
                cover_url: cover,
            },
            None => MediaMetadata::default(),
        };
        #[cfg(target_os = "windows")]
        if metadata.cover_url.is_none()
            && let Some(transport) = &self.transport
            && let Err(error) = transport
                .DisplayUpdater()
                .and_then(|display| display.SetThumbnail(None))
        {
            log::warn!("remote: cannot clear the cover: {error}");
        }
        if let Err(error) = self.controls.set_metadata(metadata) {
            log::warn!("remote: cannot publish the current track: {error:?}");
        }
    }

    pub fn set_playback(&mut self, state: &PlaybackState, at: Duration) {
        let progress = Some(MediaPosition(at));
        let playback = match state {
            PlaybackState::Playing | PlaybackState::Loading => MediaPlayback::Playing { progress },
            PlaybackState::Paused => MediaPlayback::Paused { progress },
            PlaybackState::Idle | PlaybackState::Failed(_) => MediaPlayback::Stopped,
        };
        if let Err(error) = self.controls.set_playback(playback) {
            log::warn!("remote: cannot publish playback state: {error:?}");
        }
    }

    pub fn seeked(&mut self, _at: Duration) {}

    pub fn set_volume(&mut self, _level: f64) {}
}

impl Widget for Controls {
    /// Shows `on` as the shuffle state of the Windows widgets. macOS has no such switch, and
    /// neither has a window the transport controls could not be reached for, so both take it.
    fn set_shuffle(&mut self, on: bool) -> bool {
        #[cfg(target_os = "windows")]
        if let Some(transport) = &self.transport {
            return self
                .shuffle
                .took("shuffle", transport.SetShuffleEnabled(on));
        }
        #[cfg(not(target_os = "windows"))]
        let _ = on;
        true
    }

    /// Shows `repeat` as the repeat mode of the Windows widgets, on the terms of `set_shuffle`.
    fn set_repeat(&mut self, repeat: Repeat) -> bool {
        #[cfg(target_os = "windows")]
        if let Some(transport) = &self.transport {
            return self
                .repeat
                .took("repeat", transport.SetAutoRepeatMode(auto_repeat(repeat)));
        }
        #[cfg(not(target_os = "windows"))]
        let _ = repeat;
        true
    }
}

fn command(event: MediaControlEvent) -> Option<Command> {
    Some(match event {
        MediaControlEvent::Play => Command::Play,
        MediaControlEvent::Pause | MediaControlEvent::Stop => Command::Pause,
        MediaControlEvent::Toggle => Command::Toggle,
        MediaControlEvent::Next => Command::Next,
        MediaControlEvent::Previous => Command::Previous,
        MediaControlEvent::SetPosition(MediaPosition(at)) => Command::Seek(at),
        MediaControlEvent::Seek(direction) => step(direction, SEEK_STEP),
        MediaControlEvent::SeekBy(direction, by) => step(direction, by),
        MediaControlEvent::SetVolume(level) => Command::Volume(level),
        _ => return None,
    })
}

/// The transport controls that belong to the window `hwnd`, sending the shuffle and repeat a
/// widget asks for to `commands`. Windows hands out one set per window, so this is the one
/// `souvlaki` updates. Controls that cannot be listened to are still returned, since they show
/// the state and clear the cover all the same.
#[cfg(target_os = "windows")]
fn transport(
    hwnd: *mut c_void,
    commands: &mpsc::UnboundedSender<Command>,
) -> windows::core::Result<windows::Media::SystemMediaTransportControls> {
    use windows::Media::SystemMediaTransportControls;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;

    let interop = windows::core::factory::<
        SystemMediaTransportControls,
        ISystemMediaTransportControlsInterop,
    >()?;
    let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(HWND(hwnd)) }?;
    if let Err(error) = listen(&controls, commands) {
        log::warn!("remote: cannot listen for shuffle and repeat: {error}");
    }
    Ok(controls)
}

/// Sends the shuffle and repeat a media widget asks `controls` for to `commands`. Windows offers
/// the two switches to widgets only once something listens for them.
#[cfg(target_os = "windows")]
fn listen(
    controls: &windows::Media::SystemMediaTransportControls,
    commands: &mpsc::UnboundedSender<Command>,
) -> windows::core::Result<()> {
    use windows::Foundation::TypedEventHandler;
    use windows::Media::{
        AutoRepeatModeChangeRequestedEventArgs, ShuffleEnabledChangeRequestedEventArgs,
    };
    use windows::core::Ref;

    let sender = commands.clone();
    controls.ShuffleEnabledChangeRequested(&TypedEventHandler::new(
        move |_, request: Ref<'_, ShuffleEnabledChangeRequestedEventArgs>| {
            let on = request.ok()?.RequestedShuffleEnabled()?;
            sender.send(Command::Shuffle(on)).ok();
            Ok(())
        },
    ))?;
    let sender = commands.clone();
    controls.AutoRepeatModeChangeRequested(&TypedEventHandler::new(
        move |_, request: Ref<'_, AutoRepeatModeChangeRequestedEventArgs>| {
            let mode = request.ok()?.RequestedAutoRepeatMode()?;
            sender.send(Command::Repeat(repeat(mode))).ok();
            Ok(())
        },
    ))?;
    Ok(())
}

/// The repeat mode Windows shows for `repeat`.
#[cfg(target_os = "windows")]
fn auto_repeat(repeat: Repeat) -> windows::Media::MediaPlaybackAutoRepeatMode {
    use windows::Media::MediaPlaybackAutoRepeatMode;

    match repeat {
        Repeat::Off => MediaPlaybackAutoRepeatMode::None,
        Repeat::All => MediaPlaybackAutoRepeatMode::List,
        Repeat::One => MediaPlaybackAutoRepeatMode::Track,
    }
}

/// The repeat a Windows widget asks for with `mode`. A mode Windows adds later turns repeat off.
#[cfg(target_os = "windows")]
fn repeat(mode: windows::Media::MediaPlaybackAutoRepeatMode) -> Repeat {
    use windows::Media::MediaPlaybackAutoRepeatMode;

    match mode {
        MediaPlaybackAutoRepeatMode::Track => Repeat::One,
        MediaPlaybackAutoRepeatMode::List => Repeat::All,
        _ => Repeat::Off,
    }
}

fn step(direction: SeekDirection, by: Duration) -> Command {
    match direction {
        SeekDirection::Forward => Command::Forward(by),
        SeekDirection::Backward => Command::Back(by),
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use windows::Media::MediaPlaybackAutoRepeatMode;

    use super::*;

    #[test]
    fn every_repeat_survives_the_trip_through_windows() {
        for mode in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(repeat(auto_repeat(mode)), mode);
        }
    }

    #[test]
    fn repeat_modes_match_what_the_widgets_call_them() {
        assert_eq!(auto_repeat(Repeat::One), MediaPlaybackAutoRepeatMode::Track);
        assert_eq!(auto_repeat(Repeat::All), MediaPlaybackAutoRepeatMode::List);
        assert_eq!(auto_repeat(Repeat::Off), MediaPlaybackAutoRepeatMode::None);
    }

    #[test]
    fn a_failure_that_lasts_is_noted_until_a_write_goes_through() {
        let failure = || {
            Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                -1,
            )))
        };
        let mut written = Written::default();

        assert!(!written.took("shuffle", failure()));
        assert!(written.failing);
        assert!(!written.took("shuffle", failure()));
        assert!(written.failing);
        assert!(written.took("shuffle", Ok(())));
        assert!(!written.failing);
    }

    #[test]
    fn an_unknown_repeat_mode_turns_repeat_off() {
        assert_eq!(repeat(MediaPlaybackAutoRepeatMode(99)), Repeat::Off);
    }
}
