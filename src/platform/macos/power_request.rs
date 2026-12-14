unsafe extern "C" {
    fn fw_display_asleep(display: u32) -> bool;
    fn fw_wake_display() -> bool;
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
    if !unsafe { fw_wake_display() } {
        return false;
    }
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
