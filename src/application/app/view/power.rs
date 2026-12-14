use super::*;
use crate::account::power::PowerAction;

pub(super) struct PowerConfirmation {
    device: DeviceInfo,
    action: PowerAction,
    generation: u64,
    /// 只有重启会用到：重新上线后自动发起远程连接。
    auto_connect: bool,
}

impl DeviceCenterApp {
    pub(super) fn begin_power(&mut self, device: DeviceInfo, action: PowerAction) {
        if let Err(error) = self.power_available(&device, action) {
            self.status = StatusMessage::warning(error.to_string());
            return;
        }
        self.center_ui.power = Some(PowerConfirmation {
            device,
            action,
            generation: self.login_generation,
            auto_connect: false,
        });
    }

    pub(super) fn power_confirmation(&mut self, ctx: &egui::Context) {
        let Some(mut confirm) = self.center_ui.power.take() else {
            return;
        };
        if confirm.generation != self.login_generation || self.logout_pending {
            return;
        }
        let mut commit = false;
        let mut cancel = false;
        let issue = self.power_available(&confirm.device, confirm.action).err();
        let response = egui::Modal::new(egui::Id::new("device-power-confirmation"))
            .frame(dialog_frame()).show(ctx, |ui| {
                ui.set_width(450.0_f32.min(ctx.content_rect().width() - 60.0));
                cancel = crate::ui::controls::dialog_header(ui, &format!("{}這台裝置？", confirm.action.label()), crate::ui::controls::DialogIcon::Warning, true);
                ui.add(egui::Label::new(RichText::new(display_alias(&confirm.device)).strong()).wrap());
                ui.label(RichText::new(&confirm.device.device_id).monospace().color(MUTED));
                ui.label(format!("{} · {}", confirm.device.platform_label(), confirm.device.status_label()));
                ui.add_space(12.0);
                match confirm.action {
                    PowerAction::Wake => { ui.label("傳送遠端喚醒請求，隨後等待裝置上線。需要遠端已設定網路喚醒。"); }
                    PowerAction::Shutdown | PowerAction::Reboot => {
                        ui.colored_label(AMBER, "請確保已儲存遠端工作。應用程式可能會強制關閉，所有遠端連線都會中斷。");
                        if confirm.device.participant_count() > 0 {
                            ui.label(format!("裝置目前有 {} 個遠端使用者。", confirm.device.participant_count()));
                        }
                        if self.viewer_for_device(&confirm.device.device_id).is_some() {
                            ui.label("本程式會先結束目前觀看並釋放控制按鍵，再傳送電源請求。");
                        }
                    }
                }
                if confirm.action == PowerAction::Reboot {
                    ui.add_space(10.0);
                    ui.checkbox(&mut confirm.auto_connect, "上線後自動連線");
                    ui.label(RichText::new("觀察到裝置離線後重新上線，自動發起遠端連線。").small().color(MUTED));
                }
                if let Some(issue) = &issue { ui.colored_label(AMBER, issue.to_string()); }
                let (accept, dismiss) = crate::ui::controls::dialog_actions(ui, Some(crate::ui::controls::DialogAction::new(&format!("確認{}", confirm.action.label())).enabled(issue.is_none()).danger(confirm.action != PowerAction::Wake)), Some("取消"));
                commit = accept;
                cancel |= dismiss;
            });
        if commit {
            // 先记下「上线后自动连接」的约定，交不出去（队列满了/后台没了）就作废。
            self.power_auto_connect = confirm
                .auto_connect
                .then(|| confirm.device.device_id.clone());
            self.queue_mutation(DeviceMutation::Power {
                device: confirm.device,
                action: confirm.action,
            });
            if !self.mutation_pending {
                self.power_auto_connect = None;
            }
        } else if !cancel && !response.should_close() {
            self.center_ui.power = Some(confirm);
        }
    }

    pub(super) fn power_results(&mut self, ui: &mut egui::Ui) {
        let mut dismiss = Vec::new();
        for (id, progress) in &self.power_progress {
            let message = if progress.waiting {
                format!(
                    "{} · {}\n已等待 {} 秒",
                    display_alias(&progress.device),
                    progress.message,
                    progress.elapsed()
                )
            } else {
                format!("{} · {}", display_alias(&progress.device), progress.message)
            };
            if crate::ui::controls::observe_notice_action(
                ui.ctx(),
                ("device-power-result", id),
                "裝置電源操作",
                if progress.waiting {
                    crate::ui::controls::DialogIcon::Waiting
                } else {
                    crate::ui::controls::DialogIcon::Info
                },
                Some(&message),
                if progress.waiting {
                    "停止等待"
                } else {
                    "知道了"
                },
            )
            .is_some()
            {
                dismiss.push(id.clone());
            }
        }
        for id in dismiss {
            self.power_progress.remove(&id);
            crate::ui::controls::clear_notice(ui.ctx(), ("device-power-result", &id));
        }
    }
}
