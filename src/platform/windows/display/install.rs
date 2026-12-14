//! Display-specific ownership and occupancy; package mechanics are shared.
use super::virtual_driver::Driver;
use crate::platform::windows::components::{
    Kind, Operation, Status,
    driver::{Package, Removal},
};
use anyhow::{Context, Result, ensure};
use windows::core::GUID;
const FILES: &[(&str, &[u8])] = &[
    (
        "OpenUUYCDisplay.inf",
        include_bytes!("../../../../assets/drivers/display/OpenUUYCDisplay.inf"),
    ),
    (
        "OpenUUYCDisplay.dll",
        include_bytes!("../../../../assets/drivers/display/OpenUUYCDisplay.dll"),
    ),
    (
        "OpenUUYCDisplay.cat",
        include_bytes!("../../../../assets/drivers/display/OpenUUYCDisplay.cat"),
    ),
];
const PACKAGE: Package = Package {
    kind: Kind::DisplayDriver,
    class: GUID::from_u128(0x4D36E968_E325_11CE_BFC1_08002BE10318),
    hardware: r"ROOT\OPENUUYC_DISPLAY",
    node: "OpenUUYCDisplay",
    description: "OpenUUYC Virtual Display Adapter",
    inf: "OpenUUYCDisplay.inf",
    catalog: "OpenUUYCDisplay.cat",
    files: FILES,
    repair: true,
};
#[derive(Debug, thiserror::Error)]
#[error(
    "虛擬顯示驅動程式仍有顯示器。請先接通其他顯示器、結束遠端連線並等待備援螢幕回收，再更換或解除安裝驅動程式"
)]
pub(crate) struct DriverInUse;
pub(crate) fn status() -> Result<Status> {
    let mut status = PACKAGE.status()?;
    if status.ready && Driver::device_instance().is_err() {
        status.label = "已安裝，顯示介面尚未準備好".into();
        status.ready = false;
    }
    Ok(status)
}
pub(crate) fn preflight(operation: Operation) -> Result<()> {
    let current = status()?;
    // Updating only the application/service leaves a current driver and its
    // persistent screen intact. Occupancy matters only if we replace/remove it.
    if operation == Operation::Install && current.ready {
        return Ok(());
    }
    if operation == Operation::Uninstall || current.installed {
        drop(removal_plan()?);
    }
    Ok(())
}
pub(crate) fn install() -> Result<bool> {
    let _serial = super::recovery::Serial::acquire()?;
    if status()?.ready {
        return Ok(false);
    }
    preflight(Operation::Install)?;
    PACKAGE.install()
}
fn removal_plan() -> Result<Removal> {
    let plan = PACKAGE.removal()?;
    if let Some(instance) = plan.instance()? {
        for target in super::topology::Topology::query(false)?
            .targets()?
            .iter()
            .filter(|t| t.available)
        {
            let path = target
                .adapter_path
                .trim_start_matches(r"\\?\")
                .trim_start_matches(r"\??\");
            let owner = path.split("#{").next().unwrap_or(path).replace('#', r"\");
            if owner.eq_ignore_ascii_case(&instance) {
                return Err(DriverInUse.into());
            }
        }
        if Driver::device_instance().is_ok() {
            drop(Driver::open().context("虛擬顯示驅動程式正在使用中，無法解除安裝")?);
        }
    }
    Ok(plan)
}
pub(crate) fn uninstall() -> Result<bool> {
    let _serial = super::recovery::Serial::acquire()?;
    let reboot = removal_plan()?.execute()?;
    if !reboot {
        ensure!(!status()?.removable, "解除安裝尚未完成，請重新檢查驅動程式狀態");
    }
    Ok(reboot)
}
