//! Platform preparation for the GStreamer-backed media backend.
//!
//! On macOS Servo does not use the GStreamer registry as-is: `servo` looks for a
//! fixed set of plugin libraries in `<directory of the executable>/lib` and
//! calls `std::process::exit(1)` when one of them is missing. That layout comes
//! from Servo's own build (`mach` copies the official GStreamer framework
//! plugins there), so a crate.io build with a system GStreamer — e.g. Homebrew
//! `gstreamer` — fails at startup unless the directory is populated.
//!
//! [`prepare_media_platform`] mirrors that layout by linking the host's
//! GStreamer plugins into `<exe dir>/lib`. It is a no-op when the `media`
//! feature is off, on non-macOS targets (there Servo uses the normal registry),
//! and when the plugin directory is already correct. Default builds enable
//! `media`.

#[cfg(all(feature = "media", target_os = "macos"))]
use std::path::{Path, PathBuf};
use std::sync::Once;

static PREPARE: Once = Once::new();

/// Directory names to probe for a system GStreamer installation, in order.
/// The last entry is the official Servo build dependency location.
#[cfg(all(feature = "media", target_os = "macos"))]
const PLUGIN_DIR_CANDIDATES: &[&str] = &[
    "/opt/homebrew/lib/gstreamer-1.0",
    "/usr/local/lib/gstreamer-1.0",
    "/Library/Frameworks/GStreamer.framework/Versions/1.0/lib/gstreamer-1.0",
];

/// Environment override for the plugin directory (useful for custom builds).
#[cfg(all(feature = "media", target_os = "macos"))]
const PLUGIN_DIR_ENV: &str = "RUST_BROWSER_GST_PLUGIN_DIR";

/// Make sure Servo's GStreamer backend can find its plugin libraries.
///
/// Must run before the first [`servo::Servo`] is built; calling it later has no
/// effect on the already-initialized media backend. Safe to call repeatedly.
pub fn prepare_media_platform() {
    PREPARE.call_once(|| {
        #[cfg(all(feature = "media", target_os = "macos"))]
        if let Err(err) = prepare_macos() {
            tracing::error!(error = %err, "failed to prepare GStreamer plugin directory");
        }
    });
}

#[cfg(all(feature = "media", target_os = "macos"))]
fn prepare_macos() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let target_dir = exe_dir.join("lib");

    let Some(plugin_dir) = find_plugin_dir() else {
        tracing::warn!(
            "no GStreamer plugin directory found; media playback will be unavailable \
             (set {PLUGIN_DIR_ENV} or install GStreamer)"
        );
        return Ok(());
    };

    // Already the layout Servo expects (e.g. a build produced by `mach`).
    if plugin_dir == target_dir {
        return Ok(());
    }

    let linked = link_plugins(&plugin_dir, &target_dir)?;
    tracing::info!(
        plugins = linked,
        from = %plugin_dir.display(),
        to = %target_dir.display(),
        "GStreamer plugins prepared for Servo"
    );
    Ok(())
}

#[cfg(all(feature = "media", target_os = "macos"))]
fn find_plugin_dir() -> Option<PathBuf> {
    let from_env = std::env::var_os(PLUGIN_DIR_ENV).map(PathBuf::from);
    from_env
        .into_iter()
        .chain(PLUGIN_DIR_CANDIDATES.iter().map(PathBuf::from))
        .find(|dir| dir.is_dir())
}

/// Symlink every loadable plugin from `plugin_dir` into `target_dir`.
///
/// Broken symlinks (some Homebrew plugins are optional and ship as dangling
/// links) are skipped: Servo only loads the plugins it lists, and a dangling
/// entry would only add noise. Returns the number of usable links.
#[cfg(all(feature = "media", target_os = "macos"))]
fn link_plugins(plugin_dir: &Path, target_dir: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(target_dir)?;

    let mut linked = 0;
    let mut skipped = 0;
    for entry in std::fs::read_dir(plugin_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".dylib") {
            continue;
        }
        // `canonicalize` resolves both the plugin's own symlink and fails on
        // dangling ones.
        let Ok(source) = entry.path().canonicalize() else {
            skipped += 1;
            continue;
        };
        let link = target_dir.join(&name);
        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if link.canonicalize().is_ok_and(|existing| existing == source) {
                    linked += 1;
                    continue;
                }
                std::fs::remove_file(&link)?;
            }
            Ok(_) => {
                // A real file already lives there; leave it alone.
                linked += 1;
                continue;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::os::unix::fs::symlink(&source, &link)?;
        linked += 1;
    }

    if skipped > 0 {
        tracing::debug!(skipped, "skipped unloadable GStreamer plugins");
    }
    Ok(linked)
}

#[cfg(all(test, feature = "media", target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn links_plugins_and_skips_dangling_ones() {
        let root = std::env::temp_dir().join(format!("rb-media-support-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plugins = root.join("plugins");
        let target = root.join("lib");
        std::fs::create_dir_all(&plugins).unwrap();

        let real = plugins.join("libgstcoreelements.dylib");
        std::fs::write(&real, b"stub").unwrap();
        std::fs::write(plugins.join("README"), b"not a plugin").unwrap();
        std::os::unix::fs::symlink("/nonexistent/libgstnice.dylib", plugins.join("libgstnice.dylib"))
            .unwrap();

        let linked = link_plugins(&plugins, &target).unwrap();
        assert_eq!(linked, 1);
        assert_eq!(
            target.join("libgstcoreelements.dylib").canonicalize().unwrap(),
            real.canonicalize().unwrap()
        );
        assert!(!target.join("libgstnice.dylib").exists());
        assert!(!target.join("README").exists());

        // Idempotent: a second run keeps the same links.
        assert_eq!(link_plugins(&plugins, &target).unwrap(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
