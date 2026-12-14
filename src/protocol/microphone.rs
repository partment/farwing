//! VirtualAudioDriverPolicyResponse errors shared by the host and viewer.
//! Official 4.41.2: S4F48D0 component load/init, S4077E0 policy,
//! GBE6FA0 maps these wire values independently of assistance identity.
pub(crate) const COMPONENT_UNAVAILABLE: i32 = 0x0e00_3001;
pub(crate) const NOT_ALLOWED: i32 = 0x0e00_3006;
pub(crate) const INITIALIZATION_FAILED: i32 = 0x0e00_3012;

pub(crate) fn failure_message(code: i32) -> String {
    let reason = match code {
        COMPONENT_UNAVAILABLE => {
            "被控端虛擬音訊元件不可用，請在被控端連線設定中檢查虛擬音效卡是否已安裝、是否被 Windows 阻止載入。具體原因見被控端診斷資訊"
        }
        NOT_ALLOWED => "被控端未允許麥克風輸入，或這次工作階段授權已失效",
        INITIALIZATION_FAILED => "被控端虛擬音訊初始化失敗，請查看被控端診斷資訊",
        _ => "遠端麥克風請求失敗",
    };
    format!("{reason}（{code:#x}）")
}
