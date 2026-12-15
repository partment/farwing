use super::display::topology::Mode;
use crate::media::capture::Screen;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

// This fallback supplies the sole desktop when the monitor is unplugged.
// It does not implement the protocol's separate add-monitor/super-screen features.
pub(crate) fn ready() -> bool {
    false
}
#[derive(Clone)]
pub(crate) struct Availability {
    label: String,
    detail: Option<String>,
}

impl Availability {
    /// 界面上的短标签。
    pub(crate) fn label(&self) -> &str {
        &self.label
    }
    /// 需要解释时的原因，能用时为 `None`。
    pub(crate) fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}
pub(crate) fn availability() -> Availability {
    Availability {
        label: "不支援".into(),
        detail: Some("無實體螢幕時會自動建立遠端桌面，尚未支援手動加入延伸螢幕".into()),
    }
}
unsafe extern "C" {
    fn fw_display_placeholder(id: u32) -> bool;
    fn fw_headless_create(id: u32, created: *mut u32) -> *mut c_void;
    fn fw_headless_configure(handle: *mut c_void, retina: bool, hz: u32) -> bool;
    fn fw_headless_release(handle: *mut c_void);
}

// All viewers of one console share the same display. Core Graphics releases
// it on the final close, including exceptional exits of the owning process.
static CURRENT: Mutex<Weak<Desktop>> = Mutex::new(Weak::new());
struct Desktop {
    handle: NonNull<c_void>,
    id: u32,
}
// Only the last owner releases the retained object. Creation and mode changes
// run on the host's serialized display worker.
unsafe impl Send for Desktop {}
unsafe impl Sync for Desktop {}
impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe { fw_headless_release(self.handle.as_ptr()) };
        // WindowServer removes the display asynchronously. Do not let an
        // immediate reconnect bind the next capture to the disappearing ID.
        let until = Instant::now() + Duration::from_secs(1);
        let name = self.id.to_string();
        while Instant::now() < until {
            if super::display::screens().is_ok_and(|screens| {
                !screens.is_empty() && screens.iter().all(|s| s.device_name != name)
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        tracing::info!(display = self.id, "released headless Mac desktop");
    }
}

// Some macOS releases omit smaller HiDPI modes. Keep the verified
// 4K desktop as long as the controller can switch back to 1080p.
fn has_desktop_modes(modes: &[Mode], hz: u32) -> bool {
    [(1920, 1080), (3840, 2160)].iter().all(|size| {
        modes
            .iter()
            .any(|mode| (mode.width, mode.height) == *size && mode.hz >= hz)
    })
}

pub(crate) struct Session {
    desktop: Arc<Desktop>,
    pub(crate) initial: Screen,
}
impl Session {
    pub fn headless(screen: &Screen, active: impl Fn() -> bool) -> Result<Option<Self>> {
        let source = screen.device_name.parse()?;
        let mut current = CURRENT.lock().unwrap_or_else(|p| p.into_inner());
        if !active() {
            return Ok(None);
        }
        if let Some(desktop) = current.upgrade() {
            return Ok((desktop.id == source).then(|| Self {
                desktop,
                initial: screen.clone(),
            }));
        }
        if !unsafe { fw_display_placeholder(source) } {
            return Ok(None);
        }
        let mut id = 0;
        let handle = NonNull::new(unsafe { fw_headless_create(source, &mut id) })
            .context("macOS 無法建立暫時的 4K 桌面")?;
        let display = Arc::new(Desktop { handle, id });
        let name = id.to_string();
        // WindowServer may accept a configuration but publish the old mode
        // for a few refreshes. Prefer 144 Hz at both scales before falling back.
        for (hz, retina) in [(144, true), (144, false), (60, true), (60, false)] {
            ensure!(active(), "顯示操作已取消");
            if !unsafe { fw_headless_configure(handle.as_ptr(), retina, hz) } {
                continue;
            }
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                ensure!(active(), "顯示操作已取消");
                if let Ok(screens) = super::display::screens()
                    && let Some(screen) =
                        screens.iter().find(|s| s.device_name == name && s.primary)
                    && let Ok(modes) = super::display::topology::modes(&name)
                    && has_desktop_modes(&modes, hz)
                {
                    if (screen.width, screen.height) != (3840, 2160) {
                        let target = super::display::topology::Topology::query(true)?
                            .metadata()?
                            .into_iter()
                            .find(|t| t.target == id)
                            .context("暫時螢幕已移除")?;
                        if let Err(error) = target.set_resolution(3840, 2160, &active) {
                            tracing::warn!(%error,retina,"macOS did not activate the 4K desktop mode");
                            break;
                        }
                        continue;
                    }
                    if screen.fps < hz {
                        std::thread::sleep(Duration::from_millis(30));
                        continue;
                    }
                    if screen.fps < 144 {
                        tracing::warn!(
                            refresh_hz = screen.fps,
                            "144 Hz unavailable on the Mac virtual display"
                        );
                    }
                    tracing::info!(
                        display = id,
                        retina,
                        refresh_hz = screen.fps,
                        ?modes,
                        "prepared headless Mac desktop"
                    );
                    *current = Arc::downgrade(&display);
                    return Ok(Some(Self {
                        desktop: display,
                        initial: screen.clone(),
                    }));
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        bail!("macOS 未提供預期的 4K 桌面模式")
    }
    pub fn display_id(&self) -> u32 {
        self.desktop.id
    }

    pub fn open() -> Result<Self> {
        bail!("不支援手動加入 Mac 延伸螢幕")
    }
    pub fn create(&mut self, _: u32, _: u32, _: u32) -> Result<String> {
        bail!("不支援手動加入 Mac 延伸螢幕")
    }
    pub fn remove(&mut self, _: &str) -> Result<()> {
        bail!("暫時桌面由連線管理")
    }
    pub fn sync(&mut self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    pub fn release_all(&mut self) {
        // The display owner drops with this session.
    }
}

#[test]
fn mac_headless_accepts_4k_without_720p_but_requires_a_return_mode() {
    let mut modes = [
        Mode {
            width: 1920,
            height: 1080,
            hz: 60,
        },
        Mode {
            width: 3840,
            height: 2160,
            hz: 60,
        },
    ];
    assert!(has_desktop_modes(&modes, 60));
    assert!(!has_desktop_modes(&modes, 144));
    modes[1].hz = 144;
    assert!(!has_desktop_modes(&modes, 144));
    modes[0].hz = 144;
    assert!(has_desktop_modes(&modes, 144));
    assert!(!has_desktop_modes(&modes[..1], 144));
    assert!(!has_desktop_modes(&modes[1..], 144));
}
