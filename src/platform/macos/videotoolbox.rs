use crate::media::{
    VideoCodec,
    decode_api::{DecodeError, VideoDecoderConfig},
};
use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

unsafe extern "C" {
    fn fw_vt_decode_supported(hevc: bool) -> bool;
    fn fw_decoder_new(
        hevc: bool,
        full_chroma: bool,
        sets: *const *const u8,
        lengths: *const usize,
    ) -> *mut c_void;
    fn fw_decoder_free(session: *mut c_void);
    fn fw_decode(
        session: *mut c_void,
        data: *const u8,
        len: usize,
        w: *mut u32,
        h: *mut u32,
    ) -> *mut c_void;
    fn fw_data_bytes(handle: *mut c_void, len: *mut usize) -> *const u8;
    fn fw_data_free(handle: *mut c_void);
}

// Accept one retained NSData from video.m and copy before releasing it.
pub(super) unsafe fn take_data(handle: *mut c_void) -> Option<Vec<u8>> {
    if handle.is_null() {
        return None;
    }
    let mut len = 0;
    let p = unsafe { fw_data_bytes(handle, &mut len) };
    let data = if p.is_null() || len == 0 || len > 128 * 1024 * 1024 {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(p, len) }.to_vec())
    };
    unsafe { fw_data_free(handle) };
    data
}

// 讓影格佇列直接持有已封裝好的 NSData，4K 4:4:4 每幀可少複製約 24 MiB。
struct PixelData(NonNull<c_void>);

// fw_decode 交出唯一的持有權後，沒有其他程式碼再修改這塊記憶體。
unsafe impl Send for PixelData {}

impl AsRef<[u8]> for PixelData {
    fn as_ref(&self) -> &[u8] {
        let mut len = 0;
        let data = unsafe { fw_data_bytes(self.0.as_ptr(), &mut len) };
        if data.is_null() || len == 0 || len > 128 * 1024 * 1024 {
            return &[];
        }
        // biPlanar 只回傳非空的連續資料，指標有效期與 PixelData 相同。
        unsafe { std::slice::from_raw_parts(data, len) }
    }
}

impl Drop for PixelData {
    fn drop(&mut self) {
        unsafe { fw_data_free(self.0.as_ptr()) };
    }
}

pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub full_chroma: bool,
    pub data: bytes::Bytes,
}
pub(crate) enum Output {
    Cpu(Frame),
}
pub(crate) fn probe(codec: VideoCodec, w: u32, h: u32, depth: u8, chroma: u8) -> bool {
    matches!(codec, VideoCodec::H264 | VideoCodec::H265)
        && depth == 8
        && matches!(chroma, 1 | 3)
        && (1..=8192).contains(&w)
        && (1..=8192).contains(&h)
        && w * h <= 33_554_432
        && unsafe { fw_vt_decode_supported(codec == VideoCodec::H265) }
        && (chroma == 1 || supports_444(codec, w, h))
}

// VTIsHardwareDecodeSupported 不區分 4:2:0 和 4:4:4。逐種編碼實際解碼，
// 驗證原生色度平面，快取此 Mac 可用的最高畫質。
fn supports_444(codec: VideoCodec, width: u32, height: u32) -> bool {
    use std::sync::OnceLock;
    static AVC: OnceLock<(u32, u32)> = OnceLock::new();
    static HEVC: OnceLock<(u32, u32)> = OnceLock::new();
    let cache = if codec == VideoCodec::H265 {
        &HEVC
    } else {
        &AVC
    };
    let &(w, h) = cache.get_or_init(|| {
        for (w, h) in crate::protocol::capability::QUALITY_DIMENSIONS
            .into_iter()
            .rev()
        {
            let size = (w as u32, h as u32);
            let Some(data) = crate::media::decoder::diagnostics::sample_444(codec, size) else {
                continue;
            };
            let mut session = Session::new(codec);
            if let Ok(Output::Cpu(frame)) = session.decode(data, &AtomicBool::new(false))
                && frame.full_chroma
                && (frame.width, frame.height) == size
                && frame.data.len() == w as usize * h as usize * 3
            {
                return size;
            }
        }
        (0, 0)
    });
    width.max(height) <= w && width.min(height) <= h
}
struct Decoder(NonNull<c_void>);
// Exclusive ownership moves to the decode worker. No outstanding callbacks at return.
unsafe impl Send for Decoder {}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { fw_decoder_free(self.0.as_ptr()) }
    }
}
pub(crate) struct Session {
    hevc: bool,
    full_chroma: bool,
    sets: [Vec<u8>; 3],
    decoder: Option<Decoder>,
}
impl Session {
    fn new(codec: VideoCodec) -> Self {
        Self {
            hevc: codec == VideoCodec::H265,
            full_chroma: false,
            sets: Default::default(),
            decoder: None,
        }
    }

    pub fn open(config: &VideoDecoderConfig) -> Result<Self, DecodeError> {
        let mut s = Self::new(config.codec);
        s.packet(&config.extra_data)?;
        let chroma = if s.full_chroma { 3 } else { 1 };
        if !probe(config.codec, config.width, config.height, 8, chroma) {
            return Err(DecodeError::Unsupported);
        }
        Ok(s)
    }
    fn packet(&mut self, bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(DecodeError::InvalidInput);
        }
        let mut packet = Vec::with_capacity(bytes.len());
        for unit in openuuyc_codec::syntax::h264::nal::AnnexBSplitter::new(bytes) {
            let Some(&head) = unit.first() else { continue };
            let kind = if self.hevc {
                (head >> 1) & 63
            } else {
                head & 31
            };
            let slot = match (self.hevc, kind) {
                (true, 32..=34) => Some((kind - 32) as usize),
                (false, 7..=8) => Some((kind - 7) as usize),
                _ => None,
            };
            if let Some(i) = slot {
                if unit.len() > 65535 {
                    return Err(DecodeError::InvalidInput);
                }
                if self.sets[i].as_slice() != unit {
                    // 首幀及中途變更 SPS 時都要確認格式，不可把 4:4:4 交給 NV12。
                    let format = match (self.hevc, kind) {
                        (false, 7) => crate::media::video_format::parse_h264_sps(unit),
                        (true, 33) => crate::media::video_format::parse_h265_sps(unit),
                        _ => None,
                    };
                    if let Some(format) = format {
                        if !matches!(format.chroma_format_idc, 1 | 3)
                            || format.bit_depth_luma != 8
                            || format.bit_depth_chroma != 8
                        {
                            return Err(DecodeError::Unsupported);
                        }
                        self.full_chroma = format.chroma_format_idc == 3;
                    } else if matches!((self.hevc, kind), (false, 7) | (true, 33)) {
                        return Err(DecodeError::InvalidInput);
                    }
                    self.sets[i] = unit.to_vec();
                    self.decoder = None;
                }
            } else {
                packet.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                packet.extend_from_slice(unit);
            }
        }
        Ok(packet)
    }
    pub fn decode(&mut self, payload: &[u8], cancel: &AtomicBool) -> Result<Output, DecodeError> {
        if cancel.load(Ordering::Acquire) {
            return Err(DecodeError::Closed);
        }
        let packet = self.packet(payload)?;
        if packet.is_empty() {
            return Err(DecodeError::NeedKeyframe);
        }
        if self.decoder.is_none() {
            let count = if self.hevc { 3 } else { 2 };
            if self.sets[..count].iter().any(Vec::is_empty) {
                return Err(DecodeError::NeedKeyframe);
            }
            let ptrs = self.sets.each_ref().map(Vec::as_ptr);
            let lengths = self.sets.each_ref().map(Vec::len);
            let ptr = unsafe {
                fw_decoder_new(self.hevc, self.full_chroma, ptrs.as_ptr(), lengths.as_ptr())
            };
            self.decoder = Some(Decoder(NonNull::new(ptr).ok_or(DecodeError::Unsupported)?));
        }
        let d = self.decoder.as_ref().ok_or(DecodeError::Backend)?;
        let (mut width, mut height) = (0, 0);
        let data = unsafe {
            NonNull::new(fw_decode(
                d.0.as_ptr(),
                packet.as_ptr(),
                packet.len(),
                &mut width,
                &mut height,
            ))
        }
        .ok_or(DecodeError::NeedKeyframe)?;
        if cancel.load(Ordering::Acquire) {
            return Err(DecodeError::Closed);
        }
        Ok(Output::Cpu(Frame {
            width,
            height,
            full_chroma: self.full_chroma,
            data: bytes::Bytes::from_owner(PixelData(data)),
        }))
    }
    pub fn reset(&mut self) {
        self.decoder = None;
    }
}
