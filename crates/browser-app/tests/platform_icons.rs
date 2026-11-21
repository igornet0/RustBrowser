//! Static checks for the embedded/platform icon assets and packaging metadata.
//!
//! These tests validate the files that are shipped or embedded; they do not launch
//! the GUI or inspect OS-level caches.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn read(path: impl AsRef<Path>) -> Vec<u8> {
    std::fs::read(path.as_ref())
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.as_ref().display()))
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("u32"))
}

fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("u16"))
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("u32"))
}

/// Validate a PNG signature and return `(width, height, has_alpha_channel)`.
fn png_info(bytes: &[u8]) -> (u32, u32, bool) {
    assert!(bytes.len() > 33, "PNG is too short");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "bad PNG signature");
    assert_eq!(&bytes[12..16], b"IHDR", "first PNG chunk is not IHDR");
    let width = be_u32(bytes, 16);
    let height = be_u32(bytes, 20);
    let color_type = bytes[25];
    assert!(color_type <= 6, "unsupported PNG color type {color_type}");
    // 6 = truecolour with alpha, 4 = grayscale with alpha, 3 = palette (may use tRNS).
    (width, height, matches!(color_type, 3 | 4 | 6))
}

#[test]
fn application_png_is_valid_rgba() {
    let root = workspace_root();
    let (w, h, alpha) = png_info(&read(root.join("assets/icon.png")));
    assert_eq!((w, h), (512, 512));
    assert!(alpha, "assets/icon.png must carry an alpha channel");
}

#[test]
fn linux_icons_cover_hicolor_sizes() {
    let root = workspace_root();
    for size in [16, 24, 32, 48, 64, 128, 256, 512] {
        let path = root.join(format!("assets/icons/linux/{size}x{size}/app.png"));
        let (w, h, _) = png_info(&read(&path));
        assert_eq!((w, h), (size, size), "wrong size in {}", path.display());
    }
}

#[test]
fn windows_ico_contains_expected_sizes() {
    let root = workspace_root();
    let bytes = read(root.join("assets/icons/windows/app.ico"));
    assert_eq!(le_u16(&bytes, 0), 0, "ICO reserved field");
    assert_eq!(le_u16(&bytes, 2), 1, "ICO type must be icon");
    let count = le_u16(&bytes, 4) as usize;
    assert!(count >= 7, "expected at least 7 icon images, got {count}");

    let mut sizes = Vec::new();
    for i in 0..count {
        let entry = 6 + i * 16;
        let width = match bytes[entry] {
            0 => 256,
            w => u32::from(w),
        };
        let height = match bytes[entry + 1] {
            0 => 256,
            h => u32::from(h),
        };
        let byte_len = le_u32(&bytes, entry + 8) as usize;
        let offset = le_u32(&bytes, entry + 12) as usize;
        assert_eq!(width, height, "ICO entry {i} is not square");
        assert!(byte_len > 0, "ICO entry {i} is empty");
        assert!(
            offset + byte_len <= bytes.len(),
            "ICO entry {i} points outside the file"
        );
        sizes.push(width);
    }

    for expected in [16, 24, 32, 48, 64, 128, 256] {
        assert!(
            sizes.contains(&expected),
            "ICO is missing {expected}x{expected}"
        );
    }
}

#[test]
fn macos_icns_is_valid_and_has_retina_sizes() {
    let root = workspace_root();
    let bytes = read(root.join("assets/icons/macos/AppIcon.icns"));
    assert_eq!(&bytes[..4], b"icns", "bad ICNS magic");
    let declared = be_u32(&bytes, 4) as usize;
    assert_eq!(declared, bytes.len(), "ICNS length field mismatch");

    let mut types = Vec::new();
    let mut offset = 8;
    while offset + 8 <= bytes.len() {
        let kind = &bytes[offset..offset + 4];
        let len = be_u32(&bytes, offset + 4) as usize;
        assert!(len >= 8, "ICNS chunk is too short");
        assert!(offset + len <= bytes.len(), "ICNS chunk exceeds the file");
        types.push(String::from_utf8_lossy(kind).into_owned());
        offset += len;
    }
    assert_eq!(offset, bytes.len(), "ICNS chunks do not cover the file");
    for expected in ["ic09", "ic10", "ic12", "ic13", "ic14"] {
        assert!(
            types.iter().any(|t| t == expected),
            "ICNS is missing {expected}"
        );
    }
}

#[test]
fn macos_bundle_metadata_points_at_the_icns() {
    let root = workspace_root();
    let plist = String::from_utf8(read(root.join("packaging/macos/Info.plist")))
        .expect("Info.plist must be UTF-8");
    assert!(plist.contains("<key>CFBundleIconFile</key>"));
    assert!(plist.contains("<string>AppIcon</string>"));
    assert!(plist.contains("<key>CFBundleExecutable</key>"));
    assert!(plist.contains("<string>rust-browser</string>"));
    assert!(plist.contains("<string>org.RustBrowser.RustBrowser</string>"));
    assert!(plist.contains("<key>NSHighResolutionCapable</key>"));
}

#[test]
fn linux_desktop_entry_uses_stable_names() {
    let root = workspace_root();
    let entry = String::from_utf8(read(root.join("packaging/linux/rust-browser.desktop")))
        .expect("desktop entry must be UTF-8");
    assert!(entry.starts_with("[Desktop Entry]"));
    for line in [
        "Type=Application",
        "Name=Rust Browser",
        "Exec=rust-browser",
        "Icon=rust-browser",
        "Terminal=false",
        "Categories=Network;WebBrowser;",
    ] {
        assert!(
            entry.lines().any(|l| l == line),
            "desktop entry is missing `{line}`"
        );
    }
}
