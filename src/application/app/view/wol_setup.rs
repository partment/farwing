use super::*;
use crate::features::host::wol::setup::{Action, AdapterKey};

fn issue_label(error: &str) -> String {
    match error {
        "Power-management properties could not be read" | "Power-management readback failed" => {
            "未能讀取網路卡電源管理，請嘗試設定或在裝置管理員中檢查".into()
        }
        "Advanced properties could not be read" | "Advanced-property readback failed" => {
            "未能讀取網路卡進階屬性".into()
        }
        "Could not enable device wake" => "未能啟用網路卡喚醒權限".into(),
        "Could not restrict wake to magic packets" => "未能設定僅允許喚醒封包喚醒".into(),
        _ => {
            for prefix in [
                "Could not enable ",
                "No supported enable value for ",
                "Readback did not confirm ",
            ] {
                if let Some(key) = error.strip_prefix(prefix) {
                    let p = crate::platform::wol::setup::Property {
                        key: key.into(),
                        ..Default::default()
                    };
                    return format!("{}：未確認設定生效，請在裝置管理員中檢查", p.title());
                }
            }
            error.into()
        }
    }
}

#[derive(Default)]
pub(super) struct ViewState {
    open: bool,
    generation: u64,
    selected: Option<AdapterKey>,
    confirmed: bool,
    configure_confirmation: bool,
    pending: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    error: Option<String>,
}
impl DeviceCenterApp {
    fn wol_setup_action(&mut self, action: Action, ctx: &egui::Context) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.center_ui.wol_setup.pending = Some(rx);
        self.center_ui.wol_setup.error = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = host.wol_setup_action(action);
            let _ = tx.send(result.map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
    }
    pub(super) fn wol_setup_entry(&mut self, ui: &mut egui::Ui) {
        let Some(host) = self.host.as_ref().filter(|h| !h.is_guest()) else {
            return;
        };
        let status = host.status().wol_setup;
        let text = match status.enabled {
            Some(true) => "已開啟",
            Some(false) => "未開啟",
            None => "尚未檢查",
        };
        let mut open = false;
        form_row(ui, "遠端開機", "設定本機的網路喚醒", |ui| {
            ui.horizontal(|ui| {
                ui.label(text);
                open = ui.button("設定…").clicked();
            });
        });
        if open {
            self.center_ui.wol_setup = ViewState {
                open: true,
                generation: self.login_generation,
                ..Default::default()
            };
            self.wol_setup_action(Action::Check, ui.ctx());
        }
    }
    pub(super) fn wol_setup_dialog(&mut self, ctx: &egui::Context) {
        if !self.center_ui.wol_setup.open {
            return;
        }
        if self.center_ui.wol_setup.generation != self.login_generation
            || self.host.as_ref().is_none_or(|h| h.is_guest())
        {
            self.center_ui.wol_setup = Default::default();
            return;
        }
        let host = self.host.as_ref().unwrap();
        let status = host.status().wol_setup;
        // 总开关或单台设备的放行都算「同账号控制开着」；协助开着不算。
        let allowed = host.remotely_controllable();
        let state = &mut self.center_ui.wol_setup;
        if let Some(rx) = &state.pending {
            match rx.try_recv() {
                Ok(result) => {
                    state.error = result.err();
                    state.pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    state.error = Some("設定請求中斷，請重新檢查".into());
                    state.pending = None;
                }
                Err(_) => {}
            }
        }
        if state
            .selected
            .as_ref()
            .is_none_or(|key| !status.adapters.iter().any(|a| a.key == *key))
        {
            state.selected = status
                .adapters
                .iter()
                .find(|a| Some(a.index) == status.default_index)
                .or(status.adapters.first())
                .map(|a| a.key.clone());
            state.confirmed = false;
            state.configure_confirmation = false;
        }
        let busy = status.busy || state.pending.is_some();
        let mut action = None;
        let mut close = false;
        let modal=egui::Modal::new(egui::Id::new("wol-setup")).frame(crate::ui::controls::dialog_frame()).show(ctx,|ui|{
            ui.set_width(540.);
            ui.label(RichText::new("遠端開機設定").size(20.).strong());
            ui.add_space(8.);
            ui.horizontal(|ui|{
                ui.label(match status.enabled{Some(true)=>"這台裝置：已允許遠端開機",Some(false)=>"這台裝置：未允許遠端開機",None=>"這台裝置：雲端狀態尚未確認"});
                if ui.add_enabled(!busy,egui::Button::new("重新檢查")).clicked(){action=Some(Action::Check);state.confirmed=false;}
            });
            egui::ScrollArea::vertical().max_height(460.).show(ui,|ui|{
                ui.add_space(12.);ui.label(RichText::new("1 · 檢查與設定有線網路卡").strong());
                if status.checked && status.adapters.is_empty(){ui.colored_label(AMBER,"找不到實體有線網路卡。請接上網路線再試一次。");}
                let before=state.selected.clone();
                ui.add_enabled_ui(!busy,|ui|{
                    egui::ComboBox::from_id_salt("wol-adapter").width(510.).selected_text(status.adapters.iter().find(|a|Some(&a.key)==state.selected.as_ref()).map(|a|format!("{} · {}",a.name,a.description)).unwrap_or_else(||"請選擇網路卡".into())).show_ui(ui,|ui|{
                        for adapter in &status.adapters {ui.selectable_value(&mut state.selected,Some(adapter.key.clone()),format!("{} · {}",adapter.name,adapter.description));}
                    });
                });
                if before!=state.selected{state.confirmed=false;state.configure_confirmation=false;}
                if let Some(adapter)=status.adapters.iter().find(|a|Some(&a.key)==state.selected.as_ref()) {
                    ui.label(if adapter.connected{"網路線已連線"}else{"網路線未連線"});
                    egui::Grid::new("wol-properties").num_columns(2).min_row_height(20.).spacing(vec2(20.,5.)).show(ui,|ui|{
                        for p in &adapter.items {
                            ui.label(p.title());ui.colored_label(match p.enabled(){Some(true)=>GREEN,Some(false)=>AMBER,None=>MUTED},match p.enabled(){Some(true)=>"已開啟",Some(false)=>"未開啟",None=>"不可讀取或驅動程式不支援"});ui.end_row();
                        }
                    });
                    for error in &adapter.errors{ui.colored_label(AMBER,issue_label(error));}
                    if ui.add_enabled(!busy,egui::Button::new("設定所選網路卡…")).clicked(){state.configure_confirmation=true;}
                    if state.configure_confirmation {
                        ui.label("將啟用此網路卡支援的喚醒封包、電源管理和關機喚醒設定。不會重新啟動網路卡。部分設定需下次重新啟動才生效。");
                        ui.horizontal(|ui|{
                            if ui.add_enabled(!busy,egui::Button::new("確認設定")).clicked(){action=Some(Action::Configure(adapter.key.clone()));state.configure_confirmation=false;state.confirmed=false;}
                            if ui.button("取消").clicked(){state.configure_confirmation=false;}
                        });
                    }
                }
                ui.add_space(12.);ui.label(RichText::new("2 · 確認開機條件").strong());
                ui.label("在主機板 BIOS 中開啟 Wake on LAN / PCI-E 喚醒。若 ErP 會切斷網路卡待機供電，需按主機板說明調整。程式無法代替 BIOS 檢查。");
                ui.label("目標電腦關機後仍須接上電源和網路線，並由同一個區域網路內的其他裝置或已設定的 UU 路由器代為傳送喚醒封包。");
                #[cfg(windows)]
                if status.unattended {ui.label("常駐服務已準備好，Windows 啟動後可自動上線。");}
                else {ui.colored_label(AMBER,"未安裝常駐服務：開啟時會設定登入自動啟動，登入 Windows 後才能自動上線。需要登入前被控時請安裝常駐服務。");}
                #[cfg(not(windows))]
                ui.colored_label(AMBER,"開啟時會啟用登入自動啟動（連入 systemd 圖形工作階段的桌面用 systemd 使用者服務，其餘桌面寫入 XDG 自動啟動項目），登入桌面後才能自動上線。被控要有圖形工作階段，Linux 無法在登入前被控。");
                ui.add_enabled_ui(!busy,|ui|{ui.checkbox(&mut state.confirmed,"我已瞭解上述條件，允許這台裝置被遠端開機");});
                if !allowed{ui.colored_label(AMBER,"請先在連線設定中允許遠端控制。");}
            });
            ui.add_space(10.);
            if busy{ui.horizontal(|ui|{ui.spinner();ui.label("正在處理，請稍候…");});ctx.request_repaint_after(std::time::Duration::from_millis(100));}
            else if !status.message.is_empty(){ui.label(&status.message);}
            if let Some(e)=state.error.as_ref().or(status.error.as_ref()){ui.colored_label(AMBER,e);}
            ui.add_space(8.);
            ui.horizontal(|ui|{
                if ui.add_enabled(!busy && state.confirmed && allowed && state.selected.is_some(),crate::ui::controls::primary("完成並開啟")).clicked(){action=Some(Action::Enable{adapter:state.selected.clone().unwrap(),confirmed:true});state.confirmed=false;}
                if ui.add_enabled(!busy && status.enabled==Some(true),egui::Button::new("關閉遠端開機")).clicked(){action=Some(Action::Disable);}
                if ui.button("關閉").clicked(){close=true;}
            });
        });
        if close || modal.should_close() {
            self.center_ui.wol_setup.open = false;
        }
        if let Some(action) = action {
            self.wol_setup_action(action, ctx);
        }
    }
}
