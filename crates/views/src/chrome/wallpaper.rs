use std::fs::File;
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

/// The image the listener laid behind the whole window. It is decoded once for the screen the
/// window is on and held here, apart from the artwork cache, whose budget a picture this size
/// would use up.
#[derive(Default)]
pub(crate) struct Wallpaper {
    /// The file the settings named when last followed: the one `image` was read from, the one
    /// being read now, or one that did not decode while `image` keeps the one before it.
    path: Option<PathBuf>,
    image: Option<Arc<RenderImage>>,
    load: Option<Task<()>>,
}

/// An image the listener just picked in Settings, decoded there before the pick was saved, for
/// the root to take over in place of the one it holds. Handing it over spares a second decode
/// and replaces the held image even when the file has the same path.
struct Picked(Option<(PathBuf, Arc<RenderImage>)>);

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
pub(crate) fn hand_over(path: PathBuf, image: RenderImage, cx: &mut App) {
    cx.set_global(Picked(Some((path, Arc::new(image)))));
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
        let wanted = Musicat::global(cx).settings.read(cx).background_image();
        if let Some((path, image)) = picked
            && wanted == Some(path.as_path())
        {
            self.load = None;
            if let Some(old) = self.image.replace(image) {
                cx.drop_image(old, Some(window));
            }
            self.path = Some(path);
            return true;
        }
        if wanted == self.path.as_deref() {
            return self.path.is_some();
        }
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
                if root.wallpaper.path.as_deref() != Some(path.as_path()) {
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
/// ever drawn at. A window that cannot name its screen answers with its own size.
pub(crate) fn room(window: &Window, cx: &App) -> (u32, u32) {
    let size = window
        .display(cx)
        .map_or_else(|| window.viewport_size(), |display| display.bounds().size);
    let scale = window.scale_factor();
    let device = |side: Pixels| (side.as_f32() * scale).ceil().max(1.) as u32;

    (device(size.width), device(size.height))
}

/// Reads the file at `path` and decodes it for a screen of `room` device pixels.
fn read(path: &Path, room: (u32, u32)) -> Result<RenderImage, ImageCacheError> {
    ui::wallpaper(&bytes(path, MAX_FILE_BYTES)?, room)
}

/// The bytes of the regular file at `path`, which may be no longer than `limit`. Never more than
/// that is read, even from a file that grows while it is read, and anything but a regular file,
/// such as a folder, a pipe or a device, is refused before it is read.
fn bytes(path: &Path, limit: u64) -> Result<Vec<u8>, ImageCacheError> {
    let file = File::open(path)?;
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::bytes;

    #[test]
    fn a_file_is_read_up_to_its_limit_and_refused_past_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picture.gif");
        fs::write(&path, [7; 16]).unwrap();
        assert_eq!(bytes(&path, 16).unwrap(), [7; 16]);
        assert!(bytes(&path, 15).is_err());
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
}
