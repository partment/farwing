use anyhow::{Result, ensure};
unsafe extern "C" {
    fn fw_startup(action: i32) -> i32;
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    Disabled,
    Enabled,
    RequiresApproval,
}
pub(crate) fn unavailable() -> Option<String> {
    (unsafe { fw_startup(-1) } < 0).then(|| "請使用 macOS 13 以上版本，並從應用程式套件啟動".into())
}
pub(crate) fn state() -> Result<State> {
    Ok(match unsafe { fw_startup(-1) } {
        1 => State::Enabled,
        2 => State::RequiresApproval,
        _ => State::Disabled,
    })
}
pub(crate) fn enabled() -> Result<bool> {
    Ok(state()? == State::Enabled)
}
pub(crate) fn set_image(enabled: bool, _: &std::path::Path) -> Result<()> {
    configure(enabled)
}
pub(crate) fn configure(enabled: bool) -> Result<()> {
    ensure!(
        unsafe { fw_startup(i32::from(enabled)) } == i32::from(enabled),
        "請確認「系統設定」中的登入項目"
    );
    Ok(())
}
