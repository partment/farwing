use crate::features::host::VideoConfig;
use crate::protocol::entitlements::Snapshot;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MediaPolicy {
    pub udp_lan: bool,
    pub public_limits: MediaLimits,
    pub public_bitrate_limit: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MediaLimits {
    frame_rates: [u32; 4],
    quality: i32,
    custom_bitrate: u32,
    hdr: bool,
    true_color: bool,
}

impl MediaLimits {
    pub fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        let snapshot = snapshot.unwrap_or_else(|| Snapshot::builtin_free());
        let frame_rates = [144, 90, 60, 30].map(|fps| {
            if snapshot.allows("screen_refresh_rate", Some(json!(fps))) {
                fps
            } else {
                0
            }
        });
        let custom_bitrate = snapshot
            .current("screen_custom_bitrate")
            .map(|period| &period.limit["max_bitrate"]);
        let custom_bitrate = match custom_bitrate {
            Some(Value::Bool(false)) => 0,
            Some(Value::Number(limit)) => limit
                .as_u64()
                .unwrap_or(u64::from(u32::MAX))
                .min(u64::from(u32::MAX)) as u32,
            _ => u32::MAX,
        };
        Self {
            frame_rates,
            quality: snapshot.quality_limit(),
            custom_bitrate,
            hdr: snapshot.allows("screen_hdr", None),
            true_color: snapshot.allows("screen_true_color", None),
        }
    }
}

impl MediaPolicy {
    fn public_ceiling(self) -> u32 {
        self.public_limits
            .custom_bitrate
            .min(self.public_bitrate_limit.unwrap_or(u32::MAX))
    }

    // Surplus only. Never replace a custom rate or a local administrator's
    // ceiling, or boost a background track at the foreground's expense.
    pub fn video_headroom(self, video: &VideoConfig) -> u32 {
        if video.background_track
            || video.bitrate_override_bps.is_some()
            || !matches!(video.quality, 2..=5)
        {
            return 0;
        }
        let maximum = crate::features::stream_control::MAX_CUSTOM_BITRATE_MBPS * 1_000_000;
        if self.udp_lan {
            maximum
        } else {
            maximum.min(self.public_ceiling())
        }
    }

    // Capture keeps the controller's requested configuration. Re-evaluate the
    // copy used for encoding as soon as the host changes its sending route.
    pub fn apply(self, wanted: &mut VideoConfig) -> (u8, bool) {
        if self.udp_lan {
            wanted.entitlement_quality_limit = 4;
            return (wanted.format.chroma, wanted.color.is_hdr());
        }
        let limits = self.public_limits;
        let custom_bitrate = self.public_ceiling();
        let fps = limits
            .frame_rates
            .into_iter()
            .find(|&fps| fps != 0 && fps <= wanted.requested_fps)
            .unwrap_or(30);
        wanted.requested_fps = wanted.requested_fps.min(fps);
        wanted.fps_limit = wanted.fps_limit.min(fps);
        wanted.fps = wanted.fps.min(fps);
        wanted.entitlement_quality_limit = limits.quality;
        wanted.auto_quality = wanted.auto_quality.min(limits.quality);
        match wanted.quality {
            6 if custom_bitrate < 1_000_000 => wanted.quality = 5,
            6 => wanted.bitrate = wanted.bitrate.min(custom_bitrate),
            1..=4 => wanted.quality = wanted.quality.min(limits.quality),
            _ => {}
        }
        let chroma = if limits.true_color {
            wanted.format.chroma
        } else {
            1
        };
        (chroma, limits.hdr && wanted.color.is_hdr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::format::Color;

    #[test]
    fn spare_capacity_respects_the_route_and_explicit_settings() {
        let mut policy = MediaPolicy {
            udp_lan: true,
            public_limits: MediaLimits::from_snapshot(None),
            public_bitrate_limit: None,
        };
        let video = VideoConfig {
            quality: 5,
            ..Default::default()
        };
        assert_eq!(policy.video_headroom(&video), 500_000_000);
        for restricted in [
            VideoConfig {
                quality: 6,
                ..video
            },
            VideoConfig {
                quality: 1,
                ..video
            },
            VideoConfig {
                bitrate_override_bps: Some(2_000_000),
                ..video
            },
            VideoConfig {
                background_track: true,
                ..video
            },
        ] {
            assert_eq!(policy.video_headroom(&restricted), 0);
        }
        policy.udp_lan = false;
        assert_eq!(policy.video_headroom(&video), 8_000_000);
        policy.public_bitrate_limit = Some(4_000_000);
        assert_eq!(policy.video_headroom(&video), 4_000_000);
        policy.public_limits.custom_bitrate = 0;
        assert_eq!(policy.video_headroom(&video), 0);
    }

    #[test]
    fn host_enforces_public_limits_without_a_capture_setting_request() {
        let mut requested = VideoConfig {
            fps: 90,
            requested_fps: 90,
            bitrate: 100_000_000,
            quality: 6,
            auto_quality: 4,
            color: Color::Hdr,
            ..Default::default()
        };
        requested.format.chroma = 3;
        let mut policy = MediaPolicy {
            udp_lan: true,
            public_limits: MediaLimits::from_snapshot(None),
            public_bitrate_limit: None,
        };
        let mut effective = requested;
        assert_eq!(policy.apply(&mut effective), (3, true));
        assert_eq!(effective, requested);

        policy.udp_lan = false;
        assert_eq!(policy.apply(&mut effective), (1, false));
        assert_eq!(effective.fps, 30);
        assert_eq!(effective.bitrate, 8_000_000);
        policy.public_bitrate_limit = Some(4_000_000);
        let mut international = requested;
        policy.apply(&mut international);
        assert_eq!(international.bitrate, 4_000_000);
        assert_eq!(effective.auto_quality, 2);
        effective = VideoConfig {
            quality: 4,
            ..requested
        };
        policy.apply(&mut effective);
        assert_eq!(effective.quality, 2);

        policy.udp_lan = true;
        effective = requested;
        assert_eq!(policy.apply(&mut effective), (3, true));
        assert_eq!(effective, requested);
    }
}
