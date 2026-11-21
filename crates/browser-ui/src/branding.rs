//! Centralized embedded brand assets: application icon, window icon, splash texture.
//!
//! All image bytes are embedded at compile time, so neither the window icon nor the
//! splash screen depends on the process working directory or on shipped asset files.
//! `assets/icon.png` is the single source for both the window icon and the splash.

use egui::{ColorImage, IconData, TextureHandle, TextureOptions};
use std::fmt;
use std::sync::OnceLock;
use tracing::warn;
use winit::window::Icon;

/// Window / application icon source (512×512 RGBA PNG).
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

/// Decoded once and reused by the window icon and the splash texture.
static APP_ICON_DATA: OnceLock<Result<IconData, IconError>> = OnceLock::new();
/// `winit::Icon` is platform-specific; build it once per process.
static APP_WINDOW_ICON: OnceLock<Option<Icon>> = OnceLock::new();

/// Failure to turn an embedded image into an application icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconError {
    /// The PNG bytes could not be decoded.
    Decode(String),
    /// The decoded image has a zero width or height.
    EmptyDimensions { width: u32, height: u32 },
    /// RGBA data does not match the decoded dimensions.
    InvalidRgba {
        width: u32,
        height: u32,
        byte_len: usize,
    },
    /// winit rejected the RGBA buffer.
    Winit(String),
}

impl fmt::Display for IconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(err) => write!(f, "failed to decode application icon PNG: {err}"),
            Self::EmptyDimensions { width, height } => {
                write!(f, "application icon has empty dimensions: {width}x{height}")
            }
            Self::InvalidRgba {
                width,
                height,
                byte_len,
            } => write!(
                f,
                "application icon RGBA buffer has {byte_len} bytes, expected {} for {width}x{height}",
                u64::from(*width) * u64::from(*height) * 4
            ),
            Self::Winit(err) => write!(f, "winit rejected application icon: {err}"),
        }
    }
}

impl std::error::Error for IconError {}

/// Decode PNG bytes into validated unmultiplied RGBA (`egui::IconData`).
fn decode_icon_data(png: &[u8]) -> Result<IconData, IconError> {
    let img = image::load_from_memory(png).map_err(|err| IconError::Decode(err.to_string()))?;
    let (width, height) = (img.width(), img.height());
    if width == 0 || height == 0 {
        return Err(IconError::EmptyDimensions { width, height });
    }

    let rgba = img.to_rgba8();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(IconError::InvalidRgba {
            width,
            height,
            byte_len: rgba.len(),
        })?;
    if rgba.len() != expected {
        return Err(IconError::InvalidRgba {
            width,
            height,
            byte_len: rgba.len(),
        });
    }

    Ok(IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

/// Decoded application icon (unmultiplied RGBA) from the embedded `assets/icon.png`.
///
/// The decode happens once per process; callers receive a cheap clone.
pub fn application_icon_data() -> Result<IconData, IconError> {
    APP_ICON_DATA
        .get_or_init(|| decode_icon_data(APP_ICON_PNG))
        .clone()
}

/// Application/window icon for winit (`WindowAttributes::with_window_icon`).
///
/// This is the non-eframe equivalent of `egui::ViewportBuilder::with_icon()`.
/// The icon is built once per process; a decode failure is logged and yields `None`
/// instead of panicking, so the browser still starts without an icon.
pub fn application_window_icon() -> Option<Icon> {
    APP_WINDOW_ICON
        .get_or_init(|| match application_icon_data() {
            Ok(data) => match Icon::from_rgba(data.rgba, data.width, data.height) {
                Ok(icon) => Some(icon),
                Err(err) => {
                    warn!(error = %IconError::Winit(err.to_string()), "failed to create window icon");
                    None
                }
            },
            Err(err) => {
                warn!(error = %err, "failed to load application icon");
                None
            }
        })
        .clone()
}

/// Splash / loading icon texture from the same embedded `assets/icon.png`.
pub fn load_splash_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let data = match application_icon_data() {
        Ok(data) => data,
        Err(err) => {
            warn!(error = %err, "failed to load splash icon");
            return None;
        }
    };
    let color =
        ColorImage::from_rgba_unmultiplied([data.width as usize, data.height as usize], &data.rgba);
    Some(ctx.load_texture("splash_icon", color, TextureOptions::LINEAR))
}

/// Maximum splash lifetime even if load-complete is never observed.
pub const SPLASH_MAX_SECS: f32 = 4.0;

/// Minimum time the splash stays visible after first paint.
pub const SPLASH_MIN_SECS: f32 = 1.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_application_icon_decodes_as_rgba() {
        let data = application_icon_data().expect("embedded assets/icon.png must decode");
        assert!(data.width > 0 && data.height > 0);
        assert_eq!(
            data.rgba.len(),
            data.width as usize * data.height as usize * 4
        );
        // The source icon must keep its transparency (not be flattened to opaque).
        assert!(
            data.rgba.chunks_exact(4).any(|px| px[3] < 255),
            "application icon lost its alpha channel"
        );
    }

    #[test]
    fn window_icon_builds_without_panic() {
        assert!(
            application_window_icon().is_some(),
            "embedded icon should produce a winit icon"
        );
        // Second call must reuse the cached icon.
        assert!(application_window_icon().is_some());
    }

    #[test]
    fn invalid_png_returns_error_instead_of_panicking() {
        assert!(decode_icon_data(b"not a png").is_err());
        assert!(decode_icon_data(&[]).is_err());
    }
}
