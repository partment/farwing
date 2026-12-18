//! Sample-accurate volume ramp with a stereo-linked peak limiter. Process
//! the current sample without queuing audio or allocating in the callback.
pub(super) struct Gain {
    volume: f32,
    target: f32,
    ramp: u32,
    remaining: u32,
    limit: f32,
    release: f32,
}

impl Gain {
    pub fn new(rate: u32) -> Self {
        Self {
            volume: 0.0,
            target: 0.0,
            ramp: rate.div_ceil(200), // 5 ms
            remaining: 0,
            limit: 1.0,
            release: 1.0 - (-20.0 / rate as f32).exp(), // 50 ms
        }
    }

    pub fn set(&mut self, target: f32, audible: bool) {
        if !audible {
            // A disconnected stream must not duck the next one.
            self.limit = 1.0;
            self.volume = 0.0;
            self.target = 0.0;
            self.remaining = 0;
        } else if target != self.target {
            self.target = target;
            self.remaining = self.ramp;
        }
    }

    pub fn apply(&mut self, pair: [f32; 2]) -> [f32; 2] {
        if self.remaining != 0 {
            self.volume += (self.target - self.volume) / self.remaining as f32;
            self.remaining -= 1;
        }
        let next = pair.map(|s| s * self.volume);
        let peak = next[0].abs().max(next[1].abs());
        // Attack on the first over-range sample and release slowly. Keep
        // unamplified, in-range samples bit-exact, even at full scale.
        let ceiling = if self.volume > 1.0 { 0.98 } else { 1.0 };
        self.limit += (1.0 - self.limit) * self.release;
        if peak * self.limit > ceiling {
            self.limit = ceiling / peak;
        }
        next.map(|s| (s * self.limit).clamp(-1.0, 1.0))
    }
}

#[test]
fn unity_and_limited_impulses_arrive_on_the_same_sample() {
    for rate in [8_000, 44_100, 48_000, 96_000, 384_000] {
        let mut gain = Gain::new(rate);
        for (volume, peak) in [(1.0, 1.0), (2.0, 0.98)] {
            gain.set(volume, true);
            for _ in 0..rate / 100 {
                assert_eq!(gain.apply([0.0; 2]), [0.0; 2]);
            }
            assert_eq!(gain.apply([1.0, -0.5]), [peak, -peak / 2.0]);
            assert_eq!(gain.apply([0.0; 2]), [0.0; 2]);
        }
    }
}

#[test]
fn gain_ramps_without_clipping_or_changing_the_stereo_balance() {
    for rate in [8_000, 44_100, 48_000, 96_000, 384_000] {
        let mut gain = Gain::new(rate);
        gain.set(1.0, true);
        for _ in 0..rate / 100 {
            gain.apply([0.8, -0.4]);
        }
        assert_eq!(gain.apply([0.8, -0.4]), [0.8, -0.4]);
        gain.set(2.0, true);
        for i in 0..rate / 10 {
            let sample = if i % 113 == 0 { 1.1 } else { 0.8 };
            let [l, r] = gain.apply([sample, -sample * 0.5]);
            assert!(l > 0.0 && l <= 0.981);
            assert_eq!(r, -l * 0.5);
        }
        gain.set(0.0, true);
        let mut previous = gain.apply([0.8, -0.4])[0];
        for _ in 0..rate / 100 {
            let sample = gain.apply([0.8, -0.4])[0];
            assert!((sample - previous).abs() < 0.4);
            previous = sample;
        }
        assert_eq!(previous, 0.0);
        gain.set(2.0, true);
        for _ in 0..rate / 100 {
            gain.apply([0.9, 0.2]);
        }
        gain.set(0.0, false);
        assert_eq!(gain.apply([1.0; 2]), [0.0; 2]);
    }
}

#[test]
fn amplified_tone_keeps_headroom_through_mute_and_resume() {
    let mut gain = Gain::new(48_000);
    let mut clipped = 0;
    let mut peak = 0.0_f32;
    for n in 0..48_000 {
        let sample = 0.8 * (std::f32::consts::TAU * n as f32 / 48.0).sin();
        let volume = if (12_000..24_000).contains(&n) {
            0.0
        } else {
            2.0
        };
        clipped += usize::from((sample * volume).abs() > 1.0);
        gain.set(volume, true);
        let played = gain.apply([sample, -sample * 0.5])[0];
        peak = peak.max(played.abs());
        if (13_000..24_000).contains(&n) {
            assert_eq!(played, 0.0);
        }
    }
    eprintln!("hard-clipped samples={clipped}, limited peak={peak}");
    assert!(clipped > 19_000 && (0.97..0.981).contains(&peak));
}
