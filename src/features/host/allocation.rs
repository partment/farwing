//! Streams share one connection estimate. Reservations are preferences, never
//! permission to exceed the available rate; excess is shared up to each ceiling.
use super::parameters::Bounds;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) enum View {
    Media,
    Probe,
}

/// Quiet screens can lend unused bandwidth without changing the controller's
/// limits, repair headroom or the estimate used by automatic quality.
#[derive(Default)]
pub(super) struct Streams {
    pub bounds: BTreeMap<usize, Bounds>,
    pub quiet: BTreeMap<usize, u32>,
}

impl Streams {
    pub fn media(&self, index: usize, target: u32) -> u32 {
        let lend = !self.quiet.is_empty()
            && self
                .bounds
                .keys()
                .any(|&k| k != usize::MAX && !self.quiet.contains_key(&k));
        distribute(
            &self.bounds,
            index,
            target,
            View::Media,
            lend.then_some(&self.quiet),
        )
    }
}

pub(super) fn total(streams: &BTreeMap<usize, Bounds>) -> Bounds {
    if streams.len() == 1 {
        return *streams.values().next().unwrap();
    }
    let mut sum = Bounds {
        reservation: 0,
        maximum: 0,
        initial: 0,
        probe: 0,
        expanded: 0,
    };
    for b in streams.values() {
        sum.reservation = sum.reservation.saturating_add(b.reservation);
        sum.maximum = sum.maximum.saturating_add(b.maximum);
        sum.initial = sum.initial.saturating_add(b.initial);
        sum.probe = sum.probe.saturating_add(b.maximum.max(b.probe));
        sum.expanded = sum.expanded.saturating_add(b.media_maximum());
    }
    // One link startup allowance, even when many screens join at once.
    sum.initial = sum.initial.min(super::parameters::STARTUP_CEILING);
    sum
}

pub(super) fn share(
    streams: &BTreeMap<usize, Bounds>,
    index: usize,
    target: u32,
    view: View,
) -> u32 {
    distribute(streams, index, target, view, None)
}

fn distribute(
    streams: &BTreeMap<usize, Bounds>,
    index: usize,
    target: u32,
    view: View,
    quiet: Option<&BTreeMap<usize, u32>>,
) -> u32 {
    if target == 0 || !streams.contains_key(&index) {
        return 0;
    }
    if streams.len() == 1 {
        let b = streams[&index];
        return target.min(match view {
            View::Media => b.media_maximum(),
            View::Probe => b.network_maximum(),
        });
    }
    // First fund the same ordinary allocations as a legacy connection.
    // Surplus must never displace another screen or audio.
    let extra = matches!(view, View::Media)
        && streams.values().map(|b| u64::from(b.maximum)).sum::<u64>() < u64::from(target);
    let mut rates: Vec<_> = streams
        .iter()
        .map(|(&id, b)| {
            if extra {
                return (id, b.maximum, b.media_maximum());
            }
            let maximum = if matches!(view, View::Probe) {
                b.network_maximum()
            } else if let Some(&usage) = quiet.and_then(|limits| limits.get(&id)) {
                // Keep the reservation and twice the measured wire rate for
                // repeats and repairs. Never borrow from an active display.
                b.maximum.min(b.reservation.max(usage.saturating_mul(2)))
            } else {
                b.maximum
            };
            (id, b.reservation.min(maximum), maximum)
        })
        .collect();
    let mut minimum: u64 = rates.iter().map(|(_, min, _)| u64::from(*min)).sum();
    if minimum > u64::from(target) {
        // One audio stream serves every display. Preserve a usable Opus
        // payload plus headers when several video reservations compete.
        let mut target = target;
        if let Some(&(_, audio, _)) = rates.last().filter(|(id, _, _)| *id == usize::MAX) {
            let floor = audio.min(96_000).min(target - target / 3);
            if u64::from(floor) * minimum > u64::from(audio) * u64::from(target) {
                if index == usize::MAX {
                    return floor;
                }
                rates.pop();
                target -= floor;
                minimum -= u64::from(audio);
            }
        }
        let mut remaining = target;
        for (_, rate, _) in &mut rates {
            *rate = (u64::from(*rate) * u64::from(target) / minimum) as u32;
            remaining -= *rate;
        }
        // Distribute rounding remainders deterministically across callers.
        for (_, rate, maximum) in &mut rates {
            if remaining == 0 {
                break;
            }
            if *rate < *maximum {
                *rate += 1;
                remaining -= 1;
            }
        }
        return rates
            .into_iter()
            .find(|(id, _, _)| *id == index)
            .map_or(0, |(_, rate, _)| rate);
    }
    let mut remaining = u64::from(target).saturating_sub(minimum);
    // Saturated small streams return their unused share to the remaining ones.
    while remaining > 0 {
        let count = rates.iter().filter(|(_, rate, max)| rate < max).count() as u64;
        if count == 0 {
            break;
        }
        let step = remaining / count;
        if step == 0 {
            for (_, rate, maximum) in &mut rates {
                if remaining == 0 {
                    break;
                }
                if *rate < *maximum {
                    *rate += 1;
                    remaining -= 1;
                }
            }
            break;
        }
        for (_, rate, max) in &mut rates {
            let added = step.min(u64::from(max.saturating_sub(*rate)));
            *rate += added as u32;
            remaining -= added;
        }
    }
    rates
        .into_iter()
        .find(|(id, _, _)| *id == index)
        .map_or(0, |(_, rate, _)| rate)
}

// Only verified spare capacity above *all* media ceilings may subsidize
// repairs. Each screen gets a proportional share, capped at 25 percent.
pub(super) fn repair_headroom(
    streams: &BTreeMap<usize, Bounds>,
    allocation: u32,
    target: u32,
) -> u32 {
    let ceiling = total(streams).media_maximum();
    let spare = target.saturating_sub(ceiling);
    ((u64::from(spare) * u64::from(allocation) / u64::from(ceiling.max(1))) as u32)
        .min(allocation / 4)
}

#[test]
fn random_loss_compensation_cannot_borrow_another_screens_share() {
    let bounds = Bounds {
        reservation: 300_000,
        maximum: 4_000_000,
        initial: 800_000,
        probe: 8_000_000,
        expanded: 0,
    };
    let streams = BTreeMap::from([(0, bounds), (1, bounds)]);
    for (target, expected) in [
        (6_000_000, 0),
        (8_000_000, 0),
        (9_000_000, 500_000),
        (15_000_000, 1_000_000),
    ] {
        assert_eq!(repair_headroom(&streams, 4_000_000, target), expected);
    }
}

// Leave at most half a bandwidth-delay product queued for background data.
pub(super) fn bulk_window(bps: u32, rtt_ms: u64) -> usize {
    (u64::from(bps) * rtt_ms.clamp(20, 200) / 16_000).clamp(16 * 1024, 512 * 1024) as usize
}

// Keep the data channel warm instead of refilling megabytes of SCTP backlog
// just before each repair. Only the file/clipboard channels use this window.
pub(super) fn busy_window(bps: u32, rtt_ms: u64, video_bps: u32, queued: u64) -> Option<usize> {
    // Don't reserve the link for idle desktops. A scene cut may already
    // represent 20 ms of work even before its first outgoing rate sample.
    if video_bps == 0 && queued == 0 {
        return None;
    }
    let backlog = queued >= u64::from(bps).div_ceil(400).max(2400);
    if (video_bps == 0 || video_bps < bps / 2) && !backlog {
        return None;
    }
    let spare = bps.saturating_sub(video_bps);
    // Allow ACK granularity and the next file block without another
    // full RTT of backlog on a very long route.
    let rtt = rtt_ms.clamp(20, 800);
    let bytes = u64::from(spare) * (rtt + (rtt / 2).min(50)) / 8000;
    Some(bytes.clamp(16 * 1024, 512 * 1024) as usize)
}

#[test]
fn bulk_uses_the_spare_bandwidth_delay_product_only_on_busy_links() {
    assert_eq!(busy_window(8_000_000, 100, 50_000, 0), None);
    assert_eq!(busy_window(8_000_000, 100, 6_000_000, 0), Some(37_500));
    assert_eq!(busy_window(8_000_000, 620, 6_000_000, 0), Some(167_500));
    assert_eq!(
        busy_window(8_000_000, 100, 8_000_000, 50_000),
        Some(16 * 1024)
    );
    assert_eq!(busy_window(8_000_000, 100, 0, 20_000), Some(150_000));
    assert_eq!(
        busy_window(500_000_000, 800, 300_000_000, 0),
        Some(512 * 1024)
    );
}

#[test]
fn bulk_window_is_bounded_on_slow_and_high_latency_routes() {
    assert_eq!(bulk_window(300_000, 5), 16 * 1024);
    assert_eq!(bulk_window(8_000_000, 100), 50_000);
    assert_eq!(bulk_window(500_000_000, 800), 512 * 1024);
}

#[test]
fn audio_and_video_share_a_low_budget_then_recover_the_requested_quality() {
    let mut streams = BTreeMap::new();
    for (id, maximum) in [(0, 20_000_000), (usize::MAX, 256_000)] {
        streams.insert(
            id,
            Bounds {
                reservation: maximum.min(300_000),
                maximum,
                initial: maximum,
                probe: 0,
                expanded: 0,
            },
        );
    }
    for target in [300_000, 120_000, 3_000_000] {
        let audio = share(&streams, usize::MAX, target, View::Media);
        let video = share(&streams, 0, target, View::Media);
        assert_eq!(audio + video, target);
        if target == 300_000 {
            assert_eq!(audio, 138_129);
        }
        if target == 3_000_000 {
            assert_eq!(audio, 256_000);
        }
    }
}

#[test]
fn sharing_more_screens_does_not_starve_the_audio_packet_headers() {
    let video = Bounds {
        reservation: 300_000,
        maximum: 4_000_000,
        initial: 800_000,
        probe: 0,
        expanded: 0,
    };
    let audio = Bounds {
        reservation: 156_800,
        maximum: 156_800,
        initial: 156_800,
        probe: 0,
        expanded: 0,
    };
    let streams = BTreeMap::from([(0, video), (1, video), (2, video), (usize::MAX, audio)]);
    for target in [120_000, 300_000, 1_000_000, 3_000_000] {
        let rate = |id| share(&streams, id, target, View::Media);
        assert_eq!(streams.keys().copied().map(rate).sum::<u32>(), target);
        assert!(rate(usize::MAX) >= (target - target / 3).min(96_000));
        assert!(rate(0).abs_diff(rate(2)) <= 1);
    }
}

#[test]
fn additional_capacity_is_shared_only_after_normal_video_and_audio() {
    let screen = Bounds {
        reservation: 300_000,
        maximum: 8_000_000,
        initial: 1_600_000,
        probe: 14_000_000,
        expanded: 100_000_000,
    };
    let background = Bounds {
        maximum: 24_000_000,
        expanded: 0,
        ..screen
    };
    let audio = Bounds {
        reservation: 160_000,
        maximum: 160_000,
        initial: 160_000,
        probe: 0,
        expanded: 0,
    };
    let streams = BTreeMap::from([(0, screen), (1, background), (usize::MAX, audio)]);
    let mut ordinary = streams.clone();
    ordinary.get_mut(&0).unwrap().expanded = 0;
    let total = total(&streams);
    assert_eq!(total.maximum, 32_160_000);
    assert_eq!(total.media_maximum(), 124_160_000);
    for target in [300_000, 9_000_000, 24_000_000, total.maximum] {
        for &id in streams.keys() {
            assert_eq!(
                share(&streams, id, target, View::Media),
                share(&ordinary, id, target, View::Media)
            );
        }
    }
    assert_eq!(share(&streams, 0, 50_160_000, View::Media), 26_000_000);
    assert_eq!(share(&streams, 1, 50_160_000, View::Media), 24_000_000);
    assert_eq!(
        share(&streams, usize::MAX, 50_160_000, View::Media),
        160_000
    );
    assert_eq!(repair_headroom(&streams, 26_000_000, 50_160_000), 0);
}

#[test]
fn lending_never_borrows_audio_or_overbooks_the_link() {
    let b = Bounds {
        reservation: 300_000,
        maximum: 10_000_000,
        initial: 1_000_000,
        probe: 20_000_000,
        expanded: 0,
    };
    let audio = Bounds {
        reservation: 154_000,
        maximum: 154_000,
        initial: 154_000,
        probe: 0,
        expanded: 0,
    };
    let mut streams = Streams {
        bounds: BTreeMap::from([(0, b), (1, b), (2, b), (usize::MAX, audio)]),
        quiet: BTreeMap::from([(1, 125_000), (2, 350_000)]),
    };
    let target = 9_154_000;
    assert_eq!(streams.media(usize::MAX, target), 154_000);
    assert_eq!(streams.media(0, target), 8_000_000);
    assert_eq!(streams.media(1, target), 300_000);
    assert_eq!(streams.media(2, target), 700_000);
    for cap in [
        0, 1, 50_000, 300_000, 700_000, 2_345_678, target, 18_000_000, 32_000_000,
    ] {
        let mut sum = 0;
        for (&k, b) in &streams.bounds {
            let got = streams.media(k, cap);
            assert!(got <= b.maximum);
            if k == usize::MAX {
                assert_eq!(got, share(&streams.bounds, k, cap, View::Media));
            }
            sum += got;
        }
        assert!(sum <= cap);
    }
    streams.quiet.insert(0, 0);
    assert_eq!(streams.media(0, target), 3_000_000);
}
