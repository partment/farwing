//! ConnectOptions.ClientType and account platform IDs are different enums.
use serde::{Deserialize, Serialize};

// 目前 Linux 沿用 Windows 桌面協定。帳號平台與連線類型的編號不同。
pub(crate) const LOCAL_CLIENT_TYPE: i32 = if cfg!(target_os = "macos") { 4 } else { 3 };
pub(crate) const LOCAL_ACCOUNT_PLATFORM: i32 =
    PeerPlatform::from_connect_client_type(LOCAL_CLIENT_TYPE)
        .account_code()
        .expect("本機桌面平台必須有對應的帳號代碼");

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) enum PeerPlatform {
    Windows,
    Mac,
    Android,
    Ios,
    Unknown,
}
impl PeerPlatform {
    pub const fn from_connect_client_type(value: i32) -> Self {
        match value {
            1 => Self::Ios,
            2 => Self::Android,
            3 => Self::Windows,
            4 => Self::Mac,
            _ => Self::Unknown,
        }
    }
    pub const fn account_code(self) -> Option<i32> {
        match self {
            Self::Windows => Some(1),
            Self::Android => Some(2),
            Self::Ios => Some(3),
            Self::Mac => Some(4),
            Self::Unknown => None,
        }
    }
}
