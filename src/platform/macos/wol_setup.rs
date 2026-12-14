use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdapterKey {
    pub guid: String,
    pub mac: String,
}
impl AdapterKey {
    pub fn validate(&self) -> Result<()> {
        uuid::Uuid::parse_str(&self.guid).context("網路卡識別碼無效")?;
        ensure!(
            self.mac.len() == 12 && self.mac.bytes().all(|b| b.is_ascii_hexdigit()),
            "網路卡MAC無效"
        );
        Ok(())
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Property {
    pub key: String,
    pub value: String,
    pub writable: bool,
}
impl Property {
    pub fn title(&self) -> &str {
        match self.key.as_str() {
            "WakeOnMagicPacket" => "喚醒封包喚醒（系統）",
            "*WakeOnMagicPacket" => "喚醒封包喚醒（驅動程式）",
            "AllowComputerToTurnOffDevice" => "網路卡電源管理",
            "S5WakeOnLan" => "關機後喚醒",
            "EnablePME" => "電源管理事件（PME）",
            "DeviceWake" => "允許網路卡喚醒電腦",
            "MagicPacketOnly" => "僅允許喚醒封包喚醒",
            _ => &self.key,
        }
    }
    pub fn enabled(&self) -> Option<bool> {
        match self.value.as_str() {
            "Enabled" | "1" => Some(true),
            "Disabled" | "0" => Some(false),
            _ => None,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Adapter {
    pub key: AdapterKey,
    pub name: String,
    pub description: String,
    pub index: u32,
    pub connected: bool,
    pub items: Vec<Property>,
    pub errors: Vec<String>,
}
pub(crate) fn inspect(
    key: Option<&AdapterKey>,
    apply: bool,
    cancel: &CancellationToken,
) -> Result<Vec<Adapter>> {
    ensure!(!cancel.is_cancelled(), "已取消");
    if apply {
        bail!("請在 Mac 系統設定中調整網路喚醒")
    }
    let mut result = Vec::new();
    for device in super::inventory()? {
        let id = AdapterKey {
            guid: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &device.mac).to_string(),
            mac: device.mac.iter().map(|v| format!("{v:02X}")).collect(),
        };
        if key.is_none_or(|k| *k == id) {
            result.push(Adapter {
                key: id,
                name: device.name,
                description: "macOS".into(),
                index: device.index,
                connected: true,
                items: vec![],
                errors: vec![],
            });
        }
    }
    Ok(result)
}
pub(crate) fn configure(key: &AdapterKey, cancel: &CancellationToken) -> Result<Vec<Adapter>> {
    inspect(Some(key), true, cancel)
}
