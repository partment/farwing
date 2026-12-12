//! Streams share one connection estimate. Reservations are preferences, never
//! permission to exceed the available rate; excess is shared up to each ceiling.
use super::parameters::Bounds;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) enum View {
    Media,
    Probe,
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
    };
    for b in streams.values() {
        sum.reservation = sum.reservation.saturating_add(b.reservation);
        sum.maximum = sum.maximum.saturating_add(b.maximum);
        sum.initial = sum.initial.saturating_add(b.initial);
        sum.probe = sum.probe.saturating_add(b.network_maximum());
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
    if target == 0 || !streams.contains_key(&index) {
        return 0;
    }
    let mut rates: Vec<_> = streams
        .iter()
        .map(|(&id, b)| {
            let maximum = if matches!(view, View::Probe) {
                b.network_maximum()
            } else {
                b.maximum
            };
            (id, b.reservation.min(maximum), maximum)
        })
        .collect();
    let minimum: u64 = rates.iter().map(|(_, min, _)| u64::from(*min)).sum();
    if minimum > u64::from(target) {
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
    let ceiling = total(streams).maximum;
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
