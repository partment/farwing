//! Confirmed takeover and disconnect requests for one owned computer.
use super::*;
use crate::account::api::{DeviceInfo, DeviceList};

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
        let device = verified_target(&list, target)?;
        Ok(required(&list.current_device.device_id, device))
    }
}

fn verified_target<'a>(list: &'a DeviceList, target: &str) -> Result<&'a DeviceInfo> {
    anyhow::ensure!(
        target != list.current_device.device_id,
        "不能對本機執行這項操作"
    );
    let device = list
        .my_binded_devices
        .iter()
        .find(|d| d.device_id == target)
        .context("該裝置已不在目前帳號中，請重新整理後再試一次")?;
    device.validated_device_id()?;
    anyhow::ensure!(
        matches!(device.platform, 1 | 4),
        "這台裝置類型不支援遠端控制"
    );
    anyhow::ensure!(device.is_connected(), "裝置已離線");
    anyhow::ensure!(
        device.controlled_support && device.controllable,
        "裝置目前未開放遠端控制"
    );
    Ok(device)
}

// controlled_time advances between the confirmation dialog and the live list.
// Match the controllers instead, preserving duplicates even if the order changes.
fn participant_ids(device: &DeviceInfo) -> Result<Vec<(&str, &str)>> {
    let mut ids = Vec::with_capacity(device.participant_count());
    for participant in &device.participants_info {
        let device_id = participant["device_id"].as_str().unwrap_or_default();
        let client_id = participant["client_id"].as_str().unwrap_or_default();
        anyhow::ensure!(
            !device_id.is_empty() || !client_id.is_empty(),
            "無法辨識連線中的裝置，請重新整理後再試一次"
        );
        ids.push((device_id, client_id));
    }
    ids.sort_unstable();
    Ok(ids)
}

fn verify_disconnect(list: &DeviceList, expected: &DeviceInfo) -> Result<()> {
    let device = verified_target(list, &expected.device_id)?;
    anyhow::ensure!(
        required(&list.current_device.device_id, device)
            && device.platform == expected.platform
            && device.alias == expected.alias
            && participant_ids(device)? == participant_ids(expected)?,
        "裝置或連線已變更，請重新確認要中斷的連線"
    );
    Ok(())
}

pub(crate) async fn disconnect(client: &AuthenticatedClient, expected: &DeviceInfo) -> Result<()> {
    let controller = client.device_id();
    let id = expected.validated_device_id()?;
    let _guard = shared::connection_gate(&shared::key(&controller, id))
        .try_lock_owned()
        .context("本機正在建立連線，未傳送中斷請求")?;
    let list = client.list_devices().await?;
    anyhow::ensure!(
        list.current_device.device_id == controller,
        "本機裝置已變更"
    );
    verify_disconnect(&list, expected)?;

    client
        .request(|api| async move { api.clear_room_by_device(id).await })
        .await
        .context("中斷連線未確認成功，請重新整理裝置狀態")
}

#[test]
fn disconnect_ignores_elapsed_time_and_participant_order() {
    let mut list: DeviceList = serde_json::from_value(serde_json::json!({
        "current_device": { "device_id": "controller" },
        "my_binded_devices": [{
            "device_id": "testcomputer0001", "platform": 4, "status": "CONNECTED",
            "controlled_support": true, "controllable": true,
            "participants_info": [
                {"device_id": "other", "client_id": "first", "controlled_time": 3},
                {"device_id": "another", "client_id": "second", "controlled_time": 8}
            ]
        }]
    }))
    .unwrap();
    let expected = list.my_binded_devices[0].clone();
    list.my_binded_devices[0].participants_info[0]["controlled_time"] = 5.into();
    assert!(verify_disconnect(&list, &expected).is_ok());
    list.my_binded_devices[0].participants_info.reverse();
    assert!(verify_disconnect(&list, &expected).is_ok());

    list.my_binded_devices[0].participants_info[0]["client_id"] = "replacement".into();
    assert!(verify_disconnect(&list, &expected).is_err());
    list.my_binded_devices[0].participants_info.pop();
    assert!(verify_disconnect(&list, &expected).is_err());
    list.my_binded_devices[0].participants_info[0] = serde_json::json!({"controlled_time": 5});
    assert!(verify_disconnect(&list, &list.my_binded_devices[0]).is_err());
}

#[test]
fn disconnect_requires_the_same_remote_connection() {
    let mut list: DeviceList = serde_json::from_value(serde_json::json!({
        "current_device": { "device_id": "controller" },
        "my_binded_devices": [{
            "device_id": "testcomputer0001", "platform": 1, "status": "CONNECTED",
            "controlled_support": true, "controllable": true,
            "participants_info": [{"device_id": "other"}]
        }]
    }))
    .unwrap();
    let expected = list.my_binded_devices[0].clone();
    assert!(verify_disconnect(&list, &expected).is_ok());

    list.my_binded_devices[0].participants_info[0]["device_id"] = "different".into();
    assert!(verify_disconnect(&list, &expected).is_err());
    list.my_binded_devices[0].participants_info[0]["device_id"] = "controller".into();
    assert!(verify_disconnect(&list, &list.my_binded_devices[0]).is_err());
    list.my_binded_devices[0].participants_info.clear();
    assert!(verify_disconnect(&list, &list.my_binded_devices[0]).is_err());

    list.my_binded_devices[0] = expected.clone();
    list.my_binded_devices[0].controllable = false;
    assert!(verify_disconnect(&list, &expected).is_err());
    list.my_binded_devices.clear();
    assert!(verify_disconnect(&list, &expected).is_err());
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
                "{alias} 正在被其他裝置使用。接管後，其他裝置的連線會中斷，本機會連上這台電腦。"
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
