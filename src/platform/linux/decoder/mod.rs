//! Linux and macOS video decoding. Hardware frames can carry a VA-API
//! dma-buf or a VideoToolbox pixel buffer to the renderer. Software
//! decoders return packed planes.
#![cfg(not(windows))]
use crate::media::VideoCodec;
use crate::media::decode_api::{DecodeError, DecoderMode, DecoderNotification, VideoDecoderConfig};
use bytes::Bytes;

#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(target_os = "linux")]
use self::vaapi as hardware;
#[cfg(target_os = "macos")]
use crate::platform::macos::videotoolbox as hardware;
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
pub(crate) use vaapi::{DmaBufFrame, DmaBufPlane};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuFormat {
    Nv12,
    #[cfg(target_os = "macos")]
    Nv24,
    #[cfg(target_os = "macos")]
    P010,
    I444,
}

impl CpuFormat {
    pub(crate) fn depth(self) -> u8 {
        match self {
            #[cfg(target_os = "macos")]
            Self::P010 => 10,
            _ => 8,
        }
    }

    pub(crate) fn chroma_size(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Nv24 => (width, height),
            _ => (width.div_ceil(2), height.div_ceil(2)),
        }
    }

    pub(crate) fn packed_size(self, width: u32, height: u32) -> Option<usize> {
        if width == 0 || height == 0 || self == Self::I444 {
            return None;
        }
        let (w, h) = self.chroma_size(width, height);
        let uv = (u64::from(w) * u64::from(h)).checked_mul(2)?;
        let samples = (u64::from(width) * u64::from(height)).checked_add(uv)?;
        usize::try_from(samples.checked_mul(u64::from(self.depth().div_ceil(8)))?).ok()
    }
}

pub struct CpuVideoFrame {
    pub pts: i64,
    pub width: u32,
    pub height: u32,
    pub format: CpuFormat,
    pub data: Bytes,
}

/// VA-API opens its own display; the decoder shares no device with the
/// renderer, so there is none to pass in.
pub(crate) type GpuDevice = std::convert::Infallible;

pub enum PlatformDecodedFrame {
    #[cfg(target_os = "macos")]
    VideoToolbox {
        pts: i64,
        frame: hardware::Surface,
    },
    Cpu(CpuVideoFrame),
    /// 解码 surface 直接导出的 dma-buf：渲染器自己导成纹理，不再经 CPU。
    #[cfg(target_os = "linux")]
    DmaBuf {
        pts: i64,
        frame: DmaBufFrame,
    },
}

/// Whether the local VA-API driver decodes this format in hardware.
pub fn probe_hardware(codec: VideoCodec, width: u32, height: u32, depth: u8, chroma: u8) -> bool {
    hardware::probe(codec, width, height, depth, chroma)
}

enum Backend {
    /// VA-API, which decodes one access unit per call.
    Hardware(Box<hardware::Session>),
    Software(Box<openuuyc_codec::decoder::Decoder>),
}

pub struct VideoDecoder {
    backend: Backend,
    pending: VecDeque<PlatformDecodedFrame>,
    notification: DecoderNotification,
}

fn software_error(error: openuuyc_codec::decoder::Error) -> DecodeError {
    use openuuyc_codec::decoder::Error;
    match error {
        Error::Closed => DecodeError::Closed,
        Error::Unsupported => DecodeError::Unsupported,
        Error::Allocation => DecodeError::Backend,
        Error::InvalidInput => DecodeError::InvalidInput,
        Error::NeedKeyframe => {
            tracing::debug!(%error, "software decoder input requires a new keyframe");
            DecodeError::NeedKeyframe
        }
    }
}

impl VideoDecoder {
    pub fn open(config: &VideoDecoderConfig) -> Result<Self, DecodeError> {
        let backend = match config.mode {
            // Hardware surfaces still come back on the CPU.
            DecoderMode::Hardware => Backend::Hardware(Box::new(hardware::Session::open(config)?)),
            DecoderMode::Software => {
                if config.width == 0
                    || config.height == 0
                    || config.width > 16384
                    || config.height > 16384
                {
                    return Err(DecodeError::InvalidInput);
                }
                let decoder =
                    openuuyc_codec::decoder::Decoder::new(config.codec, &config.extra_data)
                        .map_err(software_error)?;
                Backend::Software(Box::new(decoder))
            }
        };
        Ok(Self {
            backend,
            pending: VecDeque::new(),
            notification: DecoderNotification::default(),
        })
    }

    pub fn probe_format(
        _device: GpuDevice,
        codec: VideoCodec,
        width: u32,
        height: u32,
        depth: u8,
        chroma: u8,
    ) -> bool {
        hardware::probe(codec, width, height, depth, chroma)
    }

    pub fn poll_owned_frame(&mut self) -> Result<Option<PlatformDecodedFrame>, DecodeError> {
        if self.notification.is_cancelled() {
            self.pending.clear();
            return Err(DecodeError::Closed);
        }
        Ok(self.pending.pop_front())
    }

    pub fn poll_dropped_token(&mut self) -> Option<i64> {
        None
    }

    pub fn reset_for_keyframe(&mut self) -> Result<(), DecodeError> {
        self.pending.clear();
        match &mut self.backend {
            Backend::Hardware(session) => {
                session.reset();
                Ok(())
            }
            Backend::Software(decoder) => decoder.reset().map_err(software_error),
        }
    }
}

impl VideoDecoder {
    pub fn set_notification(&mut self, notification: DecoderNotification) {
        if let Backend::Software(decoder) = &mut self.backend {
            decoder.set_cancellation(notification.shared_cancellation());
        }
        self.notification = notification;
    }

    pub fn push_packet(&mut self, payload: &[u8], token: i64) -> Result<(), DecodeError> {
        if payload.len() > i32::MAX as usize {
            return Err(DecodeError::InvalidInput);
        }
        let decoder = match &mut self.backend {
            Backend::Hardware(session) => {
                #[cfg(target_os = "macos")]
                self.pending.push_back(PlatformDecodedFrame::VideoToolbox {
                    pts: token,
                    frame: session.decode_surface(payload, self.notification.cancellation())?,
                });
                #[cfg(target_os = "linux")]
                match session.decode(payload, self.notification.cancellation())? {
                    hardware::Output::Cpu(frame) => {
                        self.pending
                            .push_back(PlatformDecodedFrame::Cpu(CpuVideoFrame {
                                pts: token,
                                width: frame.width,
                                height: frame.height,
                                format: CpuFormat::Nv12,
                                data: Bytes::from(frame.data),
                            }));
                    }
                    hardware::Output::DmaBuf(frame) => {
                        self.pending
                            .push_back(PlatformDecodedFrame::DmaBuf { pts: token, frame });
                    }
                }
                return Ok(());
            }
            Backend::Software(decoder) => decoder,
        };
        for frame in decoder.push(payload, token).map_err(software_error)? {
            if self.notification.is_cancelled() {
                self.pending.clear();
                return Err(DecodeError::Closed);
            }
            let format = match frame.format {
                openuuyc_codec::PixelFormat::Nv12 => CpuFormat::Nv12,
                openuuyc_codec::PixelFormat::I444 => CpuFormat::I444,
                // 10-bit and packed 4:4:4 AV1 are never advertised here.
                _ => return Err(DecodeError::Unsupported),
            };
            // AV1 pads odd NV12 sizes to even ones, repeating the edge pixels;
            // the packed planes are laid out at the coded size.
            self.pending
                .push_back(PlatformDecodedFrame::Cpu(CpuVideoFrame {
                    pts: frame.pts,
                    width: frame.coded_width,
                    height: frame.coded_height,
                    format,
                    data: frame.data,
                }));
        }
        Ok(())
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.pending.clear();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// 把 annex-B 码流切成访问单元：`first_slice_segment_in_pic_flag`（H.264 那边是
    /// `first_mb_in_slice` 的第一个比特）为 1 的 VCL NAL 起新的一张；硬件后端一次
    /// 只吃一个访问单元。H.264 的 NAL 头只有一字节、HEVC 是两字节，切片头随之错开。
    fn access_units(codec: VideoCodec, stream: &[u8]) -> Vec<Vec<u8>> {
        let mut units = Vec::new();
        let mut current = Vec::new();
        // 参数集与 SEI 要跟它们之后的切片待在同一个访问单元里，所以只有已经收过
        // 切片的单元才会被新图像的首片切开。
        let mut saw_slice = false;
        for nal in openuuyc_codec::syntax::h264::nal::AnnexBSplitter::new(stream) {
            let Some(&head) = nal.first() else {
                continue;
            };
            let (kind, vcl, slice) = match codec {
                VideoCodec::H265 => ((head >> 1) & 0x3f, true, 2usize),
                _ => (head & 0x1f, (1..=5).contains(&(head & 0x1f)), 1usize),
            };
            let vcl = vcl && (codec != VideoCodec::H265 || kind <= 31);
            let first = nal.get(slice).is_some_and(|byte| byte & 0x80 != 0);
            if vcl && first && saw_slice {
                units.push(std::mem::take(&mut current));
                saw_slice = false;
            }
            // 起始码要还回去：解码器自己也要按 annex-B 再切一遍。
            current.extend_from_slice(&[0, 0, 0, 1]);
            current.extend_from_slice(nal);
            saw_slice |= vcl;
        }
        if !current.is_empty() {
            units.push(current);
        }
        units
    }

    /// 用硬件后端把 fixture 跑完，返回 (帧数, 首帧尺寸)。本地没有该 codec 的
    /// VA-API 解码时返回 None（没有 GPU 的机器跳过而不是失败）。
    fn decode_fixture(
        codec: VideoCodec,
        stream: &[u8],
        requested: (u32, u32),
    ) -> Option<(usize, (u32, u32))> {
        let config = VideoDecoderConfig {
            codec,
            width: requested.0,
            height: requested.1,
            mode: DecoderMode::Hardware,
            gpu_device: None,
            extra_data: Bytes::new(),
        };
        let mut decoder = match VideoDecoder::open(&config) {
            Ok(decoder) => decoder,
            Err(error) => {
                eprintln!("跳過 {codec:?} 硬體解碼：{error:?}");
                return None;
            }
        };
        // 零拷贝是进程内开关、默认开；这组测试量的是拷回内存那条路。
        crate::media::preferences::set_decoder_zero_copy(false);
        let mut size = (0, 0);
        let mut frames = 0usize;
        for unit in access_units(codec, stream) {
            if let Err(error) = decoder.push_packet(&unit, frames as i64) {
                panic!("{codec:?} 第 {frames} 影格之後解碼失敗：{error:?}");
            }
            while let Ok(Some(frame)) = decoder.poll_owned_frame() {
                // 这个测试量的是拷回内存那一路。
                let PlatformDecodedFrame::Cpu(frame) = frame else {
                    panic!("預設值下不應該拿到 dma-buf 影格");
                };
                assert_eq!(frame.format, CpuFormat::Nv12);
                assert_eq!(
                    frame.data.len(),
                    (frame.width * frame.height * 3 / 2) as usize,
                    "{codec:?} 的 NV12 長度不對"
                );
                if frames == 0 {
                    size = (frame.width, frame.height);
                }
                frames += 1;
            }
        }
        Some((frames, size))
    }

    #[test]
    fn decodes_h264_and_hevc_frames_in_hardware() {
        let h264 = include_bytes!("../../../media/decoder/fixtures/matrix/h264_1280x720.annexb");
        let hevc = include_bytes!("../../../media/decoder/fixtures/matrix/hevc_1280x720.annexb");
        for (codec, stream) in [
            (VideoCodec::H264, h264.as_slice()),
            (VideoCodec::H265, hevc.as_slice()),
        ] {
            let Some((frames, size)) = decode_fixture(codec, stream, (1280, 720)) else {
                continue;
            };
            assert!(frames > 0, "{codec:?} 一影格都沒解出來");
            assert_eq!(size, (1280, 720), "{codec:?} 出圖尺寸不對");
            eprintln!("{codec:?} 硬體解碼 {frames} 影格 @{size:?}");
        }
    }

    #[test]
    fn decodes_multi_frame_fixtures_in_hardware() {
        // 多帧样本里才有 P/B 片，参考图像列表与 DPB 才算真的被走到。
        let h264 = include_bytes!("../../../media/decoder/fixtures/h264.annexb");
        let hevc = include_bytes!("../../../media/decoder/fixtures/hevc.annexb");
        for (codec, stream) in [
            (VideoCodec::H264, h264.as_slice()),
            (VideoCodec::H265, hevc.as_slice()),
        ] {
            let Some((frames, size)) = decode_fixture(codec, stream, (1920, 1080)) else {
                continue;
            };
            assert!(frames > 1, "{codec:?} 只解出 {frames} 影格，多影格位元流沒走完");
            eprintln!("{codec:?} 硬體解碼 {frames} 影格，首影格 {size:?}");
        }
    }
}
