//! Short-term delivery limits. Keep them separate from the path estimate so an
//! isolated radio outage cannot permanently reset the encoder or quality tier.

#[derive(Default)]
pub struct Delivery {
    last: Option<i64>,
    run: u16,
    burst_until: i64,
    pub longest_run: u16,
    pub reordered: u64,
    pub last_feedback: Option<i64>,
    sample: Sample,
    bursts: Bursts,
    fast: ArrivalWindow,
    limited_at: Option<i64>,
    clean_since: Option<i64>,
    disturbed_until: i64,
    pub last_loss: Option<i64>,
    pub proven: Option<(i64, u32)>,
    previous_rate: u32,
    packed_rate: Option<u32>,
    // Extra transit time on long routes, not additional time between reports.
    pub(super) feedback_slack_us: i64,
    rebased: Option<i64>,
    pub(super) full_queue: Option<(i64, u32)>,
    slow: u8,
    cap: Option<u32>,
    saturated: Option<(i64, u32)>,
}

#[derive(Default)]
struct Sample {
    first_send: Option<i64>,
    first_arrival: Option<i64>,
    last_arrival: i64,
    longest_gap: i64,
    last_send: i64,
    send_gap: i64,
    received: u64,
    sent: u64,
    burst_rate: u32,
}

// The fastest run of packets the link just carried. A quiet desktop delivers
// few bytes on any link, and Wi-Fi jitter stretches some runs but not all.
// A bottleneck stretches every one of them.
#[derive(Default)]
struct Bursts {
    last: Option<(i64, i64)>,
    bytes: u64,
    span: i64,
}

impl Bursts {
    const BYTES: u64 = 4_800;

    /// 'base' is the transit time of an empty link. A packet belongs to the run
    /// if it was sent right after the last one, or while the last one was still
    /// waiting in the link: a full queue passes only a few of each picture.
    fn observe(&mut self, sent: i64, arrival: i64, bytes: u64, base: Option<i64>) -> u32 {
        let last = self.last.replace((sent, arrival));
        let Some((_, at)) = last.filter(|(s, at)| {
            arrival >= *at
                && (sent - s < 10_000 || base.is_some_and(|base| at - sent > base + 1_000))
        }) else {
            (self.bytes, self.span) = (0, 0);
            return 0;
        };
        self.bytes += bytes;
        self.span += arrival - at;
        if self.bytes < Self::BYTES {
            return 0;
        }
        let rate = self.bytes * 8_000_000 / self.span.max(1) as u64;
        (self.bytes, self.span) = (0, 0);
        rate.min(u64::from(u32::MAX)) as u32
    }
}

/// Link speed shown by a sample sent at 'sent_rate'. The delivery rate is only
/// a limit if the sample filled the budget; otherwise ask how fast its bursts
/// arrived. No burst means no evidence.
fn link_rate(delivered: u32, sent_rate: u64, budget: u32, burst: u32) -> u32 {
    if sent_rate >= u64::from(budget) / 4 * 3 {
        delivered
    } else if burst > 0 {
        delivered.max(burst)
    } else {
        u32::MAX
    }
}

// Measure on the receiver's clock, not the interval between feedback messages.
// A growing *minimum* transit time in two adjacent windows, plus stretching
// inside the second window, distinguishes a building queue from a single
// delayed packet, ACK compression or a step in the peers' clock offset.
#[derive(Default)]
struct ArrivalWindow {
    first: Option<(i64, i64)>,
    min_transit: i64,
    previous_min: Option<i64>,
    base: Option<(i64, i64)>,
    queue_us: i64,
    plateau: Option<(i64, i64)>,
    bytes: u64,
    burst_rate: u32,
    // The bursts behind the current 'queue_us'.
    recent_burst: u32,
}

// A receiver-clock sample. 'start' is on the sender clock so a feedback
// batch covering an old rate cannot authorize several increases at once.
struct Arrival {
    start: i64,
    rate: u32,
    sent_rate: u64,
    burst_rate: u32,
    delay: i64,
    collapse: bool,
    growing: bool,
}

impl ArrivalWindow {
    fn observe(&mut self, sent: i64, arrival: i64, bytes: u64, burst: u32) -> Option<Arrival> {
        self.burst_rate = self.burst_rate.max(burst);
        let transit = arrival - sent;
        let Some((start, received)) = self.first else {
            self.first = Some((sent, arrival));
            self.min_transit = transit;
            return None;
        };
        self.bytes = self.bytes.saturating_add(bytes);
        self.min_transit = self.min_transit.min(transit);
        let span = arrival - received;
        if span < 50_000 {
            return None;
        }
        let elapsed = sent - start;
        let delivered = std::mem::take(&mut self.bytes);
        let burst_rate = std::mem::take(&mut self.burst_rate);
        self.recent_burst = burst_rate;
        let growth = self.previous_min.map_or(0, |min| self.min_transit - min);
        // The clocks need not agree. Subtract a recent lower envelope,
        // and rebase if a new constant propagation delay settles for 500 ms.
        let base = self.base.get_or_insert((arrival, self.min_transit));
        if self.min_transit < base.1 || arrival - base.0 > 6_000_000 || span > 150_000 {
            *base = (arrival, self.min_transit);
        }
        let plateau = self.plateau.get_or_insert((arrival, self.min_transit));
        if self.min_transit.abs_diff(plateau.1) > 5000 {
            *plateau = (arrival, self.min_transit);
        } else if arrival - plateau.0 > 500_000 {
            *base = (arrival, self.min_transit);
        }
        self.queue_us = self.min_transit - base.1;
        self.previous_min = (span <= 150_000).then_some(self.min_transit);
        self.first = Some((sent, arrival));
        self.min_transit = transit;
        if span > 150_000 || delivered < 4000 || elapsed <= 0 {
            return None;
        }
        // A scene cut can fill one pacer burst. For an early reduction
        // require both rising minima and sustained delivery below half
        // of the sending speed, with at least 75 ms of excess transit.
        let delay = transit - base.1;
        let growing = self.queue_us >= 15_000 && growth >= 4000 && span - elapsed >= 4000;
        let collapse = growing && span >= 2 * elapsed && delay >= 75000;
        let rate =
            (delivered.saturating_mul(8_000_000) / span as u64).min(u64::from(u32::MAX)) as u32;
        Some(Arrival {
            start,
            rate,
            sent_rate: delivered.saturating_mul(8_000_000) / elapsed as u64,
            burst_rate,
            delay,
            collapse,
            growing,
        })
    }
}

impl Delivery {
    pub fn burst(&self, now: i64) -> bool {
        now < self.burst_until
    }

    pub fn clean(&self, now: i64) -> bool {
        self.clean_since
            .is_some_and(|start| now - start >= 1_000_000)
            && self.last_feedback.is_some_and(|at| now - at < 250_000)
    }

    pub fn disturbed(&self, now: i64) -> bool {
        now < self.disturbed_until
    }

    pub fn queue_ms(&self) -> i64 {
        self.fast.queue_us / 1000
    }

    pub fn surplus_rate(&self, now: i64, nominal: u32, rate: u32) -> u32 {
        let Some((at, delivered)) = self.saturated else {
            return rate;
        };
        // A burst of real loss can also fill a *shallow* queue before the
        // delay detector sees it. Hold the measured delivery rate, then
        // reopen only the discretionary part of the budget.
        let elapsed = now - at;
        if elapsed >= 2_000_000 {
            return rate;
        }
        let fraction = 98 + (elapsed.saturating_sub(500_000).max(0) / 250_000) as u32 * 5;
        let allowed = (delivered / 100).saturating_mul(fraction);
        rate.min(allowed.max(nominal))
    }

    pub fn rate(&self, target: u32) -> u32 {
        self.cap.map_or(target, |cap| cap.min(target))
    }

    pub fn observe(
        &mut self,
        seq: i64,
        sent: i64,
        arrival: Option<i64>,
        bytes: u64,
        now: i64,
        target: u32,
    ) {
        if let Some(last) = self.last {
            if seq <= last {
                self.reordered += u64::from(arrival.is_some());
                return;
            }
            if seq != last + 1 {
                self.run = 0;
            }
        }
        self.last = Some(seq);
        if self.last_feedback.is_some_and(|at| now - at >= 250_000) {
            self.clean_since = None;
            self.previous_rate = 0;
            self.packed_rate = None;
            self.full_queue = None;
            self.fast = ArrivalWindow::default();
            self.bursts = Bursts::default();
        }
        self.last_feedback = Some(now);
        // A single delay spike may warrant smoothing a burst of decodes,
        // but is not evidence of a sustained bandwidth drop.
        if arrival.is_none_or(|at| {
            self.fast.first.is_some() && at - sent - self.fast.min_transit >= 12_000
        }) {
            self.clean_since = None;
            self.disturbed_until = now + 1_000_000;
        } else {
            self.clean_since.get_or_insert(now);
        }
        if arrival.is_none() {
            self.last_loss = Some(now);
            self.run = self.run.saturating_add(1);
            self.longest_run = self.longest_run.max(self.run);
            if self.run >= 3 {
                self.burst_until = now + 400_000;
            }
        } else {
            self.run = 0;
        }
        if let Some(at) = arrival {
            let burst = self
                .bursts
                .observe(sent, at, bytes, self.fast.base.map(|(_, base)| base));
            self.sample.burst_rate = self.sample.burst_rate.max(burst);
            if let Some(a) = self.fast.observe(sent, at, bytes, burst) {
                self.adjust(a, now, target);
            }
        }
        let sample = &mut self.sample;
        let elapsed = sent - *sample.first_send.get_or_insert(sent);
        if sample.sent != 0 {
            sample.send_gap = sample.send_gap.max(sent - sample.last_send);
        }
        sample.last_send = sent;
        sample.sent += bytes;
        if let Some(at) = arrival {
            if sample.first_arrival.is_some() {
                sample.longest_gap = sample.longest_gap.max(at - sample.last_arrival);
            }
            sample.first_arrival.get_or_insert(at);
            sample.last_arrival = sample.last_arrival.max(at);
            sample.received += bytes;
        }
        if elapsed < 150_000 {
            return;
        }
        let sample = std::mem::take(sample);
        let span = sample.last_arrival - sample.first_arrival.unwrap_or(sample.last_arrival);
        // Compare elapsed times on each clock, never their absolute offsets.
        // Silence, a constant high RTT and feedback batching are not congestion.
        let busy = elapsed <= 400_000 && sample.sent >= 6000;
        let falling_behind = span > elapsed + 40_000 && span * 4 > elapsed * 5;
        let losing = sample.received * 4 < sample.sent * 3;
        let delivered = (sample.received * 8_000_000 / span.max(elapsed) as u64)
            .min(u64::from(u32::MAX)) as u32;
        let missing = sample.sent.saturating_sub(sample.received);
        // A few losses in an application-limited desktop sample say nothing
        // about link speed. Do not turn an idle rate into a scene-cut limit.
        let near_capacity =
            busy && sample.sent * 8_000_000 >= u64::from(target) * elapsed as u64 / 4 * 3;
        let sent_rate = sample.sent * 8_000_000 / elapsed.max(1) as u64;
        let budget = self.rate(target);
        let link = |burst| link_rate(delivered, sent_rate, budget, burst);
        // Two complete receiver windows are needed to remember a useful
        // probe rate. This is never a grant to the video encoder.
        let measured = if busy
            && !falling_behind
            && self.fast.queue_us < 12_000
            && missing * 10 <= sample.sent
        {
            delivered.min(target)
        } else {
            0
        };
        let sustained = measured.min(self.previous_rate);
        self.previous_rate = measured;
        if sustained >= 500_000
            && self
                .proven
                .is_none_or(|(when, rate)| now - when > 5_000_000 || sustained >= rate)
        {
            self.proven = Some((now, sustained));
        }
        // A full FIFO can stop growing, so a constant transit time alone
        // cannot tell us whether it drained. Require two loaded, lossy
        // windows delivering the same rate with no idle gap longer than
        // two 1200-byte packet times (allow one 250 us TWCC tick).
        // If sender gaps survive, loss alone is not evidence of a full queue.
        let previous = self.packed_rate.take();
        if busy
            && !losing
            && missing >= 3000
            && missing * 100 >= sample.sent
            && (near_capacity || self.fast.queue_us >= 5_000)
        {
            self.saturated = Some((now, delivered));
            if near_capacity
                && now - sent < 250_000 + self.feedback_slack_us
                && self.rebased.is_none_or(|at| sent > at)
                && missing * 100 >= sample.sent * 2
                && sample.received >= 36_000
                && span.abs_diff(elapsed) <= elapsed as u64 / 10
                && sample.send_gap >= sample.longest_gap + 1_000
                && sample.longest_gap <= 8_000
                && (sample.longest_gap - 250).max(0) as u64 * u64::from(delivered)
                    <= 2 * 1200 * 8_000_000
            {
                if previous.is_some_and(|rate| rate.abs_diff(delivered) <= delivered / 15) {
                    // Correct for the actual load, not an assumed encoder utilization.
                    let sustainable = u64::from(target) * sample.received / sample.sent;
                    // Leave 3% for the queue to drain. The controller caps each step at 15%.
                    // Do not stack corrections from a batch of pre-backoff sends.
                    if self.feedback_slack_us > 50_000 {
                        self.rebased = Some(now);
                    }
                    self.full_queue = Some((now, (sustainable * 97 / 100) as u32));
                } else {
                    self.packed_rate = Some(delivered);
                }
            }
        }
        // A smaller drop in capacity can overflow a short queue before
        // arrival times stretch 2:1. Require significant loss *and* a
        // persistent queue, never an isolated Wi-Fi loss or delay spike.
        if busy
            && self.limited_at.is_none()
            && missing * 100 >= sample.sent * 15
            && self.fast.queue_us >= 12_000
        {
            // The sample may begin before the link slowed down. Use the bursts
            // that saw this queue, not the fastest one.
            let burst = match self.fast.recent_burst {
                0 => sample.burst_rate,
                rate => rate,
            };
            let limit = (link(burst) / 100 * 92).max(120_000);
            if limit < target {
                self.cap = Some(limit);
                self.limited_at = Some(now);
            }
        }
        if busy && (falling_behind || losing) {
            self.slow = self.slow.saturating_add(1);
            if self.slow >= 2 {
                // If two long samples confirm overload and a quarter of
                // the packets are missing, leave drain room just once.
                let link = link(sample.burst_rate);
                let limit = if losing && self.limited_at.is_some() && self.slow == 2 {
                    (self.rate(target) / 8 * 7).min(link)
                } else {
                    link
                }
                .max(120_000);
                if limit < target {
                    self.cap = Some(if self.limited_at.is_some() {
                        self.rate(limit)
                    } else {
                        limit
                    });
                }
            }
        } else {
            self.slow = 0;
            // Sparse desktops can stop producing useful short samples.
            // Fall back to the original long-window recovery in that case.
            if let Some(cap) = self.cap
                && self.limited_at.is_none_or(|at| {
                    now - at >= 500_000 + self.feedback_slack_us || elapsed > 400_000
                })
            {
                let next = cap.saturating_add((cap / 3).max(80_000));
                self.cap = (next < target && elapsed <= 400_000).then_some(next);
                self.limited_at = None;
            }
        }
    }

    fn adjust(&mut self, window: Arrival, now: i64, target: u32) {
        let cap = self.rate(target);
        let next = if window.collapse || (self.limited_at.is_some() && window.growing) {
            // Keep a small margin while the bottleneck queue is growing.
            let link = link_rate(window.rate, window.sent_rate, cap, window.burst_rate);
            (link / 100 * 96).max(120_000).min(cap)
        } else if self.limited_at.is_none_or(|at| window.start < at) {
            return;
        } else if window.delay < 12_000 {
            // A whole fresh, drained window can restore the old estimate
            // without waiting for another 150 ms slow-path sample.
            cap.saturating_add(cap / 2)
        } else if window.delay < 25_000 {
            window.rate.clamp(cap, cap.saturating_add(cap / 4))
        } else {
            cap
        };
        self.cap = (next < target).then_some(next);
        self.limited_at = self.cap.map(|_| now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_path_waits_for_fresh_sends_before_reopening_a_short_cap() {
        let mut d = Delivery {
            limited_at: Some(1_000_000),
            cap: Some(2_000_000),
            feedback_slack_us: 520_000,
            ..Default::default()
        };
        for seq in 0..=150 {
            let sent = 800_000 + seq * 1000;
            d.observe(
                seq,
                sent,
                Some(sent + 310_000),
                1000,
                sent + 620_000,
                10_000_000,
            );
        }
        assert_eq!(d.rate(10_000_000), 2_000_000);
        for seq in 151..=370 {
            let sent = 800_000 + seq * 1000;
            d.observe(
                seq,
                sent,
                Some(sent + 310_000),
                1000,
                sent + 620_000,
                10_000_000,
            );
        }
        assert!(d.rate(10_000_000) > 2_000_000);
    }

    /// A desktop sending 'packets' every 16.6 ms through a queue of 'room'
    /// bytes. 'link' gives the speed at a time, or None if packets are
    /// lost. Returns the limit after each packet, with its send time.
    fn desktop(
        target: u32,
        packets: i64,
        room: i64,
        end: i64,
        link: impl Fn(i64) -> Option<i64>,
    ) -> Vec<(i64, u32)> {
        let (mut d, mut free, mut now) = (Delivery::default(), 0, 0);
        let mut limits = Vec::new();
        for seq in 0..end / 16_600 * packets {
            let sent = seq / packets * 16_600 + seq % packets * 100;
            let arrival = link(sent).and_then(|speed| {
                let start = free.max(sent);
                ((start - sent) * speed / 8_000_000 <= room).then(|| {
                    free = start + 1200 * 8_000_000 / speed;
                    free + 5_000
                })
            });
            now = now.max((arrival.unwrap_or(sent) + 5_000) / 50_000 * 50_000 + 50_000);
            d.observe(seq, sent, arrival, 1200, now, target);
            limits.push((sent, d.rate(target)));
        }
        limits
    }

    #[test]
    fn an_outage_on_a_quiet_desktop_is_not_a_slow_link() {
        let target = 50_000_000;
        for packets in [2, 3, 8] {
            for offset in (0..160_000).step_by(10_000) {
                for length in [150_000, 300_000, 450_000] {
                    let start = 1_000_000 + offset;
                    let limits = desktop(target, packets, 400_000, 3_000_000, |at| {
                        (!(start..start + length).contains(&at)).then_some(100_000_000)
                    });
                    assert!(
                        limits.iter().all(|(_, rate)| *rate == target),
                        "packets={packets} offset={offset} length={length}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_quiet_desktop_still_finds_a_link_that_really_slowed_down() {
        let target = 50_000_000;
        // A shallow queue overflows inside the sample that began on the fast
        // link, and then passes only a few packets of each picture.
        for (packets, speed) in [(8, 2_000_000), (3, 1_000_000), (2, 700_000)] {
            for room in [12_000, 24_000, 200_000] {
                for offset in (0..160_000).step_by(10_000) {
                    let drop = 1_000_000 + offset;
                    let limits = desktop(target, packets, room, 2_000_000, |at| {
                        Some(if at < drop { 100_000_000 } else { speed })
                    });
                    // Sparse pictures need a second long sample.
                    let wait = if packets == 8 { 280_000 } else { 400_000 };
                    let settled = limits.iter().find(|(at, _)| *at >= drop + wait);
                    let rate = i64::from(settled.unwrap().1);
                    assert!(
                        (speed / 2..=speed * 3 / 2).contains(&rate),
                        "packets={packets} room={room} offset={offset} rate={rate}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_full_queue_erases_sender_gaps_but_random_loss_does_not() {
        for (packed, stale) in [(false, false), (true, true), (true, false)] {
            let mut d = Delivery::default();
            let mut arrival = 0;
            // Groups of ten every 10 ms. Every twentieth packet is lost.
            // Only the saturated path serializes the remaining packets without gaps.
            for seq in 0..=329 {
                let sent = seq / 10 * 10_000 + seq % 10 * 100;
                let received = if seq % 20 == 9 {
                    None
                } else {
                    arrival += 1_050;
                    Some(if packed {
                        arrival + 10_000
                    } else {
                        sent + 10_000
                    })
                };
                d.observe(
                    seq,
                    sent,
                    received,
                    1000,
                    sent + if stale { 300_000 } else { 25_000 },
                    8_000_000,
                );
                // First sample ends at seq 150. The next starts at 151
                // (150.1 ms) and reaches 150 ms of its own at seq 301.
                if seq < 301 {
                    assert!(d.full_queue.is_none());
                }
            }
            if packed && !stale {
                let (when, amount) = d.full_queue.unwrap();
                assert_eq!(when, 325_100);
                assert_eq!(amount, (8_000_000_u64 * 144 / 151 * 97 / 100) as u32);
            } else {
                assert!(d.full_queue.is_none());
            }
        }
    }

    #[test]
    fn six_missing_across_feedback_batches_do_not_change_path_capacity() {
        let mut d = Delivery::default();
        for seq in 0..=9 {
            d.observe(
                seq,
                seq * 1000,
                (!(2..8).contains(&seq)).then_some(seq * 1000),
                1000,
                seq / 5 * 50_000,
                8_000_000,
            );
        }
        d.observe(4, 4000, Some(9000), 1000, 60_000, 8_000_000);
        assert_eq!((d.longest_run, d.reordered), (6, 1));
        assert!(d.burst(60_000));
        assert!(!d.burst(500_000));
        assert_eq!(d.rate(8_000_000), 8_000_000);
    }

    #[test]
    fn a_recovery_probe_requires_two_adjacent_delivery_windows() {
        let mut d = Delivery::default();
        for seq in 0..=301 {
            let at = seq * 1000;
            d.observe(seq, at, Some(at + 4000), 1000, at + 8000, 10_000_000);
            if seq < 301 {
                assert_eq!(d.proven, None);
            }
        }
        assert_eq!(d.proven, Some((309_000, 8_053_333)));
        assert_eq!(d.rate(2_000_000), 2_000_000);
    }

    #[test]
    fn shallow_queue_loss_limits_surplus_without_using_a_sparse_desktop_as_capacity() {
        let target = 80_000_000;
        let nominal = 12_000_000;
        for interval in [100_i64, 2_000] {
            let mut d = Delivery::default();
            for seq in 0..=150_000 / interval {
                let sent = seq * interval;
                let got = seq % 20 != 5;
                d.observe(
                    seq,
                    sent,
                    got.then_some(sent + 5_000),
                    1000,
                    sent + 10_000,
                    target,
                );
            }
            assert_eq!(d.rate(target), target);
            let limited = d.surplus_rate(170_000, nominal, target);
            if interval == 100 {
                assert!((74_000_000..75_000_000).contains(&limited));
                assert_eq!(d.surplus_rate(170_000, 78_000_000, target), 78_000_000);
            } else {
                assert_eq!(limited, target);
            }
            assert_eq!(d.surplus_rate(2_200_000, nominal, target), target);
        }
    }

    #[test]
    fn steady_routes_tolerate_jitter_and_scattered_or_clustered_loss() {
        for target in [2_000_000, 8_000_000, 20_000_000] {
            let interval = 8_000_000_000 / i64::from(target);
            for rtt in [5_000, 80_000, 300_000] {
                let mut d = Delivery::default();
                for seq in 0..1200 {
                    let sent = seq * interval;
                    let arrival = sent + rtt / 2 + seq % 7 * 750;
                    let lost = seq % 20 == 0 || (553..559).contains(&seq);
                    d.observe(
                        seq,
                        sent,
                        (!lost).then_some(arrival),
                        1000,
                        sent + rtt,
                        target,
                    );
                    assert_eq!(d.rate(target), target, "seq={seq}, rtt={rtt}");
                }
                assert_eq!(d.longest_run, 6);
            }
        }
    }
    #[test]
    fn a_lossless_scene_burst_must_not_cut_the_encoder_budget() {
        // 8 Mbps of 1000-byte packets on a 12 Mbps allocation. Over 120 ms
        // one-way delay grows by 60 ms and then drains. Slide the peak across
        // feedback and sampling boundaries: no frame should get a lower rate.
        for offset in (0..150).step_by(5) {
            let mut d = Delivery::default();
            let target = 12_000_000;
            for seq in 0..1600_i64 {
                let sent = seq * 1000;
                let distance = (seq - 420 - offset).abs();
                let delay = (120 - distance).max(0) * 500;
                let arrival = sent + 15_000 + delay;
                let feedback = (arrival + 49_999) / 50_000 * 50_000 + 15_000;
                d.observe(seq, sent, Some(arrival), 1000, feedback, target);
                assert_eq!(d.rate(target), target, "offset={offset} seq={seq}");
            }
        }
    }

    #[test]
    fn fast_limit_uses_forward_progress_not_feedback_batching_or_one_jitter_spike() {
        let target = 8_000_000;
        let mut d = Delivery::default();
        let mut arrival = 3_000_000;
        for seq in 0..=450 {
            arrival += if seq > 400 { 4000 } else { 1000 };
            let delayed = if seq == 150 { 42_000 } else { 0 };
            // The feedback path delivers several 50 ms reports together.
            d.observe(
                seq,
                seq * 1000,
                Some(arrival + delayed),
                1000,
                arrival / 200_000 * 200_000,
                target,
            );
            if seq <= 400 {
                assert_eq!(d.rate(target), target);
            }
        }
        // Only 50 ms of sending at the new capacity. The long window has
        // not even completed its first slow sample yet.
        assert!((1_900_000..=2_000_000).contains(&d.rate(target)));
    }

    #[test]
    fn recovery_requires_fresh_delivery_not_old_feedback_or_a_full_queue() {
        let mut d = Delivery::default();
        let sample = |start, delay| Arrival {
            start,
            rate: 3_000_000,
            sent_rate: 8_000_000,
            burst_rate: 0,
            delay,
            collapse: false,
            growing: false,
        };
        let target = 8_000_000;
        d.adjust(
            Arrival {
                collapse: true,
                growing: true,
                ..sample(0, 85_000)
            },
            200_000,
            target,
        );
        assert_eq!(d.rate(target), 2_880_000);
        d.adjust(sample(100_000, 0), 250_000, target);
        assert_eq!(d.rate(target), 2_880_000);
        d.adjust(sample(210_000, 35_000), 350_000, target);
        assert_eq!(d.rate(target), 2_880_000);
        d.adjust(sample(360_000, 12_000), 460_000, target);
        assert_eq!(d.rate(target), 3_000_000);
        for i in 0..3 {
            d.adjust(
                sample(470_000 + i * 100_000, 2_000),
                550_000 + i * 100_000,
                target,
            );
        }
        assert_eq!(d.rate(target), target);
    }

    #[test]
    fn wifi_queue_drains_while_the_desktop_keeps_sending() {
        // Isolate the short-term controller from GoogCC. Each run sends
        // 1000-byte packets for 8 s at the rate returned by Delivery.
        const TARGET: u32 = 8_000_000;
        let mut total = Vec::new();
        let mut losses = 0;
        let mut delays = Vec::new();
        let mut accepted = 0;
        for seed in 0..12 {
            let mut state = 91_356_884_u64 + seed;
            let mut random = || {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 32) as i64
            };
            let mut feedback = std::collections::VecDeque::new();
            let mut d = Delivery::default();
            let (mut seq, mut credit, mut available) = (0, 0, 0_i64);
            for ms in 0..8000 {
                let now = ms * 1000;
                while let Some(&(due, id, sent, received)) = feedback.front() {
                    if due > now {
                        break;
                    }
                    feedback.pop_front();
                    d.observe(id, sent, received, 1000, now, TARGET);
                }
                let kbps = if (1000..5000).contains(&ms) {
                    3000
                } else {
                    8000
                };
                credit += d.rate(TARGET);
                while credit >= 8_000_000 {
                    credit -= 8_000_000;
                    let queue = (available - now).max(0);
                    let full = queue * kbps / 8000 > 64_000;
                    if !full {
                        available = available.max(now) + 8_000_000 / kbps;
                    }
                    let lost = full || random() % 100 == 0;
                    // 15 ms each way, 0..4 ms jitter, feedback every 50 ms.
                    let arrival = available + 15_000 + random() % 4001;
                    let due = (arrival / 50_000 + 1) * 50_000 + 15_000;
                    feedback.push_back((due, seq, now, (!lost).then_some(arrival)));
                    seq += 1;
                    if (1000..5000).contains(&ms) {
                        total.push(queue);
                        losses += usize::from(lost);
                    }
                    // Also measure sustained operation after the first second.
                    if (2000..5000).contains(&ms) {
                        delays.push(queue);
                        accepted += usize::from(!lost);
                    }
                }
            }
            assert_eq!(d.rate(TARGET), TARGET);
        }
        let p95 = |samples: &mut [i64]| {
            samples.sort_unstable();
            samples[samples.len() * 95 / 100]
        };
        let full = p95(&mut total);
        let steady = p95(&mut delays);
        let loss = losses as f64 * 100.0 / total.len() as f64;
        let kbps = accepted * 8 / (12 * 3);
        eprintln!(
            "queue p95={full} us, loss={loss:.2}%, steady p95={steady} us, admitted={kbps} kbps"
        );
        assert!(loss < 5.0 && steady < 100_000 && kbps >= 2500);
    }

    #[test]
    fn replay_stable_rtt_capacity_step_and_recovery() {
        let mut d = Delivery::default();
        let target = 8_000_000;
        let mut arrival = 300_000;
        for seq in 0..2400 {
            arrival += if (302..604).contains(&seq) {
                4000
            } else {
                1000
            };
            d.observe(
                seq,
                seq * 1000,
                Some(arrival),
                1000,
                arrival + 150_000,
                target,
            );
            match seq {
                301 => assert_eq!(d.rate(target), target),
                603 => assert!((1_900_000..2_100_000).contains(&d.rate(target))),
                2399 => assert_eq!(d.rate(target), target),
                _ => {}
            }
        }
    }
}
