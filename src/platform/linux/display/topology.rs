//! X11 display inventory through RandR. An output's connector name is its
//! identity; protocol screen IDs and CRTC numbers never stand in for it.
//!
//! The saved and applied forms carry the same meaning as on Windows: a
//! topology is the complete set of active outputs, each with a position, a
//! mode and a rotation. Rotation is kept as the RandR bitmask and refresh as
//! the mode's dot clock over its frame length, which is all equality needs.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use x11rb::connection::Connection as _;
use x11rb::protocol::randr::{
    self, ConnectionExt as _, GetCrtcInfoReply, GetOutputInfoReply, ModeFlag, ModeInfo, Rotation,
};
use x11rb::protocol::xproto::{ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

/// A display mode the server refused to apply.
///
/// Windows tests a mode with the driver before changing anything and reports
/// a refusal with this. Xwayland rejects mode changes outright, so it reports
/// the same value: the connection keeps the current mode instead of failing.
#[derive(Debug)]
pub(crate) struct ModeTestRejected;
impl std::fmt::Display for ModeTestRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("顯示器拒絕該模式")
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
/// Which virtual-display driver owns a target. X11 has neither the UU nor the
/// OpenUUYC virtual adapter, so Linux targets never carry one; shared code
/// only compares against the variants.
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
    /// 驱动报的首选模式（Windows 那边问 DISPLAYCONFIG_TARGET_PREFERRED_MODE，
    /// 远端拿它算「跟随目标显示器比例」）。RandR 没有这个标志，而模式表的顺序不是
    /// 约定——猜一个错的比报不知道更糟（不知道时远端会退回当前分辨率），所以这里
    /// 空着。真要用得上，Wayland 采集那边读得到 `wl_output` 的 PREFERRED 标志。
    pub preferred_mode: Option<(u32, u32)>,
    /// X11 has no per-output scale; desktops that scale do it for the whole
    /// session, so no output offers a DPI choice.
    pub dpi: Option<Dpi>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedTarget {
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
    format!("x11/{name}")
}

/// [`identity`] 的逆：合成器和虚拟屏辅助程序认的是输出名本身（X11/DRM 的连接器名），
/// 只有屏幕清单和日志里才用带前缀的 identity。混了这两套说法就会得到
/// 「明明建出来了却说没出现在桌面里」这种结果。
pub(crate) fn output_name(identity: &str) -> &str {
    identity.strip_prefix("x11/").unwrap_or(identity)
}

#[cfg(test)]
mod tests {
    use super::{identity, output_name};

    #[test]
    fn an_identity_can_be_turned_back_into_the_output_name() {
        assert_eq!(output_name(&identity("DP-3")), "DP-3");
        assert_eq!(output_name(&identity("Virtual-1")), "Virtual-1");
        // 已经是不带前缀的名字时原样返回，免得把别的写法弄坏。
        assert_eq!(output_name("eDP-1"), "eDP-1");
    }
}

struct Output {
    id: randr::Output,
    name: String,
    info: GetOutputInfoReply,
    crtc: Option<GetCrtcInfoReply>,
}
impl Output {
    fn identity(&self) -> String {
        identity(&self.name)
    }
    fn connected(&self) -> bool {
        self.info.connection == randr::Connection::CONNECTED
    }
    /// Driving a mode, as opposed to connected but switched off.
    fn active(&self) -> Option<&GetCrtcInfoReply> {
        self.crtc
            .as_ref()
            .filter(|crtc| crtc.mode != 0 && crtc.width > 0 && crtc.height > 0)
    }
}

/// One consistent read of the server's RandR state.
pub(crate) struct Topology {
    connection: RustConnection,
    root: Window,
    config_timestamp: u32,
    crtcs: Vec<randr::Crtc>,
    modes: Vec<ModeInfo>,
    outputs: Vec<Output>,
    primary: randr::Output,
    active_only: bool,
}

fn connect() -> Result<(RustConnection, Window)> {
    let (connection, screen) = x11rb::connect(None).context("連線 X11 顯示失敗")?;
    let root = connection.setup().roots[screen].root;
    let version = connection
        .randr_query_version(1, 5)?
        .reply()
        .context("X 伺服器不支援 RandR")?;
    ensure!(
        (version.major_version, version.minor_version) >= (1, 3),
        "X 伺服器的 RandR 版本過舊"
    );
    Ok((connection, root))
}

/// Refresh as the exact ratio of pixel clock to frame length.
fn refresh(mode: &ModeInfo) -> (u32, u32) {
    let mut numerator = u64::from(mode.dot_clock);
    let mut denominator = u64::from(mode.htotal) * u64::from(mode.vtotal);
    if mode.mode_flags & ModeFlag::DOUBLE_SCAN != ModeFlag::from(0u32) {
        denominator *= 2;
    }
    if mode.mode_flags & ModeFlag::INTERLACE != ModeFlag::from(0u32) {
        numerator *= 2;
    }
    // Both fit comfortably for any real mode; clamp rather than wrap.
    (
        numerator.min(u64::from(u32::MAX)) as u32,
        denominator.clamp(1, u64::from(u32::MAX)) as u32,
    )
}
fn hz(mode: &ModeInfo) -> Option<u32> {
    let (numerator, denominator) = refresh(mode);
    (numerator > 0).then(|| ((f64::from(numerator) / f64::from(denominator)).round()) as u32)
}
fn interlaced(mode: &ModeInfo) -> bool {
    mode.mode_flags & ModeFlag::INTERLACE != ModeFlag::from(0u32)
}
fn sideways(rotation: Rotation) -> bool {
    rotation & (Rotation::ROTATE90 | Rotation::ROTATE270) != Rotation::from(0u16)
}

impl Topology {
    /// Whether the X server is Xwayland rather than a real X server.
    ///
    /// Xwayland advertises itself through an extension of the same name. Its
    /// RandR is a shim over the Wayland compositor, whose modes cannot be
    /// changed from X, so callers must not treat a refused mode as fatal.
    pub(crate) fn xwayland(&self) -> bool {
        self.connection
            .query_extension(b"XWAYLAND")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.present)
    }

    pub(crate) fn query(active_only: bool) -> Result<Self> {
        let (connection, root) = connect()?;
        let resources = connection
            .randr_get_screen_resources_current(root)?
            .reply()
            .context("讀取 RandR 資源失敗")?;
        let primary = connection
            .randr_get_output_primary(root)?
            .reply()
            .map_or(0, |reply| reply.output);
        let mut outputs = Vec::new();
        for &id in &resources.outputs {
            let info = connection
                .randr_get_output_info(id, resources.config_timestamp)?
                .reply()
                .context("讀取顯示輸出失敗")?;
            let crtc = if info.crtc == 0 {
                None
            } else {
                Some(
                    connection
                        .randr_get_crtc_info(info.crtc, resources.config_timestamp)?
                        .reply()
                        .context("讀取顯示控制器失敗")?,
                )
            };
            outputs.push(Output {
                id,
                name: String::from_utf8_lossy(&info.name).into_owned(),
                info,
                crtc,
            });
        }
        Ok(Self {
            connection,
            root,
            config_timestamp: resources.config_timestamp,
            crtcs: resources.crtcs,
            modes: resources.modes,
            outputs,
            primary,
            active_only,
        })
    }
    fn mode(&self, id: randr::Mode) -> Option<&ModeInfo> {
        self.modes.iter().find(|mode| mode.id == id)
    }
    fn visible(&self) -> impl Iterator<Item = &Output> {
        self.outputs
            .iter()
            .filter(|output| output.connected() && (!self.active_only || output.active().is_some()))
    }
    pub(crate) fn snapshot(&self) -> Result<SavedTopology> {
        let mut result = SavedTopology::default();
        for output in &self.outputs {
            let Some(crtc) = output.active() else {
                continue;
            };
            let mode = self.mode(crtc.mode).context("活動顯示輸出缺少模式")?;
            let (refresh_numerator, refresh_denominator) = refresh(mode);
            result.targets.push(SavedTarget {
                identity: output.identity(),
                source_group: format!("crtc/{}", output.info.crtc),
                left: i32::from(crtc.x),
                top: i32::from(crtc.y),
                width: u32::from(crtc.width),
                height: u32::from(crtc.height),
                rotation: i32::from(u16::from(crtc.rotation)),
                refresh_numerator,
                refresh_denominator,
                scan_line_ordering: if interlaced(mode) { 2 } else { 1 },
            });
        }
        Ok(result)
    }
    /// The targets without the Windows split between cheap metadata and the
    /// mode list: RandR reports modes with the outputs at no extra cost.
    pub(crate) fn metadata(&self) -> Result<Vec<Target>> {
        self.targets()
    }
    pub(crate) fn targets(&self) -> Result<Vec<Target>> {
        Ok(self
            .visible()
            .map(|output| {
                let active = output.active();
                let swap = active.is_some_and(|crtc| sideways(crtc.rotation));
                let mut modes: Vec<Mode> = output
                    .info
                    .modes
                    .iter()
                    .filter_map(|&id| self.mode(id))
                    .filter(|mode| !interlaced(mode))
                    .map(|mode| {
                        let (width, height) = (u32::from(mode.width), u32::from(mode.height));
                        let (width, height) = if swap {
                            (height, width)
                        } else {
                            (width, height)
                        };
                        Mode {
                            width,
                            height,
                            hz: hz(mode).unwrap_or(60),
                        }
                    })
                    .collect();
                // One entry per size: the fastest refresh the output offers there.
                modes.sort_by(|a, b| (b.width, b.height, b.hz).cmp(&(a.width, a.height, a.hz)));
                modes.dedup_by(|a, b| (a.width, a.height) == (b.width, b.height));
                Target {
                    identity: output.identity(),
                    name: output.name.clone(),
                    source: output.name.clone(),
                    adapter: 0,
                    adapter_path: String::new(),
                    target: output.id,
                    source_adapter: 0,
                    source_id: output.info.crtc,
                    preferred_mode: None,
                    active: active.is_some(),
                    available: output.connected(),
                    virtual_provider: None,
                    modes,
                    dpi: None,
                }
            })
            .collect())
    }
    /// The active outputs, in the capture's terms.
    pub(crate) fn monitors(&self) -> Vec<Monitor> {
        self.outputs
            .iter()
            .filter_map(|output| {
                let crtc = output.active()?;
                Some(Monitor {
                    identity: output.identity(),
                    name: output.name.clone(),
                    left: i32::from(crtc.x),
                    top: i32::from(crtc.y),
                    width: u32::from(crtc.width),
                    height: u32::from(crtc.height),
                    hz: self.mode(crtc.mode).and_then(hz),
                    primary: output.id == self.primary,
                })
            })
            .collect()
    }
}

/// A CRTC setting to send: which outputs it drives, where, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    x: i16,
    y: i16,
    mode: randr::Mode,
    rotation: Rotation,
    outputs: Vec<randr::Output>,
}

impl SavedTopology {
    /// Make exactly these outputs active with these modes and positions.
    /// Outputs that are no longer connected are returned to the caller.
    pub(crate) fn apply(&self) -> Result<Vec<String>> {
        ensure!(
            !self.targets.is_empty() && self.targets.len() <= 64,
            "無效的目標顯示設定"
        );
        let current = Topology::query(false)?;
        let mut missing = Vec::new();
        let mut plan: Vec<(randr::Crtc, Config)> = Vec::new();
        for saved in &self.targets {
            let Some(output) = current
                .outputs
                .iter()
                .find(|o| o.connected() && o.identity() == saved.identity)
            else {
                missing.push(saved.identity.clone());
                continue;
            };
            let rotation = Rotation::from(u16::try_from(saved.rotation).context("無效旋轉")?);
            let (width, height) = if sideways(rotation) {
                (saved.height, saved.width)
            } else {
                (saved.width, saved.height)
            };
            let wanted =
                f64::from(saved.refresh_numerator) / f64::from(saved.refresh_denominator.max(1));
            let mode = output
                .info
                .modes
                .iter()
                .filter_map(|&id| current.mode(id))
                .filter(|mode| (u32::from(mode.width), u32::from(mode.height)) == (width, height))
                .filter(|mode| interlaced(mode) == (saved.scan_line_ordering == 2))
                .min_by(|a, b| {
                    let rate = |m: &ModeInfo| {
                        let (n, d) = refresh(m);
                        (f64::from(n) / f64::from(d) - wanted).abs()
                    };
                    rate(a).total_cmp(&rate(b))
                })
                .with_context(|| format!("{} 不支援 {width}x{height}", output.name))?;
            let crtc = match output.info.crtc {
                0 => current
                    .crtcs
                    .iter()
                    .copied()
                    .find(|crtc| {
                        output.info.crtcs.contains(crtc)
                            && !current.outputs.iter().any(|o| o.info.crtc == *crtc)
                            && !plan.iter().any(|(used, _)| used == crtc)
                    })
                    .with_context(|| format!("沒有可驅動程式 {} 的顯示控制器", output.name))?,
                crtc => crtc,
            };
            ensure!(
                !plan.iter().any(|(used, _)| *used == crtc),
                "兩個顯示輸出共用同一顯示控制器"
            );
            plan.push((
                crtc,
                Config {
                    x: i16::try_from(saved.left).context("顯示位置超出 X11 範圍")?,
                    y: i16::try_from(saved.top).context("顯示位置超出 X11 範圍")?,
                    mode: mode.id,
                    rotation,
                    outputs: vec![output.id],
                },
            ));
        }
        ensure!(!plan.is_empty(), "目標顯示設定中的顯示器都已中斷連線");
        current.commit(&plan)?;
        Ok(missing)
    }
}

impl Topology {
    /// Send `plan` as the complete CRTC configuration: CRTCs it leaves out are
    /// switched off. The root window is resized around the result.
    fn commit(&self, plan: &[(randr::Crtc, Config)]) -> Result<()> {
        let size = |config: &Config| -> Result<(i32, i32)> {
            let mode = self.mode(config.mode).context("顯示模式已失效")?;
            let (width, height) = (i32::from(mode.width), i32::from(mode.height));
            Ok(if sideways(config.rotation) {
                (height, width)
            } else {
                (width, height)
            })
        };
        let mut right = 0;
        let mut bottom = 0;
        for (_, config) in plan {
            let (width, height) = size(config)?;
            right = right.max(i32::from(config.x) + width);
            bottom = bottom.max(i32::from(config.y) + height);
        }
        let range = self
            .connection
            .randr_get_screen_size_range(self.root)?
            .reply()?;
        ensure!(
            (i32::from(range.min_width)..=i32::from(range.max_width)).contains(&right)
                && (i32::from(range.min_height)..=i32::from(range.max_height)).contains(&bottom),
            "顯示設定超出 X 伺服器支援的桌面尺寸"
        );
        let geometry = self.connection.get_geometry(self.root)?.reply()?;
        let screen = self
            .connection
            .setup()
            .roots
            .iter()
            .find(|screen| screen.root == self.root)
            .context("X 螢幕已失效")?;
        // Keep the reported physical DPI where the new size puts it.
        let millimetres = |pixels: i32, old_pixels: u16, old_mm: u16| -> u32 {
            if old_pixels == 0 || old_mm == 0 {
                (f64::from(pixels) * 25.4 / 96.0).round() as u32
            } else {
                (f64::from(pixels) * f64::from(old_mm) / f64::from(old_pixels)).round() as u32
            }
        };
        let current = |crtc: randr::Crtc| {
            self.outputs
                .iter()
                .filter_map(|o| o.active().filter(|_| o.info.crtc == crtc))
                .next()
        };
        let set = |crtc: randr::Crtc, config: Option<&Config>| -> Result<()> {
            let reply = match config {
                Some(c) => self.connection.randr_set_crtc_config(
                    crtc,
                    x11rb::CURRENT_TIME,
                    self.config_timestamp,
                    c.x,
                    c.y,
                    c.mode,
                    c.rotation,
                    &c.outputs,
                )?,
                None => self.connection.randr_set_crtc_config(
                    crtc,
                    x11rb::CURRENT_TIME,
                    self.config_timestamp,
                    0,
                    0,
                    0,
                    Rotation::ROTATE0,
                    &[],
                )?,
            }
            .reply()
            .context("設定顯示控制器失敗")?;
            if reply.status != randr::SetConfig::SUCCESS {
                bail!("X 伺服器拒絕顯示設定：{:?}", reply.status);
            }
            Ok(())
        };
        self.connection.grab_server()?;
        let result = (|| -> Result<()> {
            // Off first: CRTCs leaving the layout, and changed CRTCs whose
            // present rectangle would not fit the new root size.
            for &crtc in &self.crtcs {
                let Some(active) = current(crtc) else {
                    continue;
                };
                let wanted = plan
                    .iter()
                    .find(|(c, _)| *c == crtc)
                    .map(|(_, config)| config);
                let fits = i32::from(active.x) + i32::from(active.width) <= right
                    && i32::from(active.y) + i32::from(active.height) <= bottom;
                let unchanged = wanted.is_some_and(|w| {
                    (w.x, w.y, w.mode, w.rotation)
                        == (active.x, active.y, active.mode, active.rotation)
                        && w.outputs == active.outputs
                });
                if wanted.is_none() || (!unchanged && !fits) {
                    set(crtc, None)?;
                }
            }
            self.connection
                .randr_set_screen_size(
                    self.root,
                    u16::try_from(right)?,
                    u16::try_from(bottom)?,
                    millimetres(right, geometry.width, screen.width_in_millimeters),
                    millimetres(bottom, geometry.height, screen.height_in_millimeters),
                )?
                .check()
                .context("調整桌面尺寸失敗")?;
            for (crtc, config) in plan {
                let unchanged = current(*crtc).is_some_and(|active| {
                    (config.x, config.y, config.mode, config.rotation)
                        == (active.x, active.y, active.mode, active.rotation)
                        && config.outputs == active.outputs
                });
                if !unchanged {
                    set(*crtc, Some(config))?;
                }
            }
            Ok(())
        })();
        let _ = self.connection.ungrab_server();
        let _ = self.connection.flush();
        result
    }
}

impl Target {
    pub(crate) fn revalidate(&self) -> Result<Self> {
        Topology::query(false)?
            .targets()?
            .into_iter()
            .find(|t| t.identity == self.identity && t.available)
            .context("目標顯示器已中斷連線")
    }
    pub(crate) fn set_dpi(&self, _requested: u32, _active: impl Fn() -> bool) -> Result<()> {
        bail!("X11 不支援按顯示器調整縮放")
    }
    pub(crate) fn set_resolution(
        &self,
        width: u32,
        height: u32,
        active: impl Fn() -> bool,
    ) -> Result<()> {
        let target = self.revalidate()?;
        ensure!(target.active, "目標顯示器未啟用");
        // Xwayland presents RandR as a shim over the Wayland compositor, which
        // owns the real modes; switching one there always fails with BadMatch
        // and can leave CRTCs switched off. Treat the mode as refused so the
        // connection keeps the current one, which is what the controller gets
        // anyway on a compositor that will not resize.
        if Topology::query(false)?.xwayland() {
            return Err(ModeTestRejected.into());
        }
        ensure!(
            target
                .modes
                .iter()
                .any(|m| m.width == width && m.height == height),
            "不支援的實體解析度"
        );
        let mut layout = Topology::query(true)?.snapshot()?;
        let index = layout
            .targets
            .iter()
            .position(|t| t.identity == self.identity)
            .context("目標顯示器未啟用")?;
        let old = layout.targets[index].clone();
        if (old.width, old.height) == (width, height) {
            return Ok(());
        }
        // Outputs lying wholly beyond the resized one's right or bottom edge
        // move with it, so the desktop neither overlaps nor gains a gap.
        let dx = i64::from(width) - i64::from(old.width);
        let dy = i64::from(height) - i64::from(old.height);
        let old_right = i64::from(old.left) + i64::from(old.width);
        let old_bottom = i64::from(old.top) + i64::from(old.height);
        for (i, other) in layout.targets.iter_mut().enumerate() {
            if i == index {
                continue;
            }
            if i64::from(other.left) >= old_right {
                other.left = i32::try_from(i64::from(other.left) + dx)?;
            }
            if i64::from(other.top) >= old_bottom {
                other.top = i32::try_from(i64::from(other.top) + dy)?;
            }
        }
        layout.targets[index].width = width;
        layout.targets[index].height = height;
        // Apply once; an ambiguous failure is never automatically replayed.
        ensure!(active(), "顯示操作已取消");
        let missing = layout.apply()?;
        ensure!(missing.is_empty(), "顯示器在切換解析度時中斷連線");
        Ok(())
    }
}

/// The sizes the output named `source` offers, as `Target::modes` lists them.
pub(crate) fn modes(source: &str) -> Result<Vec<Mode>> {
    Ok(Topology::query(true)?
        .targets()?
        .into_iter()
        .find(|target| target.source == source)
        .map(|target| target.modes)
        .unwrap_or_default())
}
