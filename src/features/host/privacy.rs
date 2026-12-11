//! 被控端隐私设置，照官方：被控时静音按主控设备记住，被控时黑屏和远程结束后锁屏是全局的。
//! 远程协助时被控端前面有人，三项都不自动套用。
//!
//! - 静音（SimpleAction 14 开、16 关）：记住静音的主控连着时，交互用户的默认播放设备保持
//!   静音，最后一条静音的连接结束时恢复；桌面声音在静音之前采集，主控端照样听得到。官方
//!   「远程结束后不恢复」（17/18）不支持，一律恢复。静音前先写恢复记录，程序意外退出或远程
//!   关机后，下次启动由 `recover` 补上。
//! - 黑屏（PrivateScreenSetting RPC）：开关时记住，之后每条被控连接开始时自动黑屏。
//! - 锁屏（SimpleAction 19，value 2 开、1 关）：最后一条被控连接结束时锁屏。
use super::lock;
use anyhow::{Context, Result};
use std::{collections::BTreeSet, io::Write, path::PathBuf, sync::Mutex};

#[cfg(windows)]
use crate::platform::windows::virtual_audio::{default_speaker, set_speaker_mute};

#[cfg(not(windows))]
fn default_speaker() -> Result<Option<(String, bool)>> {
    anyhow::bail!("此系统的被控端暂不支持静音")
}

#[cfg(not(windows))]
fn set_speaker_mute(_: &str, _: bool) -> Result<()> {
    anyhow::bail!("此系统的被控端暂不支持静音")
}

#[cfg(windows)]
fn lock_screen() -> Result<()> {
    unsafe { windows::Win32::System::Shutdown::LockWorkStation()? };
    Ok(())
}

#[cfg(not(windows))]
fn lock_screen() -> Result<()> {
    anyhow::bail!("此系统的被控端暂不支持远程结束后锁屏")
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Record {
    /// 记住静音的主控设备 ID。
    #[serde(default)]
    mute_controllers: BTreeSet<String>,
    /// 由我们静音、还没恢复的设备。
    #[serde(default)]
    restore: Option<String>,
    #[serde(default)]
    private_screen: bool,
    #[serde(default)]
    auto_lock: bool,
}

/// 一台主控看到的设置（官方 SettingMetric）。
#[derive(Clone, Copy, Default)]
pub(crate) struct Settings {
    pub(crate) keep_mute: bool,
    pub(crate) private_screen: bool,
    pub(crate) auto_lock: bool,
    pub(crate) failed: bool,
}

struct State {
    holders: usize,
    /// 这一轮由我们静音的设备；本来就静音时为 None，结束时不动它。
    muted: Option<String>,
    /// 进行中的被控连接，不含远程协助。
    controlled: usize,
}

// 计数、设备调用和记录文件的改写都在这把锁里，恢复和新的静音不会交错。
static STATE: Mutex<State> = Mutex::new(State {
    holders: 0,
    muted: None,
    controlled: 0,
});

/// 一条连接对静音的持有，最后一个放手时恢复。会调用音频设备和读写文件，别放在异步线程上。
pub(crate) struct Hold(());

impl Hold {
    pub(crate) fn new() -> Result<Self> {
        let mut state = lock(&STATE);
        if state.holders == 0 {
            state.muted = mute()?;
            tracing::info!(restore = state.muted.is_some(), "host speaker muted");
        }
        state.holders += 1;
        Ok(Self(()))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut state = lock(&STATE);
        state.holders -= 1;
        if state.holders == 0
            && let Some(device) = state.muted.take()
        {
            match restore(&device) {
                Ok(()) => tracing::info!("host speaker mute restored"),
                Err(error) => {
                    tracing::warn!(%error, "host speaker mute not restored; retried on next start")
                }
            }
        }
    }
}

/// 一条被控连接，不含远程协助。最后一条结束时，开了远程结束后锁屏就锁屏；结束时会读记录
/// 文件、锁屏，别放在异步线程上。
pub(crate) struct Controlled(());

impl Controlled {
    pub(crate) fn new() -> Self {
        lock(&STATE).controlled += 1;
        Self(())
    }
}

impl Drop for Controlled {
    fn drop(&mut self) {
        let mut state = lock(&STATE);
        state.controlled -= 1;
        if state.controlled == 0 && load().is_ok_and(|record| record.auto_lock) {
            match lock_screen() {
                Ok(()) => tracing::info!("host locked after the remote session"),
                Err(error) => tracing::warn!(%error, "host auto lock failed"),
            }
        }
    }
}

/// 这台主控看到的设置。读不到记录时当作都没开。记录文件整个改名替换，不会读到一半。
pub(crate) fn settings(controller: &str) -> Settings {
    let record = match load() {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(%error, "host privacy settings unreadable");
            return Settings { failed: true, ..Default::default() };
        }
    };
    Settings {
        keep_mute: !controller.is_empty() && record.mute_controllers.contains(controller),
        private_screen: record.private_screen,
        auto_lock: record.auto_lock,
        failed: false,
    }
}

/// 为这台主控记住或忘掉静音。主控设备 ID 未知时只影响这次连接。
pub(crate) fn remember_mute(controller: &str, enable: bool) -> Result<()> {
    if controller.is_empty() {
        return Ok(());
    }
    let _state = lock(&STATE);
    update(|record| {
        if enable {
            record.mute_controllers.insert(controller.to_owned());
        } else {
            record.mute_controllers.remove(controller);
        }
    })
}

pub(crate) fn remember_private_screen(enable: bool) -> Result<()> {
    let _state = lock(&STATE);
    update(|record| record.private_screen = enable)
}

pub(crate) fn remember_auto_lock(enable: bool) -> Result<()> {
    let _state = lock(&STATE);
    update(|record| record.auto_lock = enable)
}

/// 启动时补恢复上次没来得及恢复的静音。
pub(crate) fn recover() -> Result<()> {
    let state = lock(&STATE);
    if state.holders == 0
        && let Some(device) = load()?.restore
    {
        restore(&device)?;
    }
    Ok(())
}

fn mute() -> Result<Option<String>> {
    let leftover = load()?.restore;
    let (device, muted) = default_speaker()?.context("没有可静音的播放设备")?;
    // 上次意外退出时留下的静音：同一台接着算我们的，别台先恢复。
    if let Some(old) = &leftover
        && *old != device
        && let Err(error) = set_speaker_mute(old, false)
    {
        tracing::warn!(%error, "previous host speaker mute not restored");
    }
    if muted && leftover.as_ref() != Some(&device) {
        if leftover.is_some() {
            update(|record| record.restore = None)?;
        }
        return Ok(None);
    }
    update(|record| record.restore = Some(device.clone()))?;
    if let Err(error) = set_speaker_mute(&device, true) {
        let _ = update(|record| record.restore = None);
        return Err(error);
    }
    Ok(Some(device))
}

fn restore(device: &str) -> Result<()> {
    set_speaker_mute(device, false)?;
    update(|record| record.restore = None)
}

fn path() -> Result<PathBuf> {
    // 装成服务时和显示恢复记录一样，放在服务的受保护目录。
    if crate::platform::host_service::resident::is_owner()
        || crate::platform::host_service::vault::applies()?
    {
        return Ok(crate::platform::host_service::vault::root()?.join("privacy.json"));
    }
    Ok(crate::platform::paths::local_app_data()
        .context("本地配置目录不可用")?
        .join("OpenUUYC/privacy.json"))
}

fn load() -> Result<Record> {
    match std::fs::read(path()?) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("被控端隐私设置记录损坏"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(error) => Err(error.into()),
    }
}

/// 先写进磁盘再改名：静音前的恢复记录断电也留得住。
fn update(change: impl FnOnce(&mut Record)) -> Result<()> {
    let path = path()?;
    let mut record = load()?;
    change(&mut record);
    std::fs::create_dir_all(path.parent().context("被控端隐私设置路径无效")?)?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(&record)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, path)?;
    Ok(())
}
