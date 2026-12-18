//! RFC 2198, one previous Opus block. The primary never waits for a repair.
use bytes::{Bytes, BytesMut};
use webrtc::{
    api::media_engine::MediaEngine,
    rtp_transceiver::{
        RTCPFeedback,
        rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
    },
};

pub(crate) const PT: u8 = 63;
pub(crate) const OPUS: u8 = 111;
const PAIR: &str = "111/111";
pub(crate) const HEADER: u32 = 5;
const PAYLOAD_LIMIT: usize = 1150;
const SPACING_MS: u32 = 40;

/// Two 256 kbps / 20 ms blocks would exceed a tunnel-safe packet.
/// Use the native 10 ms Opus quantum only while sending redundancy.
pub(crate) fn protected_ms(config: super::encoder::Config) -> u32 {
    if config.bitrate > 192_000 && config.packet_ms == 20 {
        10
    } else {
        config.packet_ms
    }
}
// Space the copy outside a short loss burst. Only the copy is delayed.
const OFFSET: u32 = 48 * SPACING_MS;

#[derive(Default)]
pub(super) struct History {
    packets: std::collections::VecDeque<(u32, Bytes)>,
}

impl History {
    pub(super) fn protect(
        &mut self,
        timestamp: u32,
        data: &Bytes,
        packet_ms: u32,
        active: bool,
        marker: bool,
    ) -> Option<Bytes> {
        if !active || !matches!(packet_ms, 10 | 20) {
            self.packets.clear();
            return None;
        }
        let count = (SPACING_MS / packet_ms) as usize;
        if marker
            || self.packets.len() > count
            || self
                .packets
                .back()
                .is_some_and(|(at, _)| timestamp.wrapping_sub(*at) != packet_ms * 48)
        {
            self.packets.clear();
        }
        let pair = if self.packets.len() == count {
            let (then, prior) = self.packets.pop_front()?;
            if timestamp.wrapping_sub(then) == OFFSET {
                wrap(&prior, data)
            } else {
                None
            }
        } else {
            None
        };
        self.packets.push_back((timestamp, data.clone()));
        pair
    }
}
// TrackLocalStaticRTP restores the bound Opus PT. Carry the primary size
// to the final writer, which can still fall back if renegotiation intervenes.
pub(crate) const ATTRIBUTE: usize = 0x5245_4431;

pub(crate) fn register(media: &mut MediaEngine) -> anyhow::Result<()> {
    media.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: "audio/red".into(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: PAIR.into(),
                rtcp_feedback: vec![RTCPFeedback {
                    typ: "transport-cc".into(),
                    parameter: String::new(),
                }],
            },
            payload_type: PT,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;
    Ok(())
}

pub(crate) fn negotiated(codecs: &[RTCRtpCodecParameters]) -> bool {
    let has = |pt, mime: &str| {
        codecs.iter().any(|c| {
            c.payload_type == pt
                && c.capability.mime_type.eq_ignore_ascii_case(mime)
                && c.capability.clock_rate == 48_000
                && c.capability.channels == 2
                && (pt != PT || c.capability.sdp_fmtp_line.trim() == PAIR)
        })
    };
    has(OPUS, "audio/opus") && has(PT, "audio/red")
}

fn wrap(previous: &[u8], current: &[u8]) -> Option<Bytes> {
    let len = previous.len();
    let total = HEADER as usize + len + current.len();
    // Keep headroom for RTP extensions, SRTP, UDP/IP and a tunnel.
    if len == 0 || len > 1023 || current.is_empty() || total > PAYLOAD_LIMIT {
        return None;
    }
    let mut data = BytesMut::with_capacity(total);
    data.extend_from_slice(&[
        0x80 | OPUS,
        (OFFSET >> 6) as u8,
        ((OFFSET << 2) as u8) | (len >> 8) as u8,
        len as u8,
        OPUS,
    ]);
    data.extend_from_slice(previous);
    data.extend_from_slice(current);
    Some(data.freeze())
}

/// A valid primary can still be played if the redundant block came from
/// another RED implementation. Only our fixed spacing establishes a known
/// sequence number for a missing packet.
pub(crate) fn split(data: Bytes) -> Option<(Bytes, Option<(Bytes, u16)>)> {
    if data.len() > super::encoder::MAX_PACKET {
        return None;
    }
    if data.first() == Some(&OPUS) {
        return (data.len() > 1).then(|| (data.slice(1..), None));
    }
    let &[first, hi, lo, size, last] = data.first_chunk::<5>()?;
    let offset = (u32::from(hi) << 6) | u32::from(lo >> 2);
    let end = 5 + ((usize::from(lo) & 3) << 8) + usize::from(size);
    if first != (0x80 | OPUS) || last != OPUS || end >= data.len() {
        return None;
    }
    let samples = |b: &[u8]| opusic_c::utils::get_nb_samples(b, opusic_c::SampleRate::Hz48000).ok();
    let n = samples(&data[end..])?;
    let recover =
        offset == OFFSET && end > 5 && matches!(n, 480 | 960) && samples(&data[5..end]) == Some(n);
    Some((
        data.slice(end..),
        recover.then(|| (data.slice(5..end), (offset as usize / n) as u16)),
    ))
}

/// One history per RTP track. A copy can arrive before a reordered primary;
/// the playout engine also deduplicates by sequence *and* timestamp.
#[derive(Default)]
pub(crate) struct Ingress {
    recent: [Option<(u16, u32)>; 8],
    pub(crate) candidates: u64,
}

impl Ingress {
    pub(crate) fn push(
        &mut self,
        sequence: u16,
        timestamp: u32,
        data: Bytes,
        redundant: bool,
        mut receive: impl FnMut(Bytes, u32, u16),
    ) {
        let primary = if redundant {
            let Some((primary, repair)) = split(data) else {
                return;
            };
            if let Some((previous, distance)) = repair {
                let prev = sequence.wrapping_sub(distance);
                let prior = timestamp.wrapping_sub(OFFSET);
                let slot = &mut self.recent[prev as usize % self.recent.len()];
                if *slot != Some((prev, prior)) {
                    receive(previous, prior, prev);
                    *slot = Some((prev, prior));
                    self.candidates += 1;
                }
            }
            primary
        } else {
            data
        };
        receive(primary, timestamp, sequence);
        self.recent[sequence as usize % self.recent.len()] = Some((sequence, timestamp));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::encoder;

    #[test]
    fn receive_only_supplies_a_missing_copy_before_the_primary() {
        let config = encoder::Config::negotiated("stereo=1", Some(20)).unwrap();
        let mut encoder = encoder::create_encoder(config).unwrap();
        let mut encoded = [0; encoder::MAX_PACKET];
        let length = encoder
            .encode_float_to_slice(&[0.1; 1920], &mut encoded)
            .unwrap();
        let data = Bytes::copy_from_slice(&encoded[..length]);
        let pair = wrap(&data, &data).unwrap();
        for lost in [false, true] {
            let mut ingress = Ingress::default();
            let mut packets = Vec::new();
            let mut receive = |p, t, s| {
                assert_eq!(p, data);
                packets.push((t, s));
            };
            let prior = u32::MAX - 479;
            if !lost {
                ingress.push(u16::MAX, prior, data.clone(), false, &mut receive);
            }
            ingress.push(0, 480, data.clone(), false, &mut receive);
            ingress.push(1, 1440, pair.clone(), true, &mut receive);
            assert_eq!(ingress.candidates, u64::from(lost));
            assert_eq!(packets.len(), 3);
            assert_eq!(packets[usize::from(lost)], (prior, u16::MAX));
            assert_eq!(packets[2], (1440, 1));
        }
    }

    #[test]
    fn loss_copy_is_exact_across_wrap_but_not_across_a_reset() {
        for ms in [10, 20] {
            let config = encoder::Config::negotiated("stereo=1;useinbandfec=1", Some(ms)).unwrap();
            let mut encoder = encoder::create_encoder(config).unwrap();
            let mut history = History::default();
            let mut encoded = vec![0; 1200];
            let mut first = Bytes::new();
            let start = u32::MAX - 510;
            for i in 0..=40 / ms {
                let samples: Vec<f32> = (0..ms * 96)
                    .map(|n| (n as f32 * 0.074 + i as f32).sin() * 0.4)
                    .collect();
                let length = encoder
                    .encode_float_to_slice(&samples, &mut encoded)
                    .unwrap();
                let data = Bytes::copy_from_slice(&encoded[..length]);
                if i == 0 {
                    first = data.clone();
                }
                let timestamp = start.wrapping_add(i * ms * 48);
                let protected = history.protect(timestamp, &data, ms, true, i == 0);
                if i < 40 / ms {
                    assert!(protected.is_none());
                } else {
                    let packet = protected.unwrap();
                    assert_eq!(
                        split(packet.clone()),
                        Some((data.clone(), Some((first.clone(), (40 / ms) as u16))))
                    );
                    let mut foreign = packet.to_vec();
                    foreign[1] ^= 1;
                    assert_eq!(split(foreign.into()), Some((data.clone(), None)));
                    let mut solo = vec![OPUS];
                    solo.extend_from_slice(&data);
                    assert_eq!(split(solo.into()), Some((data.clone(), None)));
                    assert!(split(packet.slice(..4)).is_none());
                    for index in [0, 4] {
                        let mut bad = packet.to_vec();
                        bad[index] ^= 1;
                        assert!(split(bad.into()).is_none());
                    }
                    assert!(
                        history
                            .protect(timestamp.wrapping_add(ms * 48), &data, ms, true, true)
                            .is_none()
                    );
                }
            }
            assert!(history.protect(start, &first, ms, false, false).is_none());
            assert!(history.packets.is_empty());
        }
        assert!(wrap(&[0; 600], &[0; 600]).is_none());
        assert!(wrap(&[0; 1024], &[0; 10]).is_none());
    }
}
