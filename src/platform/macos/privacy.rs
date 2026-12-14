//! Local-only privacy controls. The host owns permission checks, connection
//! lifetimes and recovery records. Only persistent Core Audio UIDs cross this boundary.
use anyhow::{Context, Result, ensure};
use std::ffi::{CStr, CString, c_char};
unsafe extern "C" {
    fn fw_privacy_begin() -> bool;
    fn fw_privacy_end();
    fn fw_speaker_default(uid: *mut c_char, capacity: usize, muted: *mut bool) -> i32;
    fn fw_speaker_mute(uid: *const c_char, muted: bool) -> i32;
    fn fw_speaker_generation() -> u64;
    fn fw_lock_available() -> bool;
    fn fw_lock_screen() -> bool;
}

pub(crate) fn supported() -> bool {
    // All supported macOS versions use ScreenCaptureKit display filters.
    true
}

pub(crate) struct Blackout(());
impl Blackout {
    pub(crate) fn new() -> Result<Self> {
        ensure!(
            unsafe { fw_privacy_begin() },
            "無法在所有本機螢幕啟用螢幕隱私保護"
        );
        Ok(Self(()))
    }
}
impl Drop for Blackout {
    fn drop(&mut self) {
        unsafe { fw_privacy_end() };
    }
}

pub(crate) fn lock_supported() -> bool {
    unsafe { fw_lock_available() }
}

pub(crate) fn lock_screen() -> Result<()> {
    ensure!(unsafe { fw_lock_screen() }, "macOS 無法鎖定目前的登入階段");
    Ok(())
}

pub(crate) fn default_speaker() -> Result<Option<(String, bool)>> {
    let mut uid = [0u8; 1024];
    let mut muted = false;
    let status = unsafe { fw_speaker_default(uid.as_mut_ptr().cast(), uid.len(), &mut muted) };
    ensure!(
        status == 0,
        "無法取得預設音訊輸出的靜音狀態（Core Audio {status}）"
    );
    let uid = CStr::from_bytes_until_nul(&uid)?.to_str()?;
    Ok((!uid.is_empty()).then(|| (uid.to_owned(), muted)))
}

pub(crate) fn set_speaker_mute(device: &str, muted: bool) -> Result<()> {
    let uid = CString::new(device).context("無效的播放裝置識別碼")?;
    let status = unsafe { fw_speaker_mute(uid.as_ptr(), muted) };
    ensure!(
        status == 0,
        "無法切換播放裝置的靜音狀態（Core Audio {status}）"
    );
    Ok(())
}

pub(crate) fn speaker_changes() -> Option<impl Fn() -> bool> {
    let last = std::cell::Cell::new(unsafe { fw_speaker_generation() });
    Some(move || {
        let current = unsafe { fw_speaker_generation() };
        last.replace(current) != current
    })
}
