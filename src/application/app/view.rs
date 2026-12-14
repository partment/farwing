//! Device-center presentation. Network/account ownership remains in app.rs.
use super::*;
use crate::ui::theme::{
    self, ACCENT as BLUE, AMBER, BG, GREEN, LINE, MUTED, RED, SIDEBAR, SURFACE, TEXT,
};
use egui::{Align, Color32, FontId, RichText, Sense, Stroke, vec2};

mod about;
mod assist;
mod assist_components;
// Installing the service and drivers is part of the Windows setup.
#[cfg(windows)]
mod components;
mod device_card;
mod device_details;
mod device_visuals;
mod devices;
mod diagnostic_export;
mod diagnostics_panel;
mod host_assist;
mod host_settings;
mod logs;
#[cfg(target_os = "macos")]
mod macos_permissions;
mod port_mapping;
mod power;
mod remote_diagnostics;
mod startup;
mod terminal_control;
mod terminal_sessions;
mod update_dialog;
mod wol_setup;

fn singleline_input(value: &mut String) -> egui::TextEdit<'_> {
    crate::ui::controls::singleline(value, crate::ui::controls::HEIGHT)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Mine,
    Assist,
    Favorites,
    Management,
    DeviceDetails,
    Settings,
    Diagnostics,
    Shortcuts,
    Notifications,
    Logs,
    Plugins,
    TerminalSessions,
    About,
}
impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Mine => "我的裝置",
            Self::Assist => "遠端協助",
            Self::Favorites => "常用裝置",
            Self::Management => "全部裝置",
            Self::DeviceDetails => "裝置詳細資料",
            Self::Settings => "連線設定",
            Self::Diagnostics => "本機診斷",
            Self::Shortcuts => "快速鍵設定",
            Self::Notifications => "通知設定",
            Self::Logs => "記錄設定",
            Self::Plugins => "外掛程式管理",
            Self::TerminalSessions => "終端機工作階段",
            Self::About => "關於",
        }
    }
}

#[derive(Default)]
pub(super) struct CenterUi {
    #[cfg(windows)]
    pub(super) components: components::Manager,
    page: Page,
    device_lists: [devices::ListUi; 2],
    detail_id: Option<String>,
    detail_parent: Page,
    wallpapers: crate::application::wallpaper::Wallpapers,
    edit: Option<DeviceEdit>,
    power: Option<power::PowerConfirmation>,
    legal_document: Option<about::LegalDocument>,
    logs: logs::LogUi,
    diagnostics: diagnostics_panel::ViewState,
    wol_setup: wol_setup::ViewState,
    device_card: device_card::ViewState,
    startup: startup::ViewState,
    #[cfg(target_os = "macos")]
    macos_permissions: macos_permissions::ViewState,
    host_assist_password: Option<host_assist::PasswordEditor>,
    host_assist_settings_open: bool,
    host_assist_show_code: bool,
    guest_assist_open: bool,
    /// 远端终端面板本次打开后是否已经自动新建过，避免空列表时反复开窗。
    pub(super) terminal_auto_target: Option<String>,
    /// 当前打开着终端面板的设备，用来告诉服务观察者还在。
    pub(super) terminal_popup_target: Option<String>,
    /// 上一次给终端服务续期的时刻；面板开着时每两秒一次。
    pub(super) terminal_last_touch: Option<Instant>,
    pub(super) shortcuts: crate::application::viewer_shortcuts::Editor,

    plugins: crate::plugins::Manager,
}

struct DeviceEdit {
    device: DeviceInfo,
    alias: String,
    action: EditAction,
}
enum EditAction {
    Rename,
    Remove,
}

/// 详情页标签输入框的草稿：一台设备一份，切设备就换掉。
pub(super) struct TagDraft {
    id: String,
    text: String,
}

impl CenterUi {
    pub(super) fn clear_host_assist(&mut self) {
        self.host_assist_password = None;
        self.host_assist_settings_open = false;
        self.host_assist_show_code = false;
    }
    pub(super) fn open_details(&mut self, id: String) {
        if self.page != Page::DeviceDetails {
            self.detail_parent = self.page;
        }
        self.detail_id = Some(id);
        self.page = Page::DeviceDetails;
    }
    pub(super) fn close_details(&mut self) {
        if self.page == Page::DeviceDetails {
            self.page = self.detail_parent;
        }
        self.detail_id = None;
        self.edit = None;
        self.power = None;
        self.terminal_auto_target = None;
        self.terminal_popup_target = None;
        self.terminal_last_touch = None;
    }
    pub(super) fn finish_device_operation(&mut self) {
        self.edit = None;
        self.power = None;
    }
    pub(super) fn clear_wallpapers(&mut self) {
        self.wallpapers.clear();
    }
    pub(super) fn clear_tag_filters(&mut self) {
        for list in &mut self.device_lists {
            list.clear_tags();
        }
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Monitor,
    Settings,
    Refresh,
    Close,
    Info,
    Assist,
    Star,
    Edit,
    Logout,
    Logs,
    Plugins,
    Keyboard,
    Bell,
    Diagnostics,
    Terminal,
}

pub(super) fn configure_visuals(ctx: &egui::Context) {
    theme::configure(ctx);
}

fn paint_icon(p: &egui::Painter, rect: egui::Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let q = |x, y| c + vec2(x, y);
    let s = Stroke::new(1.5, color);
    match icon {
        Icon::Diagnostics => {
            p.add(egui::Shape::line(
                vec![
                    q(-10.0, 0.0),
                    q(-5.0, 0.0),
                    q(-2.0, -8.0),
                    q(2.0, 8.0),
                    q(5.0, 0.0),
                    q(10.0, 0.0),
                ],
                s,
            ));
        }
        Icon::Keyboard => crate::ui::controls::paint_keyboard(p, rect, color),
        Icon::Bell => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-8., 5.),
                    q(-6., 1.),
                    q(-6., -2.),
                    q(-5., -5.),
                    q(-2., -7.),
                    q(2., -7.),
                    q(5., -5.),
                    q(6., -2.),
                    q(6., 1.),
                    q(8., 5.),
                ],
                s,
            ));
            p.line_segment([q(0., -9.), q(0., -7.)], s);
            p.line_segment([q(-1.5, 8.), q(1.5, 8.)], s);
        }
        Icon::Terminal => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(18.0, 14.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.add(egui::Shape::line(
                vec![q(-5.0, -3.0), q(-1.0, 0.0), q(-5.0, 3.0)],
                s,
            ));
            p.line_segment([q(1.0, 3.0), q(5.0, 3.0)], s);
        }
        Icon::Plugins => {
            crate::plugins::paint_plugin_icon(p, rect, color);
        }
        Icon::Logs => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, vec2(15.0, 19.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            for y in [-5.0, 0.0, 5.0] {
                p.line_segment([q(-4.0, y), q(4.0, y)], s);
            }
        }
        Icon::Assist => {
            p.circle_stroke(q(-4.0, -5.0), 3.0, s);
            p.circle_stroke(q(6.0, -3.0), 2.5, s);
            p.add(egui::Shape::line(
                vec![
                    q(-10.0, 7.0),
                    q(-8.0, 1.0),
                    q(-3.0, 0.0),
                    q(2.0, 3.0),
                    q(3.0, 7.0),
                ],
                s,
            ));
            p.add(egui::Shape::line(
                vec![q(5.0, 2.0), q(9.0, 3.0), q(11.0, 7.0)],
                s,
            ));
        }
        Icon::Star => {
            let points = (0..10)
                .map(|i| {
                    let angle =
                        -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                    let radius = if i % 2 == 0 { 10.0 } else { 4.5 };
                    q(angle.cos() * radius, angle.sin() * radius)
                })
                .collect();
            p.add(egui::Shape::closed_line(points, s));
        }
        Icon::Edit => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-8.0, 8.0),
                    q(-6.0, 2.0),
                    q(5.0, -9.0),
                    q(9.0, -5.0),
                    q(-2.0, 6.0),
                ],
                s,
            ));
        }
        Icon::Monitor => {
            p.rect_stroke(
                egui::Rect::from_center_size(q(0.0, -2.0), vec2(20.0, 14.0)),
                2.0,
                s,
                egui::StrokeKind::Inside,
            );
            p.line_segment([q(0.0, 5.0), q(0.0, 9.0)], s);
            p.line_segment([q(-5.0, 9.0), q(5.0, 9.0)], s);
        }
        Icon::Settings => {
            for (y, knob) in [(-6.0, -3.0), (0.0, 4.0), (6.0, -1.0)] {
                p.line_segment([q(-9.0, y), q(9.0, y)], s);
                p.circle_filled(q(knob, y), 2.5, color);
            }
        }
        Icon::Refresh => {
            let points = (0..=32)
                .map(|i| {
                    let angle = std::f32::consts::FRAC_PI_4
                        + i as f32 / 32.0 * (std::f32::consts::TAU - std::f32::consts::FRAC_PI_4);
                    q(-2.0, 0.0) + vec2(angle.cos(), angle.sin()) * 8.0
                })
                .collect();
            p.add(egui::Shape::line(points, s));
            p.add(egui::Shape::line(
                vec![q(2.0, -4.0), q(6.0, 0.0), q(10.0, -4.0)],
                s,
            ));
        }
        Icon::Close => {
            crate::ui::controls::paint_close(p, rect, color);
        }
        Icon::Info => {
            p.circle_stroke(c, 8.0, s);
            p.circle_filled(q(0.0, -3.5), 1.0, color);
            p.line_segment([q(0.0, 0.0), q(0.0, 4.0)], s);
        }
        Icon::Logout => {
            p.add(egui::Shape::line(
                vec![q(-1.0, -8.0), q(-8.0, -8.0), q(-8.0, 8.0), q(-1.0, 8.0)],
                s,
            ));
            p.line_segment([q(-2.0, 0.0), q(9.0, 0.0)], s);
            p.add(egui::Shape::line(
                vec![q(5.0, -4.0), q(9.0, 0.0), q(5.0, 4.0)],
                s,
            ));
        }
    }
}

fn primary(label: &str) -> egui::Button<'_> {
    crate::ui::controls::primary(label).min_size(vec2(84.0, crate::ui::controls::HEIGHT))
}

fn login_button(label: &str) -> egui::Button<'_> {
    crate::ui::controls::centered_button(label)
}

fn dialog_frame() -> egui::Frame {
    crate::ui::controls::dialog_frame()
}

fn nav_item(
    ui: &mut egui::Ui,
    icon: Icon,
    title: &str,
    count: Option<usize>,
    selected: bool,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::NAV_HEIGHT),
        Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            title,
        )
    });
    if selected || response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(rect, 5.0, if selected { theme::SELECTED } else { SURFACE });
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            theme::CONTROL_RADIUS,
            Stroke::new(1.0, theme::BORDER_FOCUS),
            egui::StrokeKind::Inside,
        );
    }
    paint_icon(
        ui.painter(),
        egui::Rect::from_center_size(rect.left_center() + vec2(20.0, 0.0), vec2(22.0, 22.0)),
        icon,
        if selected { BLUE } else { MUTED },
    );
    ui.painter().text(
        rect.left_center() + vec2(42.0, 0.0),
        egui::Align2::LEFT_CENTER,
        title,
        FontId::proportional(crate::ui::theme::BODY),
        TEXT,
    );
    if let Some(count) = count {
        ui.painter().text(
            rect.right_center() - vec2(12.0, 0.0),
            egui::Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::proportional(crate::ui::theme::SMALL),
            MUTED,
        );
    }
    response.clicked()
}

fn presence_text(state: &PresenceState) -> (&'static str, Color32) {
    match state {
        PresenceState::Connecting => ("本機正在上線", MUTED),
        PresenceState::Online => ("本機已上線", GREEN),
        PresenceState::Reconnecting => ("本機正在重新連線", AMBER),
        PresenceState::Offline => ("本機離線", MUTED),
    }
}

fn form_row(ui: &mut egui::Ui, label: &str, hint: &str, content: impl FnOnce(&mut egui::Ui)) {
    form_row_content(ui, label, hint, content);
    ui.separator();
}

fn form_row_content(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    content: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        let label_width = (ui.available_width() - 258.0).max(160.0);
        ui.allocate_ui_with_layout(
            vec2(label_width, 52.0),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.label(RichText::new(label).size(crate::ui::theme::BODY));
                if !hint.is_empty() {
                    ui.label(
                        RichText::new(hint)
                            .size(crate::ui::theme::SMALL)
                            .color(MUTED),
                    );
                }
            },
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), content);
    });
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(20.0);
    ui.label(
        RichText::new(title)
            .size(crate::ui::theme::SECTION)
            .strong(),
    );
    ui.add_space(8.0);
}

fn login_scan_placeholder(p: &egui::Painter, rect: egui::Rect) {
    let c = rect.center();
    let corner = Stroke::new(2.0, crate::ui::theme::BORDER_FOCUS);
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let edge = c + vec2(x * 48.0, y * 48.0);
        p.add(egui::Shape::line(
            vec![edge - vec2(x * 15.0, 0.0), edge, edge - vec2(0.0, y * 15.0)],
            corner,
        ));
    }
    p.rect_stroke(
        egui::Rect::from_center_size(c, vec2(38.0, 64.0)),
        6.0,
        Stroke::new(2.0, BLUE),
        egui::StrokeKind::Inside,
    );
    p.line_segment(
        [c + vec2(-6.0, -23.0), c + vec2(6.0, -23.0)],
        Stroke::new(2.0, BLUE),
    );
    p.circle_filled(c + vec2(0.0, 24.0), 2.0, BLUE);
}

fn login_qr_area(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    loading: bool,
) -> egui::Rect {
    // Reserve the same square exactly once for every state. Drawing into it
    // must not advance the cursor again (Ui::put does), nor negotiate a Frame
    // width with the wider login column.
    let (rect, _) = ui.allocate_exact_size(
        vec2(theme::AUTH_QR_SIZE, theme::AUTH_QR_SIZE),
        Sense::hover(),
    );
    if let Some(texture) = texture {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, Color32::WHITE);
        ui.painter().image(
            texture.id(),
            rect.shrink(12.0),
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, crate::ui::theme::SIDEBAR);
        ui.painter().rect_stroke(
            rect,
            theme::CONTROL_RADIUS,
            Stroke::new(1.0, LINE),
            egui::StrokeKind::Inside,
        );
        if loading {
            egui::Spinner::new().paint_at(
                ui,
                egui::Rect::from_center_size(rect.center(), vec2(28.0, 28.0)),
            );
        } else {
            login_scan_placeholder(ui.painter(), rect);
        }
    }
    rect
}

fn login_surface(
    root: &mut egui::Ui,
    brand_texture: &egui::TextureHandle,
    mut content: impl FnMut(&mut egui::Ui, LoginMethod),
) {
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(BG).inner_margin(24))
        .show(root, |ui| {
            let bounds = ui.available_rect_before_wrap();
            let card = egui::Rect::from_center_size(
                bounds.center(),
                vec2(
                    800.0_f32.min(bounds.width()),
                    510.0_f32.min(bounds.height()),
                ),
            );
            let painter = ui.painter();
            painter.rect_filled(
                card.translate(vec2(0.0, 8.0)),
                theme::PANEL_RADIUS,
                Color32::from_black_alpha(28),
            );
            painter.rect_filled(card, theme::PANEL_RADIUS, crate::ui::theme::SURFACE);
            painter.rect_stroke(
                card,
                theme::PANEL_RADIUS,
                Stroke::new(1.0, LINE),
                egui::StrokeKind::Inside,
            );
            let title = painter.layout_no_wrap(
                crate::APP_NAME.into(),
                FontId::proportional(crate::ui::theme::TITLE),
                TEXT,
            );
            let brand_width = 36.0 + 12.0 + title.size().x;
            let brand = egui::Rect::from_min_size(
                egui::pos2(card.center().x - brand_width * 0.5, card.top() + 34.0),
                vec2(36.0, 36.0),
            );
            crate::ui::branding::paint(painter, brand, brand_texture);
            painter.galley(
                brand.right_center() + vec2(12.0, -title.size().y * 0.5),
                title,
                TEXT,
            );
            painter.vline(
                card.center().x,
                (card.top() + 106.0)..=(card.bottom() - 34.0),
                Stroke::new(1.0, LINE),
            );
            for (method, center_x, heading) in [
                (
                    LoginMethod::Qr,
                    card.center().x - 192.0,
                    "掃描 QR Code 登入",
                ),
                (LoginMethod::Phone, card.center().x + 192.0, "簡訊登入"),
            ] {
                let column = egui::Rect::from_min_max(
                    egui::pos2(center_x - 160.0, card.top() + 104.0),
                    egui::pos2(center_x + 160.0, card.bottom() - 24.0),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt(heading)
                        .max_rect(column)
                        .layout(egui::Layout::top_down(Align::Center)),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.label(
                            RichText::new(heading)
                                .size(crate::ui::theme::SECTION)
                                .strong(),
                        );
                        ui.add_space(18.0);
                        content(ui, method);
                    },
                );
            }
        });
}

#[derive(Default, PartialEq, Eq)]
enum QrAction {
    #[default]
    None,
    Start,
}

fn qr_form(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    running: bool,
    enabled: bool,
    status: &str,
    error: Option<&str>,
) -> QrAction {
    let rect = login_qr_area(ui, texture, running);
    let mut action = QrAction::None;
    if !running && error.is_some() {
        ui.painter()
            .rect_filled(rect, theme::CONTROL_RADIUS, Color32::from_black_alpha(205));
        let button = egui::Rect::from_center_size(
            rect.center(),
            vec2(theme::AUTH_CODE_ACTION_WIDTH, theme::CONTROL_HEIGHT),
        );
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("qr-refresh-overlay")
                .max_rect(button)
                .layout(egui::Layout::top_down(Align::Center)),
        );
        if overlay
            .add_enabled(
                enabled,
                login_button(if texture.is_some() {
                    "重新整理 QR Code"
                } else {
                    "重新登入"
                })
                .fill(BLUE)
                .stroke(Stroke::NONE)
                .min_size(button.size()),
            )
            .clicked()
        {
            action = QrAction::Start;
        }
    }
    ui.add_space(12.0);
    let message = error.unwrap_or(if status.is_empty() {
        "使用 手機上的 UU 遠端掃描 QR Code"
    } else {
        status
    });
    ui.add_sized(
        [ui.available_width(), 20.0],
        egui::Label::new(
            RichText::new(message)
                .size(theme::COMPACT_TEXT)
                .color(if error.is_some() { AMBER } else { MUTED }),
        )
        .truncate(),
    );
    action
}
impl DeviceCenterApp {
    fn needs_login(&self) -> bool {
        self.devices.is_none() && self.catalog.is_none()
    }

    pub(super) fn draw_center(&mut self, ui: &mut egui::Ui) {
        self.center_ui.wallpapers.poll(ui.ctx());
        if self.needs_login() {
            if self.login_restoring {
                self.loading_page(ui);
            } else {
                self.login_page(ui);
            }
            return;
        }
        // Reconcile navigation before choosing the panel margins. A removed
        // device must not leave an empty, edge-to-edge detail page behind.
        self.reconcile_device_details();
        let previous_page = self.center_ui.page;
        self.draw_navigation(ui);
        #[cfg(target_os = "linux")]
        self.file_transfer_fuse_bar(ui);
        if self.center_ui.page != previous_page
            && matches!(self.center_ui.page, Page::Assist | Page::Favorites)
        {
            self.request_assist_refresh();
        }
        if self.center_ui.page != Page::Shortcuts {
            self.center_ui.shortcuts.reset();
        }
        if self.center_ui.page != Page::DeviceDetails {
            self.center_ui.detail_id = None;
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(
                if self.center_ui.page == Page::DeviceDetails {
                    egui::Margin::ZERO
                } else {
                    egui::Margin::symmetric(28, 24)
                },
            ))
            .show(ui, |ui| {
                if self.center_ui.page == Page::DeviceDetails {
                    self.device_details_page(ui);
                } else if self.center_ui.page == Page::Settings {
                    self.settings_page(ui);
                } else if self.center_ui.page == Page::Diagnostics {
                    self.diagnostics_page(ui);
                } else if self.center_ui.page == Page::Shortcuts {
                    self.shortcuts_page(ui);
                } else if self.center_ui.page == Page::Notifications {
                    self.notifications_page(ui);
                } else if self.center_ui.page == Page::Logs {
                    self.logs_page(ui);
                } else if self.center_ui.page == Page::Plugins {
                    self.center_ui.plugins.show(ui);
                } else if self.center_ui.page == Page::About {
                    self.about_page(ui);
                } else if self.center_ui.page == Page::Management {
                    self.management_page(ui);
                } else if self.center_ui.page == Page::TerminalSessions {
                    self.terminal_sessions_page(ui);
                } else if matches!(self.center_ui.page, Page::Assist | Page::Favorites) {
                    self.assist_page(ui, self.center_ui.page == Page::Favorites);
                } else {
                    self.devices_page(ui);
                }
            });
    }

    /// 主界面顶部的一条 FUSE 状态栏：显示挂载点，并提供一个非模态的「结束」。
    #[cfg(target_os = "linux")]
    fn file_transfer_fuse_bar(&mut self, ui: &mut egui::Ui) {
        let mounted = crate::features::file_transfer::fuse::mounted_path();
        if mounted.is_none() && !self.fuse_busy {
            return;
        }
        egui::Panel::top("file-transfer-fuse-bar")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.fuse_busy {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(
                            RichText::new(if mounted.is_some() {
                                "正在結束掛載…"
                            } else {
                                "正在掛載遠端檔案…"
                            })
                            .size(theme::SMALL)
                            .color(MUTED),
                        );
                        return;
                    }
                    let Some(path) = mounted else { return };
                    ui.label(RichText::new("遠端檔案已掛載").strong().size(theme::SMALL));
                    ui.add_space(8.0);
                    let shown = path.display().to_string();
                    ui.add(
                        egui::Label::new(RichText::new(&shown).size(theme::SMALL).color(MUTED))
                            .truncate(),
                    )
                    .on_hover_text(&shown);
                    // 写进挂载点的文件是先落本地、再由后台传回被控端的：拷贝在
                    // 文件管理器里瞬间就完了，真正在传的是这里。失败也报在这儿
                    // （本地那份还在，下次写同一个文件会再传）。
                    let (uploads, upload_error) =
                        crate::features::file_transfer::fuse::upload_progress();
                    if !uploads.is_empty() {
                        ui.add_space(12.0);
                        let shown = uploads
                            .iter()
                            .take(2)
                            .map(|item| {
                                let name = item
                                    .path
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or(item.path.as_str());
                                let retry = if item.attempt > 1 {
                                    format!("（第 {} 次）", item.attempt)
                                } else {
                                    String::new()
                                };
                                format!(
                                    "{name} {:.1}/{:.1} MB{retry}",
                                    item.sent as f64 / 1048576.0,
                                    item.total as f64 / 1048576.0
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("、");
                        let suffix = if uploads.len() > 2 {
                            format!(" 等 {} 個檔案", uploads.len())
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!("正在傳回被控端：{shown}{suffix}"))
                                .size(theme::SMALL)
                                .color(theme::AMBER),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(400));
                    } else if let Some(error) = upload_error {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(format!("上次傳回被控端失敗：{error}"))
                                .size(theme::SMALL)
                                .color(theme::RED),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 非模态：不弹确认框，点了直接卸载。
                        if ui.add(crate::ui::controls::secondary("結束")).clicked() {
                            self.unmount_file_transfer_fuse();
                        }
                    });
                });
            });
    }

    fn draw_navigation(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("center-navigation")
            .resizable(false)
            .default_size(theme::SIDEBAR_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(12, 20)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let (row, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                let response = response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("在 GitHub 查看 OpenUUYC");
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        "在 GitHub 查看 OpenUUYC",
                    )
                });
                let title_color = if response.hovered() { BLUE } else { TEXT };
                if response.clicked() {
                    ui.ctx()
                        .open_url(egui::OpenUrl::new_tab("https://github.com/djkcyl/openuuyc"));
                }
                let title = ui.painter().layout_no_wrap(
                    crate::APP_NAME.into(),
                    FontId::proportional(crate::ui::theme::BRAND),
                    title_color,
                );
                let width = 30.0 + 8.0 + title.size().x;
                let icon = egui::Rect::from_min_size(
                    egui::pos2(row.center().x - width * 0.5, row.center().y - 15.0),
                    vec2(30.0, 30.0),
                );
                crate::ui::branding::paint(ui.painter(), icon, &self.brand_texture);
                ui.painter().galley(
                    icon.right_center() + vec2(8.0, -title.size().y * 0.5),
                    title,
                    title_color,
                );
                ui.add_space(24.0);
                let footer = if cfg!(windows) { 130.0 } else { 92.0 };
                egui::ScrollArea::vertical()
                    .id_salt("device-center-nav")
                    .auto_shrink([false, true])
                    .max_height((ui.available_height() - footer).max(theme::NAV_HEIGHT))
                    .show(ui, |ui| self.navigation_items(ui));
                ui.with_layout(egui::Layout::bottom_up(Align::Min), |ui| {
                    self.draw_account_footer(ui);
                    ui.add_space(8.0);
                    #[cfg(windows)]
                    {
                        let active = self
                            .host
                            .as_ref()
                            .is_some_and(|h| h.status().session_active);
                        self.center_ui.components.button(ui, active);
                    }
                });
            });
    }

    fn navigation_items(&mut self, ui: &mut egui::Ui) {
        // Keep the account controls reachable on smaller windows.
        ui.spacing_mut().item_spacing.y = 3.0;
        let count = self
            .devices
            .as_ref()
            .map(|list| {
                list.my_binded_devices
                    .iter()
                    .filter(|d| self.show_in_watching_list(d))
                    .count()
            })
            .unwrap_or_default();
        if nav_item(
            ui,
            Icon::Monitor,
            "我的裝置",
            Some(count),
            self.center_ui.page == Page::Mine
                || (self.center_ui.page == Page::DeviceDetails
                    && self.center_ui.detail_parent == Page::Mine),
        ) {
            self.center_ui.page = Page::Mine;
        }
        if nav_item(
            ui,
            Icon::Monitor,
            "全部裝置",
            self.catalog.as_ref().map(|c| c.groups.entries().count()),
            self.center_ui.page == Page::Management
                || (self.center_ui.page == Page::DeviceDetails
                    && self.center_ui.detail_parent == Page::Management),
        ) {
            self.center_ui.page = Page::Management;
        }
        let terminals = crate::features::host::terminal::running();
        ui.add_space(14.0);
        ui.label(RichText::new("遠端存取").small().color(MUTED));
        if nav_item(
            ui,
            Icon::Terminal,
            "終端機工作階段",
            (terminals > 0).then_some(terminals),
            self.center_ui.page == Page::TerminalSessions,
        ) {
            self.center_ui.page = Page::TerminalSessions;
        }
        ui.add_space(14.0);
        ui.label(RichText::new("遠端協助").small().color(MUTED));
        if nav_item(
            ui,
            Icon::Assist,
            "提供協助",
            None,
            self.center_ui.page == Page::Assist,
        ) {
            self.center_ui.page = Page::Assist;
            self.request_assist_refresh();
        }
        if nav_item(
            ui,
            Icon::Star,
            "常用裝置",
            self.assist.lists.as_ref().map(|l| l.favorites.len()),
            self.center_ui.page == Page::Favorites,
        ) {
            self.center_ui.page = Page::Favorites;
            self.request_assist_refresh();
        }
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(8.0);
        if nav_item(
            ui,
            Icon::Settings,
            Page::Settings.title(),
            None,
            self.center_ui.page == Page::Settings,
        ) {
            self.center_ui.page = Page::Settings;
        }
        if nav_item(
            ui,
            Icon::Keyboard,
            Page::Shortcuts.title(),
            None,
            self.center_ui.page == Page::Shortcuts,
        ) {
            self.center_ui.page = Page::Shortcuts;
        }
        if nav_item(
            ui,
            Icon::Bell,
            Page::Notifications.title(),
            None,
            self.center_ui.page == Page::Notifications,
        ) {
            self.center_ui.page = Page::Notifications;
        }
        if nav_item(
            ui,
            Icon::Plugins,
            "外掛程式管理",
            None,
            self.center_ui.page == Page::Plugins,
        ) {
            self.center_ui.page = Page::Plugins;
        }
        if nav_item(
            ui,
            Icon::Logs,
            "記錄設定",
            None,
            self.center_ui.page == Page::Logs,
        ) {
            self.center_ui.page = Page::Logs;
        }
        if nav_item(
            ui,
            Icon::Diagnostics,
            "本機診斷",
            None,
            self.center_ui.page == Page::Diagnostics,
        ) {
            self.center_ui.page = Page::Diagnostics;
        }
        if nav_item(
            ui,
            Icon::Info,
            "關於",
            None,
            self.center_ui.page == Page::About,
        ) {
            self.center_ui.page = Page::About;
            self.center_ui.legal_document = None;
        }
    }

    fn draw_account_footer(&mut self, ui: &mut egui::Ui) {
        let (bounds, _) = ui.allocate_exact_size(vec2(ui.available_width(), 76.0), Sense::hover());
        let left = bounds.left() + 6.0;
        let right = bounds.right() - 6.0;
        ui.painter()
            .hline(left..=right, bounds.top(), Stroke::new(1.0, LINE));

        let account = if self.logout_pending {
            "正在登出…"
        } else if self.account_name.trim().is_empty() {
            "已登入"
        } else {
            &self.account_name
        };
        let account = self
            .membership_profile
            .as_ref()
            .filter(|_| !self.logout_pending)
            .and_then(|rx| rx.borrow().and_then(|profile| profile.tier))
            .map(|tier| format!("{account} · {}", tier.label()))
            .unwrap_or_else(|| account.to_owned());
        let account_row = egui::Rect::from_min_max(
            egui::pos2(left, bounds.top() + 16.0),
            egui::pos2(right - 34.0, bounds.top() + 44.0),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(account_row)
                .layout(egui::Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&account)
                            .size(crate::ui::theme::BODY)
                            .color(TEXT),
                    )
                    .truncate(),
                )
                .on_hover_text(account);
            },
        );

        let exit = egui::Rect::from_center_size(
            egui::pos2(right - 12.0, account_row.center().y),
            vec2(28.0, 28.0),
        );
        if self.logout_pending {
            egui::Spinner::new().paint_at(ui, exit.shrink(5.0));
        } else {
            let response = ui
                .interact(exit, ui.id().with("account-logout"), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("登出");
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "登出"));
            if response.hovered() {
                ui.painter().rect_filled(exit, 5.0, SURFACE);
            }
            paint_icon(
                ui.painter(),
                exit,
                Icon::Logout,
                if response.hovered() { TEXT } else { MUTED },
            );
            if response.clicked() {
                self.logout();
            }
        }

        let (presence, color) = if self.host.as_ref().is_some_and(|h| h.status().connected) {
            ("正在接受遠端控制", GREEN)
        } else {
            presence_text(&self.presence)
        };
        let baseline = bounds.top() + 62.0;
        ui.painter()
            .circle_filled(egui::pos2(left + 3.0, baseline), 3.0, color);
        let presence_rect = ui.painter().text(
            egui::pos2(left + 13.0, baseline),
            egui::Align2::LEFT_CENTER,
            presence,
            FontId::proportional(crate::ui::theme::TINY),
            MUTED,
        );
        self.draw_version(
            ui,
            egui::Rect::from_min_max(
                egui::pos2((presence_rect.right() + 8.0).min(right), baseline - 11.0),
                egui::pos2(right, baseline + 11.0),
            ),
        );
    }

    fn draw_version(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        use super::updates::State;
        let current = format!("v{}", env!("CARGO_PKG_VERSION"));
        let (label, color, mut hint, destination) = match &self.updates.state {
            State::Checking => (
                "檢查中…".into(),
                MUTED,
                format!("目前版本 {current}，正在檢查更新…"),
                None,
            ),
            State::Current => (
                current.clone(),
                MUTED,
                format!(
                    "目前版本 {current}，已是最新{}，按一下重新檢查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::Ahead => (
                current.clone(),
                MUTED,
                format!(
                    "目前版本 {current} 高於 GitHub 最新{}，按一下重新檢查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::NoRelease => (
                current.clone(),
                MUTED,
                format!(
                    "目前版本 {current}，目前沒有公開{}，按一下重新檢查",
                    self.updates.release_label()
                ),
                None,
            ),
            State::Disabled => (
                current.clone(),
                MUTED,
                format!("目前版本 {current}\n本分支不檢查上游的發布"),
                None,
            ),
            State::Failed(error) => (
                format!("{current} !"),
                AMBER,
                format!("目前版本 {current}\n檢查更新失敗：{error}\n按一下再試一次"),
                None,
            ),
            State::Available {
                version,
                url,
                prerelease,
                ..
            } => {
                let label = format!("↑ v{version}");
                (
                    if label.chars().count() <= 10 {
                        label
                    } else {
                        "有新版本".into()
                    },
                    BLUE,
                    format!(
                        "發現{} v{version}（目前 {current}）\n按一下查看更新內容",
                        if *prerelease {
                            "測試版"
                        } else {
                            "新版本"
                        }
                    ),
                    Some(url.clone()),
                )
            }
        };
        let checking = matches!(self.updates.state, State::Checking);
        let wait = self.updates.retry_wait();
        let enabled = !checking && (destination.is_some() || wait == 0);
        if !checking && destination.is_none() && wait > 0 {
            hint.push_str(&format!("\n{wait} 秒後可重新檢查"));
        }
        let mut job = egui::text::LayoutJob::simple_singleline(
            label,
            FontId::proportional(crate::ui::theme::TINY),
            Color32::PLACEHOLDER,
        );
        job.wrap.max_width = rect.width().max(0.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let text = ui.painter().layout_job(job);
        let text_size = text.size();
        let hit_rect = egui::Rect::from_min_size(
            rect.right_center() - vec2(text_size.x, text_size.y * 0.5),
            text_size,
        )
        .expand(2.0)
        .intersect(rect)
        .intersect(ui.clip_rect());
        let response = ui
            .interact(
                hit_rect,
                ui.id().with("check-release"),
                if enabled {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            )
            .on_hover_text(hint);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, "檢查更新")
        });
        let response = if enabled {
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            response
        };
        ui.painter()
            .with_clip_rect(rect.intersect(ui.clip_rect()))
            .galley(
                rect.right_center() - vec2(text_size.x, text_size.y * 0.5),
                text,
                if enabled && response.hovered() {
                    BLUE
                } else {
                    color
                },
            );
        if response.clicked() {
            if destination.is_some() {
                self.updates.dialog_open = true;
            } else {
                self.updates.request(ui.ctx());
            }
        }
    }

    fn alert(&mut self, ui: &mut egui::Ui) {
        self.power_results(ui);
        crate::ui::controls::progress_notice(
            ui.ctx(),
            "device-operation-progress",
            "裝置操作",
            self.mutation_pending.then_some("正在處理…"),
        );
        if self.status.kind.is_alert() {
            let icon = match self.status.kind {
                StatusKind::Notice => crate::ui::controls::DialogIcon::Info,
                StatusKind::Error => crate::ui::controls::DialogIcon::Error,
                _ => crate::ui::controls::DialogIcon::Warning,
            };
            crate::ui::controls::notice(
                ui.ctx(),
                "device-center-status",
                "操作提示",
                icon,
                self.status.text.clone(),
            );
            self.status = StatusMessage::info("");
        }
    }

    fn active_view(&mut self, ui: &mut egui::Ui) {
        if self.viewers.active.len() > 1 {
            let mut close = None;
            ui.menu_button(
                format!("觀看視窗（{}）", self.viewers.active.len()),
                |ui| {
                    for session in &self.viewers.active {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    !session.closing,
                                    crate::ui::controls::secondary(&format!(
                                        "{} · {}",
                                        session.alias,
                                        session.device_id.as_deref().unwrap_or("協助連線")
                                    )),
                                )
                                .clicked()
                            {
                                session.handle.focus();
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    !session.closing,
                                    crate::ui::controls::secondary(if session.closing {
                                        "正在關閉"
                                    } else {
                                        "中斷連線"
                                    }),
                                )
                                .clicked()
                            {
                                close = Some(session.key.clone());
                                ui.close();
                            }
                        });
                    }
                },
            );
            if let Some(key) = close {
                if let Some(session) = self.viewers.active.iter_mut().find(|s| s.key == key) {
                    session.handle.request_close();
                    session.closing = true;
                }
            }
            if ui
                .add_enabled(
                    self.viewers.active.iter().any(|s| !s.closing),
                    crate::ui::controls::secondary("結束全部觀看"),
                )
                .clicked()
            {
                self.stop_viewer();
            }
            return;
        }
        let Some(session) = self.viewers.active.first() else {
            return;
        };
        let closing = session.closing;
        let key = session.key.clone();
        let alias = session.alias.clone();
        // Inline in the existing right-aligned header; never add a session row
        // above the device list or assistance form.
        if ui
            .add_enabled(!closing, crate::ui::controls::secondary("結束觀看"))
            .clicked()
        {
            if let Some(session) = self.viewers.active.iter_mut().find(|s| s.key == key) {
                session.handle.request_close();
                session.closing = true;
            }
        }
        let text = if closing {
            format!("正在關閉  {alias}")
        } else {
            format!("觀看視窗已開啟  ·  {alias}")
        };
        ui.add_sized(
            [
                ui.available_width()
                    .min(crate::ui::theme::SESSION_STATUS_WIDTH)
                    .max(0.),
                crate::ui::theme::CONTROL_HEIGHT,
            ],
            egui::Label::new(
                RichText::new(&text)
                    .size(crate::ui::theme::SMALL)
                    .color(MUTED),
            )
            .truncate(),
        )
        .on_hover_text(text);
    }

    fn empty_state(&mut self, ui: &mut egui::Ui, title: &str, action: Option<&str>) -> bool {
        ui.add_space(56.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
            paint_icon(ui.painter(), rect, Icon::Monitor, MUTED);
            ui.add_space(10.0);
            ui.label(
                RichText::new(title)
                    .size(crate::ui::theme::DIALOG_TITLE)
                    .strong(),
            );
            let clicked = action.is_some_and(|label| {
                ui.add_space(16.0);
                ui.add(crate::ui::controls::secondary(label)).clicked()
            });
            if self.devices.is_none() && !self.refresh_pending {
                ui.add_space(16.0);
                if ui
                    .add_enabled(
                        !self.login_running && !self.logout_pending && !self.has_viewers(),
                        primary("重新整理"),
                    )
                    .clicked()
                {
                    self.request_refresh();
                }
            }
            clicked
        })
        .inner
    }

    fn shortcuts_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new(Page::Shortcuts.title())
                .size(theme::TITLE)
                .strong(),
        );
        ui.add_space(18.0);
        crate::ui::controls::page_scroll("center-shortcuts-scroll").show(ui, |ui| {
            self.center_ui.shortcuts.draw(ui);
        });
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        let original_media = self.media;
        let original_window_mode = self.viewer_window_mode;
        ui.label(
            RichText::new(Page::Settings.title())
                .size(crate::ui::theme::TITLE)
                .strong(),
        );
        ui.add_space(18.0);
        self.alert(ui);
        crate::ui::controls::page_scroll("center-settings-scroll").show(ui, |ui| {
            #[cfg(target_os = "macos")]
            self.center_ui.macos_permissions.show(ui);
            self.startup_settings(ui);
            self.host_settings(ui);
            self.device_card_settings(ui);
            section(ui, "主控端設定");
            form_row(
                ui,
                "全螢幕浮動按鈕",
                if cfg!(target_os = "macos") {
                    "開啟後，改用右側的圓形按鈕展開工具列。關閉時，將指標停在螢幕頂端即可展開。"
                } else {
                    "使用觸控全螢幕時，點一下右側的圓形按鈕即可展開工具列。"
                },
                |ui| {
                    crate::ui::controls::switch(ui, &mut self.media.fullscreen_floating_ball);
                },
            );
            form_row(
                ui,
                "裝置視窗模式",
                "僅影響新連線。現有觀看視窗保持不變",
                |ui| {
                    egui::ComboBox::from_id_salt("viewer-window-mode")
                        .width(238.0)
                        .selected_text(self.viewer_window_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in [
                                crate::application::viewer::ViewerWindowMode::Shared,
                                crate::application::viewer::ViewerWindowMode::Separate,
                            ] {
                                ui.selectable_value(
                                    &mut self.viewer_window_mode,
                                    mode,
                                    mode.label(),
                                );
                            }
                        });
                },
            );
            form_row(
                ui,
                "串流影格率",
                "以遠端實際更新率為準",
                |ui| {
                    egui::ComboBox::from_id_salt("center-fps")
                        .width(238.0)
                        .selected_text(self.media.frame_rate.label(self.local_display))
                        .show_ui(ui, |ui| {
                            for choice in FrameRateChoice::available(self.local_display) {
                                ui.selectable_value(
                                    &mut self.media.frame_rate,
                                    choice,
                                    choice.label(self.local_display),
                                );
                            }
                        });
                },
            );
            form_row(
                ui,
                "編碼格式",
                if self.media.codec.restricted() {
                    "已固定，可在進階限制中調整"
                } else {
                    "無法使用時會自動改用其他選項。重新連線後生效。"
                },
                |ui| {
                    if self.media.codec.restricted() {
                        ui.label(self.media.codec.label());
                        return;
                    }
                    egui::ComboBox::from_id_salt("center-codec")
                        .width(238.0)
                        .selected_text(self.media.codec.label())
                        .show_ui(ui, |ui| {
                            for choice in CodecPreference::PREFERRED {
                                ui.selectable_value(&mut self.media.codec, choice, choice.label());
                            }
                        });
                },
            );
            form_row(
                ui,
                "解碼器",
                "僅影響本機播放。重新連線後生效",
                |ui| {
                    if self.media.decoder.mode.hardware() {
                        self.media_inventory.draw(
                            ui,
                            "center-decoder-gpu",
                            &mut self.media.decoder.gpu,
                            false,
                        );
                    } else {
                        ui.label("僅軟體解碼");
                    }
                },
            );
            let restriction = super::media_preferences::limits_title(
                self.media.decoder.mode,
                self.media
                    .codec
                    .restricted()
                    .then(|| self.media.codec.label()),
            );
            egui::CollapsingHeader::new(restriction)
                .id_salt("controller-codec-limits")
                .show(ui, |ui| {
                    form_row(ui, "解碼方式", "", |ui| {
                        egui::ComboBox::from_id_salt("center-decoder")
                            .width(238.)
                            .selected_text(self.media.decoder.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in crate::media::selection::ProcessingMode::ALL {
                                    ui.selectable_value(
                                        &mut self.media.decoder.mode,
                                        mode,
                                        mode.label(),
                                    );
                                }
                            });
                    });
                    form_row(ui, "格式限制", "", |ui| {
                        egui::ComboBox::from_id_salt("center-codec-only")
                            .width(238.)
                            .selected_text(if self.media.codec.restricted() {
                                self.media.codec.label()
                            } else {
                                "不限制"
                            })
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(!self.media.codec.restricted(), "不限制")
                                    .clicked()
                                {
                                    self.media.codec = CodecPreference::Auto;
                                }
                                for codec in CodecPreference::ONLY {
                                    ui.selectable_value(
                                        &mut self.media.codec,
                                        codec,
                                        codec.label(),
                                    );
                                }
                            });
                    });
                });
            if cfg!(not(windows)) {
                form_row(
                    ui,
                    "零複製解碼",
                    "讓顯示卡直接讀取解碼後的畫面，減少記憶體複製。",
                    |ui| {
                        ui.checkbox(&mut self.media.zero_copy, "啟用");
                    },
                );
            }
            form_row(
                ui,
                "連線方式",
                "自動模式支援直連與轉送切換",
                |ui| {
                    egui::ComboBox::from_id_salt("center-route")
                        .width(238.0)
                        .selected_text(self.media.transport.label())
                        .show_ui(ui, |ui| {
                            for choice in [
                                TransportChoice::Auto,
                                TransportChoice::P2p,
                                TransportChoice::Relay,
                            ] {
                                ui.selectable_value(
                                    &mut self.media.transport,
                                    choice,
                                    choice.label(),
                                );
                            }
                        });
                },
            );
            #[cfg(windows)]
            {
                let active = self
                    .host
                    .as_ref()
                    .is_some_and(|h| h.status().session_active);
                self.center_ui.components.management(ui, active);
            }
        });
        if self.viewer_window_mode != original_window_mode
            && let Err(error) = self.viewer_window_mode.save()
        {
            self.viewer_window_mode = original_window_mode;
            self.status = StatusMessage::error(format!("儲存裝置視窗模式失敗：{error:#}"));
        }
        if self.media != original_media {
            // 零拷贝开关是进程内生效的（解码器建池子时读），保存的同时就换过来。
            crate::media::preferences::set_decoder_zero_copy(self.media.zero_copy);
            if let Err(error) = crate::media::preferences::save(self.media) {
                self.media = original_media;
                self.status = StatusMessage::error(format!("儲存編解碼設定失敗：{error:#}"));
            }
        }
    }

    pub(super) fn draw_dialogs(&mut self, ctx: &egui::Context) {
        if self.exit_requested {
            return;
        }
        if self.host_assist_dialog(ctx) {
            return;
        }
        if self.needs_login() {
            self.logout_confirmation = false;
            self.takeover_confirmation = None;
            return;
        }
        if self.takeover_confirmation.is_some() {
            self.takeover_dialog(ctx);
            return;
        }
        if self.center_ui.power.is_some() {
            self.power_confirmation(ctx);
        } else if self.center_ui.edit.is_some() {
            self.device_edit_dialog(ctx);
        } else if self.tag_sync.is_some() {
            self.tag_sync_dialog(ctx);
        }
        if self.logout_confirmation {
            self.logout_dialog(ctx);
        }
        if self.center_ui.edit.is_none()
            && self.center_ui.power.is_none()
            && self.center_ui.page != Page::DeviceDetails
            && !self.logout_confirmation
        {
            self.assist_dialogs(ctx);
        }
    }

    fn takeover_dialog(&mut self, ctx: &egui::Context) {
        let Some((generation, device, audio_only)) = self.takeover_confirmation.take() else {
            return;
        };
        if generation != self.login_generation || self.logout_pending || self.mutation_pending {
            return;
        }
        match crate::session::controller::takeover::confirmation(ctx, &device) {
            Some(true) => {
                if !self.is_viewing_target(&device.device_id) {
                    self.status =
                        StatusMessage::warning("裝置已不在可觀看清單中，請重新整理後再試一次");
                } else if let Some(issue) = self.viewer_action_issue(&device) {
                    self.status = StatusMessage::warning(issue);
                } else {
                    let approval =
                        crate::session::controller::takeover::Approval::confirmed(&device);
                    self.spawn_viewer_with_takeover(
                        display_alias(&device).to_owned(),
                        Some(device.device_id),
                        None,
                        Some(approval),
                        audio_only,
                    );
                }
            }
            Some(false) => {}
            None => self.takeover_confirmation = Some((generation, device, audio_only)),
        }
    }

    fn device_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.center_ui.edit.take() else {
            return;
        };
        let mut commit = false;
        let mut cancel = false;
        let rename = matches!(edit.action, EditAction::Rename);
        let response = egui::Modal::new(egui::Id::new("edit-account-device"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(450.0);
                cancel = crate::ui::controls::dialog_header(
                    ui,
                    if rename {
                        "重新命名裝置"
                    } else {
                        "從帳號移除裝置？"
                    },
                    if rename {
                        crate::ui::controls::DialogIcon::Edit
                    } else {
                        crate::ui::controls::DialogIcon::Warning
                    },
                    true,
                );
                ui.add(egui::Label::new(display_alias(&edit.device)).wrap());
                ui.label(
                    RichText::new(&edit.device.device_id)
                        .monospace()
                        .small()
                        .color(MUTED),
                );
                ui.add_space(12.0);
                if rename {
                    ui.add_sized(
                        [ui.available_width(), theme::CONTROL_HEIGHT],
                        singleline_input(&mut edit.alias).hint_text("裝置名稱"),
                    );
                    crate::ui::controls::observe_form_notice(
                        ui.ctx(),
                        "device-name-validation",
                        "名稱無效",
                        crate::ui::controls::DialogIcon::Warning,
                        edit.alias
                            .chars()
                            .any(char::is_control)
                            .then_some("名稱不能包含換行或控制字元"),
                    );
                    if let Some(catalog) = &self.catalog
                        && edit.device.device_id == catalog.groups.current_device_id
                        && ui
                            .button(format!("使用短名  {}", catalog.suggested_name))
                            .clicked()
                    {
                        edit.alias = catalog.suggested_name.clone();
                    }
                } else {
                    if self.viewer_for_device(&edit.device.device_id).is_some() {
                        ui.colored_label(AMBER, "目前觀看將結束。");
                    }
                }
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(
                        crate::ui::controls::DialogAction::new(if rename {
                            "儲存名稱"
                        } else {
                            "確認移除"
                        })
                        .enabled(
                            !self.mutation_pending
                                && (!rename
                                    || (!edit.alias.trim().is_empty()
                                        && edit.alias != edit.device.alias
                                        && !edit.alias.chars().any(char::is_control))),
                        )
                        .danger(!rename),
                    ),
                    Some("取消"),
                );
                commit = accept;
                cancel |= dismiss;
            });
        if commit {
            let change = match edit.action {
                EditAction::Rename => DeviceMutation::Rename {
                    id: edit.device.device_id,
                    alias: edit.alias.trim().to_owned(),
                },
                EditAction::Remove => DeviceMutation::Remove {
                    id: edit.device.device_id,
                },
            };
            self.queue_mutation(change);
        } else if !cancel && !response.should_close() {
            self.center_ui.edit = Some(edit);
        }
    }

    fn tag_sync_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.tag_sync.take() else {
            return;
        };
        let mut save = false;
        let mut close = false;
        let response = egui::Modal::new(egui::Id::new("device-tag-sync"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(520.0);
                close = crate::ui::controls::dialog_header(
                    ui,
                    "標籤同步",
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.add(
                    egui::Label::new(
                        "在各台電腦選擇同一個同步資料夾，可搭配雲端硬碟、Syncthing 或 Git 使用。每台電腦只寫入自己的檔案，讀取時會自動採用各裝置最新的標籤。",
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                ui.add_sized(
                    [ui.available_width(), theme::CONTROL_HEIGHT],
                    singleline_input(&mut draft).hint_text("同步資料夾，留空表示只存本機"),
                );
                ui.add_space(6.0);
                let (writer, files, skipped, error, synced_at) = self
                    .tags
                    .as_ref()
                    .map(|store| {
                        let report = store.report();
                        (
                            store.writer().to_owned(),
                            report.files,
                            report.skipped,
                            report.error.clone(),
                            report.at,
                        )
                    })
                    .unwrap_or_default();
                match error {
                    Some(error) => {
                        ui.colored_label(AMBER, error);
                    }
                    None => {
                        let ago = synced_at
                            .and_then(|at| at.elapsed().ok())
                            .map(|elapsed| format!("，{} 秒前", elapsed.as_secs()))
                            .unwrap_or_default();
                        ui.label(
                            RichText::new(format!("已讀取 {files} 個檔案{ago}"))
                                .size(theme::TINY)
                                .color(MUTED),
                        );
                    }
                }
                if skipped > 0 {
                    ui.colored_label(AMBER, format!("跳過了 {skipped} 個無法讀取的檔案"));
                }
                ui.label(
                    RichText::new(format!("本機寫入 {writer}.json"))
                        .size(theme::TINY)
                        .color(MUTED),
                );
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("儲存並同步").enabled(self.tags.is_some())),
                    Some("關閉"),
                );
                save = accept;
                close |= dismiss;
            });
        if save {
            let path = draft.trim();
            let dir = (!path.is_empty()).then(|| std::path::PathBuf::from(path));
            match self.tags.as_mut().map(|store| store.set_sync_dir(dir)) {
                Some(Ok(())) => {
                    let failure = self
                        .tags
                        .as_ref()
                        .and_then(|store| store.report().error.clone());
                    self.status = match failure {
                        Some(error) => StatusMessage::error(format!("標籤同步失敗：{error}")),
                        None => StatusMessage::success("標籤已同步"),
                    };
                }
                Some(Err(error)) => {
                    self.status = StatusMessage::error(format!("儲存同步資料夾失敗：{error:#}"))
                }
                None => self.status = StatusMessage::error("標籤儲存不可用"),
            }
        } else if !close && !response.should_close() {
            self.tag_sync = Some(draft);
        }
    }

    fn loading_page(&self, root: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(root, |ui| {
                let bounds = ui.available_rect_before_wrap();
                let center = bounds.center();
                crate::ui::branding::paint(
                    ui.painter(),
                    egui::Rect::from_center_size(center - vec2(0.0, 192.0), vec2(88.0, 88.0)),
                    &self.brand_texture,
                );
                ui.painter().text(
                    center - vec2(0.0, 128.0),
                    egui::Align2::CENTER_CENTER,
                    crate::APP_NAME,
                    FontId::proportional(crate::ui::theme::TITLE),
                    TEXT,
                );
                let width = (bounds.width() - 48.0).min(440.0);
                let rect = egui::Rect::from_min_size(
                    egui::pos2(center.x - width / 2.0, center.y - 88.0),
                    vec2(width, 330.0),
                );
                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("startup-progress")
                        .max_rect(rect)
                        .layout(egui::Layout::top_down(Align::Min)),
                );
                let current = self.startup_stage.index();
                content.horizontal(|ui| {
                    ui.strong(self.startup_stage.title());
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.weak(format!(
                            "步驟 {} / {}",
                            current + 1,
                            StartupStage::ALL.len()
                        ));
                    });
                });
                let detail = if self.startup_stage == StartupStage::Devices
                    && !ui.ctx().input(|i| i.focused)
                {
                    "視窗不在前景，裝置清單重新整理已暫停。返回視窗後繼續載入。"
                } else {
                    self.startup_stage.detail()
                };
                content.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(crate::ui::theme::COMPACT_TEXT)
                            .color(MUTED),
                    )
                    .wrap(),
                );
                content.add_space(6.0);
                // Completed stages, not an estimate of remaining time.
                content.add(
                    egui::ProgressBar::new(current as f32 / StartupStage::ALL.len() as f32)
                        .desired_width(width)
                        .desired_height(7.0)
                        .fill(BLUE),
                );
                content.add_space(12.0);
                for (index, stage) in StartupStage::ALL.iter().enumerate() {
                    let active = index == current;
                    content.horizontal(|ui| {
                        let (mark, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                        if index < current {
                            let c = mark.center();
                            ui.painter().line_segment(
                                [c + vec2(-4.0, 0.0), c + vec2(-1.0, 3.0)],
                                Stroke::new(1.5, GREEN),
                            );
                            ui.painter().line_segment(
                                [c + vec2(-1.0, 3.0), c + vec2(5.0, -4.0)],
                                Stroke::new(1.5, GREEN),
                            );
                        } else {
                            ui.painter().circle_stroke(
                                mark.center(),
                                4.0,
                                Stroke::new(1.3, if active { BLUE } else { LINE }),
                            );
                            if active {
                                ui.painter().circle_filled(mark.center(), 2.0, BLUE);
                            }
                        }
                        ui.label(
                            RichText::new(stage.title())
                                .size(crate::ui::theme::COMPACT_TEXT)
                                .color(if active { TEXT } else { MUTED }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let status = if index < current {
                                "已完成".into()
                            } else if active {
                                let elapsed = self.startup_stage_since.elapsed().as_secs();
                                if elapsed >= 3 {
                                    format!("進行中 · {elapsed} 秒")
                                } else {
                                    "進行中".into()
                                }
                            } else {
                                "等待".into()
                            };
                            ui.label(
                                RichText::new(status)
                                    .size(crate::ui::theme::SMALL)
                                    .color(if active { BLUE } else { MUTED }),
                            );
                        });
                    });
                }
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            });
    }

    fn login_page(&mut self, root: &mut egui::Ui) {
        if self.center_ui.guest_assist_open {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG).inner_margin(32))
                .show(root, |ui| {
                    if ui.add(crate::ui::controls::secondary("返回登入")).clicked() {
                        self.center_ui.guest_assist_open = false;
                    }
                    ui.add_space(24.0);
                    ui.heading("遠端協助");
                    ui.label(
                        RichText::new("不需登入，將裝置 ID 和驗證碼分享給協助你的人。")
                            .color(MUTED),
                    );
                    ui.add_space(20.0);
                    if self.host.as_ref().is_some_and(|h| h.is_guest()) {
                        self.host_assist_controls(ui);
                        self.notification_delivery(ui);
                        if let Some(host) = &self.host {
                            let status = host.status();
                            ui.add_space(12.0);
                            ui.label(if status.connected {
                                "正在接受遠端協助"
                            } else if !host.assistance.settings().enabled {
                                "尚未開啟遠端協助"
                            } else {
                                &status.message
                            });
                            if status.connected
                                && ui.add(crate::ui::controls::secondary("中斷連線")).clicked()
                            {
                                host.disconnect();
                            }
                            if let Some(error) = status.error {
                                ui.colored_label(AMBER, error);
                            }
                        }
                    } else {
                        ui.label("正在準備本機協助…");
                    }
                });
            return;
        }
        egui::Panel::bottom("guest-assist-entry")
            .frame(egui::Frame::new().fill(BG).inner_margin(16))
            .show(root, |ui| {
                ui.vertical_centered(|ui| {
                    if ui
                        .add(crate::ui::controls::secondary("不需登入 · 接受遠端協助"))
                        .clicked()
                    {
                        self.center_ui.guest_assist_open = true;
                    }
                });
            });
        let locked = self.login_restoring
            || self.logout_pending
            || self.has_viewers()
            || self.mutation_pending;
        // First restore saved credentials. Once the login page is idle,
        // request QR automatically; failures require an explicit refresh.
        if !locked && !self.qr_running && self.login_qr.is_none() && self.login_error.is_none() {
            self.begin_login();
        }
        let mut qr_action = QrAction::None;
        let mut phone_action = PhoneAction::default();
        login_surface(root, &self.brand_texture, |ui, method| match method {
            LoginMethod::Qr => {
                qr_action = qr_form(
                    ui,
                    self.login_qr.as_ref(),
                    self.login_restoring || self.qr_running,
                    !locked,
                    &self.login_status,
                    self.login_error.as_deref(),
                );
            }
            LoginMethod::Phone => {
                let running = self.phone.sending || self.phone.submitting;
                phone_action =
                    phone_form(ui, &mut self.phone, locked || running, running && !locked);
            }
        });
        if phone_action.cancel {
            self.cancel_phone_login();
        } else if qr_action == QrAction::Start {
            self.begin_login();
        } else if phone_action.send {
            self.request_sms_code();
        } else if phone_action.submit {
            self.submit_sms_login();
        }
    }
}

#[derive(Default)]
struct PhoneAction {
    send: bool,
    submit: bool,
    cancel: bool,
}

fn phone_form(
    ui: &mut egui::Ui,
    phone: &mut PhoneForm,
    busy: bool,
    can_cancel: bool,
) -> PhoneAction {
    let before = phone.contact().ok();
    let mut action = PhoneAction::default();
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 0.0), egui::Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        ui.label(RichText::new("手機號碼").color(MUTED));
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.add_sized(
                    [theme::AUTH_COUNTRY_WIDTH, theme::CONTROL_HEIGHT],
                    singleline_input(&mut phone.country)
                        .hint_text("+86")
                        .char_limit(6)
                        .horizontal_align(Align::Center),
                );
                ui.add_sized(
                    [
                        width - theme::AUTH_COUNTRY_WIDTH - 8.0,
                        theme::CONTROL_HEIGHT,
                    ],
                    singleline_input(&mut phone.mobile)
                        .hint_text("請輸入手機號碼")
                        .char_limit(24),
                );
            });
        });
        if phone.contact().ok() != before {
            phone.code.clear();
            phone.status.clear();
            phone.error = None;
        }
        ui.add_space(14.0);
        ui.label(RichText::new("驗證碼").color(MUTED));
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                let response = ui.add_sized(
                    [
                        width - theme::AUTH_CODE_ACTION_WIDTH - 8.0,
                        theme::CONTROL_HEIGHT,
                    ],
                    singleline_input(&mut phone.code)
                        .hint_text("6 位數簡訊驗證碼")
                        .char_limit(6),
                );
                if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action.submit = phone.can_submit();
                }
            });
            let remaining = phone.remaining();
            let label = if phone.sending {
                "傳送中…".into()
            } else if remaining > 0 {
                format!("{remaining} 秒後可重新傳送")
            } else {
                "取得驗證碼".into()
            };
            action.send = ui
                .add_enabled(
                    !busy && remaining == 0 && phone.agreed && phone.contact().is_ok(),
                    login_button(&label)
                        .min_size(vec2(theme::AUTH_CODE_ACTION_WIDTH, theme::CONTROL_HEIGHT)),
                )
                .clicked();
        });
        ui.add_space(12.0);
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().interact_size.y = 20.0;
                ui.checkbox(
                    &mut phone.agreed,
                    RichText::new("我已閱讀並同意").size(crate::ui::theme::SMALL),
                );
                ui.hyperlink_to(
                    RichText::new("使用者條款").size(crate::ui::theme::SMALL),
                    login::sms::TERMS_URL,
                );
                ui.label(RichText::new("和").size(crate::ui::theme::SMALL));
                ui.hyperlink_to(
                    RichText::new("隱私權政策").size(crate::ui::theme::SMALL),
                    login::sms::PRIVACY_URL,
                );
            });
        });
        ui.add_space(18.0);
        action.submit |= ui
            .add_enabled_ui(!busy && phone.can_submit(), |ui| {
                ui.add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    login_button(if busy && !phone.sending {
                        "正在登入…"
                    } else {
                        "登入"
                    })
                    .fill(BLUE)
                    .stroke(Stroke::NONE),
                )
            })
            .inner
            .clicked();
        if !busy && !phone.status.is_empty() {
            crate::ui::controls::notice(
                ui.ctx(),
                "phone-login-result",
                "登入提示",
                if phone.error.is_some() {
                    crate::ui::controls::DialogIcon::Error
                } else {
                    crate::ui::controls::DialogIcon::Info
                },
                std::mem::take(&mut phone.status),
            );
        }
        if can_cancel {
            ui.add_space(8.0);
            action.cancel = ui
                .add_sized(
                    [width, theme::CONTROL_HEIGHT],
                    login_button("取消").frame(false),
                )
                .clicked();
        }
    });
    action
}

impl DeviceCenterApp {
    fn logout_dialog(&mut self, ctx: &egui::Context) {
        let mut confirm = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new("center-logout"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(410.0);
                cancel = crate::ui::controls::dialog_header(
                    ui,
                    "登出？",
                    crate::ui::controls::DialogIcon::Warning,
                    true,
                );
                ui.label("目前連線將結束，本機裝置也會從帳號中移除。");
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("登出").danger(true)),
                    Some("取消"),
                );
                confirm = accept;
                cancel |= dismiss;
            });
        if confirm {
            self.logout_confirmation = false;
            self.logout_pending = true;
            self.cancel_login();
            self.stop_viewer();
            self.status = StatusMessage::info("正在結束觀看並登出…");
        } else if cancel || response.should_close() {
            self.logout_confirmation = false;
        }
    }
}
