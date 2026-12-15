use std::borrow::Cow;

use anyhow::Result;
use gpui::{App, AppContext as _, AssetSource, SharedString};

include!(concat!(env!("OUT_DIR"), "/fonts.rs"));

/// Embeds a file from the workspace's `assets` folder, through the copy the build script stages
/// into `OUT_DIR`. The file must be listed in `ARTWORK` in build.rs. `#[macro_use]` on the module
/// makes it available to the modules declared after it.
macro_rules! artwork {
    ($path:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/embedded/assets/", $path))
    };
}

/// Where About asks for the app icon, and the icon this platform shows for the app.
const APP_ICON: &str = "brand/sonora.svg";
#[cfg(target_os = "macos")]
const APP_ICON_SVG: &[u8] = artwork!("macos/sonora.svg");
#[cfg(target_os = "windows")]
const APP_ICON_SVG: &[u8] = artwork!("windows/sonora.svg");
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const APP_ICON_SVG: &[u8] = artwork!("linux/sonora.svg");

/// The dithered cat behind Musicat's welcome, for dark and for light themes.
const WELCOME: [(&str, &[u8]); 2] = [
    (
        "brand/musicat-welcome-dark.png",
        artwork!("musicat/welcome-dark.png"),
    ),
    (
        "brand/musicat-welcome-light.png",
        artwork!("musicat/welcome-light.png"),
    ),
];

/// RGBA icon sizes shared by X11 windows and status notifier pixmaps.
#[cfg(target_os = "linux")]
pub const LINUX_ICONS: &[(u32, &[u8])] = &[
    (16, artwork!("linux/icons/hicolor/16x16/apps/sonora.png")),
    (22, artwork!("linux/icons/hicolor/22x22/apps/sonora.png")),
    (24, artwork!("linux/icons/hicolor/24x24/apps/sonora.png")),
    (32, artwork!("linux/icons/hicolor/32x32/apps/sonora.png")),
    (48, artwork!("linux/icons/hicolor/48x48/apps/sonora.png")),
    (64, artwork!("linux/icons/hicolor/64x64/apps/sonora.png")),
    (128, artwork!("linux/icons/hicolor/128x128/apps/sonora.png")),
    (256, artwork!("linux/icons/hicolor/256x256/apps/sonora.png")),
    (512, artwork!("linux/icons/hicolor/512x512/apps/sonora.png")),
];

/// Faces that only stand in for one script and are big enough to slow the first window, so they
/// are added just after it opens rather than before.
const LATE_FONTS: [&str; 1] = ["fonts/SonoraHangul.ttf"];

/// Embedded fonts and platform artwork exposed to GPUI alongside the active icon pack.
pub struct Assets;

impl Assets {
    /// Adds every embedded face but the [`LATE_FONTS`], which [`load_late_fonts`] adds.
    ///
    /// [`load_late_fonts`]: Self::load_late_fonts
    pub fn load_fonts(&self, cx: &App) -> Result<()> {
        cx.text_system().add_fonts(faces(false))
    }

    /// Adds the [`LATE_FONTS`] on a background thread and redraws every window once they are
    /// in, so text a window drew with another font until then takes them up.
    pub fn load_late_fonts(&self, cx: &mut App) {
        let text_system = cx.text_system().clone();
        cx.spawn(async move |cx| {
            let added = cx
                .background_spawn(async move { text_system.add_fonts(faces(true)) })
                .await;
            match added {
                Ok(()) => cx.update(|cx| cx.refresh_windows()),
                Err(error) => log::error!("sonora: cannot load the late bundled fonts: {error:#}"),
            }
        })
        .detach();
    }
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON {
            return Ok(Some(Cow::Borrowed(APP_ICON_SVG)));
        }
        if let Some((_, bytes)) = WELCOME.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = icons::asset(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some((_, bytes)) = FONTS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        log::warn!("assets: {path} is not registered");
        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut listed = icons::Assets.list(path)?;
        listed.extend(
            FONTS
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::new_static(name)),
        );
        Ok(listed)
    }
}

/// Matches the installed desktop file for launcher icons and window grouping on Linux.
pub fn app_id() -> &'static str {
    match cfg!(target_os = "linux") && std::path::Path::new("/.flatpak-info").exists() {
        true => "io.github.nolight132.sonora",
        false => "sonora",
    }
}

/// The embedded faces that are late, or the ones that are not.
fn faces(late: bool) -> Vec<Cow<'static, [u8]>> {
    FONTS
        .iter()
        .filter(|(name, _)| LATE_FONTS.contains(name) == late)
        .map(|(_, bytes)| Cow::Borrowed(*bytes))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A late face that was renamed or removed would quietly load before the first window again.
    #[test]
    fn every_late_font_is_embedded() {
        for late in LATE_FONTS {
            assert!(FONTS.iter().any(|(name, _)| *name == late), "{late}");
        }
    }
}
