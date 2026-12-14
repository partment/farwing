//! Account-device power commands. See docs/official-device-power.md.
use crate::account::api::DeviceInfo;
use anyhow::{Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerAction {
    Wake,
    Shutdown,
    Reboot,
}

impl PowerAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Wake => "開機",
            Self::Shutdown => "關機",
            Self::Reboot => "重新啟動",
        }
    }

    pub fn check(
        self,
        device: &DeviceInfo,
        features: &crate::account::feature_ability::FeatureCatalog,
    ) -> Result<()> {
        device.validated_device_id()?;
        if !matches!(device.platform, 1 | 4) || !device.controlled_support {
            bail!("該裝置不支援電腦電源操作");
        }
        if !device.controllable {
            bail!("該裝置未開放遠端控制");
        }
        match self {
            Self::Wake => {
                if device.status != "DISCONNECTED" {
                    bail!("只有離線裝置可以傳送開機請求");
                }
                if !device.support_wol {
                    bail!("該裝置未提供遠端開機能力");
                }
            }
            Self::Shutdown | Self::Reboot => {
                let feature = if self == Self::Shutdown {
                    crate::account::feature_ability::Feature::Shutdown
                } else {
                    crate::account::feature_ability::Feature::Reboot
                };
                if !features
                    .policy(device.platform, &device.version_name)
                    .supports(feature)
                {
                    bail!("官方目前能力設定不支援該裝置的電源操作");
                }
                if !device.is_connected() {
                    bail!("只有上線裝置可以關機或重新啟動");
                }
            }
        }
        Ok(())
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct PowerReceipt {
    pub current_device_in_same_network: Option<bool>,
    pub assist_count: Option<u32>,
    pub router_wol: Option<bool>,
}

impl PowerReceipt {
    pub fn summary(&self, action: PowerAction) -> String {
        if action != PowerAction::Wake {
            return "請求已接受，等待裝置狀態變化".into();
        }
        let mut routes = Vec::new();
        if self.current_device_in_same_network == Some(true) {
            routes.push("目前裝置同網".to_owned());
        }
        if let Some(count) = self.assist_count {
            routes.push(format!("{count} 台協助裝置"));
        }
        if self.router_wol == Some(true) {
            routes.push("路由器喚醒".to_owned());
        }
        if routes.is_empty() {
            "開機請求已接受，等待上線".into()
        } else {
            format!("開機請求已接受，等待上線 · {}", routes.join(" · "))
        }
    }
}
