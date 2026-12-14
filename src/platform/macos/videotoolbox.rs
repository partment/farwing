use crate::media::{
    VideoCodec,
    decode_api::{DecodeError, VideoDecoderConfig},
};
use crate::platform::decoder::CpuFormat;
use openuuyc_codec::syntax::av1::{Chroma, Sequence, obu::Units, visible};
use std::borrow::Cow;
use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

unsafe extern "C" {
    fn fw_vt_decode_supported(hevc: bool) -> bool;
    fn fw_vt_av1_supported() -> bool;
    fn fw_av1_decoder_new(
        av1c: *const u8,
        length: usize,
        width: u32,
        height: u32,
        ten_bit: bool,
        full_range: bool,
    ) -> *mut c_void;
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
    pub format: CpuFormat,
    pub data: bytes::Bytes,
}
pub(crate) enum Output {
    Cpu(Frame),
}
pub(crate) fn probe(codec: VideoCodec, w: u32, h: u32, depth: u8, chroma: u8) -> bool {
    if !valid_dimensions(w, h) {
        return false;
    }
    if codec == VideoCodec::Av1 {
        return chroma == 1
            && matches!(depth, 8 | 10)
            && unsafe { fw_vt_av1_supported() }
            && verified_size(codec, depth, w, h);
    }
    depth == 8
        && matches!(chroma, 1 | 3)
        && unsafe { fw_vt_decode_supported(codec == VideoCodec::H265) }
        && (chroma == 1 || verified_size(codec, depth, w, h))
}

fn valid_dimensions(w: u32, h: u32) -> bool {
    (1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 33_554_432
}

// VTIsHardwareDecodeSupported 不區分色度和位元深度，實際解碼後再回報可用的最高畫質。
fn verified_size(codec: VideoCodec, depth: u8, width: u32, height: u32) -> bool {
    use std::sync::OnceLock;
    static AVC: OnceLock<(u32, u32)> = OnceLock::new();
    static HEVC: OnceLock<(u32, u32)> = OnceLock::new();
    static AV1: OnceLock<(u32, u32)> = OnceLock::new();
    static AV1_10: OnceLock<(u32, u32)> = OnceLock::new();
    let (cache, chroma, expected) = match (codec, depth) {
        (VideoCodec::H264, 8) => (&AVC, 3, CpuFormat::Nv24),
        (VideoCodec::H265, 8) => (&HEVC, 3, CpuFormat::Nv24),
        (VideoCodec::Av1, 8) => (&AV1, 1, CpuFormat::Nv12),
        (VideoCodec::Av1, 10) => (&AV1_10, 1, CpuFormat::P010),
        _ => return false,
    };
    let &(w, h) = cache.get_or_init(|| {
        for (w, h) in crate::protocol::capability::QUALITY_DIMENSIONS
            .into_iter()
            .rev()
        {
            let size = (w as u32, h as u32);
            let Some(data) = crate::media::decoder::diagnostics::sample(codec, chroma, depth, size)
            else {
                continue;
            };
            let mut session = Session::new(codec);
            if let Ok(Output::Cpu(frame)) = session.decode(data, &AtomicBool::new(false))
                && frame.format == expected
                && (frame.width, frame.height) == size
                && expected.packed_size(size.0, size.1) == Some(frame.data.len())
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
struct Av1Config {
    sequence: Sequence,
    record: Vec<u8>,
}

impl Av1Config {
    fn create(&self) -> *mut c_void {
        let seq = self.sequence;
        unsafe {
            fw_av1_decoder_new(
                self.record.as_ptr(),
                self.record.len(),
                seq.max_width,
                seq.max_height,
                seq.depth == 10,
                seq.full_range,
            )
        }
    }
}

pub(crate) struct Session {
    codec: VideoCodec,
    format: CpuFormat,
    av1: Option<Av1Config>,
    visible: Option<(u32, u32)>,
    sets: [Vec<u8>; 3],
    decoder: Option<Decoder>,
}
impl Session {
    fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            format: CpuFormat::Nv12,
            av1: None,
            visible: None,
            sets: Default::default(),
            decoder: None,
        }
    }

    pub fn open(config: &VideoDecoderConfig) -> Result<Self, DecodeError> {
        let mut s = Self::new(config.codec);
        s.packet(&config.extra_data)?;
        let chroma = if s.format == CpuFormat::Nv24 { 3 } else { 1 };
        if !probe(
            config.codec,
            config.width,
            config.height,
            s.format.depth(),
            chroma,
        ) {
            return Err(DecodeError::Unsupported);
        }
        Ok(s)
    }

    // RTP 已重組成含長度的 OBU。保留原始位元流，絕不能套用 H.26x 的 NAL 長度前綴。
    fn av1_packet<'a>(&mut self, bytes: &'a [u8]) -> Result<&'a [u8], DecodeError> {
        let mut sequence = None;
        let mut picture = false;
        let mut offset = 0;
        let units = Units::new(bytes).map_err(|_| DecodeError::InvalidInput)?;
        for (index, unit) in units.enumerate() {
            let unit = unit.map_err(|_| DecodeError::InvalidInput)?;
            match unit.kind {
                1 if sequence.is_none() && !picture && unit.bytes.len() <= 65535 => {
                    sequence = Some(unit);
                }
                2 if index == 0 && unit.payload.is_empty() => {
                    offset = unit.bytes.len();
                }
                3 | 6 if !picture && !unit.payload.is_empty() => picture = true,
                1 | 2 | 3 | 6 => return Err(DecodeError::InvalidInput),
                _ => {}
            }
        }
        if let Some(unit) = sequence {
            if self
                .av1
                .as_ref()
                .is_none_or(|config| config.record[4..] != *unit.bytes)
            {
                let seq = Sequence::parse(unit).map_err(|_| DecodeError::InvalidInput)?;
                if seq.profile != 0
                    || seq.chroma != Chroma::Yuv420
                    || !matches!(seq.depth, 8 | 10)
                    || !valid_dimensions(seq.max_width, seq.max_height)
                {
                    return Err(DecodeError::Unsupported);
                }
                // AV1CodecConfigurationRecord (av1C)，含第一個 operating point 和完整序列標頭。
                let mut record = vec![
                    0x81,
                    (seq.profile << 5) | seq.level,
                    (u8::from(seq.high_tier) << 7)
                        | (u8::from(seq.depth == 10) << 6)
                        | 0x0c
                        | seq.chroma_sample_position,
                    0,
                ];
                record.extend_from_slice(unit.bytes);
                self.av1 = Some(Av1Config {
                    sequence: seq,
                    record,
                });
                self.format = if seq.depth == 10 {
                    CpuFormat::P010
                } else {
                    CpuFormat::Nv12
                };
                self.decoder = None;
            }
            self.visible = visible::declared(bytes).flatten();
        }
        Ok(if picture { &bytes[offset..] } else { &[] })
    }

    fn packet<'a>(&mut self, bytes: &'a [u8]) -> Result<Cow<'a, [u8]>, DecodeError> {
        if self.codec == VideoCodec::Av1 {
            return self.av1_packet(bytes).map(Cow::Borrowed);
        }
        let hevc = self.codec == VideoCodec::H265;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(DecodeError::InvalidInput);
        }
        let mut packet = Vec::with_capacity(bytes.len());
        for unit in openuuyc_codec::syntax::h264::nal::AnnexBSplitter::new(bytes) {
            let Some(&head) = unit.first() else { continue };
            let kind = if hevc { (head >> 1) & 63 } else { head & 31 };
            let slot = match (hevc, kind) {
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
                    let format = match (hevc, kind) {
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
                        self.format = if format.chroma_format_idc == 3 {
                            CpuFormat::Nv24
                        } else {
                            CpuFormat::Nv12
                        };
                    } else if matches!((hevc, kind), (false, 7) | (true, 33)) {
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
        Ok(Cow::Owned(packet))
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
            let ptr = if self.codec == VideoCodec::Av1 {
                self.av1.as_ref().ok_or(DecodeError::NeedKeyframe)?.create()
            } else {
                let hevc = self.codec == VideoCodec::H265;
                let count = if hevc { 3 } else { 2 };
                if self.sets[..count].iter().any(Vec::is_empty) {
                    return Err(DecodeError::NeedKeyframe);
                }
                let ptrs = self.sets.each_ref().map(Vec::as_ptr);
                let lengths = self.sets.each_ref().map(Vec::len);
                unsafe {
                    fw_decoder_new(
                        hevc,
                        self.format == CpuFormat::Nv24,
                        ptrs.as_ptr(),
                        lengths.as_ptr(),
                    )
                }
            };
            self.decoder = Some(Decoder(NonNull::new(ptr).ok_or(DecodeError::Unsupported)?));
        }
        let d = self.decoder.as_ref().ok_or(DecodeError::Backend)?;
        let (mut width, mut height) = self.visible.unwrap_or_default();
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
        let data = PixelData(data);
        if cancel.load(Ordering::Acquire) {
            return Err(DecodeError::Closed);
        }
        Ok(Output::Cpu(Frame {
            width,
            height,
            format: self.format,
            data: bytes::Bytes::from_owner(data),
        }))
    }
    pub fn reset(&mut self) {
        self.decoder = None;
    }
}
