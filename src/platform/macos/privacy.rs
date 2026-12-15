//! Local-only privacy controls. The host owns permission checks, connection
//! lifetimes and recovery records. Process taps are never persisted.
use anyhow::{Context, Result, ensure};
use std::ffi::{CStr, CString, c_char};
unsafe extern "C" {
    fn fw_privacy_begin() -> bool;
    fn fw_privacy_end();
    fn fw_speaker_default(
        uid: *mut c_char,
        capacity: usize,
        muted: *mut bool,
        streams: *mut u32,
    ) -> i32;
    fn fw_speaker_tap(uid: *const c_char, stream: u32, tap: *mut u32) -> i32;
    fn fw_speaker_tap_active(tap: u32) -> bool;
    fn fw_speaker_untap(tap: u32) -> i32;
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

pub(crate) enum Speaker {
    Hardware { uid: String, muted: bool },
    Fixed { uid: String, streams: u32 },
}

pub(crate) fn default_speaker() -> Result<Option<Speaker>> {
    let mut uid = [0u8; 1024];
    let mut muted = false;
    let mut streams = 0;
    let status =
        unsafe { fw_speaker_default(uid.as_mut_ptr().cast(), uid.len(), &mut muted, &mut streams) };
    ensure!(
        status == 0,
        "無法取得預設音訊輸出的靜音狀態（Core Audio {status}）"
    );
    let uid = CStr::from_bytes_until_nul(&uid)?.to_str()?;
    Ok((!uid.is_empty()).then(|| {
        let uid = uid.to_owned();
        if streams == 0 {
            Speaker::Hardware { uid, muted }
        } else {
            Speaker::Fixed { uid, streams }
        }
    }))
}

// A private tap is owned by this process and released by Core Audio on exit.
// Never use the persistent hardware recovery path to unmute a different sink.
pub(crate) struct OutputTap(u32);

impl OutputTap {
    pub(crate) fn new(device: &str, stream: u32) -> Result<Self> {
        let uid = CString::new(device).context("無效的播放裝置識別碼")?;
        let mut id = 0;
        let status = unsafe { fw_speaker_tap(uid.as_ptr(), stream, &mut id) };
        ensure!(
            status == 0 && id != 0,
            "無法將此音訊輸出靜音，請確認 macOS 14.2 以上及系統音訊錄製權限（Core Audio {status}）"
        );
        let tap = Self(id);
        ensure!(tap.active(), "系統未啟用此裝置的軟體靜音");
        Ok(tap)
    }

    pub(crate) fn active(&self) -> bool {
        unsafe { fw_speaker_tap_active(self.0) }
    }
}

impl Drop for OutputTap {
    fn drop(&mut self) {
        let status = unsafe { fw_speaker_untap(self.0) };
        if status != 0 {
            tracing::warn!(status, "無法解除音訊輸出的軟體靜音");
        }
    }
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
