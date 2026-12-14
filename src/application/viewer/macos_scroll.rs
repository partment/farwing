//! 將 AppKit 的滾輪與觸控板事件換成 Windows 的 WHEEL_DELTA 單位。
use std::time::{Duration, Instant};
use winit::event::{MouseScrollDelta, TouchPhase};

#[derive(Default)]
pub(super) struct Scroll {
    last: Option<Instant>,
    speed: f64,
    remainder: [f64; 2],
}

impl Scroll {
    pub(super) fn translate(
        &mut self,
        delta: MouseScrollDelta,
        phase: TouchPhase,
        scale: f64,
        now: Instant,
    ) -> [i32; 2] {
        // AppKit 與 Windows 的水平正方向相反。垂直方向沿用使用者的捲動偏好。
        let position = match delta {
            MouseScrollDelta::LineDelta(x, y) => {
                *self = Self::default();
                // 非精確事件的行數已套用 macOS 加速，每次滾動只取方向。
                return [-x, y].map(|v| {
                    if v.is_finite() && v != 0.0 {
                        120 * v.signum() as i32
                    } else {
                        0
                    }
                });
            }
            MouseScrollDelta::PixelDelta(position) => position,
        };

        if phase == TouchPhase::Started || phase == TouchPhase::Cancelled {
            *self = Self::default();
        }
        if phase == TouchPhase::Cancelled || !scale.is_finite() || scale <= 0.0 {
            return [0, 0];
        }
        // winit 將 AppKit 的點轉成實體像素，還原時只用視窗倍率，與遠端解析度無關。
        let points = [-position.x / scale, position.y / scale];
        let distance = points[0].hypot(points[1]);
        if !distance.is_finite() || distance == 0.0 {
            return [0, 0];
        }
        let dt = self
            .last
            .map(|last| now.saturating_duration_since(last))
            .filter(|dt| *dt <= Duration::from_millis(150));
        if dt.is_none() {
            self.remainder = [0.0; 2];
        }
        // 慢滑時放大細微移動，快滑時平順降低倍率。用點／秒估速，避免
        // 事件頻率不同就得到不同的靈敏度。第一筆以 120 Hz 估計。
        let seconds = dt.map_or(1.0 / 120.0, |t| t.as_secs_f64().clamp(0.001, 0.05));
        let speed = distance / seconds;
        self.speed = if dt.is_some() {
            self.speed + (speed - self.speed) * (seconds / (0.024 + seconds))
        } else {
            speed
        };
        self.last = Some(now);
        let gain = 1.0 + 6.0 / (1.0 + self.speed / 240.0);
        std::array::from_fn(|axis| {
            if points[axis] == 0.0 {
                return 0;
            }
            let units = (points[axis] * gain).clamp(-960.0, 960.0) + self.remainder[axis];
            let whole = units.round();
            self.remainder[axis] = units - whole;
            whole as i32
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    fn pixels(x: f64, y: f64) -> MouseScrollDelta {
        MouseScrollDelta::PixelDelta(PhysicalPosition::new(x, y))
    }

    #[test]
    fn wheel_notches_ignore_appkit_acceleration_and_keep_direction() {
        let mut scroll = Scroll::default();
        let now = Instant::now();
        for lines in [0.1, 0.7, 1.0, 2.0, 9.5, 32.0] {
            for (x, y, expected) in [
                (0.0, lines, [0, 120]),
                (lines, -lines, [-120, -120]),
                (-lines, 0.0, [120, 0]),
            ] {
                assert_eq!(
                    scroll.translate(
                        MouseScrollDelta::LineDelta(x, y),
                        TouchPhase::Moved,
                        2.0,
                        now
                    ),
                    expected
                );
            }
        }
    }

    #[test]
    fn precise_scroll_is_independent_of_retina_and_event_rate() {
        let travel = |speed: f64, hz: u32, scale: f64| {
            let mut scroll = Scroll::default();
            let start = Instant::now();
            let delta = pixels(0.0, speed * scale / f64::from(hz));
            (0..hz)
                .map(|i| {
                    let at = start + Duration::from_secs_f64(f64::from(i) / f64::from(hz));
                    scroll.translate(delta, TouchPhase::Moved, scale, at)[1]
                })
                .sum::<i32>()
        };
        for speed in [60.0, 120.0, 480.0, 1200.0, 2400.0] {
            let reference = travel(speed, 120, 1.0);
            assert_eq!(reference, travel(speed, 120, 2.0));
            assert_eq!(reference, -travel(-speed, 120, 2.0));
            for hz in [60, 90, 240] {
                assert!((travel(speed, hz, 2.0) - reference).abs() < reference / 20);
            }
        }
        // 原本 Retina 每點固定送 4 單位。
        assert!(travel(120.0, 120, 2.0) > 480);
        assert!(travel(1200.0, 120, 2.0) < 4800);
        assert!(travel(2400.0, 120, 2.0) > travel(1200.0, 120, 2.0));
    }

    #[test]
    fn precise_scroll_preserves_tiny_diagonal_motion_and_resets_between_gestures() {
        let mut scroll = Scroll::default();
        let start = Instant::now();
        let step = pixels(0.04, -0.08);
        let mut total = [0, 0];
        for i in 0..100 {
            let motion = scroll.translate(
                step,
                TouchPhase::Moved,
                2.0,
                start + Duration::from_millis(i * 8),
            );
            for axis in 0..2 {
                total[axis] += motion[axis];
            }
        }
        assert!(total[0] < 0 && (total[1] - 2 * total[0]).abs() <= 1);
        assert_eq!(
            scroll.translate(step, TouchPhase::Started, 2.0, start),
            [0, 0]
        );
        assert_eq!(
            scroll.translate(step, TouchPhase::Cancelled, 2.0, start),
            [0, 0]
        );
        assert_eq!(
            scroll.translate(pixels(0.0, 2.0), TouchPhase::Moved, 2.0, start),
            [0, 5]
        );
    }
}
