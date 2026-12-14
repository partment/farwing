use super::window_manager::{self, Request};
use std::ffi::c_void;
unsafe extern "C" {
    fn fw_tray(callback: extern "C" fn(bool)) -> *mut c_void;
    fn fw_tray_active(tray: *mut c_void, active: bool);
    fn fw_tray_close(tray: *mut c_void);
}
extern "C" fn selected(exit: bool) {
    let _ = window_manager::send(if exit {
        Request::Exit
    } else {
        Request::ShowMain
    });
}
pub(super) struct Tray(std::ptr::NonNull<c_void>);
impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        std::ptr::NonNull::new(unsafe { fw_tray(selected) })
            .map(Self)
            .ok_or_else(|| anyhow::anyhow!("無法建立選單列項目"))
    }
    pub fn set_controlled(&self, active: bool) {
        unsafe { fw_tray_active(self.0.as_ptr(), active) }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe { fw_tray_close(self.0.as_ptr()) }
    }
}
