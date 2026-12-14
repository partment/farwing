use super::capture::{Desktop, Device, Image};
use crate::media::encoding::{Backend, Capability, Codec, Color, Format, QualityTarget, Rate};
pub(crate) use crate::media::encoding::{Encoded, FrameTiming};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

pub(crate) fn probe(
    desktop: &mut Desktop,
    is_active: impl Fn() -> bool,
) -> Result<Vec<Capability>> {
    // Capability discovery must never capture a desktop before a user accepts a connection.
    let size = (320, 192);
    let image = Image::Cpu {
        width: size.0,
        height: size.1,
        pixels: std::sync::Arc::new(vec![0; (size.0 * size.1 * 4) as usize]),
    };
    let candidates = [
        (Backend::VideoToolbox, Format::AVC),
        (
            Backend::VideoToolbox,
            Format {
                codec: Codec::H265,
                ..Format::AVC
            },
        ),
        (Backend::Software, Format::AVC),
    ];
    let rate = Rate {
        target: 2_000_000,
        peak: 2_000_000,
        fps: 30,
        quality: 1,
        quality_target: QualityTarget {
            bitrate: 2_000_000,
            fps: 30,
        },
    };
    let mut result = Vec::new();
    for (backend, format) in candidates {
        if !is_active() {
            bail!("被控準備已取消");
        }
        let probe = (|| -> Result<Capability> {
            let mut encoder = if backend == Backend::Software {
                Encoder::software_format(&desktop.device, size, format, rate)?
            } else {
                Encoder::hardware_format(backend, &desktop.device, size, format, rate, Color::Sdr)?
            };
            let output = encoder
                .encode(&image, 0, true)?
                .into_iter()
                .find_map(|encoded| {
                    crate::media::video_format::parse_stream_format(
                        format.codec.media(),
                        &encoded.data,
                    )
                })
                .context("編碼器沒有產生可驗證的影像格式")?;
            ensure!(
                output.chroma_format_idc == format.chroma
                    && output.bit_depth_luma == format.depth
                    && output.bit_depth_chroma == format.depth
                    && (output.visible_width, output.visible_height) == size,
                "編碼器實際位元流與請求格式不一致"
            );
            Ok(Capability {
                adapter: desktop.screen.adapter,
                backend,
                format,
                maximum: encoder.maximum_size(),
            })
        })();
        match probe {
            Ok(capability) => {
                tracing::debug!(?capability, "host encoder capability verified from SPS");
                result.push(capability);
            }
            Err(error) => {
                tracing::debug!(?backend, ?format, %error, "host encoder capability rejected")
            }
        }
    }
    ensure!(!result.is_empty(), "所選桌面沒有可用的視訊編碼器");
    Ok(result)
}

pub(crate) struct Runtime;
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct SwitchCandidate(pub String);
impl Runtime {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self)
    }
    /// Windows 那边这个构造器会顺手抢一份 GPU 调度租约（采集和编码挤在同一块卡上
    /// 时给谁优先）；Linux 没有这回事，只为让共享的采集循环两边同一个形状。
    pub(crate) fn with_gpu_compatibility(_compatible: bool) -> Result<Self> {
        Self::new()
    }
    pub(crate) fn begin_gpu_work(&mut self, _compatible: bool) {}
    pub(crate) fn end_gpu_work(&mut self) {}
}
unsafe extern "C" {
    fn fw_encoder_new(hevc: bool, w: u32, h: u32, bps: u32, fps: u32, nv12: bool) -> *mut c_void;
    fn fw_encoder_rate(handle: *mut c_void, bps: u32, fps: u32) -> bool;
    fn fw_encoder_upload(handle: *mut c_void, pixels: *const u8, len: usize) -> *mut c_void;
    fn fw_encode(
        handle: *mut c_void,
        buffer: *mut c_void,
        pts: i64,
        key: bool,
        sync: *mut bool,
    ) -> *mut c_void;
    fn fw_submit_delta(
        handle: *mut c_void,
        buffer: *mut c_void,
        pts: i64,
        job: *mut c_void,
        done: extern "C" fn(*mut c_void, *mut c_void, bool),
    );
    fn fw_encoder_drain(handle: *mut c_void);
    fn fw_encoder_free(handle: *mut c_void);
}
pub(crate) struct Hardware {
    session: NonNull<c_void>,
    format: Format,
    size: (u32, u32),
    rate: crate::media::encoding::rate::Controller,
    fps: u32,
    live: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
}
// Only the encoder worker touches the VT session. Callbacks own their data.
unsafe impl Send for Hardware {}
impl Drop for Hardware {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        unsafe { fw_encoder_free(self.session.as_ptr()) }
    }
}
fn output(format: Format, data: Vec<u8>, timestamp: i64, keyframe: bool) -> Encoded {
    Encoded {
        data,
        keyframe,
        timestamp_100ns: timestamp,
        is_new: true,
        timing: None,
        format,
        // Match VideoToolbox's sRGB / BT.709 video-range VUI.
        color: crate::media::video_color::VideoColorSpace {
            primaries: 1,
            transfer: 13,
            matrix: 1,
            range: 1,
            hdr_metadata: None,
        },
    }
}

impl Hardware {
    pub(crate) fn asynchronous(&self) -> bool {
        // At 4K the AVC encoder queues more work than it can finish in
        // one refresh. Keep that mode serial to avoid a second frame of lag.
        self.live.load(Ordering::Acquire)
            && (self.format.codec == Codec::H265 || self.size.0 * self.size.1 < 3840 * 2160)
    }

    // A full send queue can also mean that the network is busy. Only
    // abandon overlap if both permits are still inside VideoToolbox.
    pub(crate) fn both_inputs_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) >= 2
    }

    pub(crate) fn finish_synchronously(&mut self) {
        if self.live.swap(false, Ordering::AcqRel) {
            unsafe { fw_encoder_drain(self.session.as_ptr()) };
        }
    }

    // Only the capture owner submits frames. The completion owns the packet
    // and its queue reservation. It never borrows the encoder or the surface.
    pub(crate) fn submit_delta(
        &mut self,
        image: &Image,
        timestamp: i64,
        complete: impl FnOnce(Option<Encoded>) + Send + 'static,
    ) -> Result<()> {
        ensure!(image.size() == self.size, "畫面尺寸與編碼器不符");
        let Image::Surface { buffer, .. } = image else {
            bail!("非原生影格無法排入 VideoToolbox");
        };
        let format = self.format;
        let size = self.size;
        let live = Arc::clone(&self.live);
        let pending = Arc::clone(&self.pending);
        pending.fetch_add(1, Ordering::AcqRel);
        let job = move |bytes: Option<Vec<u8>>, key: bool| {
            pending.fetch_sub(1, Ordering::AcqRel);
            if !live.load(Ordering::Acquire) {
                return;
            }
            let data = bytes.filter(|data| {
                crate::media::video_format::parse_stream_format(format.codec.media(), data)
                    .is_none_or(|actual| {
                        actual.chroma_format_idc == format.chroma
                            && actual.bit_depth_luma == format.depth
                            && actual.bit_depth_chroma == format.depth
                            && (actual.visible_width, actual.visible_height) == size
                    })
            });
            if data.is_none() {
                live.store(false, Ordering::Release);
            }
            complete(data.map(|bytes| output(format, bytes, timestamp, key)));
        };
        unsafe {
            submit(self.session, buffer.as_ptr(), timestamp, job);
        }
        Ok(())
    }
}

// The native reply owns the Box and calls this exact monomorphization
// once, including synchronous submission errors and discarded callbacks.
unsafe fn submit<F: FnOnce(Option<Vec<u8>>, bool) + Send + 'static>(
    session: NonNull<c_void>,
    frame: *mut c_void,
    timestamp: i64,
    job: F,
) {
    extern "C" fn done<F: FnOnce(Option<Vec<u8>>, bool)>(
        context: *mut c_void,
        data: *mut c_void,
        key: bool,
    ) {
        let job = unsafe { Box::from_raw(context.cast::<F>()) };
        job(unsafe { super::videotoolbox::take_data(data) }, key);
    }
    unsafe {
        fw_submit_delta(
            session.as_ptr(),
            frame,
            timestamp,
            Box::into_raw(Box::new(job)).cast(),
            done::<F>,
        );
    }
}

pub(crate) enum Encoder {
    Hardware(Hardware),
    Software(Box<super::software_encoder::Encoder>),
}
impl Encoder {
    pub(crate) fn hardware_format(
        backend: Backend,
        _device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
    ) -> Result<Self> {
        Self::open_hardware(backend, size, format, rate, color, false)
    }

    fn open_hardware(
        backend: Backend,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
        nv12: bool,
    ) -> Result<Self> {
        ensure!(
            backend == Backend::VideoToolbox && backend.accepts(format) && !color.is_hdr(),
            "不支援這個影像格式"
        );
        ensure!(
            size.0 > 0
                && size.1 > 0
                && size.0 <= 4096
                && size.1 <= 4096
                && size.0 % 2 == 0
                && size.1 % 2 == 0,
            "無效的視訊尺寸"
        );
        let ptr = unsafe {
            fw_encoder_new(
                format.codec == Codec::H265,
                size.0,
                size.1,
                rate.target,
                rate.fps,
                nv12,
            )
        };
        Ok(Self::Hardware(Hardware {
            session: NonNull::new(ptr).context("無法建立 VideoToolbox 編碼器")?,
            format,
            size,
            rate: crate::media::encoding::rate::Controller::new(rate),
            fps: rate.fps,
            live: Arc::new(AtomicBool::new(true)),
            pending: Arc::new(AtomicUsize::new(0)),
        }))
    }
    #[cfg(test)]
    pub(super) fn synthetic_surface(&self, bytes: &[u8]) -> Image {
        let Self::Hardware(e) = self else {
            panic!("surface test needs VideoToolbox")
        };
        let pixel = unsafe {
            super::stream::PixelBuffer::owned(fw_encoder_upload(
                e.session.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
            ))
            .unwrap()
        };
        Image::Surface {
            buffer: std::sync::Arc::new(pixel),
            width: e.size.0,
            height: e.size.1,
        }
    }

    pub(crate) fn hardware_images(backend: Backend) -> bool {
        backend == Backend::VideoToolbox
    }
    pub(crate) fn hardware_format_from_frame(
        backend: Backend,
        _device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
        image: &Image,
    ) -> Result<Self> {
        let nv12 = image.nv12();
        Self::open_hardware(backend, size, format, rate, color, nv12)
    }
    pub(crate) fn reconfigure_stream(
        &mut self,
        _device: &Device,
        _size: (u32, u32),
        _format: Format,
        _rate: Rate,
        _color: Color,
    ) -> Result<bool> {
        Ok(false)
    }
    pub(crate) fn software_format(
        _device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
    ) -> Result<Self> {
        Ok(Self::Software(Box::new(
            super::software_encoder::Encoder::new(size, format, rate)?,
        )))
    }
    pub(crate) fn path(&self) -> &'static str {
        match self {
            Self::Hardware(_) => "VideoToolbox",
            Self::Software(_) => "Rust H.264",
        }
    }
    pub(crate) fn implementation(&self) -> i32 {
        match self {
            Self::Hardware(_) => Backend::VideoToolbox,
            Self::Software(_) => Backend::Software,
        }
        .implementation()
    }
    pub(crate) fn maximum_size(&self) -> (u32, u32) {
        match self {
            Self::Hardware(_) => (3840, 2160),
            Self::Software(e) => e.maximum_size(),
        }
    }
    pub(crate) fn configure_rate(&mut self, rate: Rate) -> Result<bool> {
        match self {
            Self::Hardware(e) => {
                // The capture loop asks on every frame. Its return value means
                // "references lost, force an IDR", not "property call succeeded".
                // Use the negotiated FPS for VT even after a still desktop.
                // The shared controller can retain a lower observed FPS after
                // switching 30 -> 60. Use it for bitrate thresholds only.
                let Some(update) = e.rate.decide(rate) else {
                    return Ok(false);
                };
                ensure!(
                    unsafe {
                        fw_encoder_rate(
                            e.session.as_ptr(),
                            update.rate.target,
                            if e.fps == rate.fps { 0 } else { rate.fps },
                        )
                    },
                    "VideoToolbox 無法更新位元率或影格率"
                );
                e.fps = rate.fps;
                e.rate.commit(update);
                // Updating a live VT session preserves its reference frames.
                Ok(false)
            }
            Self::Software(e) => e.configure(rate),
        }
    }
    pub(crate) fn encode(
        &mut self,
        image: &Image,
        timestamp: i64,
        keyframe: bool,
    ) -> Result<Vec<Encoded>> {
        self.encode_cancellable(
            image,
            timestamp,
            keyframe,
            &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }
    pub(crate) fn encode_cancellable(
        &mut self,
        image: &Image,
        timestamp: i64,
        keyframe: bool,
        cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<Encoded>> {
        if keyframe && let Self::Software(e) = self {
            e.request_keyframe();
        }
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire),
            "編碼已取消"
        );
        match self {
            Self::Software(e) => e.encode(image, timestamp, keyframe, cancel),
            Self::Hardware(e) => {
                ensure!(image.size() == e.size, "畫面尺寸與編碼器不符");
                let uploaded;
                let buffer = match image {
                    Image::Surface { buffer, .. } => buffer.as_ref(),
                    Image::Cpu { pixels, .. } => {
                        uploaded = unsafe {
                            super::stream::PixelBuffer::owned(fw_encoder_upload(
                                e.session.as_ptr(),
                                pixels.as_ptr(),
                                pixels.len(),
                            ))?
                        };
                        &uploaded
                    }
                };
                let mut sync = false;
                let data = unsafe {
                    super::videotoolbox::take_data(fw_encode(
                        e.session.as_ptr(),
                        buffer.as_ptr(),
                        timestamp,
                        keyframe,
                        &mut sync,
                    ))
                }
                .context("VideoToolbox 編碼失敗")?;
                Ok(vec![output(e.format, data, timestamp, sync)])
            }
        }
    }
}
