use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    ptr::NonNull,
    time::{Duration, Instant},
};
unsafe extern "C" {
    fn fw_capture_permitted() -> bool;
    fn fw_capture_open(
        id: u32,
        w: u32,
        h: u32,
        audio: bool,
        cursor: bool,
        nv12: bool,
    ) -> *mut c_void;
    fn fw_capture_cursor(handle: *mut c_void, visible: bool) -> bool;
    fn fw_capture_close(handle: *mut c_void) -> i32;
    fn fw_capture_video(
        handle: *mut c_void,
        out: *mut *mut c_void,
        w: u32,
        h: u32,
        timeout: u32,
        age_ns: *mut u64,
    ) -> i32;
    fn fw_pixel_has_content(image: *mut c_void) -> bool;
    fn fw_pixel_nv12(image: *mut c_void) -> bool;
    fn fw_pixel_free(image: *mut c_void);
    fn fw_pixel_copy(image: *mut c_void, dest: *mut u8, len: usize) -> i32;
    fn fw_capture_audio(handle: *mut c_void, dest: *mut f32, count: usize) -> i32;
}
/// A retained BGRA or video-range NV12 CVPixelBuffer. Its producer cannot recycle this surface
/// until the last cached or in-flight frame releases it.
pub(crate) struct PixelBuffer(NonNull<c_void>);
// Core Video reference counts are thread safe. Consumers only read the image.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}
impl PixelBuffer {
    /// The caller transfers one retain of a valid Core Video pixel buffer.
    pub(super) unsafe fn owned(ptr: *mut c_void) -> Result<Self> {
        Ok(Self(NonNull::new(ptr).context("無法取得影格緩衝區")?))
    }
    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
    pub(super) fn nv12(&self) -> bool {
        unsafe { fw_pixel_nv12(self.as_ptr()) }
    }
    pub(super) fn has_content(&self) -> bool {
        unsafe { fw_pixel_has_content(self.as_ptr()) }
    }
    pub(super) fn packed(&self, w: u32, h: u32) -> Result<Vec<u8>> {
        let len = usize::try_from(u64::from(w) * u64::from(h))?
            .checked_mul(4)
            .context("無效的畫面尺寸")?;
        ensure!(len <= 256 * 1024 * 1024, "畫面太大");
        let mut bytes = Vec::with_capacity(len);
        ensure!(
            unsafe { fw_pixel_copy(self.as_ptr(), bytes.as_mut_ptr(), len) } == 1,
            "無法讀取影格像素"
        );
        // fw_pixel_copy initializes every packed row before reporting success.
        unsafe { bytes.set_len(len) };
        Ok(bytes)
    }
}
impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { fw_pixel_free(self.as_ptr()) }
    }
}

pub(crate) fn permitted() -> bool {
    unsafe { fw_capture_permitted() }
}
pub(super) enum Video {
    Frame(PixelBuffer, Instant),
    Idle,
    Blank,
}
pub(super) struct Stream(NonNull<c_void>, bool);
// One worker owns the handle. ScreenCaptureKit serializes callbacks into the native condition lock.
unsafe impl Send for Stream {}
impl Stream {
    pub fn open(
        id: u32,
        (w, h): (u32, u32),
        audio: bool,
        cursor: bool,
        nv12: bool,
    ) -> Result<Self> {
        ensure!(
            permitted(),
            "請在「系統設定 → 隱私權與安全性 → 螢幕與系統音訊錄製」允許 OpenUUYC"
        );
        NonNull::new(unsafe { fw_capture_open(id, w, h, audio, cursor, nv12) })
            .map(|handle| Self(handle, audio))
            .context("無法啟動 ScreenCaptureKit，請確認螢幕與系統音訊錄製權限")
    }
    pub fn set_cursor(&mut self, visible: bool) -> bool {
        unsafe { fw_capture_cursor(self.0.as_ptr(), visible) }
    }
    pub fn video(&mut self, (w, h): (u32, u32), timeout: u32) -> Result<Video> {
        let mut image = std::ptr::null_mut();
        let mut age_ns = 0;
        match unsafe { fw_capture_video(self.0.as_ptr(), &mut image, w, h, timeout, &mut age_ns) } {
            1 => {
                let now = Instant::now();
                let displayed = now.checked_sub(Duration::from_nanos(age_ns)).unwrap_or(now);
                Ok(Video::Frame(
                    unsafe { PixelBuffer::owned(image)? },
                    displayed,
                ))
            }
            0 => Ok(Video::Idle),
            2 => Ok(Video::Blank),
            _ => anyhow::bail!("螢幕擷取已中斷"),
        }
    }
    pub fn audio(&mut self, samples: &mut [f32]) -> Result<bool> {
        let code =
            unsafe { fw_capture_audio(self.0.as_ptr(), samples.as_mut_ptr(), samples.len()) };
        ensure!(code >= 0, "系統音訊擷取已中斷");
        Ok(code == 1)
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        let status = unsafe { fw_capture_close(self.0.as_ptr()) };
        let kind = if self.1 { "audio" } else { "display" };
        if status == 0 {
            tracing::info!(kind, "ScreenCaptureKit stream stopped");
        } else {
            tracing::warn!(kind, status, "ScreenCaptureKit stop not confirmed");
        }
    }
}
