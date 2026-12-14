use crate::media::LocalDisplayInfo;
use crate::media::capture::Screen;
pub(crate) use crate::media::capture::source_id;
use crate::platform::{CompositorLayout, CompositorOutput};
use anyhow::{Context, Result};
use std::sync::{Arc, RwLock};

static LAYOUT: RwLock<Option<Arc<CompositorLayout>>> = RwLock::new(None);
#[path = "../linux/display/recovery.rs"]
pub(crate) mod recovery;
#[path = "topology.rs"]
pub(crate) mod topology;
#[path = "../linux/display/virtual_driver.rs"]
pub(crate) mod virtual_driver;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeDisplay {
    id: u32,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    hz: u32,
    scale: u32,
    primary: u32,
}
unsafe extern "C" {
    fn fw_displays(out: *mut NativeDisplay, capacity: u32) -> i32;
}
pub(crate) fn screens() -> Result<Vec<Screen>> {
    let mut displays = [NativeDisplay::default(); 32];
    let n = unsafe { fw_displays(displays.as_mut_ptr(), displays.len() as u32) };
    anyhow::ensure!((0..=32).contains(&n), "無法列出 Mac 的顯示器");
    let displays = &displays[..n as usize];
    // Input names points in the Quartz desktop. Video negotiation needs
    // backing pixels instead. Keep their snapshots paired by display ID.
    let layout = CompositorLayout {
        outputs: displays
            .iter()
            .map(|d| CompositorOutput {
                name: Some(d.id.to_string()),
                left: d.left,
                top: d.top,
                width: d.width,
                height: d.height,
                rotation: Default::default(),
            })
            .collect(),
    };
    *LAYOUT.write().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(layout));
    pixel_screens(displays)
}

fn scaled(value: i32, percent: u32) -> i32 {
    (f64::from(value) * f64::from(percent) / 100.0).round() as i32
}

fn pixel_screens(displays: &[NativeDisplay]) -> Result<Vec<Screen>> {
    // Use a common grid for origins so adjacent mixed-scale displays cannot
    // overlap in the desktop advertised to the controller.
    let grid = displays.iter().map(|d| d.scale).max().unwrap_or(100);
    displays
        .iter()
        .map(|d| {
            let key = format!("mac/{}", d.id);
            Ok(Screen {
                id: source_id(&key)?,
                device_name: d.id.to_string(),
                display_name: format!("Mac · {}", d.id),
                width: scaled(d.width as i32, d.scale) as u32,
                height: scaled(d.height as i32, d.scale) as u32,
                left: scaled(d.left, grid),
                top: scaled(d.top, grid),
                primary: d.primary != 0,
                fps: d.hz,
                dpi_scale: Some(d.scale),
                hdr: false,
                adapter: 0,
                render_adapter: None,
                identity: Some(key),
            })
        })
        .collect()
}
pub fn detect_local_display() -> Result<LocalDisplayInfo> {
    let all = screens()?;
    let s = all
        .iter()
        .find(|s| s.primary)
        .or_else(|| all.first())
        .context("找不到顯示器")?;
    Ok(LocalDisplayInfo {
        width: s.width,
        height: s.height,
        refresh_hz: s.fps,
    })
}
pub(crate) fn local_display_dimensions() -> Vec<(u32, u32)> {
    screens()
        .unwrap_or_default()
        .iter()
        .map(|s| (s.width, s.height))
        .collect()
}
pub(crate) fn compositor_layout() -> Option<Arc<CompositorLayout>> {
    LAYOUT.read().unwrap_or_else(|p| p.into_inner()).clone()
}
pub(crate) fn compositor_layout_soon() -> Option<Arc<CompositorLayout>> {
    compositor_layout()
}

pub(super) fn pixel_position(screen: &Screen, point: (i32, i32)) -> Option<(i32, i32)> {
    let layout = compositor_layout()?;
    let output = layout.output(&screen.device_name)?;
    position_on(screen, output, point)
}

fn position_on(
    screen: &Screen,
    output: &CompositorOutput,
    (x, y): (i32, i32),
) -> Option<(i32, i32)> {
    let project = |v: i32, from: i32, points: u32, to: i32, pixels: u32| {
        let delta = i64::from(v) - i64::from(from);
        if !(0..i64::from(points)).contains(&delta) {
            return None;
        }
        to.checked_add((delta * i64::from(pixels) / i64::from(points)) as i32)
    };
    Some((
        project(x, output.left, output.width, screen.left, screen.width)?,
        project(y, output.top, output.height, screen.top, screen.height)?,
    ))
}

#[test]
fn retina_video_and_pointer_keep_distinct_coordinate_spaces() {
    let screens = pixel_screens(&[
        NativeDisplay {
            id: 9001,
            width: 1920,
            height: 1080,
            scale: 200,
            ..Default::default()
        },
        NativeDisplay {
            id: 9002,
            left: -1280,
            top: -240,
            width: 1280,
            height: 1024,
            scale: 100,
            ..Default::default()
        },
    ])
    .unwrap();
    let main = &screens[0];
    assert_eq!((main.width, main.height), (3840, 2160));
    let layout = CompositorOutput {
        name: None,
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
        rotation: Default::default(),
    };
    assert_eq!(position_on(main, &layout, (960, 540)), Some((1920, 1080)));
    assert_eq!(position_on(main, &layout, (1919, 1079)), Some((3838, 2158)));
    assert_eq!(position_on(main, &layout, (-1, 0)), None);
    let other = &screens[1];
    let layout = CompositorOutput {
        left: -1280,
        top: -240,
        width: 1280,
        height: 1024,
        ..layout
    };
    assert_eq!(
        position_on(other, &layout, (-640, 272)),
        Some((other.left + 640, other.top + 512))
    );
    assert!(other.left + other.width as i32 <= main.left);
}
pub(crate) mod compositor {
    pub fn ensure_available() -> anyhow::Result<()> {
        anyhow::bail!("不支援虛擬顯示器")
    }
    pub fn set_mode(_: &str, _: u32, _: u32, _: Option<u32>) -> anyhow::Result<()> {
        ensure_available()
    }
}
