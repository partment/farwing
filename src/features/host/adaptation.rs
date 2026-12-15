//! Per-stream scheduling policies. None of these raise the negotiated caps.
use std::time::{Duration, Instant};
use webrtc::rtcp::playout::Workload;

pub(super) struct Cadence {
    active: Instant,
    input: u64,
}

impl Cadence {
    pub fn new(now: Instant) -> Self {
        Self {
            active: now,
            input: 0,
        }
    }

    pub fn active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.active) < Duration::from_millis(900)
    }
    /// Suppress redundant work only. The capture source keeps listening at
    /// full speed so a new desktop event never waits for an idle timer.
    pub fn allow(
        &mut self,
        now: Instant,
        last: Option<Instant>,
        input: u64,
        changed: bool,
        force: bool,
        fps: u32,
    ) -> bool {
        let wake = self.input != input;
        if changed || wake || force || last.is_none() {
            self.input = input;
            self.active = now;
            return true;
        }
        let hz = if self.active(now) { 30 } else { 4 };
        let period = Duration::from_secs_f64(1.0 / f64::from(fps.clamp(1, hz)));
        last.is_none_or(|at| now.saturating_duration_since(at) >= period)
    }
}

#[derive(Default)]
pub(super) struct ReceiverLimit {
    last: Option<Instant>,
    over: u8,
    clear: u8,
    cap: Option<u32>,
}

impl ReceiverLimit {
    pub fn observe(&mut self, now: Instant, sent_fps: u32, load: Workload) {
        if let Some(last) = self.last {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < Duration::from_millis(160) {
                return;
            }
            if elapsed >= Duration::from_secs(2) {
                *self = Self::default();
            }
        }
        self.last = Some(now);
        let fps = sent_fps.clamp(1, 144);
        let busy = load.queued >= 3
            || load.dropped >= 2
            || u32::from(load.decode_ms) * fps > 1150
            || u32::from(load.render_queue_ms) * fps > 2000;
        if busy {
            self.clear = 0;
            self.over += 1;
            if self.over == 3 {
                self.over = 0;
                self.cap = Some((fps * 4 / 5).max(12));
            }
        } else {
            self.over = 0;
            self.clear = self.clear.saturating_add(1);
            if self.clear >= 4
                && let Some(cap) = self.cap
            {
                self.clear = 0;
                let next = cap + (cap / 5).max(4);
                self.cap = (next < 144).then_some(next);
            }
        }
    }

    pub fn limit(&self, now: Instant, requested: u32) -> u32 {
        if self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2))
        {
            requested.min(self.cap.unwrap_or(requested))
        } else {
            requested
        }
    }
}

/// Keep a single outstanding network refresh. A local format/console switch
/// bypasses this gate. Charge only a fully transmitted recovery picture.
#[derive(Default)]
pub(super) struct Recovery {
    pending: bool,
    issued: Option<Instant>,
    next: Option<Instant>,
}

impl Recovery {
    pub fn request(&mut self, now: Instant) -> bool {
        if let Some(at) = self.issued {
            // A PLI and FIR can describe the same loss. Latch a later
            // request until this frame finishes or the encoder times out.
            if now.saturating_duration_since(at) < Duration::from_millis(100) {
                return false;
            }
            self.next = Some(at + Duration::from_secs(1));
        }
        self.pending = true;
        self.poll(now)
    }

    pub fn poll(&mut self, now: Instant) -> bool {
        if !self.pending || self.next.is_some_and(|at| now < at) {
            return false;
        }
        self.pending = false;
        self.issued = Some(now);
        true
    }

    pub fn sent(&mut self, now: Instant, bytes: usize, bps: u32, rtt: Duration) {
        self.pending = false;
        let Some(start) = self.issued.take() else {
            return;
        };
        // Recover no faster than the measured wire cost at a third of the
        // current media share. A bad estimate can delay a repeat by at most
        // 750 ms from issue, including time already spent sending the frame.
        let cost = Duration::from_secs_f64((bytes as f64 * 24.0 / f64::from(bps.max(1))).min(0.75));
        let period = cost
            .max(rtt.saturating_mul(2))
            .clamp(Duration::from_millis(200), Duration::from_millis(750));
        self.next = Some((start + period).max(now + Duration::from_millis(60)));
    }
}

/// Preserve socket headroom for input, audio and repair. The observed buffer
/// is capacity, not free space. Never use it to raise the controller's rate.
pub(super) fn burst_limit(burst: f64, capacity: u64, queued: u64) -> f64 {
    if capacity == 0 {
        return burst;
    }
    let share = if queued >= capacity / 2 { 8 } else { 4 };
    burst.min((capacity / share).max(1200) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_desktop_wakes_on_input_or_damage_without_waiting_for_keepalive() {
        let t = Instant::now();
        let mut c = Cadence::new(t);
        let idle = t + Duration::from_secs(2);
        let last = Some(idle - Duration::from_millis(100));
        assert!(!c.allow(idle, last, 0, false, false, 60));
        assert!(c.allow(idle, last, 1, false, false, 60));
        assert!(c.allow(idle, Some(idle), 1, true, false, 60));
        assert!(c.allow(idle, Some(idle), 1, false, true, 60));
        let mut sent = 0;
        let mut last = last;
        for step in 0..400 {
            let at = idle + Duration::from_millis(2000 + step * 10);
            if c.allow(at, last, 1, false, false, 60) {
                sent += 1;
                last = Some(at);
            }
        }
        assert_eq!(sent, 16);
    }

    #[test]
    fn pressure_must_persist_and_expires() {
        let t = Instant::now();
        let mut l = ReceiverLimit::default();
        let busy = Workload {
            queued: 3,
            ..Default::default()
        };
        for i in 0..=2 {
            let at = t + Duration::from_millis(i * 250);
            assert_eq!(l.limit(at, 60), 60);
            l.observe(at, 60, busy);
            l.observe(at, 60, busy);
        }
        assert_eq!(l.limit(t + Duration::from_millis(501), 60), 48);
        assert_eq!(l.limit(t + Duration::from_millis(501), 10), 10);
        for i in 3..=6 {
            l.observe(t + Duration::from_millis(i * 250), 48, Workload::default());
        }
        assert_eq!(l.limit(t + Duration::from_millis(1500), 60), 57);
        assert_eq!(l.limit(t + Duration::from_secs(4), 60), 60);
    }

    #[test]
    fn delayed_request_does_not_wait_forever_for_a_failed_encoder() {
        let mut r = Recovery::default();
        let t = Instant::now();
        assert!(r.request(t));
        assert!(!r.request(t + Duration::from_millis(200)));
        assert!(!r.poll(t + Duration::from_millis(999)));
        assert!(r.poll(t + Duration::from_secs(1)));
        r.sent(
            t + Duration::from_millis(1100),
            60000,
            12000000,
            Duration::from_millis(8),
        );
        assert!(!r.poll(t + Duration::from_secs(3)));
    }

    #[test]
    fn recovery_cost_merges_duplicates_and_bounds_wait() {
        let t = Instant::now();
        for (bps, expected) in [(8_000_000, 750), (80_000_000, 200)] {
            let mut r = Recovery::default();
            assert!(r.request(t));
            assert!(!r.request(t));
            r.sent(t, 500_000, bps, Duration::from_millis(10));
            assert!(!r.request(t + Duration::from_millis(100)));
            assert!(!r.poll(t + Duration::from_millis(expected - 1)));
            assert!(r.poll(t + Duration::from_millis(expected)));
            assert!(!r.poll(t + Duration::from_secs(10)));
        }
    }

    #[test]
    fn socket_cap_can_only_reduce_bursts() {
        assert_eq!(burst_limit(50000., 0, 90000), 50000.);
        assert_eq!(burst_limit(50000., 65536, 90000), 8192.);
        assert_eq!(burst_limit(50000., 65536, 0), 16384.);
        assert_eq!(burst_limit(800., 65536, 0), 800.);
    }
}
