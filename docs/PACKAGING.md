# Packaging and platform icons

The application icon is embedded from `assets/icon.png` for the window/titlebar.
Platform package formats use the pre-generated resources in `assets/icons/`.

## Windows

`crates/browser-app/build.rs` embeds `assets/icons/windows/app.ico` into the
`rust-browser.exe` PE resource section when the target OS is Windows. The build
script is a no-op on other targets, and works for native builds and for
cross-compilation (`windres` for GNU targets, `llvm-rc`/`rc.exe` for MSVC).

No MSI/NSIS installer configuration exists in this repository, so there is no
installer payload to update.

## macOS

A plain executable does not get a Dock/Cmd+Tab icon from winit; macOS requires an
`.app` bundle. Build one with:

```bash
packaging/macos/package.sh            # release
packaging/macos/package.sh --debug    # debug
open "dist/Rust Browser.app"
```

The bundle contains:

```
Rust Browser.app/
└── Contents/
    ├── Info.plist                 # CFBundleIconFile = AppIcon
    ├── PkgInfo
    ├── MacOS/rust-browser
    └── Resources/AppIcon.icns
```

`CFBundleIdentifier` is `org.RustBrowser.RustBrowser`, matching the
`directories::ProjectDirs::from("org", "RustBrowser", "RustBrowser")` profile path.
Running the raw `target/<profile>/rust-browser` binary still works but shows the
generic executable icon in the Dock.

## Linux

Build, then install the desktop entry and hicolor icons:

```bash
cargo build --release -p browser-app
sudo packaging/linux/install.sh          # /usr/local, may need root
packaging/linux/install.sh --user        # ~/.local, no root
```

The desktop entry (`packaging/linux/rust-browser.desktop`) uses the stable names
`Exec=rust-browser` and `Icon=rust-browser`. Icons are installed as
`rust-browser.png` into the standard hicolor sizes
(16/24/32/48/64/128/256/512). Normal application startup never requires root;
only a system-wide installation may. `$HOME/.local/bin` must be on `PATH` for the
`--user` desktop entry to launch the browser.
