//! Container ("browser session") UI: tab-strip context menu and Settings →
//! Containers management.
//!
//! Containers are the existing [`browser_profile::ProfileManager`] profiles.
//! This module never owns isolation state; it only asks the controller to create
//! tabs in a profile, edit profile metadata, clear profile-scoped data or delete
//! a profile. That keeps a single session manager in the codebase.

use crate::controller::BrowserController;
use crate::i18n;
use crate::icons::{self, Icon};
use crate::page_backend::PageBackend;
use crate::theme::{self, radius, space};
use crate::widgets;
use browser_profile::{
    BrowserProfile, ContainerColor, NetworkMode, ProfileIcon, ProfileId, StorageMode,
};
use egui::{Align2, Color32, CornerRadius, Key, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};
use std::time::{Duration, Instant};

const MENU_FADE: f32 = 0.12;

#[derive(Debug, Clone)]
pub struct TabMenuEntry {
    pub id: ProfileId,
    pub name: String,
    pub icon: ProfileIcon,
    pub color: ContainerColor,
    pub network: NetworkMode,
    pub vpn: bool,
    pub tabs: usize,
    pub active: bool,
}

#[derive(Debug)]
pub struct TabContextMenu {
    pub pos: Pos2,
    pub entries: Vec<TabMenuEntry>,
    opened_at: Instant,
    closing_at: Option<Instant>,
    ignore_outside_click: bool,
}

impl TabContextMenu {
    pub fn new(pos: Pos2, entries: Vec<TabMenuEntry>) -> Self {
        Self {
            pos,
            entries,
            opened_at: Instant::now(),
            closing_at: None,
            ignore_outside_click: true,
        }
    }
}

pub fn icon_for_profile(icon: ProfileIcon) -> Icon {
    match icon {
        ProfileIcon::Profile => Icon::Profile,
        ProfileIcon::Work => Icon::Folder,
        ProfileIcon::Bank => Icon::Lock,
        ProfileIcon::Shopping => Icon::Star,
        ProfileIcon::Personal => Icon::Home,
        ProfileIcon::Secure => Icon::Shield,
        ProfileIcon::Globe => Icon::Globe,
        ProfileIcon::Star => Icon::Star,
        ProfileIcon::Home => Icon::Home,
        ProfileIcon::Folder => Icon::Folder,
    }
}

pub fn color_for_container(color: ContainerColor) -> Color32 {
    match color {
        ContainerColor::Violet => Color32::from_rgb(124, 108, 255),
        ContainerColor::Blue => Color32::from_rgb(56, 168, 255),
        ContainerColor::Green => Color32::from_rgb(64, 200, 140),
        ContainerColor::Orange => Color32::from_rgb(255, 138, 90),
        ContainerColor::Red => Color32::from_rgb(255, 105, 105),
        ContainerColor::Pink => Color32::from_rgb(232, 120, 180),
        ContainerColor::Teal => Color32::from_rgb(60, 200, 200),
        ContainerColor::Gray => Color32::from_rgb(150, 154, 166),
    }
}

fn network_label(lang: browser_profile::UiLanguage, mode: NetworkMode) -> &'static str {
    match mode {
        NetworkMode::Direct => i18n::t(lang, "container_route_direct"),
        NetworkMode::Proxy => i18n::t(lang, "container_route_proxy"),
        NetworkMode::Vpn => i18n::t(lang, "container_route_vpn"),
    }
}

#[derive(Debug, Clone)]
pub struct ContainerDraft {
    pub editing: Option<ProfileId>,
    pub name: String,
    pub icon: ProfileIcon,
    pub color: ContainerColor,
    pub storage_mode: StorageMode,
    pub network_mode: NetworkMode,
    pub proxy_uri: String,
    pub auto_connect_vpn: bool,
}

impl ContainerDraft {
    pub fn new(index: usize) -> Self {
        Self {
            editing: None,
            name: format!("Container {}", index + 1),
            icon: ProfileIcon::Profile,
            color: ContainerColor::ALL[index % ContainerColor::ALL.len()],
            storage_mode: StorageMode::Persistent,
            network_mode: NetworkMode::Direct,
            proxy_uri: String::new(),
            auto_connect_vpn: false,
        }
    }

    pub fn from_profile(
        profile: &BrowserProfile,
        settings: &browser_profile::Settings,
        vpn_auto_connect: bool,
    ) -> Self {
        Self {
            editing: Some(profile.id),
            name: profile.name.clone(),
            icon: profile.icon,
            color: profile.color.unwrap_or(ContainerColor::Violet),
            storage_mode: profile.storage_mode,
            network_mode: settings.network_mode,
            proxy_uri: settings.proxy_uri.clone(),
            auto_connect_vpn: vpn_auto_connect,
        }
    }
}

// ── Tab-bar context menu ────────────────────────────────────────────────

enum MenuAction {
    NewTab,
    OpenIn(ProfileId),
    AddContainer,
    ManageContainers,
}

pub fn draw_tab_context_menu(
    ctx: &egui::Context,
    controller: &mut BrowserController,
    engine: &mut PageBackend,
) {
    let Some(mut menu) = controller.tab_context_menu.take() else {
        return;
    };
    let now = Instant::now();
    let open_alpha =
        ((now.duration_since(menu.opened_at).as_secs_f32()) / MENU_FADE).clamp(0.0, 1.0);
    let close_alpha = menu
        .closing_at
        .map(|started| 1.0 - (now.duration_since(started).as_secs_f32() / MENU_FADE))
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    if close_alpha <= 0.0 {
        controller.tab_context_menu = None;
        return;
    }
    let alpha = open_alpha.min(close_alpha);
    let closing = menu.closing_at.is_some();
    let t = theme::current();
    let lang = controller.store.settings.language;
    let screen = ctx.content_rect();
    let mut action: Option<MenuAction> = None;

    let area = egui::Area::new(egui::Id::new("tab_bar_context_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(menu.pos)
        .constrain_to(screen)
        .show(ctx, |ui| {
            ui.set_opacity(alpha);
            if closing {
                ui.disable();
            }
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(
                    t.surface_raised.r(),
                    t.surface_raised.g(),
                    t.surface_raised.b(),
                    248,
                ))
                .stroke(Stroke::new(1.0_f32, t.border_strong))
                .corner_radius(CornerRadius::same(radius::LG as u8))
                .inner_margin(egui::Margin::same(space::SM as i8))
                .shadow(egui::Shadow {
                    offset: [0, 6],
                    blur: 18,
                    spread: 0,
                    color: t.shadow,
                })
                .show(ui, |ui| {
                    ui.set_min_width(244.0);

                    if menu_row(
                        ui,
                        Icon::Plus,
                        t.text_secondary,
                        None,
                        i18n::t(lang, "new_tab"),
                        None,
                        false,
                    )
                    .clicked()
                    {
                        action = Some(MenuAction::NewTab);
                    }

                    menu_separator(ui, t.border);

                    ui.label(
                        RichText::new(i18n::t(lang, "container_open_in"))
                            .size(11.0)
                            .color(t.text_tertiary),
                    );
                    ui.add_space(space::XS);
                    for entry in &menu.entries {
                        let color = color_for_container(entry.color);
                        let mut details = vec![network_label(lang, entry.network).to_string()];
                        if entry.vpn {
                            details.push(i18n::t(lang, "container_vpn").to_string());
                        }
                        if entry.tabs > 0 {
                            details.push(format!(
                                "{} {}",
                                entry.tabs,
                                i18n::t(lang, "container_tabs_short")
                            ));
                        }
                        let detail = details.join(" · ");
                        if menu_row(
                            ui,
                            icon_for_profile(entry.icon),
                            color,
                            Some(color),
                            &entry.name,
                            Some(detail.as_str()),
                            entry.active,
                        )
                        .on_hover_text(i18n::t(lang, "container_open_here"))
                        .clicked()
                        {
                            action = Some(MenuAction::OpenIn(entry.id));
                        }
                    }

                    menu_separator(ui, t.border);

                    if menu_row(
                        ui,
                        Icon::Plus,
                        t.text_secondary,
                        None,
                        i18n::t(lang, "container_add"),
                        None,
                        false,
                    )
                    .clicked()
                    {
                        action = Some(MenuAction::AddContainer);
                    }
                    if menu_row(
                        ui,
                        Icon::Settings,
                        t.text_secondary,
                        None,
                        i18n::t(lang, "container_manage"),
                        None,
                        false,
                    )
                    .clicked()
                    {
                        action = Some(MenuAction::ManageContainers);
                    }
                });
        });

    let rect = area.response.rect;
    let mut close = false;
    if !closing {
        if menu.ignore_outside_click {
            menu.ignore_outside_click = false;
        } else {
            let pointer = ctx.input(|i| i.pointer.interact_pos());
            let pressed = ctx.input(|i| i.pointer.any_pressed());
            if pressed && pointer.map_or(true, |pos| !rect.contains(pos)) {
                close = true;
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            close = true;
        }
    }

    if let Some(action) = action {
        close = true;
        match action {
            MenuAction::NewTab => controller.new_tab(engine),
            MenuAction::OpenIn(id) => {
                if let Err(err) = controller.new_tab_in_profile(id, engine) {
                    controller.push_status(format!("Container tab failed: {err}"));
                }
            }
            MenuAction::AddContainer => controller.begin_new_container(engine),
            MenuAction::ManageContainers => controller.open_container_manager(engine),
        }
        controller.tab_context_menu = None;
        return;
    }

    if close {
        menu.closing_at = Some(now);
    }
    if menu
        .closing_at
        .map(|started| now.duration_since(started) >= Duration::from_millis(120))
        .unwrap_or(false)
    {
        controller.tab_context_menu = None;
    } else {
        let animating = alpha < 1.0 || menu.closing_at.is_some();
        controller.tab_context_menu = Some(menu);
        if animating {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
}

fn menu_separator(ui: &mut Ui, color: Color32) {
    ui.add_space(space::XS);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, color));
    ui.add_space(space::XS);
}

/// One hoverable row. `swatch` paints a colored circle behind the icon.
fn menu_row(
    ui: &mut Ui,
    icon: Icon,
    icon_color: Color32,
    swatch: Option<Color32>,
    label: &str,
    detail: Option<&str>,
    active: bool,
) -> egui::Response {
    let t = theme::current();
    let height = if detail.is_some() { 40.0 } else { 32.0 };
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let fill = if response.hovered() {
        t.surface_hover
    } else if active {
        t.accent_muted
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, radius::MD, fill);
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 20.0, rect.center().y),
        Vec2::splat(22.0),
    );
    if let Some(swatch) = swatch {
        ui.painter()
            .circle_filled(icon_rect.center(), 11.0, swatch.gamma_multiply(0.18));
    }
    icons::paint(ui, icon, icon_rect.shrink(5.0), icon_color);

    let text_x = rect.left() + 38.0;
    match detail {
        Some(detail) => {
            ui.painter().text(
                Pos2::new(text_x, rect.center().y - 7.0),
                Align2::LEFT_CENTER,
                label,
                egui::FontId::proportional(13.0),
                t.text,
            );
            ui.painter().text(
                Pos2::new(text_x, rect.center().y + 8.0),
                Align2::LEFT_CENTER,
                detail,
                egui::FontId::proportional(10.5),
                t.text_tertiary,
            );
        }
        None => {
            ui.painter().text(
                Pos2::new(text_x, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                egui::FontId::proportional(13.0),
                t.text,
            );
        }
    }
    if active {
        ui.painter().text(
            Pos2::new(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "✓",
            egui::FontId::proportional(12.0),
            t.accent,
        );
    }
    response
}

// ── Settings → Containers ───────────────────────────────────────────────

pub fn draw_containers_settings(
    ui: &mut Ui,
    controller: &mut BrowserController,
    engine: &mut PageBackend,
) {
    let lang = controller.store.settings.language;
    let t = theme::current();
    let ctx = ui.ctx().clone();

    ui.label(
        RichText::new(i18n::t(lang, "container_isolation_hint"))
            .size(12.0)
            .color(t.text_secondary),
    );
    ui.add_space(space::MD);
    if widgets::primary_button(ui, i18n::t(lang, "container_new")).clicked() {
        controller.container_draft = Some(ContainerDraft::new(controller.profiles.list().len()));
    }
    ui.add_space(space::MD);

    let profiles = controller.profiles.list().to_vec();
    let active = controller.profiles.active().ok().map(|p| p.id);
    for profile in profiles {
        let settings = controller
            .profiles
            .read_settings(profile.id)
            .unwrap_or_default();
        let vpn_auto = read_vpn_auto(&profile);
        let key = profile.id.to_string();
        let tabs = controller
            .browser
            .tabs
            .iter()
            .filter(|tab| tab.profile_id.as_deref() == Some(key.as_str()))
            .count();
        let color = color_for_container(profile.color.unwrap_or(ContainerColor::Violet));

        egui::Frame::new()
            .fill(t.surface)
            .stroke(Stroke::new(1.0_f32, t.border))
            .corner_radius(CornerRadius::same(radius::MD as u8))
            .inner_margin(egui::Margin::same(space::MD as i8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let icon_rect = Rect::from_center_size(
                        Pos2::new(ui.cursor().left() + 16.0, ui.cursor().center().y),
                        Vec2::splat(30.0),
                    );
                    ui.painter().circle_filled(
                        icon_rect.center(),
                        15.0,
                        color.gamma_multiply(0.18),
                    );
                    icons::paint(
                        ui,
                        icon_for_profile(profile.icon),
                        icon_rect.shrink(8.0),
                        color,
                    );
                    ui.add_space(38.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&profile.name).strong().size(14.0));
                            if Some(profile.id) == active {
                                ui.label(
                                    RichText::new(i18n::t(lang, "container_current"))
                                        .size(10.0)
                                        .color(t.accent),
                                );
                            }
                            ui.label(
                                RichText::new(network_label(lang, settings.network_mode))
                                    .size(10.5)
                                    .color(t.text_tertiary),
                            );
                            if vpn_auto || settings.network_mode == NetworkMode::Vpn {
                                ui.label(
                                    RichText::new(i18n::t(lang, "container_vpn"))
                                        .size(10.5)
                                        .color(t.accent),
                                );
                            }
                        });
                        ui.label(
                            RichText::new(format!(
                                "{} {} · {} · {}",
                                tabs,
                                i18n::t(lang, "container_tabs_short"),
                                i18n::t(lang, "container_storage"),
                                match profile.storage_mode {
                                    StorageMode::Persistent =>
                                        i18n::t(lang, "container_storage_persistent"),
                                    StorageMode::Temporary =>
                                        i18n::t(lang, "container_storage_temporary"),
                                }
                            ))
                            .size(11.0)
                            .color(t.text_tertiary),
                        );
                        ui.label(
                            RichText::new(profile.directory.display().to_string())
                                .size(10.0)
                                .color(t.text_tertiary),
                        );
                    });
                });
                ui.add_space(space::SM);
                ui.horizontal_wrapped(|ui| {
                    if widgets::ghost_button(ui, i18n::t(lang, "container_new_tab")).clicked() {
                        if let Err(err) = controller.new_tab_in_profile(profile.id, engine) {
                            controller.push_status(format!("New tab failed: {err}"));
                        }
                    }
                    if Some(profile.id) != active
                        && widgets::ghost_button(ui, i18n::t(lang, "profiles_switch")).clicked()
                    {
                        if let Err(err) = controller.switch_profile_runtime(profile.id, engine) {
                            controller.push_status(format!("Container switch failed: {err}"));
                        }
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "profiles_new_window")).clicked() {
                        let exe = std::env::current_exe().unwrap_or_default();
                        let _ = std::process::Command::new(exe)
                            .arg("--profile")
                            .arg(profile.id.to_string())
                            .spawn();
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "container_edit")).clicked() {
                        controller.begin_edit_container(profile.id);
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "container_vpn_settings")).clicked()
                    {
                        if let Err(err) = controller.open_container_vpn_settings(profile.id, engine)
                        {
                            controller.push_status(format!("VPN settings: {err}"));
                        }
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "container_network_settings"))
                        .clicked()
                    {
                        if let Err(err) =
                            controller.open_container_network_settings(profile.id, engine)
                        {
                            controller.push_status(format!("Network settings: {err}"));
                        }
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "container_clear_data")).clicked() {
                        controller.pending_container_clear = Some(profile.id);
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "container_delete")).clicked() {
                        controller.pending_container_delete = Some(profile.id);
                    }
                });
            });
        ui.add_space(space::SM);
    }

    draw_container_draft_window(&ctx, controller, engine);
    draw_container_confirms(&ctx, controller, engine);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_defaults_are_usable() {
        let draft = ContainerDraft::new(0);
        assert!(!draft.name.trim().is_empty());
        assert!(draft.editing.is_none());
        assert_eq!(draft.storage_mode, StorageMode::Persistent);
        assert_eq!(draft.network_mode, NetworkMode::Direct);
    }

    #[test]
    fn every_profile_icon_maps_to_a_real_icon() {
        for icon in ProfileIcon::ALL {
            let _ = icon_for_profile(icon);
        }
    }

    #[test]
    fn menu_holds_the_snapshot_it_was_opened_with() {
        let entry = TabMenuEntry {
            id: ProfileId::default(),
            name: "Work".into(),
            icon: ProfileIcon::Work,
            color: ContainerColor::Blue,
            network: NetworkMode::Vpn,
            vpn: true,
            tabs: 2,
            active: false,
        };
        let menu = TabContextMenu::new(Pos2::new(10.0, 10.0), vec![entry.clone()]);
        assert_eq!(menu.entries.len(), 1);
        assert_eq!(menu.entries[0].name, "Work");
        assert_eq!(menu.pos, Pos2::new(10.0, 10.0));
    }
}

fn read_vpn_auto(profile: &BrowserProfile) -> bool {
    let path = profile.directory.join("vpn").join("session.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<browser_vpn::VpnSessionSettings>(&text).ok())
        .map(|settings| settings.auto_connect)
        .unwrap_or(false)
}

fn draw_container_draft_window(
    ctx: &egui::Context,
    controller: &mut BrowserController,
    engine: &mut PageBackend,
) {
    let Some(mut draft) = controller.container_draft.take() else {
        return;
    };
    let lang = controller.store.settings.language;
    let t = theme::current();
    let is_new = draft.editing.is_none();
    let mut save = false;
    let mut cancel = false;

    egui::Window::new(if is_new {
        i18n::t(lang, "container_new")
    } else {
        i18n::t(lang, "container_edit")
    })
    .collapsible(false)
    .resizable(false)
    .default_width(420.0)
    .show(ctx, |ui| {
        ui.label(
            RichText::new(i18n::t(lang, "container_name"))
                .size(11.0)
                .color(t.text_tertiary),
        );
        ui.add(egui::TextEdit::singleline(&mut draft.name).desired_width(f32::INFINITY));
        ui.add_space(space::SM);

        ui.label(
            RichText::new(i18n::t(lang, "container_icon"))
                .size(11.0)
                .color(t.text_tertiary),
        );
        ui.horizontal_wrapped(|ui| {
            for icon in ProfileIcon::ALL {
                let selected = draft.icon == icon;
                if ui.selectable_label(selected, icon.label()).clicked() {
                    draft.icon = icon;
                }
            }
        });
        ui.add_space(space::SM);

        ui.label(
            RichText::new(i18n::t(lang, "container_color"))
                .size(11.0)
                .color(t.text_tertiary),
        );
        ui.horizontal(|ui| {
            for color in ContainerColor::ALL {
                let selected = draft.color == color;
                let (rect, response) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                let c = color_for_container(color);
                ui.painter().circle_filled(rect.center(), 9.0, c);
                if selected {
                    ui.painter()
                        .circle_stroke(rect.center(), 11.0, Stroke::new(1.5_f32, t.text));
                }
                if response.clicked() {
                    draft.color = color;
                }
                response.on_hover_text(color.label());
            }
        });
        ui.add_space(space::SM);

        ui.label(
            RichText::new(i18n::t(lang, "container_storage"))
                .size(11.0)
                .color(t.text_tertiary),
        );
        ui.add_enabled_ui(is_new, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut draft.storage_mode,
                    StorageMode::Persistent,
                    i18n::t(lang, "container_storage_persistent"),
                );
                ui.selectable_value(
                    &mut draft.storage_mode,
                    StorageMode::Temporary,
                    i18n::t(lang, "container_storage_temporary"),
                );
            });
        });
        if !is_new {
            ui.label(
                RichText::new(i18n::t(lang, "container_storage_locked"))
                    .size(10.0)
                    .color(t.text_tertiary),
            );
        }
        ui.add_space(space::SM);

        ui.label(
            RichText::new(i18n::t(lang, "container_network"))
                .size(11.0)
                .color(t.text_tertiary),
        );
        ui.horizontal(|ui| {
            ui.selectable_value(
                &mut draft.network_mode,
                NetworkMode::Direct,
                i18n::t(lang, "container_route_direct"),
            );
            ui.selectable_value(
                &mut draft.network_mode,
                NetworkMode::Proxy,
                i18n::t(lang, "container_route_proxy"),
            );
            ui.selectable_value(
                &mut draft.network_mode,
                NetworkMode::Vpn,
                i18n::t(lang, "container_route_vpn"),
            );
        });
        if draft.network_mode == NetworkMode::Proxy {
            ui.add_space(space::XS);
            ui.add(
                egui::TextEdit::singleline(&mut draft.proxy_uri)
                    .hint_text("http://127.0.0.1:8080")
                    .desired_width(f32::INFINITY),
            );
        }
        ui.add_space(space::SM);
        ui.checkbox(
            &mut draft.auto_connect_vpn,
            i18n::t(lang, "container_vpn_auto"),
        );
        ui.label(
            RichText::new(i18n::t(lang, "container_vpn_hint"))
                .size(10.5)
                .color(t.text_tertiary),
        );

        ui.add_space(space::MD);
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, i18n::t(lang, "save")).clicked() {
                save = true;
            }
            if widgets::ghost_button(ui, i18n::t(lang, "cancel")).clicked() {
                cancel = true;
            }
        });
    });

    if save {
        if let Err(err) = controller.save_container_draft(draft.clone(), engine) {
            controller.push_status(format!("Container save failed: {err}"));
            controller.container_draft = Some(draft);
        }
    } else if !cancel {
        controller.container_draft = Some(draft);
    }
}

fn draw_container_confirms(
    ctx: &egui::Context,
    controller: &mut BrowserController,
    engine: &mut PageBackend,
) {
    let lang = controller.store.settings.language;
    let t = theme::current();

    if let Some(id) = controller.pending_container_delete {
        let name = controller
            .profiles
            .list()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new(i18n::t(lang, "container_delete"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} “{name}”?",
                        i18n::t(lang, "container_delete_confirm")
                    ))
                    .color(t.text),
                );
                ui.label(
                    RichText::new(i18n::t(lang, "container_delete_hint"))
                        .size(11.0)
                        .color(t.text_tertiary),
                );
                ui.add_space(space::SM);
                ui.horizontal(|ui| {
                    if widgets::primary_button(ui, i18n::t(lang, "container_delete")).clicked() {
                        confirm = true;
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "cancel")).clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            controller.pending_container_delete = None;
            if let Err(err) = controller.delete_container(id, engine) {
                controller.push_status(format!("Delete failed: {err}"));
            }
        } else if cancel {
            controller.pending_container_delete = None;
        }
    }

    if let Some(id) = controller.pending_container_clear {
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new(i18n::t(lang, "container_clear_data"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(i18n::t(lang, "container_clear_confirm"));
                ui.label(
                    RichText::new(i18n::t(lang, "container_clear_hint"))
                        .size(11.0)
                        .color(t.text_tertiary),
                );
                ui.add_space(space::SM);
                ui.horizontal(|ui| {
                    if widgets::primary_button(ui, i18n::t(lang, "container_clear_data")).clicked()
                    {
                        confirm = true;
                    }
                    if widgets::ghost_button(ui, i18n::t(lang, "cancel")).clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            controller.pending_container_clear = None;
            if let Err(err) = controller.clear_container_data(id, engine) {
                controller.push_status(format!("Clear data failed: {err}"));
            }
        } else if cancel {
            controller.pending_container_clear = None;
        }
    }
}
