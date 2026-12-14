//! One product installation entry; service and driver backends remain separate.
use super::*;
use crate::platform::windows::components::{self as install, Kind, Operation, Status};
struct ResultState {
    status: Result<Status, String>,
    components: Vec<(Kind, Result<Status, String>)>,
    operation: Option<(Kind, Operation, Result<bool, String>)>,
}
#[derive(Default)]
pub(in crate::application::app) struct Manager {
    status: Option<Status>,
    components: Vec<(Kind, Result<Status, String>)>,
    pending: Option<std::sync::mpsc::Receiver<ResultState>>,
    confirm: Option<Operation>,
    audio_confirm: Option<Operation>,
    error: Option<String>,
    reboot: bool,
    allow_sas: bool,
    /// 是否用本程序打开系统里的 `uuremote://` 协助链接（见
    /// `crate::platform::windows::assist_link`）。`None` 表示这次会话里还没选过，
    /// 按注册表里的现状显示。
    takeover_links: Option<bool>,
    removal: install::RemovalOptions,
    offered: bool,
    completed: bool,
    handoff: bool,
}
impl Manager {
    /// 勾选框的状态。第一次用到时按注册表里的现状定，之后以用户的选择为准——
    /// 重装或更新不会把上一次的决定悄悄翻掉。
    fn link_takeover(&mut self) -> bool {
        *self
            .takeover_links
            .get_or_insert_with(crate::platform::windows::assist_link::owned)
    }
    /// 协助链接的接管与交回都不需要提权，也不该拖累服务安装：注册失败只提示，
    /// 服务照装——程序本体还在，链接随时能改。
    fn apply_link_takeover(&mut self) {
        let result = if self.link_takeover() {
            crate::platform::windows::assist_link::enable()
        } else {
            crate::platform::windows::assist_link::disable()
        };
        if let Err(error) = result {
            self.error = Some(format!("註冊 uuremote:// 協助連結失敗：{error:#}"));
        }
    }
    fn work(&mut self, operation: Option<Operation>, ctx: egui::Context) {
        self.work_kind(Kind::Suite, operation, ctx);
    }
    fn work_kind(&mut self, kind: Kind, operation: Option<Operation>, ctx: egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        self.error = None;
        let allow_sas = self.allow_sas;
        let removal = self.removal;
        std::thread::spawn(move || {
            let operation = operation.map(|op| {
                (
                    kind,
                    op,
                    install::request(
                        kind,
                        op,
                        kind == Kind::Suite && op == Operation::Install && allow_sas,
                        if kind == Kind::Suite && op == Operation::Uninstall {
                            removal
                        } else {
                            Default::default()
                        },
                    )
                    .map_err(|e| format!("{e:#}")),
                )
            });
            let status = install::status(Kind::Suite).map_err(|e| format!("{e:#}"));
            let components = Kind::ALL
                .into_iter()
                .map(|kind| (kind, install::status(kind).map_err(|e| format!("{e:#}"))))
                .collect();
            let _ = tx.send(ResultState {
                status,
                components,
                operation,
            });
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(result) => {
                self.pending = None;
                self.components = result.components;
                match result.status {
                    Ok(status) => self.status = Some(status),
                    Err(error) => self.error = Some(error),
                }
                if let Some((kind, operation, result)) = result.operation {
                    match result {
                        Ok(reboot) => {
                            self.reboot |= reboot;
                            self.completed = true;
                            if kind == Kind::Suite && operation == Operation::Install {
                                self.apply_link_takeover();
                            }
                            self.handoff = kind == Kind::Suite
                                && operation == Operation::Install
                                && !reboot
                                && self.error.is_none();
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => (),
            Err(_) => {
                self.pending = None;
                self.error = Some("安裝工作已中斷，請重新檢查".into());
            }
        }
    }
    pub(in crate::application::app) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn button(&mut self, ui: &mut egui::Ui, active: bool) {
        self.poll();
        if self.status.is_none() && self.error.is_none() && self.pending.is_none() {
            self.work(None, ui.ctx().clone());
        }
        if !self.reboot && self.status.as_ref().is_none_or(|s| s.installed && s.ready) {
            return;
        }
        let installed = self.status.as_ref().is_some_and(|s| s.installed);
        let label = if self.pending.is_some() {
            "正在處理…"
        } else if self.reboot {
            "需要重新啟動 Windows"
        } else if installed {
            "更新服務"
        } else {
            "安裝服務"
        };
        let actionable = self
            .status
            .as_ref()
            .is_some_and(|s| !s.installed || !s.ready);
        let response = ui.add_enabled(
            actionable && !active && !self.reboot && self.pending.is_none(),
            crate::ui::controls::centered_primary(label).min_size(vec2(ui.available_width(), 30.0)),
        );
        if response.clicked() {
            self.confirm = Some(Operation::Install);
        }
        response.on_hover_text(if active {
            "請先結束遠端存取工作階段"
        } else {
            self.status
                .as_ref()
                .map_or("正在檢查服務", |s| s.label.as_str())
        });
    }
    pub(super) fn management(&mut self, ui: &mut egui::Ui, active: bool) {
        self.poll();
        section(ui, "服務管理");
        if self.status.as_ref().is_some_and(|s| s.installed) {
            let mut takeover = self.link_takeover();
            if ui
                .add_enabled(
                    self.pending.is_none(),
                    egui::Checkbox::new(&mut takeover, "用 OpenUUYC 開啟 UU 遠端協助邀請連結"),
                )
                .changed()
            {
                self.takeover_links = Some(takeover);
                self.error = None;
                self.apply_link_takeover();
            }
        }
        let label = self
            .status
            .as_ref()
            .map_or("正在檢查…", |s| s.label.as_str());
        let removable = self.status.as_ref().is_some_and(|s| s.removable);
        form_row(ui, "常駐服務", label, |ui| {
            if ui
                .add_enabled(
                    removable && !active && !self.reboot && self.pending.is_none(),
                    egui::Button::new("修復安裝"),
                )
                .clicked()
            {
                self.confirm = Some(Operation::Install);
            }
            if ui
                .add_enabled(
                    removable && !active && !self.reboot && self.pending.is_none(),
                    egui::Button::new("解除安裝服務"),
                )
                .on_disabled_hover_text(if active {
                    "請先結束遠端存取工作階段"
                } else {
                    "服務未安裝或正在處理"
                })
                .clicked()
            {
                self.removal = Default::default();
                self.confirm = Some(Operation::Uninstall);
            }
        });
        self.audio_management(ui, active);
    }
    fn audio_management(&mut self, ui: &mut egui::Ui, active: bool) {
        let audio_result = self
            .components
            .iter()
            .find(|(kind, _)| *kind == Kind::AudioDriver)
            .map(|(_, status)| status);
        let audio = audio_result.and_then(|status| status.as_ref().ok());
        let installed = audio.is_some_and(|s| s.installed);
        let removable = audio.is_some_and(|s| s.removable);
        let label = match audio_result {
            Some(Ok(status)) => status.label.clone(),
            Some(Err(error)) => format!("檢查失敗：{error}"),
            None => "正在檢查…".into(),
        };
        form_row(ui, "虛擬音效卡", &label, |ui| {
            if !audio.is_some_and(|status| status.ready)
                && ui
                    .add_enabled(
                        !active && self.pending.is_none(),
                        egui::Button::new(if installed {
                            "更新驅動程式"
                        } else {
                            "安裝驅動程式"
                        }),
                    )
                    .clicked()
            {
                self.audio_confirm = Some(Operation::Install);
            }
            if ui
                .add_enabled(
                    !active && self.pending.is_none() && removable,
                    egui::Button::new("解除安裝驅動程式"),
                )
                .clicked()
            {
                self.audio_confirm = Some(Operation::Uninstall);
            }
        });
        if audio.is_some_and(|status| status.installed && !status.ready) {
            ui.label(
                "虛擬音效卡使用測試簽章驅動程式，需要 Windows 允許載入。重新安裝不一定能解決載入失敗。",
            );
        }
    }
    fn audio_dialog(&mut self, ctx: &egui::Context, active: bool) {
        if let Some(operation) = self.audio_confirm {
            let title = if operation == Operation::Install {
                if self.components.iter().any(|(kind, status)| {
                    *kind == Kind::AudioDriver && status.as_ref().is_ok_and(|s| s.installed)
                }) {
                    "更新虛擬音效卡"
                } else {
                    "安裝虛擬音效卡"
                }
            } else {
                "解除安裝虛擬音效卡"
            };
            let mut accepted = false;
            let mut dismissed = false;
            let result = egui::Modal::new(egui::Id::new("audio-driver-confirm"))
                .frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
                    ui.set_width(460.0);
                    dismissed = crate::ui::controls::dialog_header(ui, title, crate::ui::controls::DialogIcon::Warning, true);
                    ui.label(if operation == Operation::Install {
                        "安裝 OpenUUYC 虛擬喇叭和虛擬麥克風。此建置使用測試簽章驅動程式，需要在允許測試驅動程式的啟動環境中安裝。是否允許載入由 Windows 判斷。"
                    } else { "移除 OpenUUYC 虛擬喇叭和虛擬麥克風。請先關閉正在使用這些裝置的應用程式。" });
                    let (yes, close) = crate::ui::controls::dialog_actions(ui,
                        Some(crate::ui::controls::DialogAction::new(title).enabled(!active && self.pending.is_none())), Some("取消"));
                    accepted = yes;
                    dismissed |= close;
                });
            if accepted {
                self.audio_confirm = None;
                self.work_kind(Kind::AudioDriver, Some(operation), ctx.clone());
            } else if dismissed || result.should_close() {
                self.audio_confirm = None;
            }
        }
    }
    fn dialogs(&mut self, ctx: &egui::Context, active: bool, home: bool) {
        self.audio_dialog(ctx, active);
        if home
            && !self.offered
            && !active
            && self.pending.is_none()
            && self.confirm.is_none()
            && self.audio_confirm.is_none()
            && self.error.is_none()
            && self.status.is_some()
            && ctx.memory(|m| m.top_modal_layer().is_none())
        {
            self.offered = true;
            let remember = (|| -> anyhow::Result<bool> {
                let path = std::path::PathBuf::from(
                    std::env::var_os("LOCALAPPDATA").context("本機設定資料夾不可用")?,
                )
                .join("OpenUUYC/resident-install-prompt.seen");
                let seen = path.exists();
                if !seen {
                    std::fs::create_dir_all(path.parent().unwrap())?;
                    std::fs::write(path, b"1")?;
                }
                Ok(seen)
            })();
            match remember {
                Ok(false) if self.status.as_ref().is_some_and(|s| !s.installed) => {
                    self.confirm = Some(Operation::Install)
                }
                Err(e) => self.error = Some(e.to_string()),
                _ => (),
            }
        }
        self.poll();
        crate::ui::controls::observe_notice(
            ctx,
            "component-error",
            "服務管理",
            crate::ui::controls::DialogIcon::Error,
            self.error.as_deref(),
        );
        if let Some(operation) = self.confirm {
            let mut accepted = false;
            let mut dismiss = false;
            let result = egui::Modal::new(egui::Id::new("component-confirm")).frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
                ui.set_width(480.0);
                let verb = if operation == Operation::Uninstall { "解除安裝服務" } else if self.status.as_ref().is_some_and(|s| s.installed) { "更新服務" } else { "安裝服務" };
                dismiss = crate::ui::controls::dialog_header(ui,verb,crate::ui::controls::DialogIcon::Warning,true);
                if operation == Operation::Install {
                    ui.label("安裝被控服務、輸入驅動程式及虛擬顯示驅動程式，登入後自動啟動系統匣。允許遠端控制時，重新啟動後不需登入 Windows 即可連線。");
                    ui.label("程式安裝到系統資料夾並建立桌面和開始選單捷徑，完成後重新開啟控制中心。");
                    ui.label("目前帳號授權和本機身分將加密儲存在本機，由目前 Windows 使用者和系統服務使用。登出會撤銷授權。");
                    ui.checkbox(&mut self.allow_sas,"允許服務傳送 Ctrl+Alt+Del");
                    let mut takeover = self.link_takeover();
                    if ui
                        .checkbox(
                            &mut takeover,
                            "用 OpenUUYC 開啟 UU 遠端協助邀請連結（uuremote://）",
                        )
                        .changed()
                    {
                        self.takeover_links = Some(takeover);
                    }
                    ui.collapsing("驅動程式與憑證", |ui| {
                        if let Some((subject, thumbprint, _)) = Kind::InputDriver.certificate() { ui.label(subject); ui.label(egui::RichText::new(thumbprint).monospace().small()); }
                        ui.label("兩個驅動程式共用此憑證，安裝時加入本機受信任根憑證及受信任發布者。");
                        ui.hyperlink_to("顯示驅動程式上游與授權條款", "https://github.com/SudoMaker/SudoVDA");
                    });
                } else {
                    ui.label("停止開機被控，解除安裝服務和輸入驅動程式，移除自動啟動與背景帳號授權。");
                    ui.checkbox(&mut self.removal.remove_display_driver, "同時解除安裝 OpenUUYC 虛擬顯示驅動程式" );
                    ui.checkbox(&mut self.removal.remove_audio_driver, "同時解除安裝 OpenUUYC 虛擬音效卡" );
                    ui.label("保留程式本體、目前帳號和設定，仍可在普通桌面以可攜模式使用。");
                }
                for (kind,status) in &self.components { ui.horizontal(|ui| { ui.label(kind.label()); ui.label(match status { Ok(s) => s.label.as_str(), Err(e) => e.as_str() }); }); }
                let (yes, close) = crate::ui::controls::dialog_actions(ui,Some(crate::ui::controls::DialogAction::new(verb).enabled(!active && self.pending.is_none())),Some("取消")); accepted = yes; dismiss |= close;
            });
            if accepted {
                self.confirm = None;
                self.work(Some(operation), ctx.clone());
            } else if dismiss || result.should_close() {
                self.confirm = None;
            }
        }
        if self.pending.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}
impl DeviceCenterApp {
    pub(in crate::application::app) fn component_dialogs(&mut self, ctx: &egui::Context) {
        self.center_ui.components.poll();
        if std::mem::take(&mut self.center_ui.components.handoff) {
            crate::application::schedule_installed_handoff();
            self.exit_requested = true;
            self.exit_ready = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.exit_requested {
            return;
        }
        if std::mem::take(&mut self.center_ui.components.completed)
            && self.needs_login()
            && !self.logout_pending
        {
            self.begin_login();
        }
        if self.needs_login() || self.logout_pending {
            self.center_ui.components.confirm = None;
            self.center_ui.components.audio_confirm = None;
            return;
        }
        let active = self
            .host
            .as_ref()
            .is_some_and(|h| h.status().session_active);
        self.center_ui.components.dialogs(
            ctx,
            active,
            !self.needs_login() && self.center_ui.page == Page::Mine,
        );
    }
}
