unsafe extern "C" {
    fn fw_display_asleep(display: u32) -> bool;
    fn fw_remote_activity() -> u32;
    fn fw_power(viewing: bool) -> u32;
    fn fw_release_power(id: u32);
}
pub(crate) fn asleep(display: u32) -> bool {
    unsafe { fw_display_asleep(display) }
}

/// Declare one remote activity only when needed. This neither changes the
/// user's sleep settings nor sends a keystroke to the lock screen.
pub(crate) fn wake(id: u32) -> bool {
    if !asleep(id) {
        return true;
    }
    let Ok(_activity) = Request::remote_activity() else {
        return false;
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while asleep(id) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    let awake = !asleep(id);
    tracing::info!(display_id = id, awake, "Mac display wake requested");
    awake
}

pub(crate) struct Request(u32);
impl Request {
    fn remote_activity() -> anyhow::Result<Self> {
        let id = unsafe { fw_remote_activity() };
        anyhow::ensure!(id != 0, "無法向 macOS 回報遠端使用者活動");
        Ok(Self(id))
    }
    fn new(viewing: bool) -> anyhow::Result<Self> {
        let id = unsafe { fw_power(viewing) };
        anyhow::ensure!(id != 0, "無法暫停 Mac 自動睡眠");
        Ok(Self(id))
    }
    pub fn capture() -> anyhow::Result<Self> {
        Self::new(false)
    }
    pub fn viewing() -> anyhow::Result<Self> {
        Self::new(true)
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        unsafe { fw_release_power(self.0) }
    }
}

/// A virtual display can report awake while loginwindow still considers
/// the user inactive. PreventUserIdleDisplaySleep alone cannot wake it.
pub(super) struct LockedDisplay {
    _activity: Request,
    _display: Request,
}

impl LockedDisplay {
    pub(super) fn acquire() -> anyhow::Result<Self> {
        let activity = Request::remote_activity()?;
        let display = Request::viewing()?;
        tracing::info!("declared remote user activity for Mac lock screen");
        Ok(Self {
            _activity: activity,
            _display: display,
        })
    }
}
