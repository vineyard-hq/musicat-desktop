use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Global, Hsla, ImageCacheError, ImageSource, ObjectFit, Pixels,
    RenderImage, Task, Window, div, img,
};
use state::{Musicat, Outcome, Toasts};
use ui::ActiveTheme as _;

use crate::root::Root;

/// The largest file read as a background image.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// The names Windows gives to devices in every folder, which open the device rather than a file
/// whatever extension follows. `COM` and `LPT` also take a digit, superscripts included.
#[cfg(any(windows, test))]
const DEVICE_NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// The image the listener laid behind the whole window. It is decoded once for the screen the
/// window is on and held here, apart from the artwork cache, whose budget a picture this size
/// would use up.
#[derive(Default)]
pub(crate) struct Wallpaper {
    /// The file the settings named when last followed: the one `image` was read from, the one
    /// being read now, or one that did not decode while `image` keeps the one before it.
    path: Option<PathBuf>,
    revision: u64,
    image: Option<Arc<RenderImage>>,
    load: Option<Task<()>>,
}

/// An image the listener just picked in Settings, decoded there before the pick was saved, for
/// the root to take over in place of the one it holds. Handing it over spares a second decode
/// and replaces the held image even when the file has the same path.
struct Picked(Option<(u64, Arc<RenderImage>)>);

impl Global for Picked {}

/// Decodes the file the listener picked for a window on `room`, before the pick is saved. The
/// caller saves it only once this succeeds and then hands the image over with `hand_over`.
pub(crate) fn decode_pick(
    path: PathBuf,
    room: (u32, u32),
    cx: &App,
) -> Task<Result<RenderImage, ImageCacheError>> {
    cx.background_spawn(async move { read(&path, room) })
}

/// Leaves a decoded pick for the root, which takes it on its next frame.
pub(crate) fn hand_over(image: RenderImage, cx: &mut App) {
    let revision = Musicat::global(cx).settings.read(cx).background_revision();
    cx.set_global(Picked(Some((revision, Arc::new(image)))));
}

impl Wallpaper {
    /// Takes over an image just picked in Settings, or starts reading the image the settings
    /// name when it is not the one held. The held image stays until the new one decodes, so a
    /// file that does not keeps the last good background, and goes at once when they name none.
    /// Returns whether the settings name an image, which is what makes the window opaque to the
    /// desktop, whether or not the file decodes.
    pub(crate) fn follow(&mut self, window: &mut Window, cx: &mut Context<Root>) -> bool {
        let picked = cx
            .try_global::<Picked>()
            .is_some_and(|picked| picked.0.is_some())
            .then(|| cx.global_mut::<Picked>().0.take())
            .flatten();
        let settings = Musicat::global(cx).settings.read(cx);
        let revision = settings.background_revision();
        let wanted = settings.background_image();
        if let Some((picked_at, image)) = picked
            && revision == picked_at
            && let Some(path) = wanted.map(Path::to_path_buf)
        {
            self.load = None;
            self.revision = revision;
            if let Some(old) = self.image.replace(image) {
                cx.drop_image(old, Some(window));
            }
            self.path = Some(path);
            return true;
        }
        if self.revision == revision && wanted == self.path.as_deref() {
            return self.path.is_some();
        }
        self.revision = revision;
        self.path = wanted.map(Path::to_path_buf);
        self.load = None;
        let Some(path) = self.path.clone() else {
            if let Some(image) = self.image.take() {
                cx.drop_image(image, Some(window));
            }
            return false;
        };

        let room = room(window, cx);
        let decode = cx.background_spawn({
            let path = path.clone();
            async move { read(&path, room) }
        });
        self.load = Some(cx.spawn(async move |root, cx| {
            let decoded = decode.await;
            root.update(cx, |root, cx| {
                let wanted = Musicat::global(cx).settings.read(cx).background_revision();
                if wanted != revision || root.wallpaper.revision != revision {
                    return;
                }
                match decoded {
                    Ok(image) => {
                        if let Some(old) = root.wallpaper.image.replace(Arc::new(image)) {
                            cx.drop_image(old, None);
                        }
                    }
                    Err(error) => {
                        log::warn!("wallpaper: cannot show {}: {error}", path.display());
                        Toasts::show(Outcome::Failed, "toast-background-image-failed", cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        true
    }

    /// Whether an image is drawn behind the window now. The settings can name one that has not
    /// decoded yet or never will, and then nothing but the page colour lies there.
    pub(crate) fn shows(&self) -> bool {
        self.image.is_some()
    }

    /// The layer under everything else the window draws. The page colour goes down at full
    /// strength, since nothing of the desktop shows through, then the image once it is decoded,
    /// then `veil`, the see-through page colour the root would otherwise have painted itself.
    /// `radius` rounds the layer where the window's corners are the app's to draw.
    pub(crate) fn layer(&self, radius: Option<Pixels>, veil: Option<Hsla>, cx: &App) -> AnyElement {
        let ground = Hsla {
            a: 1.,
            ..cx.theme().background
        };
        let rounded = |this: gpui::Div| match radius {
            Some(radius) => this.rounded(radius),
            None => this,
        };

        rounded(div().absolute().inset_0().bg(ground))
            .when_some(self.image.clone(), |this, image| {
                this.child(
                    img(ImageSource::Render(image))
                        .id("wallpaper")
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .when_some(radius, |this, radius| this.rounded(radius)),
                )
            })
            .when_some(veil, |this, veil| {
                this.child(rounded(div().absolute().inset_0().bg(veil)))
            })
            .into_any_element()
    }
}

/// The size in device pixels of the screen the window is on, which is the most a background is
/// ever drawn at. A window that cannot name its screen answers with its own size. The screen's
/// size is in its own scale, which the interface scale does not enlarge.
pub(crate) fn room(window: &Window, cx: &App) -> (u32, u32) {
    let (size, scale) = match window.display(cx) {
        Some(display) => (display.bounds().size, window.scale_factor() / window.zoom()),
        None => (window.viewport_size(), window.scale_factor()),
    };
    let device = |side: Pixels| (side.as_f32() * scale).ceil().max(1.) as u32;

    (device(size.width), device(size.height))
}

/// Reads the file at `path` and decodes it for a screen of `room` device pixels.
fn read(path: &Path, room: (u32, u32)) -> Result<RenderImage, ImageCacheError> {
    ui::wallpaper(&bytes(path, MAX_FILE_BYTES)?, room)
}

/// The bytes of the regular file at `path`, which may be no longer than `limit`. Never more than
/// that is read, even from a file that grows while it is read, and anything but a regular file,
/// such as a folder, a pipe or a device, is refused before it is read. On Windows a network or
/// device path is refused before the file system is touched at all.
fn bytes(path: &Path, limit: u64) -> Result<Vec<u8>, ImageCacheError> {
    // The picker can return a native path that the settings file cannot represent.
    if path.to_str().is_none() {
        return Err(ImageCacheError::Asset(
            "the image path cannot be saved as text".into(),
        ));
    }
    let file = open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(ImageCacheError::Asset(
            "the path is not a regular file".into(),
        ));
    }
    let size = metadata.len();
    if size > limit {
        return Err(ImageCacheError::Asset(
            format!("the file is {size} bytes, more than a background may be").into(),
        ));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ImageCacheError::Asset(
            format!("the file grew past {limit} bytes while it was read").into(),
        ));
    }
    Ok(bytes)
}

/// Opens `path` for reading without waiting on it. A pipe opens at once rather than blocking
/// until something writes to it, so the caller can refuse it from the open handle, and a
/// terminal never becomes the app's controlling one.
#[cfg(unix)]
fn open(path: &Path) -> Result<File, ImageCacheError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?)
}

/// Opens `path` for reading once its text names a file on a local drive, so that a network
/// share or a device named in the settings is never reached.
#[cfg(windows)]
fn open(path: &Path) -> Result<File, ImageCacheError> {
    use std::os::windows::ffi::OsStrExt as _;

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::HSTRING;

    if !local_volume(&wide, |root| {
        let volume = HSTRING::from_wide(root);
        // SAFETY: the drive root is a valid NUL-terminated string for the call.
        unsafe { GetDriveTypeW(&volume) }
    }) {
        return Err(ImageCacheError::Asset(
            "the path is not a file on a local drive".into(),
        ));
    }
    Ok(OpenOptions::new().read(true).open(path)?)
}

/// Opens `path` for reading.
#[cfg(not(any(unix, windows)))]
fn open(path: &Path) -> Result<File, ImageCacheError> {
    Ok(OpenOptions::new().read(true).open(path)?)
}

/// Ask about the drive root alone before opening a path. Reject mapped shares and unknown
/// drives. A link on a local volume may still lead to a remote file.
#[cfg(any(windows, test))]
fn local_volume(path: &[u16], drive_type: impl FnOnce(&[u16]) -> u32) -> bool {
    if !on_local_drive(path) {
        return false;
    }
    let drive = match path[1] == u16::from(b':') {
        true => path[0],
        false => path[4],
    };
    let root = [drive, u16::from(b':'), u16::from(b'\\')];
    // GetDriveTypeW reports removable, fixed, optical and RAM drives as local.
    matches!(drive_type(&root), 2 | 3 | 5 | 6)
}

/// Whether the Windows path in `path`, as UTF-16, names a file on a drive letter, judged from
/// its text alone. Only `C:\…` and its long form `\\?\C:\…` pass. A share in any spelling
/// (`\\server`, `//server`, `\\?\UNC\…`), a device namespace (`\\.\`, `\??\`, `\\?\GLOBALROOT`),
/// a relative or drive-relative path, and a last component that is a device name such as
/// `NUL` or `com1.png` are refused. A drive letter mapped to a share, or a link on a local
/// drive that points to one, cannot be told from its text and still passes.
#[cfg(any(windows, test))]
fn on_local_drive(path: &[u16]) -> bool {
    let separator = |unit: u16| unit == u16::from(b'\\') || unit == u16::from(b'/');
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    let rest = match path.strip_prefix(verbatim.as_slice()) {
        Some(rest) => rest,
        None => path,
    };
    let [drive, colon, root, ..] = rest else {
        return false;
    };
    let lettered = u8::try_from(*drive).is_ok_and(|drive| drive.is_ascii_alphabetic())
        && *colon == u16::from(b':')
        && match rest.len() == path.len() {
            true => separator(*root),
            false => *root == u16::from(b'\\'),
        };
    if !lettered {
        return false;
    }
    let last = path
        .rsplit(|unit| separator(*unit))
        .next()
        .unwrap_or_default();
    !is_device_name(&String::from_utf16_lossy(last))
}

/// Whether `name`, the last component of a Windows path, opens a device: a reserved name such
/// as `CON` or `LPT1`, alone or before an extension, a stream or trailing dots and spaces.
#[cfg(any(windows, test))]
fn is_device_name(name: &str) -> bool {
    let stem = name
        .split(['.', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if DEVICE_NAMES.contains(&stem.as_str()) {
        return true;
    }
    let mut chars = stem.chars();
    let port: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (port == "COM" || port == "LPT")
        && chars.next().is_none()
        && digit.is_some_and(|digit| digit.is_ascii_digit() || matches!(digit, '¹' | '²' | '³'))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{bytes, local_volume, on_local_drive};

    fn local(path: &str) -> bool {
        on_local_drive(&path.encode_utf16().collect::<Vec<_>>())
    }

    #[test]
    fn a_file_is_read_up_to_its_limit_and_refused_past_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picture.gif");
        fs::write(&path, [7; 16]).unwrap();
        assert_eq!(bytes(&path, 16).unwrap(), [7; 16]);
        assert!(bytes(&path, 15).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_readable_image_with_a_non_utf8_path_is_refused_before_decode() {
        use std::os::unix::ffi::OsStrExt as _;

        let root = tempfile::tempdir().unwrap();
        let path = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"sky\xff.png"));
        fs::write(&path, [7; 16]).unwrap();
        assert!(bytes(&path, 16).is_err());
    }

    #[test]
    fn a_folder_or_a_missing_file_is_refused() {
        let root = tempfile::tempdir().unwrap();
        assert!(bytes(root.path(), u64::MAX).is_err());
        assert!(bytes(&root.path().join("gone.png"), u64::MAX).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_endless_device_is_refused_rather_than_read() {
        let error = bytes(std::path::Path::new("/dev/zero"), 16)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("regular file"), "{error}");
    }

    #[test]
    fn mapped_or_unknown_drives_are_refused_before_opening_the_image() {
        for path in [r"Z:\cover.png", "Z:/cover.png", r"\\?\Z:\cover.png"] {
            let wide: Vec<_> = path.encode_utf16().collect();
            assert!(!local_volume(&wide, |root| {
                assert_eq!(String::from_utf16_lossy(root), "Z:\\");
                4
            }));
            assert!(!local_volume(&wide, |_| 0));
            assert!(local_volume(&wide, |_| 3));
        }
        let share: Vec<_> = r"\\server\share\cover.png".encode_utf16().collect();
        assert!(!local_volume(&share, |_| panic!("unexpected volume query")));
    }

    #[test]
    fn files_on_a_local_drive_pass_in_short_and_long_form() {
        assert!(local(r"C:\Users\me\Pictures\sky.png"));
        assert!(local("d:/Pictures/sky.png"));
        assert!(local(r"C:\Pictures/mixed\sky.png"));
        assert!(local(r"\\?\C:\Pictures\sky.png"));
        let deep = format!(r"\\?\C:\{}\sky.png", ["folder"; 60].join(r"\"));
        assert!(deep.len() > 260);
        assert!(local(&deep));
        assert!(local(&deep[4..]));
        assert!(local(r"C:\Pictures\console.png"));
        assert!(local(r"C:\Pictures\com10.png"));
    }

    #[test]
    fn shares_in_every_spelling_are_refused_before_any_file_is_touched() {
        for path in [
            r"\\server\share\sky.png",
            "//server/share/sky.png",
            r"\/server\share\sky.png",
            r"/\server/share/sky.png",
            r"\\?\UNC\server\share\sky.png",
            r"//?/UNC/server/share/sky.png",
            r"\\?\unc\server\share\sky.png",
            r"\??\UNC\server\share\sky.png",
            r"\\localhost\C$\sky.png",
            r"\\127.0.0.1\share\sky.png",
        ] {
            assert!(!local(path), "{path}");
        }
    }

    #[test]
    fn devices_and_paths_without_a_drive_are_refused() {
        for path in [
            r"\\.\PhysicalDrive0",
            "//./pipe/name",
            r"\\.\C:\sky.png",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\sky.png",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\sky.png",
            r"\\?\C:/sky.png",
            r"\??\C:\sky.png",
            r"\Pictures\sky.png",
            "sky.png",
            "C:sky.png",
            "C:",
            "",
            r"C:\Pictures\NUL",
            r"C:\Pictures\con.png",
            r"C:\Pictures\Aux .png",
            r"C:\Pictures\COM1",
            r"C:\Pictures\lpt9.gif",
            r"C:\Pictures\COM¹.png",
            r"C:\Pictures\CONOUT$",
            r"C:\Pictures\nul...",
            r"C:\Pictures\prn:stream",
        ] {
            assert!(!local(path), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_nobody_writes_to_is_refused_without_waiting() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picture.png");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        let (sent, received) = mpsc::channel();
        std::thread::spawn(move || {
            let error = bytes(&path, 16).err().map(|error| error.to_string());
            sent.send(error).ok();
        });
        let error = received
            .recv_timeout(Duration::from_secs(10))
            .expect("reading a pipe blocked")
            .expect("a pipe was read");
        assert!(error.contains("regular file"), "{error}");
    }
}
