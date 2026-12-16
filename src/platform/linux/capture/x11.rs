//! X11 capture: MIT-SHM `GetImage` from the root window, one monitor's
//! rectangle at a time, with the XFixes cursor drawn in on request. Without
//! MIT-SHM (a remote X server) the plain request returns the same pixels,
//! only slower. This is Sunshine's `x11grab` path.
//!
//! XDamage reports changes to the root image. Keep a periodic full read for
//! drivers that miss damage, and poll as before on servers without XDamage.
use super::Screen;
use anyhow::{Context, Result, bail, ensure};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

/// A shared-memory segment the X server writes captured pixels into.
struct Segment {
    id: u32,
    address: *mut u8,
    size: usize,
}

// The segment is only touched from the capture thread that owns the grab.
unsafe impl Send for Segment {}

impl Segment {
    fn new(connection: &RustConnection, size: usize) -> Result<Self> {
        // SAFETY: plain SysV shared memory calls; every failure is checked and
        // the segment is marked for removal as soon as the server holds it, so
        // it cannot outlive this process.
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600) };
        ensure!(shmid >= 0, "設定共用記憶體失敗");
        let address = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        if address as isize == -1 {
            unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
            bail!("對應共用記憶體失敗");
        }
        let id = connection.generate_id()?;
        let attached = connection
            .shm_attach(id, shmid as u32, false)
            .map_err(anyhow::Error::from)
            .and_then(|cookie| cookie.check().map_err(anyhow::Error::from));
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
        if let Err(error) = attached {
            unsafe { libc::shmdt(address) };
            return Err(error.context("X 伺服器無法附加共用記憶體"));
        }
        Ok(Self {
            id,
            address: address.cast(),
            size,
        })
    }

    fn pixels(&self) -> &[u8] {
        // SAFETY: the mapping stays valid until drop, and it is only read after
        // the server has answered the request that filled it.
        unsafe { std::slice::from_raw_parts(self.address, self.size) }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above; the server writes only while a request is pending,
        // and the cursor is drawn after the reply.
        unsafe { std::slice::from_raw_parts_mut(self.address, self.size) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        unsafe { libc::shmdt(self.address.cast()) };
    }
}

enum Grabber {
    Shm(Segment),
    Plain,
}

pub(super) struct Grab {
    connection: RustConnection,
    root: Window,
    grabber: Grabber,
    cursor_available: bool,
    last_cursor: Option<(u32, i16, i16)>,
    damage: Option<u32>,
    last_read: Option<Instant>,
    /// Without MIT-SHM, the latest picture as the server sent it.
    plain: Vec<u8>,
    /// The byte length of the latest picture.
    length: usize,
}

impl Grab {
    pub fn open(screen: &Screen) -> Result<Self> {
        // Under Wayland the X server is XWayland, whose root window holds only
        // the X clients' pixels: a capture would stream a black desktop.
        ensure!(
            !super::wayland_session(),
            "Wayland 工作階段中 X11 只能看到 X 用戶端的視窗"
        );
        let (connection, screen_index) = x11rb::connect(None).context("連線 X11 顯示失敗")?;
        let setup = connection.setup();
        let root_screen = &setup.roots[screen_index];
        let root = root_screen.root;
        // Only the common 24/32-bit TrueColor layout is read as BGRA; anything
        // else would need a conversion this capture does not have.
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == root_screen.root_depth)
            .context("X 伺服器沒有根視窗深度對應的像素格式")?;
        ensure!(
            format.bits_per_pixel == 32
                && matches!(root_screen.root_depth, 24 | 32)
                && setup.image_byte_order == x11rb::protocol::xproto::ImageOrder::LSB_FIRST,
            "只支援 32 位小端 TrueColor 桌面"
        );
        let size = screen.width as usize * screen.height as usize * 4;
        let grabber = match connection
            .extension_information(x11rb::protocol::shm::X11_EXTENSION_NAME)
            .ok()
            .flatten()
        {
            Some(_) => match Segment::new(&connection, size) {
                Ok(segment) => Grabber::Shm(segment),
                Err(error) => {
                    tracing::debug!(error = %format!("{error:#}"), "MIT-SHM 不可用，改用普通 GetImage");
                    Grabber::Plain
                }
            },
            None => Grabber::Plain,
        };
        let cursor_available = connection
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        let damage = (|| -> Result<u32> {
            connection.damage_query_version(1, 1)?.reply()?;
            let id = connection.generate_id()?;
            connection
                .damage_create(id, root, ReportLevel::NON_EMPTY)?
                .check()?;
            Ok(id)
        })()
        .ok();
        Ok(Self {
            connection,
            root,
            grabber,
            cursor_available,
            last_cursor: None,
            damage,
            last_read: None,
            plain: Vec::new(),
            length: 0,
        })
    }

    pub fn name(&self) -> &'static str {
        match self.grabber {
            Grabber::Shm(_) => "X11 MIT-SHM",
            Grabber::Plain => "X11 GetImage",
        }
    }

    /// This connection is private to the grab. Clear the dirty region before
    /// requesting pixels, so a change during the read triggers another grab.
    fn changed(&mut self) -> Result<bool> {
        let Some(id) = self.damage else {
            return Ok(true);
        };
        let mut dirty = false;
        while let Some(event) = self.connection.poll_for_event()? {
            if matches!(event, x11rb::protocol::Event::DamageNotify(e) if e.damage == id) {
                dirty = true;
            }
        }
        if dirty
            && self
                .connection
                .damage_subtract(id, x11rb::NONE, x11rb::NONE)?
                .check()
                .is_err()
        {
            self.damage = None;
        }
        Ok(dirty)
    }

    pub fn grab(&mut self, screen: &Screen, cursor: bool, force: bool) -> Result<bool> {
        // XFixes cursor changes are independent of the root window's damage.
        let image = if cursor && self.cursor_available {
            self.connection
                .xfixes_get_cursor_image()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
        } else {
            None
        };
        let cursor_key = image.as_ref().map(|c| (c.cursor_serial, c.x, c.y));
        if !self.changed()?
            && !force
            && cursor_key == self.last_cursor
            && self
                .last_read
                .is_some_and(|at| at.elapsed() < Duration::from_millis(250))
        {
            return Ok(false);
        }
        self.last_read = None;
        let (x, y) = (
            i16::try_from(screen.left).context("顯示器座標超出 X11 範圍")?,
            i16::try_from(screen.top).context("顯示器座標超出 X11 範圍")?,
        );
        let (width, height) = (
            u16::try_from(screen.width).context("顯示器寬度超出 X11 範圍")?,
            u16::try_from(screen.height).context("顯示器高度超出 X11 範圍")?,
        );
        let length = usize::from(width) * usize::from(height) * 4;
        self.length = 0;
        match &self.grabber {
            Grabber::Shm(segment) => {
                ensure!(segment.size >= length, "共用記憶體小於所選顯示器");
                self.connection
                    .shm_get_image(
                        self.root,
                        x,
                        y,
                        width,
                        height,
                        !0,
                        ImageFormat::Z_PIXMAP.into(),
                        segment.id,
                        0,
                    )?
                    .reply()
                    .context("讀取螢幕畫面失敗")?;
            }
            Grabber::Plain => {
                let reply = self
                    .connection
                    .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, width, height, !0)?
                    .reply()
                    .context("讀取螢幕畫面失敗")?;
                ensure!(reply.data.len() >= length, "螢幕畫面資料不完整");
                self.plain = reply.data;
            }
        }
        self.length = length;
        self.last_cursor = cursor_key;
        if let Some(image) = image {
            let _ = self.draw_cursor(screen, image);
        }
        self.last_read = Some(Instant::now());
        Ok(true)
    }

    /// The latest picture, BGRA at the monitor's full size; the alpha byte is
    /// whatever X left in the padding.
    pub fn pixels(&self) -> &[u8] {
        match &self.grabber {
            Grabber::Shm(segment) => &segment.pixels()[..self.length],
            Grabber::Plain => &self.plain[..self.length],
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        match &mut self.grabber {
            Grabber::Shm(segment) => &mut segment.pixels_mut()[..self.length],
            Grabber::Plain => &mut self.plain[..self.length],
        }
    }

    fn draw_cursor(&mut self, screen: &Screen, image: GetCursorImageReply) -> Result<()> {
        let (width, height) = (i32::from(image.width), i32::from(image.height));
        ensure!(
            image.cursor_image.len() >= (width * height) as usize,
            "游標影像不完整"
        );
        let origin_x = i32::from(image.x) - i32::from(image.xhot) - screen.left;
        let origin_y = i32::from(image.y) - i32::from(image.yhot) - screen.top;
        let (screen_width, screen_height) = (screen.width as i32, screen.height as i32);
        let pixels = self.pixels_mut();
        for row in 0..height {
            let y = origin_y + row;
            if !(0..screen_height).contains(&y) {
                continue;
            }
            for column in 0..width {
                let x = origin_x + column;
                if !(0..screen_width).contains(&x) {
                    continue;
                }
                // Premultiplied ARGB, one u32 per pixel.
                let argb = image.cursor_image[(row * width + column) as usize];
                let alpha = argb >> 24;
                if alpha == 0 {
                    continue;
                }
                let offset = ((y * screen_width + x) * 4) as usize;
                let pixel = &mut pixels[offset..offset + 4];
                let inverse = 255 - alpha;
                for (channel, shift) in [(0usize, 0u32), (1, 8), (2, 16)] {
                    let over = (argb >> shift) & 0xff;
                    let under = u32::from(pixel[channel]);
                    pixel[channel] = (over + (under * inverse + 127) / 255).min(255) as u8;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an idle Xvfb display with XDamage and XFixes"]
    fn damage_and_cursor_changes_wake_a_still_desktop() -> Result<()> {
        let screen = &super::super::screens()?[0];
        let mut grab = Grab::open(screen)?;
        assert!(grab.damage.is_some() && grab.cursor_available);
        assert!(grab.grab(screen, false, true)?);
        assert!(!grab.grab(screen, false, false)?);
        assert!(grab.grab(screen, true, false)?);
        assert!(!grab.grab(screen, true, false)?);
        assert!(grab.grab(screen, false, false)?);
        assert!(grab.last_cursor.is_none());

        // A small window on the test display changes the root twice.
        let window = grab.connection.generate_id()?;
        grab.connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                grab.root,
                0,
                0,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &x11rb::protocol::xproto::CreateWindowAux::new().background_pixel(0xffffff),
            )?
            .check()?;
        grab.connection.map_window(window)?.check()?;
        assert!(grab.grab(screen, false, false)?);
        assert!(!grab.grab(screen, false, false)?);
        grab.connection.destroy_window(window)?.check()?;
        assert!(grab.grab(screen, false, false)?);
        assert!(!grab.grab(screen, false, false)?);
        assert!(grab.grab(screen, false, true)?);
        grab.damage = None;
        assert!(grab.grab(screen, false, false)?);
        Ok(())
    }
}
