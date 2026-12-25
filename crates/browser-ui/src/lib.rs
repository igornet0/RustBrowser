//! Desktop shell: winit event loop, egui chrome, Servo page content.

mod app;
mod branding;
mod browser_icons;
mod chrome;
mod command_palette;
mod containers;
mod controller;
mod i18n;
mod icons;
mod media_menu;
mod page_backend;
mod settings_panel;
mod session_lru;
mod splash;
mod theme;
mod vpn;
mod waker;
mod widgets;

pub use app::{run, run_with, LaunchOptions};
pub use browser_ipc::RemoteContentSession;
