//! Explicit, single-use authorization for taking over one owned computer.
use super::*;
use crate::account::api::DeviceInfo;

pub(crate) fn required(controller: &str, device: &DeviceInfo) -> bool {
    device.participant_count() > 0 && !super::local_connection(controller, device)
}

#[tokio::test]
async fn only_another_controllers_room_requires_takeover() {
    let device: DeviceInfo = serde_json::from_value(serde_json::json!({
        "device_id": "test-target", "participants_info": [{"device_id": "controller"}]
    })).unwrap();
    assert!(!required("controller", &device));
    assert!(required("local", &device));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let key = shared::key("local", &device.device_id);
    let private = shared::publish_room(None, tx.clone(), false, tokio::spawn(async { Ok(()) }));
    assert!(required("local", &device));
    let room = shared::publish_room(Some(&key), tx, false, tokio::spawn(async { Ok(()) }));
    assert!(!required("local", &device));
    drop(room);
    assert!(required("local", &device));
    drop(private);
}
#[derive(Clone)]
pub(crate) struct Approval {
    device_id: String,
}

impl Approval {
    pub(crate) fn confirmed(device: &DeviceInfo) -> Self {
        Self {
            device_id: device.device_id.clone(),
        }
    }

    pub(super) fn permits(&self, device_id: &str) -> bool {
        self.device_id == device_id
    }

    pub(super) async fn verify(&self, client: &AuthenticatedClient, target: &str) -> Result<bool> {
        anyhow::ensure!(self.permits(target), "接管確認對應的裝置已變化，請重新選擇");
        let list = client.list_devices().await?;
        self.verify_list(&list, target)
    }

    fn verify_list(&self, list: &crate::account::api::DeviceList, target: &str) -> Result<bool> {
        anyhow::ensure!(self.permits(target), "接管確認對應的裝置已變化，請重新選擇");
        anyhow::ensure!(
            target != list.current_device.device_id,
            "不能接管本機觀看身分"
        );
        let device = list
            .my_binded_devices
            .iter()
            .find(|d| d.device_id == target)
            .context("該裝置已不在目前帳號中，請重新整理後再試一次")?;
        device.validated_device_id()?;
        anyhow::ensure!(matches!(device.platform, 1 | 4), "這台裝置類型不支援接管");
        anyhow::ensure!(device.is_connected(), "裝置已離線");
        anyhow::ensure!(
            device.controlled_support && device.controllable,
            "裝置目前未開放遠端控制"
        );
        Ok(required(&list.current_device.device_id, device))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Required(pub DeviceInfo);

impl std::fmt::Display for Required {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("裝置正在被其他裝置使用，需要確認後才能接管")
    }
}

impl std::error::Error for Required {}

pub(crate) fn confirmation(ctx: &egui::Context, device: &DeviceInfo) -> Option<bool> {
    let mut choice = None;
    let response = egui::Modal::new(egui::Id::new(("takeover-device", &device.device_id)))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(crate::ui::theme::TAKEOVER_DIALOG_WIDTH);
            if crate::ui::controls::dialog_header(
                ui,
                "接管裝置？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                choice = Some(false);
            }
            let alias = if device.alias.is_empty() {
                "未命名裝置"
            } else {
                &device.alias
            };
            ui.label(format!(
                "{alias} 正在被其他裝置使用。強制接管將中斷連線目前連線，並由本用戶端連線。"
            ));
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!("裝置 ID：{}", device.device_id))
                    .size(crate::ui::theme::SMALL)
                    .color(crate::ui::theme::MUTED),
            );

            let (accept, cancel) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("強制接管")),
                Some("取消"),
            );
            if accept {
                choice = Some(true);
            } else if cancel {
                choice = Some(false);
            }
        });
    choice.or_else(|| response.should_close().then_some(false))
}
