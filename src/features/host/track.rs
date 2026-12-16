//! One ordinary video SSRC, with only SDP-negotiated codec payload types.
use super::{
    format::{Codec, Format},
    lock,
};
use async_trait::async_trait;
use bytes::Bytes;
use std::{
    any::Any,
    sync::{Arc, Mutex},
};
use webrtc::{
    Error,
    rtp::packet::Packet,
    rtp_transceiver::rtp_codec::{RTCRtpCodecParameters, RTPCodecType},
    track::track_local::{TrackLocal, TrackLocalContext},
};

// A frame uses one negotiation snapshot. A rebind retires it even if
// the next context reuses the same SSRC or payload type.
pub(super) struct Binding {
    context: TrackLocalContext,
    pub(super) mid: Option<(u8, Bytes)>,
}

impl Binding {
    pub(super) fn ssrc(&self) -> u32 {
        self.context.ssrc()
    }
    pub(super) fn mid_len(&self) -> usize {
        self.mid.as_ref().map_or(0, |(_, mid)| mid.len())
    }

    pub(super) fn payload_type(&self, format: Format) -> Option<u8> {
        self.context
            .codec_parameters()
            .iter()
            .filter(|p| {
                p.capability
                    .mime_type
                    .eq_ignore_ascii_case(format.codec.mime())
            })
            .filter(|p| {
                format.codec != Codec::Av1
                    || crate::media::av1::rtp_profile(&p.capability.sdp_fmtp_line)
                        .is_some_and(|profile| profile >= u8::from(format.chroma == 3))
            })
            .min_by_key(|p| {
                if format.codec == Codec::Av1 {
                    crate::media::av1::rtp_profile(&p.capability.sdp_fmtp_line).unwrap_or(255)
                } else {
                    0
                }
            })
            .map(|p| p.payload_type)
    }
}
pub(crate) struct VideoTrack {
    id: String,
    preferred: Codec,
    negotiated: Mutex<Arc<super::format::Negotiated>>,
    binding: Mutex<Option<Arc<Binding>>>,
}
impl VideoTrack {
    pub fn new(index: usize, preferred: Codec, negotiated: Arc<super::format::Negotiated>) -> Self {
        Self {
            id: format!("video_{index}"),
            preferred,
            negotiated: Mutex::new(negotiated),
            binding: Mutex::new(None),
        }
    }
    pub(super) fn binding(&self) -> Option<Arc<Binding>> {
        lock(&self.binding).clone()
    }
    pub(super) fn ssrc(&self) -> Option<u32> {
        lock(&self.binding).as_ref().map(|b| b.context.ssrc())
    }
    pub fn configure(&self, negotiated: Arc<super::format::Negotiated>) {
        let mut current = lock(&self.negotiated);
        if let Some(binding) = lock(&self.binding).as_ref() {
            negotiated.bind_codecs(binding.context.codec_parameters());
        }
        *current = negotiated;
    }
    pub(super) async fn write(
        &self,
        binding: &Arc<Binding>,
        packet: &Packet,
    ) -> webrtc::error::Result<usize> {
        if !lock(&self.binding)
            .as_ref()
            .is_some_and(|b| Arc::ptr_eq(b, binding))
        {
            return Ok(0);
        }
        binding.context.write_stream().write_rtp(packet).await
    }
}
#[async_trait]
impl TrackLocal for VideoTrack {
    async fn bind(
        &self,
        context: &TrackLocalContext,
    ) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let selected = context
            .codec_parameters()
            .iter()
            .find(|c| {
                c.capability
                    .mime_type
                    .eq_ignore_ascii_case(self.preferred.mime())
            })
            .or_else(|| {
                context.codec_parameters().iter().find(|c| {
                    [Codec::Av1, Codec::H265, Codec::H264].iter().any(|codec| {
                        let negotiated = lock(&self.negotiated);
                        (negotiated.choices.is_empty() || negotiated.supports_codec(*codec))
                            && c.capability.mime_type.eq_ignore_ascii_case(codec.mime())
                    })
                })
            })
            .cloned()
            .ok_or(Error::ErrUnsupportedCodec)?;
        lock(&self.negotiated).bind_codecs(context.codec_parameters());
        let mid = context.mid().and_then(|mid| {
            context
                .header_extensions()
                .iter()
                .find(|e| e.uri == "urn:ietf:params:rtp-hdrext:sdes:mid")
                .map(|e| (e.id as u8, Bytes::copy_from_slice(mid.as_bytes())))
        });
        *lock(&self.binding) = Some(Arc::new(Binding {
            context: context.clone(),
            mid,
        }));
        Ok(selected)
    }
    async fn unbind(&self, context: &TrackLocalContext) -> webrtc::error::Result<()> {
        let mut binding = lock(&self.binding);
        if binding
            .as_ref()
            .is_some_and(|b| b.context.id() == context.id())
        {
            *binding = None;
            Ok(())
        } else {
            Err(Error::ErrUnbindFailed)
        }
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn rid(&self) -> Option<&str> {
        None
    }
    fn stream_id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Video
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}
