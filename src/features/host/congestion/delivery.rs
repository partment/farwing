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
    slow: u8,
    cap: Option<u32>,
}

#[derive(Default)]
struct Sample {
    first_send: Option<i64>,
    first_arrival: Option<i64>,
    last_arrival: i64,
    received: u64,
    sent: u64,
}

impl Delivery {
    pub fn burst(&self, now: i64) -> bool {
        now < self.burst_until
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
        self.last_feedback = Some(now);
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
        if arrival.is_none() {
            self.run = self.run.saturating_add(1);
            self.longest_run = self.longest_run.max(self.run);
            if self.run >= 3 {
                self.burst_until = now + 400_000;
            }
        } else {
            self.run = 0;
        }
        let sample = &mut self.sample;
        let elapsed = sent - *sample.first_send.get_or_insert(sent);
        sample.sent += bytes;
        if let Some(at) = arrival {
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
        if busy && (falling_behind || losing) {
            self.slow = self.slow.saturating_add(1);
            if self.slow >= 2 {
                let delivered = sample.received * 8_000_000 / span.max(elapsed) as u64;
                let limit = delivered.clamp(120_000, u64::from(u32::MAX)) as u32;
                if limit < target {
                    self.cap = Some(limit);
                }
            }
        } else {
            self.slow = 0;
            if let Some(cap) = self.cap {
                let next = cap.saturating_add((cap / 3).max(80_000));
                self.cap = (next < target && elapsed <= 400_000).then_some(next);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
