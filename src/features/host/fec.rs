//! UU RS-FEC sender, using the already validated systematic CM256 implementation.
use crate::transport::rsfec::{RsFecConfig, cm256_encode_repairs, zero_mutable_extensions};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use webrtc::{
    interceptor::stream_info::StreamInfo,
    rtp::packet::Packet,
    util::marshal::{Marshal, MarshalSize},
};

// T542CF4 tables in the current V4.7.3 SDK. Only reachable low-RTT rows are kept.
const HIGH: &[u8; 109 * 256] = include_bytes!("fec-high-rtt.bin");
const LOW: &[u8; 70 * 256] = include_bytes!("fec-low-rtt.bin");
pub(crate) struct Sender {
    max_k: usize,
    mutable: HashMap<u8, usize>,
    sources: Vec<(u16, Vec<u8>)>,
    block: u16,
    frames: u32,
    keyframe: bool,
    interleave: bool,
    tail: Option<(Instant, Packet)>,
}
pub(crate) struct Block {
    id: u16,
    sources: Vec<(u16, Vec<u8>)>,
    protected_ssrc: u32,
    pub desired: usize,
    pub shard_size: usize,
    pub keyframe: bool,
    lanes: usize,
}
impl Sender {
    pub fn new(info: &StreamInfo) -> Self {
        let config = RsFecConfig::from_fmtp(&info.sdp_fmtp_line);
        let mutable = info
            .rtp_header_extensions
            .iter()
            .filter_map(|e| {
                let preserve = match e.uri.as_str() {
                    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
                    | "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time"
                    | "urn:ietf:params:rtp-hdrext:toffset"
                    | "http://www.webrtc.org/experiments/rtp-hdrext/video-frame-sending-delay" => 0,
                    "http://www.webrtc.org/experiments/rtp-hdrext/video-timing" => 7,
                    _ => return None,
                };
                u8::try_from(e.id).ok().map(|id| (id, preserve))
            })
            .collect();
        Self {
            max_k: config.max_k as usize,
            mutable,
            sources: Vec::new(),
            block: rand::random(),
            frames: 0,
            keyframe: false,
            interleave: false,
            tail: None,
        }
    }
    pub fn clear(&mut self) {
        self.sources.clear();
        self.frames = 0;
        self.keyframe = false;
        self.tail = None;
    }
    pub fn push(
        &mut self,
        packet: &Packet,
        keyframe: bool,
        loss: f64,
        rtt_ms: u64,
        fps: u32,
        interleave: bool,
    ) -> Result<Option<Block>> {
        let size = packet.marshal_size();
        ensure!(size + 2 <= 1500, "RSFEC source exceeds shard capacity");
        let mut shard = vec![0u8; size + 2];
        shard[..2].copy_from_slice(&(size as u16).to_be_bytes());
        packet.marshal_to(&mut shard[2..])?;
        zero_mutable_extensions(&mut shard[2..], &self.mutable)
            .context("RSFEC source extensions invalid")?;
        if self.sources.first().is_some_and(|(base, _)| {
            packet.header.sequence_number.wrapping_sub(*base) as usize >= self.max_k
        }) {
            self.clear();
        }
        self.interleave = interleave && (self.sources.is_empty() || self.interleave);
        self.sources.push((packet.header.sequence_number, shard));
        self.keyframe |= keyframe;
        self.frames += u32::from(packet.header.marker);
        let max_frames =
            ((2.0 * rtt_ms as f64 * fps.max(1) as f64 / 1000.0).round() as u32).clamp(1, 6);
        let factor = (loss.clamp(0.0, 0.35) * 256.0) as usize;
        let min_group = if factor < 81 { 10 } else { 8 };
        // Keep the original RTP order. Across three independent ten-packet
        // groups, a run of six missing packets costs two repairs per group.
        let limit = if self.interleave { 30 } else { self.max_k };
        if self.sources.len() < limit
            && !(packet.header.marker
                && (self.keyframe
                    || self.frames >= max_frames
                    || (!self.interleave && self.sources.len() >= min_group)))
        {
            if packet.header.marker && self.tail.is_none() {
                self.tail = Some((Instant::now(), packet.clone()));
            }
            return Ok(None);
        }
        Ok(Some(self.finish(packet, loss, rtt_ms)))
    }
    // The regular 25 ms controller tick completes a small last frame even if
    // the desktop stops producing new pictures. Never delay original RTP.
    pub fn flush_tail(&mut self, now: Instant, loss: f64, rtt_ms: u64) -> Option<(Block, Packet)> {
        let (at, _) = self.tail.as_ref()?;
        if now.saturating_duration_since(*at) < Duration::from_millis(15) {
            return None;
        }
        let (_, source) = self.tail.take()?;
        Some((self.finish(&source, loss, rtt_ms), source))
    }
    fn finish(&mut self, packet: &Packet, loss: f64, rtt_ms: u64) -> Block {
        self.tail = None;
        let sources = std::mem::take(&mut self.sources);
        let k = sources.len();
        let shard_size = sources.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
        let loss = (loss.clamp(0.0, 1.0) * 255.0).round() as usize;
        let table = if rtt_ms > 120 || self.keyframe || k >= 71 {
            &HIGH[..]
        } else {
            &LOW[..]
        };
        let mut desired = table[(k - 1) * 256 + loss] as usize;
        if !self.keyframe && rtt_ms < 20 {
            desired = 0;
        }
        // Thresholds are quantized to /256 by T1EAD1A before T542CF4.
        let floor = ((k * 12 + 128) >> 8).max(1);
        let ceiling = ((k * 89 + 128) >> 8).max(1);
        desired = desired.clamp(floor, ceiling).min(k).min(256 - k);
        let lanes = if self.interleave && k == 30 { 3 } else { 1 };
        if lanes > 1 {
            desired = desired.max(lanes * 2);
        }
        let block = Block {
            id: self.block,
            lanes,
            sources,
            protected_ssrc: packet.header.ssrc,
            desired,
            shard_size,
            keyframe: self.keyframe,
        };
        self.block = self.block.wrapping_add(lanes as u16);
        self.frames = 0;
        self.keyframe = false;
        block
    }
}
impl Block {
    pub fn payloads(mut self, count: usize) -> Result<Vec<Vec<u8>>> {
        if self.lanes == 1 || count < self.lanes * 2 {
            return self.encode(count);
        }
        let mut groups = [Vec::new(), Vec::new(), Vec::new()];
        for (i, source) in std::mem::take(&mut self.sources).into_iter().enumerate() {
            groups[i % self.lanes].push(source);
        }
        let mut payloads = Vec::with_capacity(count);
        for (i, sources) in groups.into_iter().enumerate() {
            let n = count / self.lanes + usize::from(i < count % self.lanes);
            let group = Self {
                id: self.id.wrapping_add(i as u16),
                sources,
                lanes: 1,
                ..self
            };
            payloads.extend(group.encode(n)?);
        }
        Ok(payloads)
    }
    fn encode(mut self, count: usize) -> Result<Vec<Vec<u8>>> {
        let k = self.sources.len();
        let count = count.min(self.desired).min(k).min(256 - k);
        if count == 0 {
            return Ok(Vec::new());
        }
        let base = self.sources[0].0;
        let span = self.sources.last().unwrap().0.wrapping_sub(base) as usize + 1;
        ensure!(span <= 109, "RSFEC sequence span exceeds mask");
        let mask_size = if span <= 15 {
            2
        } else if span <= 46 {
            6
        } else {
            14
        };
        let mut header = vec![0u8; 13 + mask_size];
        header[..2].copy_from_slice(&self.id.to_be_bytes());
        header[2] = k as u8;
        header[3] = count as u8;
        header[5..9].copy_from_slice(&self.protected_ssrc.to_be_bytes());
        header[9..11].copy_from_slice(&(self.shard_size as u16).to_be_bytes());
        header[11..13].copy_from_slice(&base.to_be_bytes());
        header[13
            + match mask_size {
                2 => 0,
                6 => 2,
                _ => 6,
            }] = 0x80;
        for (seq, shard) in &mut self.sources {
            let bit = seq.wrapping_sub(base) as usize;
            let wire = bit
                + if bit < 15 {
                    1
                } else if bit < 46 {
                    2
                } else {
                    3
                };
            header[13 + wire / 8] |= 0x80 >> (wire % 8);
            shard.resize(self.shard_size, 0);
        }
        let sources: Vec<_> = self.sources.into_iter().map(|(_, s)| s).collect();
        let repairs = cm256_encode_repairs(&sources, count as u8, self.shard_size)?;
        Ok(repairs
            .into_iter()
            .enumerate()
            .map(|(i, repair)| {
                let mut payload = header.clone();
                payload[4] = (k + i) as u8;
                payload.extend(repair);
                payload
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(seq: u16, marker: bool) -> Packet {
        Packet {
            header: webrtc::rtp::header::Header {
                version: 2,
                ssrc: 99,
                sequence_number: seq,
                marker,
                ..Default::default()
            },
            payload: bytes::Bytes::from(vec![seq as u8; 100]),
        }
    }
    #[test]
    fn final_small_picture_gets_protection_without_another_frame() {
        let mut sender = Sender::new(&StreamInfo::default());
        let p = packet(3, true);
        assert!(
            sender
                .push(&p, false, 0.08, 120, 60, false)
                .unwrap()
                .is_none()
        );
        let now = Instant::now();
        assert!(sender.flush_tail(now, 0.08, 120).is_none());
        let at = now + Duration::from_millis(40);
        let (block, _) = sender.flush_tail(at, 0.08, 120).unwrap();
        assert_eq!(block.payloads(1).unwrap().len(), 1);
        assert!(sender.flush_tail(at, 0.08, 120).is_none());
        assert!(
            sender
                .push(&packet(4, true), true, 0.08, 120, 60, false)
                .unwrap()
                .is_some()
        );
        sender
            .push(&packet(5, true), false, 0.08, 120, 60, false)
            .unwrap();
        sender.clear();
        assert!(sender.flush_tail(at, 0.08, 120).is_none());
    }

    #[test]
    fn early_repair_uses_first_copy_of_out_of_order_media() {
        let mut sender = Sender::new(&StreamInfo::default());
        let mut receiver = crate::transport::rsfec::RsFecReceiver::new(99, 48, []);
        let mut block = None;
        let mut media = Vec::new();
        for seq in [65534, 65535, 0, 1] {
            let p = packet(seq, seq == 1);
            block = sender.push(&p, true, 0.05, 120, 60, false).unwrap();
            media.push(p.marshal().unwrap());
        }
        let repair = block.unwrap().payloads(1).unwrap().remove(0);
        assert!(
            receiver
                .receive_repair(&repair)
                .unwrap()
                .recovered_packets
                .is_empty()
        );
        receiver.remember_media(1, &media[3]).unwrap();
        let mut duplicate = media[3].to_vec();
        duplicate[12] ^= 1;
        receiver.remember_media(1, &duplicate).unwrap();
        receiver.remember_media(65534, &media[0]).unwrap();
        let recovered = receiver.remember_media(0, &media[2]).unwrap();
        assert_eq!(recovered.recovered_packets, [media[1].to_vec()]);
        assert!(
            receiver
                .receive_repair(&repair)
                .unwrap()
                .recovered_packets
                .is_empty()
        );
    }

    #[test]
    fn every_burst_offset_recovers_across_wrap_with_and_without_interleaving() {
        // Six repairs enable three lanes. With fewer, the sender falls back
        // to one block and can still cover a burst up to its repair count.
        for count in 1..=6 {
            for start in 0..=30 - count {
                let mut sender = Sender::new(&StreamInfo::default());
                let mut receiver = crate::transport::rsfec::RsFecReceiver::new(99, 48, []);
                let mut missing = Vec::new();
                let mut block = None;
                for i in 0u16..30 {
                    let seq = 65522u16.wrapping_add(i);
                    let p = packet(seq, i == 29);
                    block = sender.push(&p, true, 0.05, 120, 60, true).unwrap();
                    let raw = p.marshal().unwrap();
                    if (start..start + count).contains(&usize::from(i)) {
                        missing.push(raw.to_vec());
                    } else {
                        receiver.remember_media(seq, &raw).unwrap();
                    }
                }
                let block = block.unwrap();
                assert_eq!(block.lanes, 3);
                let mut recovered = Vec::new();
                for payload in block.payloads(count).unwrap().into_iter().rev() {
                    recovered.extend(receiver.receive_repair(&payload).unwrap().recovered_packets);
                }
                recovered.sort();
                missing.sort();
                assert_eq!(recovered, missing, "start={start}, repairs={count}");
            }
        }
    }
}
