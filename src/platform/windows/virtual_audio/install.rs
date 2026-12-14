//! Optional audio component, using the common PnP/installation transaction.
use crate::platform::windows::components::{Kind, Operation, Status, driver::Package};
use anyhow::{Context, Result, ensure};
use windows::core::GUID;
include!(concat!(env!("OUT_DIR"), "/audio_driver.rs"));
const PACKAGE: Package = Package {
    kind: Kind::AudioDriver,
    class: GUID::from_u128(0x4d36e96c_e325_11ce_bfc1_08002be10318),
    hardware: r"ROOT\OPENUUYC_AUDIO",
    node: "OpenUUYCAudio",
    description: "OpenUUYC Virtual Audio",
    inf: "OpenUUYCAudio.inf",
    catalog: "OpenUUYCAudio.cat",
    files: FILES,
    repair: true,
};
pub(crate) fn status() -> Result<Status> {
    PACKAGE.status()
}
pub(crate) fn needs_package_update() -> Result<bool> {
    PACKAGE.needs_package_update()
}
pub(crate) fn bridge_open_error(error: windows::core::Error) -> anyhow::Error {
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    };
    let missing = [
        ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND,
        ERROR_DEV_NOT_EXIST,
        ERROR_DEVICE_NOT_CONNECTED,
    ]
    .iter()
    .any(|code| error.code() == code.to_hresult());
    let reason = if missing {
        match PACKAGE.unavailable_reason() {
            Ok(Some(reason)) => {
                format!("OpenUUYC 虛擬音效卡不可用：{reason}。請在被控端連線設定中檢查虛擬音效卡")
            }
            Ok(None) => {
                "OpenUUYC 虛擬音效卡裝置已啟動，但音訊介面不可用，請查看被控端診斷資訊".into()
            }
            Err(status) => format!("OpenUUYC 虛擬音效卡介面不可用，裝置狀態讀取失敗：{status:#}"),
        }
    } else if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
        "無法存取 OpenUUYC 虛擬音效卡，請檢查被控服務是否已安裝並正常執行".into()
    } else if error.code() == ERROR_SHARING_VIOLATION.to_hresult() {
        "OpenUUYC 虛擬音效卡正在被其他工作階段或處理程序使用，請結束占用後再試一次".into()
    } else {
        "無法開啟 OpenUUYC 虛擬音效卡介面，請查看被控端診斷資訊".into()
    };
    // Preserve the original Windows error for policy classification and the
    // installer's occupancy guard; the diagnostic text is not an error code.
    anyhow::Error::new(error).context(reason)
}
fn idle() -> Result<()> {
    if status()?.installed {
        // If another process owns the bridge, open fails and the mutation is
        // refused. Active WASAPI users also prevent removal, even without us.
        match super::Bridge::open() {
            Ok(mut bridge) => {
                let state = bridge.state()?;
                ensure!(
                    state.microphone_running == 0 && state.speaker_running == 0,
                    "虛擬音效卡正在使用，請先關閉使用它的套用和連線"
                );
            }
            Err(error) => {
                use windows::Win32::Foundation::{
                    ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND,
                    ERROR_PATH_NOT_FOUND,
                };
                let missing = error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|error| {
                        [
                            ERROR_FILE_NOT_FOUND,
                            ERROR_PATH_NOT_FOUND,
                            ERROR_DEV_NOT_EXIST,
                            ERROR_DEVICE_NOT_CONNECTED,
                        ]
                        .iter()
                        .any(|code| error.code() == code.to_hresult())
                    });
                ensure!(missing, "虛擬音效卡介面不可用或正在使用中：{error:#}");
            }
        }
    }
    Ok(())
}
pub(crate) fn preflight() -> Result<()> {
    idle()?;
    // Resolve ownership before other components are stopped or removed.
    drop(PACKAGE.removal()?);
    Ok(())
}
pub(crate) fn execute(operation: Operation) -> Result<bool> {
    idle()?;
    match operation {
        Operation::Install => {
            let mut defaults =
                super::defaults::Defaults::snapshot().context("無法儲存安裝前的預設音訊裝置")?;
            // Windows decides whether this boot permits the test-signed image.
            // TESTSIGNING is not the only supported development route (the
            // Startup Settings one-boot option leaves that BCD setting off).
            // Catalog verification, package ownership and PnP checks still run.
            let installed = PACKAGE.install().context("虛擬音效卡安裝或載入失敗。此測試簽章包需要這次啟動允許測試驅動程式，具體原因見系統錯誤和安裝記錄")
                .and_then(|reboot| { if !reboot { defaults.wait_for_install()?; } Ok(reboot) });
            let restored = defaults.restore().context("安裝後恢復預設音訊裝置失敗");
            match (installed, restored) {
                (Err(error), _) => Err(error),
                (Ok(_), Err(error)) => Err(error),
                (Ok(reboot), Ok(())) => Ok(reboot),
            }
        }
        Operation::Uninstall => {
            super::Defaults::recover_defaults().context("解除安裝前恢復預設音訊裝置失敗")?;
            PACKAGE.removal()?.execute()
        }
    }
}
