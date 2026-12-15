//! OpenUUYC video timing, negotiated as a single versioned RTP extension.
//! RTP carries a zero-based fragment index and a count. RTCP APP carries only
//! aggregate receiver workload. Neither direction needs synchronized clocks.
use crate::raw_packet::RawPacket;

pub const EXTENSION: &str = "urn:openuuyc:video-playout:1";

pub fn fragment(index: usize, count: usize) -> Option<[u8; 4]> {
    if count > 16384 || index >= count {
        return None;
    }
    let [a, b] = (index as u16).to_be_bytes();
    let [c, d] = (count as u16).to_be_bytes();
    Some([a, b, c, d])
}

/// Returns distances to the first and last packet in RTP sequence space.
pub fn distances(bytes: &[u8], marker: bool) -> Option<(u16, u16)> {
    let &[a, b, c, d] = bytes else { return None };
    let index = u16::from_be_bytes([a, b]);
    let count = u16::from_be_bytes([c, d]);
    if count > 16384 || index >= count || marker != (index + 1 == count) {
        return None;
    }
    Some((index, count - index - 1))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Workload {
    pub decode_ms: u8,
    pub render_queue_ms: u8,
    pub queued: u8,
    pub dropped: u8,
}

impl Workload {
    pub fn packet(self, sender: u32, media: u32) -> RawPacket {
        let mut buf = [0u8; 20];
        buf[..4].copy_from_slice(&[0x80, 204, 0, 4]);
        buf[4..8].copy_from_slice(&sender.to_be_bytes());
        buf[8..12].copy_from_slice(b"FWQ1");
        buf[12..16].copy_from_slice(&media.to_be_bytes());
        buf[16..].copy_from_slice(&[
            self.decode_ms,
            self.render_queue_ms,
            self.queued,
            self.dropped,
        ]);
        RawPacket(buf.to_vec().into())
    }

    pub fn parse(packet: &RawPacket) -> Option<(u32, Self)> {
        let b = &packet.0;
        if b.len() != 20 || b[..4] != [0x80, 204, 0, 4] || &b[8..12] != b"FWQ1" {
            return None;
        }
        let media = u32::from_be_bytes(b[12..16].try_into().ok()?);
        (media != 0).then_some((
            media,
            Self {
                decode_ms: b[16],
                render_queue_ms: b[17],
                queued: b[18],
                dropped: b[19],
            },
        ))
    }
}
