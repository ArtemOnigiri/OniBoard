use bevy::prelude::*;

/// Shows the Board icon in the Dock and the app switcher.
///
/// Board runs as a bare executable rather than an `.app` bundle, so macOS has no bundle icon to
/// pick up and the icon has to be handed to `NSApplication` at runtime.
pub struct AppIconPlugin;

impl Plugin for AppIconPlugin {
    fn build(&self, _app: &mut App) {
        // winit creates its own NSApplication subclass when the event loop starts, so the icon is
        // set from a startup system, which runs inside the event loop on the main thread.
        #[cfg(target_os = "macos")]
        _app.add_systems(Startup, macos::set_dock_icon);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io::Cursor;

    use bevy::ecs::system::NonSendMarker;
    use image::{ImageFormat, RgbaImage, imageops};
    use objc2::{AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    const ICON_PNG: &[u8] = include_bytes!("../assets/etc/icon.png");

    /// Side of the square canvas macOS draws the Dock tile from.
    const CANVAS: u32 = 1024;
    /// Side of the area the artwork fits into, matching the margins of the macOS icon grid so the
    /// icon is the same size as its neighbours in the Dock.
    const ARTWORK: u32 = 824;

    pub(super) fn set_dock_icon(_main_thread: NonSendMarker) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let png = match dock_icon_png() {
            Ok(png) => png,
            Err(error) => {
                bevy::log::warn!("Could not prepare the app icon: {error}");
                return;
            }
        };
        let data = NSData::with_bytes(&png);
        let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) else {
            bevy::log::warn!("macOS could not read the app icon");
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: called on the main thread with a valid image.
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }

    /// Centres the artwork on a square transparent canvas, keeping its aspect ratio, because macOS
    /// stretches a non-square image across the whole Dock tile.
    fn dock_icon_png() -> image::ImageResult<Vec<u8>> {
        let artwork = image::load_from_memory_with_format(ICON_PNG, ImageFormat::Png)?.into_rgba8();
        let (width, height) = artwork.dimensions();
        let scale = ARTWORK as f32 / width.max(height) as f32;
        let fitted_width = ((width as f32 * scale).round() as u32).max(1);
        let fitted_height = ((height as f32 * scale).round() as u32).max(1);
        let fitted = imageops::resize(
            &artwork,
            fitted_width,
            fitted_height,
            imageops::FilterType::Lanczos3,
        );

        let mut canvas = RgbaImage::new(CANVAS, CANVAS);
        imageops::overlay(
            &mut canvas,
            &fitted,
            i64::from((CANVAS - fitted_width) / 2),
            i64::from((CANVAS - fitted_height) / 2),
        );

        let mut png = Vec::new();
        canvas.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
        Ok(png)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dock_icon_is_square_with_transparent_margin() {
            let png = dock_icon_png().unwrap();
            let icon = image::load_from_memory(&png).unwrap().into_rgba8();
            assert_eq!(icon.dimensions(), (CANVAS, CANVAS));
            assert_eq!(icon.get_pixel(0, CANVAS / 2)[3], 0);
            assert_eq!(icon[(CANVAS / 2, CANVAS / 2)][3], 255);
        }
    }
}
