//! Shared streaming budgets for actual output geometry and negotiated format.
//! A preset is the ordinary allocation. Only negotiated peers can use
//! measured spare capacity, never a custom or administrative ceiling.
use super::format::{Codec, Format};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bounds {
    /// Preferred allocation, reduced when the link cannot satisfy all streams.
    pub reservation: u32,
    pub maximum: u32,
    pub initial: u32,
    pub probe: u32,
    /// Optional media ceiling above the preset, separate from probe-only credit.
    pub expanded: u32,
}
impl Bounds {
    fn video(maximum: u32) -> Self {
        Self {
            reservation: NETWORK_FLOOR.min(maximum),
            maximum,
            initial: (maximum / 5)
                .clamp(NETWORK_FLOOR, STARTUP_CEILING)
                .min(maximum),
            probe: 0,
            expanded: 0,
        }
    }
    pub(super) fn startup_rate(self, udp_lan: bool) -> u32 {
        if udp_lan {
            self.maximum.min(20_000_000)
        } else {
            self.initial
        }
    }
    pub fn media_maximum(self) -> u32 {
        self.maximum.max(self.expanded)
    }
    pub fn network_maximum(self) -> u32 {
        self.media_maximum().max(self.probe)
    }
}

pub(crate) const NETWORK_FLOOR: u32 = 300_000;
pub(crate) const STARTUP_CEILING: u32 = 3_000_000;
pub(crate) const MIN_ENCODER_RATE: u32 = 30_000;

// A quality decision threshold, never a network allocation guarantee.
fn downgrade_threshold(maximum: u32) -> u32 {
    (maximum / 5 * 2).clamp(200_000, 15_000_000)
}

pub(crate) use crate::media::geometry::dimensions;

// 60 FPS ceilings in Mbps at 720p, 1080p, 1440p and 4K. Each codec has
// independent quality anchors; compression savings are content-dependent.
// 10-bit preserves gradients without a blanket raw-bit-depth surcharge.
fn standard(format: Format, quality: i32, source: (u32, u32), fps: u32) -> Bounds {
    let rates = match (format.codec, quality) {
        (Codec::H264, 1) => [1.5, 1.5, 1.5, 1.5],
        (Codec::H264, 3) => [8.0, 14.0, 24.0, 24.0],
        (Codec::H264, 4) => [12.0, 20.0, 36.0, 60.0],
        (Codec::H264, _) => [5.5, 8.0, 8.0, 8.0],
        (Codec::H265, 1) => [1.3, 1.3, 1.3, 1.3],
        (Codec::H265, 3) => [7.0, 12.0, 22.0, 22.0],
        (Codec::H265, 4) => [10.0, 17.0, 32.0, 48.0],
        (Codec::H265, _) => [4.5, 7.0, 7.0, 7.0],
        (Codec::Av1, 1) => [1.2, 1.2, 1.2, 1.2],
        (Codec::Av1, 3) => [6.0, 11.0, 18.0, 18.0],
        (Codec::Av1, 4) => [8.0, 15.0, 28.0, 42.0],
        (Codec::Av1, _) => [4.0, 6.0, 6.0, 6.0],
    };
    let size = crate::media::geometry::output_size(source.0, source.1, quality);
    let pixels = u64::from(size.0) * u64::from(size.1);
    let anchors = [1280u64 * 720, 1920 * 1080, 2560 * 1440, 3840 * 2160];
    let base = if pixels <= anchors[0] {
        rates[0] * (pixels as f64 / anchors[0] as f64).max(0.25)
    } else {
        (1..anchors.len())
            .find(|&i| pixels <= anchors[i])
            .map_or(rates[3], |i| {
                let fraction =
                    (pixels - anchors[i - 1]) as f64 / (anchors[i] - anchors[i - 1]) as f64;
                rates[i - 1] + (rates[i] - rates[i - 1]) * fraction
            })
    };
    // Like Moonlight's default-rate curve, high FPS grows sublinearly: adjacent
    // frames share more information. No 30/60/90/120 tier discontinuities.
    let ratio = f64::from(fps.clamp(1, 144)) / 60.0;
    let color = if format.chroma == 3 { 2.0 } else { 1.0 };
    let rate = (base * 1_000_000.0 * color * if fps <= 60 { ratio } else { ratio.sqrt() })
        .round()
        .clamp(500_000.0, 500_000_000.0) as u32;
    Bounds::video(rate)
}

impl super::VideoConfig {
    /// Keep the negotiated dimensions, frame rate and automatic quality decisions.
    /// Only the bandwidth ceiling belongs to the local override.
    pub(super) fn bitrate_bounds(&self, size: (u32, u32), initial_auto: bool) -> Bounds {
        if let Some(bps) = self.bitrate_override_bps {
            return Bounds::video(bps);
        }
        if self.quality == 5 {
            automatic(self.format, self.auto_quality, size, self.fps, initial_auto)
        } else {
            fixed(self.format, self.quality, self.bitrate, size, self.fps)
        }
    }
}

pub(crate) fn fixed(
    format: Format,
    quality: i32,
    custom: u32,
    size: (u32, u32),
    fps: u32,
) -> Bounds {
    if quality != 6 {
        return standard(format, quality, size, fps);
    }
    Bounds::video(custom.clamp(1_000_000, 500_000_000))
}

fn automatic(format: Format, quality: i32, source: (u32, u32), fps: u32, initial: bool) -> Bounds {
    let mut result = standard(format, quality, source, fps);
    result.probe = if quality >= 4 {
        result.maximum
    } else {
        let next = standard(format, quality + 1, source, fps);
        if initial {
            next.maximum
        } else {
            (((f64::from(downgrade_threshold(next.maximum)) + f64::from(next.maximum)) * 0.8)
                as u32)
                .min(next.maximum)
        }
    };
    result
}

#[test]
fn local_ceiling_survives_quality_changes_and_limits_probes() {
    let size = (1920, 1080);
    let mut config = super::VideoConfig {
        fps: 60,
        bitrate_override_bps: Some(50_000_000),
        ..Default::default()
    };
    for (quality, normal) in [
        (6, 8_000_000),
        (2, 8_000_000),
        (5, 8_000_000),
        (4, 20_000_000),
    ] {
        config.quality = quality;
        let original = super::VideoConfig {
            bitrate_override_bps: None,
            ..config
        };
        assert_eq!(original.bitrate_bounds(size, true).maximum, normal);
        for initial in [true, false] {
            let bounds = config.bitrate_bounds(size, initial);
            assert_eq!(bounds.maximum, 50_000_000);
            assert_eq!(bounds.network_maximum(), 50_000_000);
        }
    }
    config.quality = 5;
    config.bitrate_override_bps = Some(2_000_000);
    assert_eq!(
        config.bitrate_bounds(size, true).network_maximum(),
        2_000_000
    );
}

#[test]
fn official_bitrate_can_exceed_the_request_and_still_back_off_on_route_change() {
    use crate::features::stream_control::publisher::{CaptureParams, config};
    let mut video = config(Some(&CaptureParams {
        quality: 6,
        bitrate: 8_000_000,
        ..Default::default()
    }));
    video.bitrate_override_bps = Some(50_000_000);
    let mut controller =
        super::congestion::Controller::new(video.bitrate_bounds((1920, 1080), true));
    controller.route_changed(true);
    controller.network(true);
    controller.tick(0);
    assert!(controller.send_budget() > video.bitrate);
    assert!(controller.send_budget() <= 50_000_000);
    controller.route_changed(false);
    assert!(controller.send_budget() <= STARTUP_CEILING);
}

// Admit fewer pictures before encoding. Changing the configured framerate here
// would rebuild some hardware encoders and force a keyframe on every dip.
pub(super) fn capture_fps(requested: u32, target: u32, budget: u32) -> u32 {
    if target == 0 || budget >= target {
        return requested;
    }
    ((requested as f64 * (budget as f64 / target as f64).sqrt()).round() as u32)
        // Keep the clock valid even when there is no media allocation.
        // The capture worker skips encoding below MIN_ENCODER_RATE.
        .max(1)
        .min(requested)
}

// Apply once to the effective target after display, codec and account limits.
pub(super) fn smooth_fps_floor(target: u32) -> u32 {
    target.div_ceil(2).max(30).min(target)
}

#[test]
fn smooth_fps_floor_rounds_up_and_never_exceeds_the_target() {
    for (target, floor) in [
        (8, 8),
        (24, 24),
        (30, 30),
        (45, 30),
        (60, 30),
        (61, 31),
        (75, 38),
        (90, 45),
        (120, 60),
        (144, 72),
    ] {
        assert_eq!(smooth_fps_floor(target), floor);
    }
}
#[test]
fn capture_limit_follows_delivery_and_recovers_to_the_original_target() {
    assert_eq!(capture_fps(90, 8_000_000, 2_000_000), 45);
    assert_eq!(capture_fps(90, 8_000_000, 8_000_000), 90);
    assert_eq!(capture_fps(60, 8_000_000, 120_000), 7);
    assert_eq!(capture_fps(8, 8_000_000, 120_000), 1);
    assert_eq!(capture_fps(8, 8_000_000, 8_000_000), 8);
    assert_eq!(capture_fps(144, 8_000_000, 0), 1);
}
pub(crate) struct AutoQuality {
    current: i32,
    maximum: i32,
    startup: i32,
    probes: VecDeque<u32>,
    lower: VecDeque<u32>,
    at: Option<Instant>,
    policy: Option<(Format, (u32, u32), u32, u64)>,
}

#[derive(Clone, Copy)]
pub(crate) struct NetworkSample {
    pub probe: u32,
    pub lower: u32,
    pub loss: f64,
    pub generation: u64,
}
impl AutoQuality {
    pub fn new(startup: i32, maximum: i32) -> Self {
        let maximum = maximum.clamp(1, 4);
        let startup = startup.clamp(1, maximum);
        Self {
            current: startup,
            maximum,
            startup,
            probes: VecDeque::with_capacity(15),
            lower: VecDeque::with_capacity(15),
            at: None,
            policy: None,
        }
    }
    pub fn quality(&self) -> i32 {
        self.current
    }
    pub fn limit(&mut self, maximum: i32) {
        self.maximum = maximum.clamp(1, 4);
        self.current = self.current.min(self.maximum);
    }
    pub fn observe(
        &mut self,
        now: Instant,
        format: Format,
        source: (u32, u32),
        fps: u32,
        has_frames: bool,
        sample: NetworkSample,
    ) -> Option<i32> {
        let policy = (format, source, fps, sample.generation);
        if self.policy != Some(policy) {
            self.policy = Some(policy);
            self.probes.clear();
            self.lower.clear();
            self.at = None;
        }
        if self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1))
        {
            return None;
        }
        self.at = Some(now);
        if !has_frames {
            return None;
        }
        for (window, value) in [
            (&mut self.probes, sample.probe),
            (&mut self.lower, sample.lower),
        ] {
            if window.len() == 15 {
                window.pop_front();
            }
            window.push_back(value);
        }
        if self.startup > 2 && self.probes.len() < 5 {
            return None;
        }
        let mean = |window: &VecDeque<u32>| -> u32 {
            (window.iter().map(|v| u64::from(*v)).sum::<u64>() / window.len() as u64) as u32
        };
        let probe = mean(&self.probes);
        let lower = mean(&self.lower);
        let bounds = standard(format, self.current, source, fps);
        let mut selected = self.current;
        if probe > bounds.maximum && sample.loss <= f64::EPSILON && self.current < self.maximum {
            let next = standard(format, self.current + 1, source, fps);
            if f64::from(probe)
                > (f64::from(downgrade_threshold(next.maximum)) + f64::from(next.maximum)) * 0.5
            {
                selected += 1;
            }
        }
        // The lower-limit decision takes precedence over a simultaneous probe.
        if lower != 0 && lower <= downgrade_threshold(bounds.maximum) {
            selected = (self.current - 1).max(2);
        }
        selected = selected.min(self.maximum);
        if selected == self.current {
            None
        } else {
            self.current = selected;
            Some(selected)
        }
    }
}
