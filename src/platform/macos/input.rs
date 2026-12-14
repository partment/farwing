use super::capture::Console;
use anyhow::{Result, bail, ensure};
use std::collections::BTreeSet;
use std::time::Instant;
unsafe extern "C" {
    fn fw_pointer(x: *mut i32, y: *mut i32) -> bool;
    fn fw_keyboard(
        expected: i32,
        code: u16,
        down: bool,
        flags: u64,
        text: *const u16,
        length: usize,
    ) -> bool;
    fn fw_mouse(
        expected: i32,
        kind: u32,
        x: i32,
        y: i32,
        button: u32,
        flags: u64,
        clicks: i32,
    ) -> bool;
    fn fw_wheel(expected: i32, x: i32, y: i32, flags: u64) -> bool;
    fn fw_caps() -> bool;
    fn fw_front() -> u32;
}
#[derive(Clone, Copy)]
pub(crate) struct Touch {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub radius: f32,
}

/// Lock keys whose state a controller can ask to match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lock {
    Caps,
    Num,
    Scroll,
}
impl Lock {
    pub fn from_virtual_key(key: u16) -> Option<Self> {
        match key {
            0x14 => Some(Self::Caps),
            0x90 => Some(Self::Num),
            0x91 => Some(Self::Scroll),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Desktop {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// 合成器全局布局的外接矩形，包括没有名字的输出：合成器把绝对指针映射到
/// 它全部输出的外接矩形上（wlroots 的 output layout、Hyprland、niri、KWin 的
/// 工作区、Mutter 的 stage），少算一块屏落点就整体偏。
pub(crate) fn layout_bounds(layout: &crate::platform::CompositorLayout) -> Option<Desktop> {
    let mut outputs = layout
        .outputs
        .iter()
        .filter(|o| o.width > 0 && o.height > 0);
    let first = outputs.next()?;
    let span = |o: &crate::platform::CompositorOutput| {
        (
            i64::from(o.left),
            i64::from(o.top),
            i64::from(o.left) + i64::from(o.width),
            i64::from(o.top) + i64::from(o.height),
        )
    };
    let (mut left, mut top, mut right, mut bottom) = span(first);
    for output in outputs {
        let (l, t, r, b) = span(output);
        left = left.min(l);
        top = top.min(t);
        right = right.max(r);
        bottom = bottom.max(b);
    }
    Some(Desktop {
        left: i32::try_from(left).ok()?,
        top: i32::try_from(top).ok()?,
        width: u32::try_from(right - left).ok()?,
        height: u32::try_from(bottom - top).ok()?,
    })
}
fn delivered(ok: bool, expected: Console) -> Result<()> {
    use super::permissions::{Permission, Status};
    if ok {
        return Ok(());
    }
    ensure!(
        Console::current() == expected,
        "Mac 主控台已切換，正在等待新畫面"
    );
    ensure!(
        Permission::Accessibility.status() == Status::Allowed,
        "請在「隱私權與安全性 → 輔助使用」允許 OpenUUYC 操作 Mac"
    );
    bail!("macOS 無法建立鍵盤與滑鼠事件")
}
pub(crate) fn pointer() -> Result<(i32, i32)> {
    let (mut x, mut y) = (0, 0);
    ensure!(
        unsafe { fw_pointer(&mut x, &mut y) },
        "無法取得 Mac 游標位置"
    );
    Ok((x, y))
}
pub(crate) fn mission_control() -> Result<()> {
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-b", "com.apple.exposelauncher"])
        .status()?;
    ensure!(status.success(), "無法開啟指揮中心");
    Ok(())
}
pub(crate) fn system_monitor() -> Result<()> {
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-b", "com.apple.ActivityMonitor"])
        .status()?;
    ensure!(status.success(), "無法開啟活動監視器");
    Ok(())
}
pub(crate) fn lock_session() -> Result<()> {
    super::privacy::lock_screen()
}

// UU sends Windows virtual key values. CGEvent takes physical ANSI positions.
fn keycode(vk: u16) -> Option<u16> {
    use crate::protocol::keyboard::KeyboardKey;
    match KeyboardKey::from_windows_vk(4, vk)? {
        KeyboardKey::Mac(code) => Some(code),
        KeyboardKey::Windows(_) => None,
    }
}
fn modifier(code: u16) -> u64 {
    match code {
        56 | 60 => 1 << 17,
        59 | 62 => 1 << 18,
        58 | 61 => 1 << 19,
        54 | 55 => 1 << 20,
        _ => 0,
    }
}
// Windows sends 120 units per detent, including fractions from precision
// wheels. Quartz accepts whole points. Carry the sub-point part on each axis.
#[derive(Default)]
pub(crate) struct Wheel {
    x: ScrollAxis,
    y: ScrollAxis,
}

impl Wheel {
    pub fn points(&mut self, x: i32, y: i32, now: Instant) -> (i32, i32) {
        // Positive horizontal wheel motion is right on Windows, left in Quartz.
        (-self.x.points(x, now), self.y.points(y, now))
    }
}

#[derive(Default)]
struct ScrollAxis {
    last: Option<Instant>,
    direction: i32,
    recent: f64,
    fraction: f64,
}

impl ScrollAxis {
    fn points(&mut self, delta: i32, now: Instant) -> i32 {
        const NOTCH: f64 = 120.0;
        const SLOW: f64 = 48.0;
        const FAST: f64 = 12.0;
        const RECOVERY_SECONDS: f64 = 0.150;

        if delta == 0 {
            return 0;
        }
        if self.direction != delta.signum() {
            self.direction = delta.signum();
            self.fraction = 0.0;
            self.recent = 0.0;
        }
        // Give the first notch its full travel, then taper the distance per
        // notch during a burst. Refill by elapsed time, never by packet count.
        if let Some(last) = self.last.replace(now) {
            let elapsed = now.saturating_duration_since(last).as_secs_f64();
            self.recent = (self.recent - elapsed / RECOVERY_SECONDS).max(0.0);
        }
        // Bound malformed deltas before they can fling a whole document.
        let notches = (f64::from(delta.unsigned_abs()) / NOTCH).min(8.0);
        let slow = notches.min(1.0 - self.recent);
        self.recent += slow;
        let distance = self.fraction + notches * FAST + slow * (SLOW - FAST);
        let whole = distance.round();
        self.fraction = distance - whole;
        self.direction * whole as i32
    }
}

pub(crate) struct Injector {
    console: Console,
    modifiers: BTreeSet<u16>,
    buttons: u32,
    click: Option<(Instant, u32, i32, i32, i32)>,
}
impl Injector {
    pub fn open() -> Result<Self> {
        Ok(Self {
            console: Console::Away,
            modifiers: Default::default(),
            buttons: 0,
            click: None,
        })
    }
    pub fn set_console(&mut self, console: Console) {
        self.console = console;
        self.click = None;
    }
    pub fn label(&self) -> &'static str {
        "Quartz CGEvent"
    }
    pub fn has_absolute_pointer(&self) -> bool {
        true
    }
    pub fn has_touchscreen(&self) -> bool {
        false
    }
    pub fn pointer(&mut self) -> Result<(i32, i32)> {
        pointer()
    }
    pub fn foreground(&mut self) -> Option<u32> {
        Some(unsafe { fw_front() })
    }
    fn flags(&self) -> u64 {
        self.modifiers.iter().fold(0, |f, k| f | modifier(*k))
    }
    pub fn key(&mut self, key: u16, down: bool) -> Result<()> {
        let Some(code) = keycode(key) else {
            return Ok(());
        };
        let mut mods = self.modifiers.clone();
        if modifier(code) != 0 {
            if down {
                mods.insert(code);
            } else {
                mods.remove(&code);
            }
        }
        let flags = mods.iter().fold(0, |f, k| f | modifier(*k));
        delivered(
            unsafe { fw_keyboard(self.console as i32, code, down, flags, std::ptr::null(), 0) },
            self.console,
        )?;
        self.modifiers = mods;
        Ok(())
    }
    pub fn text(
        &mut self,
        text: &str,
        _: &BTreeSet<u16>,
        permitted: impl Fn() -> bool,
    ) -> Result<()> {
        for ch in text.chars() {
            ensure!(permitted(), "被控權限已撤銷");
            let mut buf = [0; 2];
            let utf16 = ch.encode_utf16(&mut buf);
            for down in [true, false] {
                delivered(
                    unsafe {
                        fw_keyboard(self.console as i32, 0, down, 0, utf16.as_ptr(), utf16.len())
                    },
                    self.console,
                )?;
            }
        }
        Ok(())
    }
    pub fn button(&mut self, button: u8, down: bool) -> Result<()> {
        let (id, start) = match button {
            1 => (0, 1),
            3 => (1, 3),
            2 => (2, 25),
            8 => (3, 25),
            9 => (4, 25),
            _ => bail!("未知滑鼠按鈕"),
        };
        let (x, y) = pointer()?;
        if down {
            let n = self
                .click
                .filter(|(at, b, a, c, _)| {
                    at.elapsed().as_millis() < 450
                        && *b == id
                        && a.abs_diff(x) < 4
                        && c.abs_diff(y) < 4
                })
                .map_or(1, |v| (v.4 + 1).min(3));
            self.click = Some((Instant::now(), id, x, y, n));
        }
        delivered(
            unsafe {
                fw_mouse(
                    self.console as i32,
                    start + u32::from(!down),
                    x,
                    y,
                    id,
                    self.flags(),
                    self.click.map_or(1, |v| v.4),
                )
            },
            self.console,
        )?;
        if down {
            self.buttons |= 1 << id;
        } else {
            self.buttons &= !(1 << id);
        }
        Ok(())
    }
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let (event, button) = match self.buttons.trailing_zeros() {
            32 => (5, 0),
            0 => (6, 0),
            1 => (7, 1),
            b => (27, b),
        };
        delivered(
            unsafe { fw_mouse(self.console as i32, event, x, y, button, self.flags(), 0) },
            self.console,
        )
    }
    pub fn move_by(&mut self, dx: i32, dy: i32) -> Result<()> {
        let (x, y) = pointer()?;
        self.move_to(x.saturating_add(dx), y.saturating_add(dy))
    }
    pub fn scroll(&mut self, x: i32, y: i32) -> Result<()> {
        if x == 0 && y == 0 {
            return Ok(());
        }
        delivered(
            unsafe { fw_wheel(self.console as i32, x, y, self.flags()) },
            self.console,
        )
    }
    pub fn toggled(&mut self, lock: Lock) -> Result<bool> {
        Ok(lock == Lock::Caps && unsafe { fw_caps() })
    }
    pub fn aim(&mut self, x: i32, y: i32, _: Desktop) -> Result<()> {
        self.move_to(x, y)
    }
    pub fn forget_aim(&mut self) {}
    pub fn touch(&mut self, _: u8, _: &[Touch], _: crate::platform::Rotation) -> Result<bool> {
        Ok(false)
    }
    pub fn release_touch(&mut self) -> Result<()> {
        Ok(())
    }
    pub fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wheel_preserves_fine_motion_and_both_axes() {
        let now = Instant::now();
        let mut wheel = Wheel::default();
        assert_eq!(wheel.points(30, -60, now), (-12, -24));
        assert_eq!(wheel.points(0, -60, now), (0, -24));
        assert_eq!(wheel.points(-120, 120, now), (48, 48));
        let mut fine = Wheel::default();
        let distance: i32 = (0..120).map(|_| fine.points(0, 1, now).1).sum();
        assert_eq!(distance, 48);
        assert_eq!(fine.points(0, 0, now), (0, 0));
    }

    #[test]
    fn wheel_tapers_fast_turns_without_delaying_or_replaying_motion() {
        use std::time::Duration;
        let start = Instant::now();
        let step = |ms| start + Duration::from_millis(ms);
        let mut wheel = Wheel::default();
        assert_eq!(wheel.points(0, 120, start), (0, 48));
        assert_eq!(wheel.points(0, 120, step(50)), (0, 24));
        assert_eq!(wheel.points(0, 120, step(150)), (0, 36));
        assert_eq!(wheel.points(0, 120, step(300)), (0, 48));
        assert_eq!(wheel.points(0, -120, step(301)), (0, -48));
        assert_eq!(wheel.points(0, 0, step(302)), (0, 0));
        // The same turn can arrive in one large message or many small ones.
        for units in [1, 8, 15, 30, 40, 60, 120, 240, 480] {
            let mut split = Wheel::default();
            let total: i32 = (0..480 / units)
                .map(|_| split.points(units, 0, start).0)
                .sum();
            assert_eq!(total, -84);
        }
        let mut extreme = Wheel::default();
        assert_eq!(extreme.points(i32::MIN, i32::MAX, start), (132, 132));
    }

    #[test]
    fn translates_common_keys() {
        assert_eq!(keycode(0x41), Some(0));
        assert_eq!(keycode(0x5b), Some(55));
        assert_eq!(keycode(0x25), Some(123));
        assert_eq!(keycode(0x7a), Some(103)); // F11, Show Desktop on macOS
        assert_eq!(keycode(0xffff), None);
        assert_eq!(modifier(54), modifier(55));
    }
}
