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
    fn fw_decoder_new(hevc: bool, sets: *const *const u8, lengths: *const usize) -> *mut c_void;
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
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}
pub(crate) enum Output {
    Cpu(Frame),
}
pub(crate) fn probe(codec: VideoCodec, w: u32, h: u32, depth: u8, chroma: u8) -> bool {
    matches!(codec, VideoCodec::H264 | VideoCodec::H265)
        && depth == 8
        && chroma == 1
        && (1..=8192).contains(&w)
        && (1..=8192).contains(&h)
        && w * h <= 33_554_432
        && unsafe { fw_vt_decode_supported(codec == VideoCodec::H265) }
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
    sets: [Vec<u8>; 3],
    decoder: Option<Decoder>,
}
impl Session {
    pub fn open(config: &VideoDecoderConfig) -> Result<Self, DecodeError> {
        if !probe(config.codec, config.width, config.height, 8, 1) {
            return Err(DecodeError::Unsupported);
        }
        let mut s = Self {
            hevc: config.codec == VideoCodec::H265,
            sets: Default::default(),
            decoder: None,
        };
        s.packet(&config.extra_data)?;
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
            let ptr = unsafe { fw_decoder_new(self.hevc, ptrs.as_ptr(), lengths.as_ptr()) };
            self.decoder = Some(Decoder(NonNull::new(ptr).ok_or(DecodeError::Unsupported)?));
        }
        let d = self.decoder.as_ref().ok_or(DecodeError::Backend)?;
        let (mut width, mut height) = (0, 0);
        let data = unsafe {
            take_data(fw_decode(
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
            data,
        }))
    }
    pub fn reset(&mut self) {
        self.decoder = None;
    }
}
