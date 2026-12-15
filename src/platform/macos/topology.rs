use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
#[derive(Debug)]
pub(crate) struct ModeTestRejected;
impl std::fmt::Display for ModeTestRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("顯示器拒絕這個解析度")
    }
}
impl std::error::Error for ModeTestRejected {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Dpi {
    pub current: u32,
    pub recommended: u32,
    pub supported: Vec<u32>,
}
/// Provider values used by the shared display protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum VirtualProvider {
    Uu,
    OpenUuyc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub identity: String,
    pub name: String,
    pub source: String,
    pub adapter: u64,
    pub adapter_path: String,
    pub target: u32,
    pub source_adapter: u64,
    pub source_id: u32,
    pub active: bool,
    pub available: bool,
    pub virtual_provider: Option<VirtualProvider>,
    pub modes: Vec<Mode>,
    pub preferred_mode: Option<(u32, u32)>,
    pub dpi: Option<Dpi>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedTarget {
    #[serde(default)]
    pub native_mode: Option<i32>,
    pub identity: String,
    pub source_group: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub rotation: i32,
    pub refresh_numerator: u32,
    pub refresh_denominator: u32,
    pub scan_line_ordering: i32,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedTopology {
    pub targets: Vec<SavedTarget>,
}

/// An active output as the capture sees it.
#[derive(Clone, Debug)]
pub(crate) struct Monitor {
    pub identity: String,
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub hz: Option<u32>,
    pub primary: bool,
}
pub(crate) fn identity(name: &str) -> String {
    format!("mac/{name}")
}
pub(crate) fn output_name(id: &str) -> &str {
    id.strip_prefix("mac/").unwrap_or(id)
}
pub(crate) struct Topology(Vec<crate::media::capture::Screen>);
impl Topology {
    pub fn query(_: bool) -> Result<Self> {
        Ok(Self(super::screens()?))
    }
    pub fn xwayland(&self) -> bool {
        false
    }
    pub fn monitors(&self) -> Vec<Monitor> {
        self.0
            .iter()
            .map(|s| Monitor {
                identity: identity(&s.device_name),
                name: s.device_name.clone(),
                left: s.left,
                top: s.top,
                width: s.width,
                height: s.height,
                hz: Some(s.fps),
                primary: s.primary,
            })
            .collect()
    }
    pub fn targets(&self) -> Result<Vec<Target>> {
        let mut targets = self.metadata()?;
        for target in &mut targets {
            target.modes = modes(&target.source)?;
        }
        Ok(targets)
    }
    pub fn metadata(&self) -> Result<Vec<Target>> {
        self.0
            .iter()
            .map(|s| {
                Ok(Target {
                    identity: identity(&s.device_name),
                    name: s.display_name.clone(),
                    source: s.device_name.clone(),
                    adapter: 0,
                    adapter_path: String::new(),
                    target: s.device_name.parse()?,
                    source_adapter: 0,
                    source_id: s.id as u32,
                    active: true,
                    available: true,
                    virtual_provider: None,
                    modes: Vec::new(),
                    preferred_mode: Some((s.width, s.height)),
                    dpi: None,
                })
            })
            .collect()
    }
    pub fn snapshot(&self) -> Result<SavedTopology> {
        Ok(SavedTopology {
            targets: self
                .0
                .iter()
                .map(|s| SavedTarget {
                    native_mode: s.device_name.parse().ok().and_then(current_mode),
                    identity: identity(&s.device_name),
                    source_group: s.device_name.clone(),
                    left: s.left,
                    top: s.top,
                    width: s.width,
                    height: s.height,
                    rotation: 0,
                    refresh_numerator: s.fps,
                    refresh_denominator: 1,
                    scan_line_ordering: 0,
                })
                .collect(),
        })
    }
}
impl SavedTopology {
    pub fn apply(&self) -> Result<Vec<String>> {
        let mut missing = Vec::new();
        let current = super::screens()?;
        for saved in &self.targets {
            if saved.source_group.starts_with("current/") {
                continue;
            }
            let Some(screen) = current
                .iter()
                .find(|s| s.identity.as_deref() == Some(&saved.identity))
            else {
                missing.push(saved.identity.clone());
                continue;
            };
            let display = screen.device_name.parse()?;
            let Some(mode) = saved.native_mode else {
                continue;
            };
            if current_mode(display) == Some(mode) {
                continue;
            }
            let Some(target) = native_modes(display)?.into_iter().find(|m| {
                m.mode == mode
                    && (m.width, m.height) == (saved.width, saved.height)
                    && (m.hz == 0 || m.hz == saved.refresh_numerator)
            }) else {
                missing.push(saved.identity.clone());
                continue;
            };
            apply_mode(display, target)?;
        }
        Ok(missing)
    }
}
impl Target {
    pub fn revalidate(&self) -> Result<Self> {
        Topology::query(true)?
            .metadata()?
            .into_iter()
            .find(|t| t.identity == self.identity)
            .context("顯示器已移除")
    }
    pub fn set_dpi(&self, _: u32, _: impl Fn() -> bool) -> Result<()> {
        bail!("請在 Mac 顯示器設定調整縮放比例")
    }
    pub fn set_resolution(&self, w: u32, h: u32, active: impl Fn() -> bool) -> Result<()> {
        ensure!(active(), "顯示操作已取消");
        let screen = self.revalidate()?;
        if screen.preferred_mode == Some((w, h)) {
            return Ok(());
        }
        let id = screen.target;
        let modes = native_modes(id)?;
        let mode = choose_mode(&modes, w, h).ok_or(ModeTestRejected)?;
        ensure!(active(), "顯示操作已取消");
        apply_mode(id, mode)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct NativeMode {
    width: u32,
    height: u32,
    hz: u32,
    scale: u32,
    mode: i32,
}
unsafe extern "C" {
    fn fw_display_current_mode(display: u32, value: *mut i32) -> bool;
    fn fw_display_modes(display: u32, out: *mut NativeMode, capacity: usize) -> i32;
    fn fw_display_set_mode(display: u32, mode: *const NativeMode) -> i32;
}
fn current_mode(display: u32) -> Option<i32> {
    let mut value = 0;
    unsafe { fw_display_current_mode(display, &mut value) }.then_some(value)
}

impl SavedTarget {
    pub(crate) fn prepare_mode(&mut self, width: u32, height: u32) -> Result<()> {
        ensure!(self.native_mode.is_some(), "無法記錄原先的顯示模式");
        let raw = native_modes(self.source_group.parse()?)?;
        let mode = choose_mode(&raw, width, height).ok_or(ModeTestRejected)?;
        self.native_mode = Some(mode.mode);
        self.refresh_numerator = mode.hz;
        Ok(())
    }
}

fn native_modes(display: u32) -> Result<Vec<NativeMode>> {
    let mut modes = vec![NativeMode::default(); 1024];
    let n = unsafe { fw_display_modes(display, modes.as_mut_ptr(), modes.len()) };
    ensure!(n >= 0 && n as usize <= modes.len(), "無法列出 Mac 顯示模式");
    modes.truncate(n as usize);
    Ok(modes)
}

impl NativeMode {
    fn offered(&self) -> bool {
        self.scale > 0 && self.width.min(self.height) >= 480 && self.width.max(self.height) <= 16384
    }
}

fn choose_mode(modes: &[NativeMode], width: u32, height: u32) -> Option<NativeMode> {
    modes
        .iter()
        .copied()
        .filter(|m| m.offered() && (m.width, m.height) == (width, height))
        // High pixel counts benefit from HiDPI. For 1080p prefer a readable
        // 1920-point desktop over a 960-point one. Preserve the fastest refresh.
        .max_by_key(|m| {
            (
                if width.max(height) >= 2560 {
                    m.scale >= 200
                } else {
                    m.scale == 100
                },
                m.hz,
            )
        })
}
fn apply_mode(display_id: u32, mode: NativeMode) -> Result<()> {
    let status = unsafe { fw_display_set_mode(display_id, &mode) };
    if status != 0 {
        tracing::warn!(status, mode = mode.mode, "macOS rejected display mode");
        return Err(ModeTestRejected.into());
    }
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if current_mode(display_id) == Some(mode.mode)
            && let Ok(screens) = super::screens()
            && screens.iter().any(|s| {
                s.device_name == display_id.to_string()
                    && (s.width, s.height, s.dpi_scale)
                        == (mode.width, mode.height, Some(mode.scale))
            })
        {
            tracing::info!(
                id = display_id,
                width = mode.width,
                height = mode.height,
                scale = mode.scale,
                hz = mode.hz,
                "Mac display mode confirmed"
            );
            return Ok(());
        }
        ensure!(Instant::now() < until, "macOS 未套用要求的解析度");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn usable_modes(raw: &[NativeMode]) -> Vec<Mode> {
    let mut modes = raw
        .iter()
        .filter(|m| m.offered())
        .map(|m| Mode {
            width: m.width,
            height: m.height,
            hz: m.hz,
        })
        .collect::<Vec<_>>();
    modes.sort_unstable_by_key(|m| (m.width, m.height, std::cmp::Reverse(m.hz)));
    modes.dedup_by_key(|m| (m.width, m.height));
    modes
}
pub(crate) fn modes(source: &str) -> Result<Vec<Mode>> {
    Ok(usable_modes(&native_modes(source.parse()?)?))
}

#[test]
fn resolution_choices_preserve_hidpi_and_remove_duplicate_refresh_rates() {
    let mode = |width, height, hz, scale| NativeMode {
        width,
        height,
        hz,
        scale,
        mode: 0,
    };
    let raw = [
        mode(3840, 2160, 60, 100),
        mode(1920, 1080, 60, 100),
        mode(2560, 1440, 60, 200),
        mode(3840, 2160, 60, 200),
        mode(1920, 1080, 60, 200),
        mode(3840, 2160, 120, 200),
    ];
    assert_eq!(usable_modes(&raw).len(), 3);
    let selected = choose_mode(&raw, 3840, 2160).unwrap();
    assert_eq!((selected.scale, selected.hz), (200, 120));
    assert_eq!(choose_mode(&raw, 1920, 1080).unwrap().scale, 100);
    assert!(choose_mode(&raw, 7680, 4320).is_none());
}
