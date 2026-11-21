//! Embed the Windows application icon into the PE executable.
//!
//! This runs only when the target OS is Windows (including cross-compilation from
//! macOS/Linux). On other targets the script is a no-op, so `cargo check`/`cargo test`
//! on macOS and Linux never require a Windows resource compiler.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/windows/app.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/icons/windows/app.ico")
        .set("FileDescription", "Rust Browser")
        .set("ProductName", "Rust Browser")
        .set("OriginalFilename", "rust-browser.exe")
        .set("LegalCopyright", "Rust Browser Contributors");

    if let Err(err) = res.compile() {
        panic!("failed to compile Windows resources (app.ico): {err}");
    }
}
