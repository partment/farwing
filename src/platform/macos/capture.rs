use super::stream::{PixelBuffer, Stream, Video};
pub(crate) use crate::media::capture::{Screen, SourceGone};
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// ScreenCaptureKit and VideoToolbox share Core Video surfaces on this Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device;

/// Nothing on the CPU path can be removed from under the capture.
pub(crate) fn device_lost(_device: &Device) -> bool {
    false
}

/// The macOS media stack chooses its own hardware device.
pub(crate) fn create_device(_adapter: u64) -> Result<(Device, ())> {
    Ok((Device, ()))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EncodingAdapter {
    #[serde(default)]
    pub id: Option<crate::media::selection::GpuId>,
    pub luid: u64,
    pub vendor: u32,
    pub name: String,
}

pub(crate) fn encoding_adapters() -> Result<Vec<EncodingAdapter>> {
    Ok(Vec::new())
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum Console {
    #[default]
    Away = 0,
    Desktop = 1,
    Locked = 2,
}
impl Console {
    pub(crate) fn current() -> Self {
        unsafe extern "C" {
            fn fw_console_state() -> i32;
        }
        match unsafe { fw_console_state() } {
            1 => Self::Desktop,
            2 => Self::Locked,
            _ => Self::Away,
        }
    }
    pub(crate) fn can_view(self, lock_screen_allowed: bool) -> bool {
        self == Self::Desktop || (self == Self::Locked && lock_screen_allowed)
    }
}
pub(crate) fn console_active() -> bool {
    Console::current() != Console::Away
}
pub(crate) fn session_locked() -> Option<bool> {
    Some(Console::current() != Console::Desktop)
}
#[derive(Clone)]
pub(crate) enum Image {
    Surface {
        buffer: Arc<PixelBuffer>,
        width: u32,
        height: u32,
    },
    /// Tightly packed, `width * height * 4` bytes.
    Cpu {
        pixels: Arc<Vec<u8>>,
        width: u32,
        height: u32,
    },
}
impl Image {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Cpu { width, height, .. } | Self::Surface { width, height, .. } => {
                (*width, *height)
            }
        }
    }
    pub(super) fn nv12(&self) -> bool {
        matches!(self, Self::Surface { buffer, .. } if buffer.nv12())
    }
    pub fn pixels(&self) -> Result<std::borrow::Cow<'_, [u8]>> {
        match self {
            Self::Cpu { pixels, .. } => Ok(std::borrow::Cow::Borrowed(pixels)),
            Self::Surface {
                buffer,
                width,
                height,
            } => Ok(std::borrow::Cow::Owned(buffer.packed(*width, *height)?)),
        }
    }
}
#[derive(Clone)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub image: Image,
    pub captured: Instant,
    pub(crate) displayed: Instant,
    pub is_new: bool,
    pub hdr_metadata: Option<crate::media::video_color::HdrMetadata>,
}
/// Only the Windows capture backend uses a separate raw capture pipeline.
pub(crate) struct RawCapture {
    pub width: u32,
    pub height: u32,
    pub is_new: bool,
    pub captured: Instant,
}
impl Frame {
    pub fn hardware_image(&self) -> bool {
        self.image.nv12()
    }
    pub(crate) fn has_content(&self) -> bool {
        match &self.image {
            Image::Surface { buffer, .. } => buffer.has_content(),
            Image::Cpu { pixels, .. } => pixels
                .chunks_exact(4)
                .any(|p| p[..3].iter().any(|&v| v > 16)),
        }
    }
    pub fn cacheable(&self) -> bool {
        true
    }
}
pub(crate) fn screens() -> Result<Vec<Screen>> {
    super::display::screens()
}
pub(crate) fn refresh(selected: &Screen) -> Result<Screen> {
    screens()?
        .into_iter()
        .find(|s| s.identity == selected.identity)
        .ok_or_else(|| SourceGone.into())
}
pub(crate) fn needs_consent() -> bool {
    !super::stream::permitted()
}
pub(crate) fn wayland_session() -> bool {
    false
}

pub(crate) struct Desktop {
    pub device: Device,
    pub screen: Screen,
    pub generation: u64,
    pub available: bool,
    pub cursor: Option<super::cursor_shape::Snapshot>,
    stream: Option<Stream>,
    nv12: bool,
    nv12_unavailable: bool,
    size: (u32, u32),
    refreshed: Instant,
    _power: Option<super::power_request::Request>,
    display_power: Option<super::power_request::LockedDisplay>,
    pub(crate) console: Console,
    pub(crate) lock_screen_allowed: bool,
    retry_at: Instant,
    waiting_since: Option<Instant>,
}
impl Desktop {
    pub fn open_selected(selected: &Screen) -> Result<Self> {
        Ok(Self {
            device: Device,
            screen: refresh(selected)?,
            generation: 1,
            available: false,
            cursor: None,
            stream: None,
            nv12: false,
            nv12_unavailable: false,
            size: (0, 0),
            refreshed: Instant::now(),
            _power: super::power_request::Request::capture().ok(),
            display_power: None,
            console: Console::current(),
            lock_screen_allowed: false,
            retry_at: Instant::now(),
            waiting_since: None,
        })
    }
    pub fn raw_desc(&self) -> Option<(u32, u32, u32)> {
        None
    }
    pub fn backend_name(&self) -> &'static str {
        "ScreenCaptureKit"
    }
    pub fn waiting(&self) -> Option<String> {
        (!self.available).then(|| "正在等待 macOS 提供畫面".into())
    }
    pub fn hdr_available(&self) -> bool {
        false
    }
    pub fn hardware_images(&mut self, enabled: bool) -> bool {
        let nv12 = enabled && !self.nv12_unavailable;
        if self.nv12 != nv12 {
            self.nv12 = nv12;
            if self.stream.is_some() {
                self.invalidate();
            }
        }
        self.nv12
    }
    pub fn hardware_active(&self) -> bool {
        self.nv12
    }

    // A generation change also discards the shared worker's cached frame.
    // A frame from the unlocked desktop must never be its lock-screen keep-alive.
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.available = false;
        self.cursor = None;
        self.stream = None;
        self.waiting_since = None;
    }
    fn retry(&mut self, reason: &str) {
        if self.nv12 && !self.available && self.waiting_since.is_some() {
            // Some systems accept the configuration but fail before the first
            // usable surface. Only fall back for this capture owner.
            self.nv12_unavailable = true;
            self.nv12 = false;
        }
        self.invalidate();
        self.retry_at = Instant::now() + Duration::from_millis(600);
        tracing::warn!(reason, console = ?self.console, "waiting for Mac display capture to resume");
    }

    pub fn next(
        &mut self,
        timeout: u32,
        quality: i32,
        cursor: bool,
        _hdr: bool,
        maximum: (u32, u32),
    ) -> Result<Option<Frame>> {
        let console = Console::current();
        if self.console != console {
            self.invalidate();
            self.console = console;
            self.retry_at = Instant::now();
            self.display_power = None;
            tracing::info!(?console, "Mac console changed");
        }
        if !console.can_view(self.lock_screen_allowed) {
            self.display_power = None;
            if self.stream.is_some() {
                self.invalidate();
            }
            return Ok(None);
        }
        if Instant::now() < self.retry_at {
            return Ok(None);
        }
        if self.stream.is_none() && !super::stream::permitted() {
            anyhow::bail!("OpenUUYC 未取得螢幕錄製權限");
        }
        let display: u32 = self
            .screen
            .device_name
            .parse()
            .context("顯示器識別碼無效")?;
        let recheck = self.stream.is_none() || self.refreshed.elapsed() >= Duration::from_secs(1);
        if recheck {
            // Entering an authorized lock screen needs a system wake even
            // when the captured surface is already producing frames.
            if console == Console::Locked && self.display_power.is_none() {
                match super::power_request::LockedDisplay::acquire() {
                    Ok(power) => self.display_power = Some(power),
                    Err(error) => tracing::warn!(%error, "Mac lock screen wake request failed"),
                }
            }
            if super::power_request::asleep(display) {
                if !super::power_request::wake(display) {
                    self.retry("display asleep");
                    return Ok(None);
                }
                // An existing SCStream can still refer to the sleeping surface.
                self.invalidate();
            }
            let current = refresh(&self.screen)?;
            self.refreshed = Instant::now();
            if current != self.screen {
                self.invalidate();
                self.screen = current;
            }
        }
        let size = output(self.screen.width, self.screen.height, quality, maximum);
        ensure!(
            size.0 > 0 && size.1 > 0 && size.0 <= 16384 && size.1 <= 16384,
            "畫面尺寸無效"
        );
        // A configuration update is normally enough. Reopen on failure so
        // the viewer never stays stuck with an extra cursor on a static frame.
        if self.size != size || !self.stream.as_mut().is_some_and(|s| s.set_cursor(cursor)) {
            if self.stream.is_some() {
                self.invalidate();
            }
            match Stream::open(display, size, false, cursor, self.nv12) {
                Ok(stream) => self.stream = Some(stream),
                Err(error) if !super::stream::permitted() => return Err(error),
                Err(error) if self.nv12 => {
                    tracing::warn!(%error, "NV12 capture unavailable, retrying BGRA");
                    self.nv12_unavailable = true;
                    self.nv12 = false;
                    self.invalidate();
                    return Ok(None);
                }
                Err(error) => {
                    tracing::debug!(%error,"ScreenCaptureKit not ready");
                    self.retry("stream open failed");
                    return Ok(None);
                }
            }
            self.waiting_since = Some(Instant::now());
            tracing::info!(
                source_width = self.screen.width,
                source_height = self.screen.height,
                width = size.0,
                height = size.1,
                quality,
                nv12 = self.nv12,
                "Mac screen capture started"
            );
            self.size = size;
        }
        self.cursor = Some(super::cursor_shape::Snapshot::desktop(
            super::input::pointer()
                .ok()
                .and_then(|point| super::display::pixel_position(&self.screen, point)),
            self.screen.dpi_scale,
        ));
        let stream = self.stream.as_mut().context("未啟動螢幕擷取")?;
        let (width, height) = size;
        let video = stream.video(size, timeout);
        if Console::current() != console {
            self.invalidate();
            return Ok(None);
        }
        let (buffer, displayed) = match video {
            Ok(Video::Frame(buffer, displayed)) => (buffer, displayed),
            Ok(Video::Idle) => {
                // Idle after a real frame is normal. No first frame at all
                // after a wake is a stalled stream, not an idle desktop.
                if self
                    .waiting_since
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
                {
                    self.retry("no first frame");
                }
                return Ok(None);
            }
            Ok(Video::Blank) => {
                self.retry("display blank or suspended");
                return Ok(None);
            }
            Err(error) => {
                if !super::stream::permitted() {
                    return Err(error);
                }
                self.retry("stream interrupted");
                return Ok(None);
            }
        };
        if console == Console::Locked && (recheck || !self.available) {
            if !buffer.has_content() {
                if self
                    .waiting_since
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
                {
                    self.retry("black lock screen after wake");
                }
                return Ok(None);
            }
            if !self.available {
                tracing::info!("Mac lock screen delivered a visible frame");
            }
        }
        self.waiting_since = None;
        let frame = Frame {
            width,
            height,
            image: Image::Surface {
                buffer: Arc::new(buffer),
                width,
                height,
            },
            captured: Instant::now(),
            displayed,
            is_new: true,
            hdr_metadata: None,
        };
        self.available = true;
        Ok(Some(frame))
    }
}
fn output(width: u32, height: u32, quality: i32, maximum: (u32, u32)) -> (u32, u32) {
    let size = crate::media::geometry::output_size(width, height, quality);
    crate::media::geometry::fit_size(size.0, size.1, maximum)
}

#[test]
fn native_4k_respects_the_requested_quality_and_decoder_limit() {
    assert_eq!(output(3840, 2160, 6, (3840, 2160)), (3840, 2160));
    assert_eq!(output(3840, 2160, 3, (3840, 2160)), (2560, 1440));
    assert_eq!(output(3840, 2160, 6, (1920, 1080)), (1920, 1080));
    assert_eq!(output(1920, 1080, 6, (3840, 2160)), (1920, 1080));
}

#[test]
fn locked_console_requires_an_authorized_viewer_and_never_follows_user_switches() {
    for allowed in [false, true] {
        assert!(!Console::Away.can_view(allowed));
        assert!(Console::Desktop.can_view(allowed));
        assert_eq!(Console::Locked.can_view(allowed), allowed);
    }
}
