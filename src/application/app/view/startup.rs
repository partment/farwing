//! Login startup switch. The system's own startup entry is the setting, so
//! the switch shows what the system will do, read back after every change.
use super::*;
use crate::platform::host_service;
use host_service::startup::State;
use std::time::{Duration, Instant};

/// Reading the entry and the install mode touches the registry/filesystem, and
/// on Linux spawns `systemctl`, so the page rereads them at most this often.
const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct ViewState {
    checked: Option<Instant>,
    startup: Option<Result<State, String>>,
    /// Why login startup cannot work here at all, if it cannot. Windows never
    /// says so; Linux only when it has neither a systemd user unit nor an XDG
    /// autostart entry to write.
    unavailable: Option<String>,
    /// The resident service keeps the device online before login on its own.
    managed: bool,
}
impl ViewState {
    fn refresh(&mut self) {
        self.startup = Some(host_service::startup::state().map_err(|error| format!("{error:#}")));
        self.unavailable = host_service::startup::unavailable();
        self.managed = host_service::resident::managed();
        self.checked = Some(Instant::now());
    }
}

impl DeviceCenterApp {
    pub(super) fn startup_settings(&mut self, ui: &mut egui::Ui) {
        let state = &mut self.center_ui.startup;
        if state.checked.is_none_or(|at| at.elapsed() >= REFRESH) {
            state.refresh();
        }
        ui.ctx().request_repaint_after(REFRESH);
        let readable = matches!(state.startup, Some(Ok(_)));
        #[cfg(target_os = "macos")]
        let system_disabled = matches!(state.startup, Some(Ok(State::RequiresApproval)));
        #[cfg(not(target_os = "macos"))]
        let system_disabled = matches!(state.startup, Some(Ok(State::DisabledByWindows)));
        let mut enabled = matches!(state.startup, Some(Ok(State::Enabled)));
        let unavailable = state.unavailable.clone();
        // 自启用不了时打开只会失败；但已经开着的还要能关掉。
        let toggleable = unavailable.is_none() || enabled;
        let managed = state.managed;
        // Installing or removing components rewrites this entry. Nothing
        // installable exists on Linux, so the switch is never busy there.
        #[cfg(windows)]
        let busy = self.center_ui.components.busy();
        #[cfg(not(windows))]
        let busy = false;
        section(ui, "啟動");
        let mut changed = false;
        form_row(
            ui,
            "開機時自動啟動",
            if managed {
                "登入後在系統匣啟動。不影響常駐服務的被控端設定"
            } else {
                "登入後在背景啟動 OpenUUYC"
            },
            |ui| {
                changed = ui
                    .add_enabled_ui(readable && !busy && !system_disabled && toggleable, |ui| {
                        crate::ui::controls::switch(ui, &mut enabled)
                    })
                    .inner
                    .changed();
            },
        );
        if changed {
            if let Err(error) = host_service::startup::configure(enabled) {
                self.status = StatusMessage::error(format!("開機時自動啟動設定失敗：{error:#}"));
            }
            self.center_ui.startup.refresh();
        }
        let wol_enabled = self
            .host
            .as_ref()
            .filter(|host| !host.is_guest())
            .is_some_and(|host| host.status().wol_setup.enabled == Some(true));
        match &self.center_ui.startup.startup {
            Some(Err(error)) => {
                ui.colored_label(AMBER, format!("無法讀取開機時自動啟動設定：{error}"));
            }
            #[cfg(target_os = "macos")]
            Some(Ok(State::RequiresApproval)) => {
                ui.colored_label(
                    AMBER,
                    "請在「系統設定 → 一般 → 登入項目與延伸功能」允許 OpenUUYC。",
                );
            }
            #[cfg(not(target_os = "macos"))]
            Some(Ok(State::DisabledByWindows)) => {
                ui.colored_label(
                    AMBER,
                    "Windows 已停用本程式自動啟動，請在「應用程式 → 啟動」中啟用 OpenUUYC。",
                );
                if ui
                    .add_enabled(!busy, egui::Button::new("開啟 Windows 啟動設定"))
                    .clicked()
                {
                    ui.ctx()
                        .open_url(egui::OpenUrl::new_tab("ms-settings:startupapps"));
                }
            }
            Some(Ok(State::Disabled)) if wol_enabled && !managed => {
                ui.colored_label(
                    AMBER,
                    "已開啟遠端開機：關閉自動啟動後，被喚醒的電腦需登入並開啟 OpenUUYC 才會上線。",
                );
            }
            _ => {}
        }
        if readable && let Some(reason) = &unavailable {
            ui.colored_label(AMBER, format!("開機時自動啟動不可用：{reason}"));
        }
    }
}
