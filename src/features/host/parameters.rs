//! Shared streaming budgets for actual output geometry and negotiated format.
//! Quality is a bandwidth ceiling, not a promise of constant traffic or fidelity.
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
        }
    }
    pub(super) fn startup_rate(self, udp_lan: bool) -> u32 {
        if udp_lan {
            self.maximum.min(20_000_000)
        } else {
            self.initial
        }
    }
    pub fn network_maximum(self) -> u32 {
        self.maximum.max(self.probe)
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
        .clamp(requested.min(12), requested)
}

#[test]
fn capture_limit_recovers_without_changing_low_user_framerates() {
    assert_eq!(capture_fps(90, 8_000_000, 2_000_000), 45);
    assert_eq!(capture_fps(90, 8_000_000, 8_000_000), 90);
    assert_eq!(capture_fps(8, 8_000_000, 120_000), 8);
}
pub(crate) struct AutoQuality {
    current: i32,
    maximum: i32,
    startup: i32,
    probes: VecDeque<u32>,
    lower: VecDeque<u32>,
    at: Option<Instant>,
    policy: Option<(Format, (u32, u32), u32, u64)>,
    up: u8,
    down: u8,
    promoted: Option<Instant>,
    retry_after: Option<Instant>,
    cooldown: u64,
    #[cfg(target_os = "macos")]
    slow_encodes: u64,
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
            up: 0,
            down: 0,
            promoted: None,
            retry_after: None,
            cooldown: 8,
            #[cfg(target_os = "macos")]
            slow_encodes: 0,
        }
    }
    pub fn quality(&self) -> i32 {
        self.current
    }
    pub fn limit(&mut self, maximum: i32) {
        self.maximum = maximum.clamp(1, 4);
        self.current = self.current.min(self.maximum);
    }
    // A fast network cannot make a saturated encoder finish sooner. Count
    // sustained overruns, allowing both outstanding VideoToolbox inputs on
    // the asynchronous path. Only auto quality can change the stream size.
    #[cfg(target_os = "macos")]
    pub fn observe_encoding(&mut self, now: Instant, count: u64, elapsed: Duration, slots: u32) {
        let Some((_, _, fps, _)) = self.policy else {
            return;
        };
        if count == 0 || self.current <= 2 || fps <= 60 {
            return;
        }
        if elapsed.as_secs_f64() * f64::from(fps) > count as f64 * f64::from(slots) {
            self.slow_encodes += count;
        } else {
            self.slow_encodes = self.slow_encodes.saturating_sub(count * 2);
        }
        if self.slow_encodes >= 48 {
            self.current -= 1;
            self.slow_encodes = 0;
            self.promoted = None;
            self.retry_after = Some(now + Duration::from_secs(self.cooldown.max(30)));
            self.cooldown = (self.cooldown.max(30) * 2).min(120);
            self.up = 0;
            self.down = 0;
            self.probes.clear();
            self.lower.clear();
            tracing::info!(
                fps,
                quality = self.current,
                "lowered automatic quality for encoder throughput"
            );
        }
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
        #[cfg(target_os = "macos")]
        if self.policy != Some(policy) || !has_frames {
            self.slow_encodes = 0;
        }
        if self.policy != Some(policy) {
            self.policy = Some(policy);
            self.probes.clear();
            self.lower.clear();
            self.at = None;
            self.up = 0;
            self.down = 0;
            self.promoted = None;
            self.retry_after = None;
            self.cooldown = 8;
        }
        if self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1))
        {
            return None;
        }
        if self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(2))
        {
            self.up = 0;
            self.down = 0;
            self.lower.clear();
            self.probes.clear();
        }
        self.at = Some(now);
        if !has_frames {
            self.up = 0;
            self.down = 0;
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
        let threshold = downgrade_threshold(bounds.maximum);
        // React to a sustained step down even if the preceding 15 s were fast.
        // A single bad probe or an idle connection must not resize the stream.
        let low = sample.lower > 0 && sample.lower <= threshold;
        self.down = if low { self.down.saturating_add(1) } else { 0 };
        let next = standard(format, (self.current + 1).min(self.maximum), source, fps);
        let gate = u64::from(downgrade_threshold(next.maximum)) + u64::from(next.maximum);
        let eligible = !low
            && sample.loss <= f64::EPSILON
            && self.current < self.maximum
            && probe > bounds.maximum
            && u64::from(probe.min(sample.probe)) * 2 > gate
            && self.retry_after.is_none_or(|at| now >= at);
        self.up = if eligible {
            self.up.saturating_add(1)
        } else {
            0
        };
        if self
            .promoted
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(30))
        {
            self.promoted = None;
            self.cooldown = 8;
        }
        if self.current > 2 && self.down >= 3 && (lower <= threshold || self.down >= 5) {
            self.current -= 1;
            if self.promoted.take().is_some() {
                self.retry_after = Some(now + Duration::from_secs(self.cooldown));
                self.cooldown = (self.cooldown * 2).min(120);
            }
        } else if self.up >= if self.current >= 3 { 10 } else { 6 } {
            self.current += 1;
            self.promoted = Some(now);
        } else {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            self.slow_encodes = 0;
        }
        self.probes.clear();
        self.lower.clear();
        self.up = 0;
        self.down = 0;
        Some(self.current)
    }
}

#[cfg(target_os = "macos")]
#[test]
fn automatic_quality_only_steps_down_for_sustained_high_rate_encoder_pressure() {
    let now = Instant::now();
    let mut auto = AutoQuality::new(4, 4);
    let poll = |a: &mut AutoQuality, fps, active| {
        a.observe(
            now,
            Format::AVC,
            (3840, 2160),
            fps,
            active,
            NetworkSample {
                probe: 100_000_000,
                lower: 100_000_000,
                loss: 0.0,
                generation: 0,
            },
        )
    };
    poll(&mut auto, 60, true);
    auto.observe_encoding(now, 60, Duration::from_secs(2), 1);
    assert_eq!(auto.quality(), 4);
    poll(&mut auto, 144, true);
    for _ in 0..60 {
        auto.observe_encoding(now, 1, Duration::from_millis(10), 2);
    }
    assert_eq!(auto.quality(), 4);
    auto.observe_encoding(now, 47, Duration::from_millis(47 * 16), 2);
    poll(&mut auto, 144, false);
    poll(&mut auto, 144, true);
    auto.observe_encoding(now, 1, Duration::from_millis(16), 2);
    assert_eq!(auto.quality(), 4);
    auto.observe_encoding(now, 47, Duration::from_millis(47 * 16), 2);
    assert_eq!(auto.quality(), 3);
    assert!(auto.retry_after.unwrap() >= now + Duration::from_secs(30));
    auto.observe_encoding(now, 48, Duration::from_millis(48 * 8), 1);
    assert_eq!(auto.quality(), 2);
    auto.observe_encoding(now, 48, Duration::from_millis(48 * 8), 1);
    assert_eq!(auto.quality(), 2);
}
#[test]
fn quality_requires_sustained_headroom_and_backs_off_on_failed_promotions() {
    let mut a = AutoQuality::new(2, 4);
    let t = Instant::now();
    let format = Format {
        codec: Codec::H265,
        chroma: 1,
        depth: 8,
    };
    let sample = |a: &mut AutoQuality, rate, route, second| {
        a.observe(
            t + Duration::from_secs(second),
            format,
            (3840, 2160),
            60,
            true,
            NetworkSample {
                probe: rate,
                lower: rate,
                loss: 0.,
                generation: route,
            },
        )
    };
    for s in 0..5 {
        assert_eq!(sample(&mut a, 50_000_000, 1, s), None);
    }
    assert_eq!(sample(&mut a, 50_000_000, 1, 5), Some(3));
    for s in 6..8 {
        assert_eq!(sample(&mut a, 500_000, 1, s), None);
    }
    assert_eq!(sample(&mut a, 500_000, 1, 8), Some(2));
    for s in 9..21 {
        assert_eq!(sample(&mut a, 50_000_000, 1, s), None);
    }
    assert_eq!(sample(&mut a, 50_000_000, 1, 21), Some(3));
    for s in 22..25 {
        sample(&mut a, 500_000, 1, s);
    }
    assert_eq!(a.retry_after, Some(t + Duration::from_secs(40)));
    for s in 25..31 {
        sample(&mut a, 50_000_000, 2, s);
    }
    assert_eq!(a.quality(), 3);
    a.limit(2);
    for s in 31..50 {
        sample(&mut a, 50_000_000, 2, s);
    }
    assert_eq!(a.quality(), 2);
}
