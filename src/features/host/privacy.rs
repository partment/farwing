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

#[cfg(target_os = "macos")]
use crate::platform::macos::privacy::Speaker;
#[cfg(all(target_os = "macos", not(test)))]
use crate::platform::macos::privacy::{
    OutputTap, default_speaker, lock_screen, set_speaker_mute, speaker_changes,
};
#[cfg(windows)]
use crate::platform::windows::virtual_audio::{default_speaker, set_speaker_mute};
#[cfg(all(target_os = "macos", test))]
use isolated::{OutputTap, default_speaker, lock_screen, set_speaker_mute, speaker_changes};

#[cfg(target_os = "linux")]
fn default_speaker() -> Result<Option<(String, bool)>> {
    anyhow::bail!("此系統的被控端暫時不支援靜音")
}

#[cfg(target_os = "linux")]
fn set_speaker_mute(_: &str, _: bool) -> Result<()> {
    anyhow::bail!("此系統的被控端暫時不支援靜音")
}

#[cfg(windows)]
fn lock_screen() -> Result<()> {
    unsafe { windows::Win32::System::Shutdown::LockWorkStation()? };
    Ok(())
}

#[cfg(target_os = "linux")]
fn lock_screen() -> Result<()> {
    anyhow::bail!("此系統的被控端暫時不支援連線結束後鎖定螢幕")
}

// 旧记录只有一台设备，未静音时为 null。
fn restore_devices<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeSet<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Devices {
        Legacy(Option<String>),
        List(BTreeSet<String>),
    }
    Ok(match serde::Deserialize::deserialize(d)? {
        Devices::Legacy(device) => device.into_iter().collect(),
        Devices::List(devices) => devices,
    })
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Record {
    /// 记住静音的主控设备 ID。
    #[serde(default)]
    mute_controllers: BTreeSet<String>,
    /// 由我们静音、还没恢复的设备。
    #[serde(default, deserialize_with = "restore_devices")]
    restore: BTreeSet<String>,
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
    #[cfg(any(windows, target_os = "macos"))]
    watcher: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(target_os = "macos")]
    output_taps: Option<(String, Vec<OutputTap>)>,
    mute_failed: bool,
    /// 进行中的被控连接，不含远程协助。
    controlled: usize,
}

// 计数、设备调用和记录文件的改写都在这把锁里，恢复和新的静音不会交错。
static STATE: Mutex<State> = Mutex::new(State {
    holders: 0,
    #[cfg(any(windows, target_os = "macos"))]
    watcher: None,
    #[cfg(target_os = "macos")]
    output_taps: None,
    mute_failed: false,
    controlled: 0,
});

/// 一条连接对静音的持有，最后一个放手时恢复。会调用音频设备和读写文件，别放在异步线程上。
pub(crate) struct Hold(());

impl Hold {
    pub(crate) fn new() -> Result<Self> {
        let mut state = lock(&STATE);
        #[cfg(any(windows, target_os = "macos"))]
        if state.holders == 0 {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("speaker-mute".into())
                .spawn(move || follow_speaker(rx))?;
            state.watcher = Some(tx);
        }
        if let Err(error) = mute(&mut state) {
            state.mute_failed = true;
            if state.holders == 0 {
                #[cfg(any(windows, target_os = "macos"))]
                state.watcher.take();
                if let Err(error) = restore() {
                    tracing::warn!(%error, "host speaker rollback incomplete");
                }
            }
            return Err(error);
        }
        state.mute_failed = false;
        state.holders += 1;
        Ok(Self(()))
    }
    pub(crate) fn active(&self) -> bool {
        !lock(&STATE).mute_failed
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut state = lock(&STATE);
        state.holders -= 1;
        if state.holders == 0 {
            #[cfg(any(windows, target_os = "macos"))]
            state.watcher.take();
            #[cfg(target_os = "macos")]
            state.output_taps.take();
            state.mute_failed = false;
            if let Err(error) = restore() {
                tracing::warn!(%error, "host speaker mute not restored; retried on next start");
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
        failed: !record.restore.is_empty() && lock(&STATE).holders == 0,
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

#[cfg(windows)]
pub(super) fn private_screen_requested() -> Result<bool> {
    Ok(load()?.private_screen)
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
    if state.holders == 0 {
        restore()?;
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn follow_speaker(stop: std::sync::mpsc::Receiver<()>) {
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
    use std::time::{Duration, Instant};
    #[cfg(target_os = "macos")]
    let changed = speaker_changes();
    #[cfg(windows)]
    let changed = crate::platform::windows::virtual_audio::speaker_changes()
        .map_err(|error| tracing::warn!(%error, "speaker notifications unavailable"))
        .ok();
    let mut checked = None::<Instant>;
    loop {
        // 注册后立即核对一次，覆盖首次静音与注册之间的切换。定期补查漏掉的通知。
        if checked.is_none_or(|last| last.elapsed() >= Duration::from_secs(3))
            || changed.as_ref().is_some_and(|poll| poll())
        {
            let mut state = lock(&STATE);
            if state.holders == 0 || matches!(stop.try_recv(), Err(TryRecvError::Disconnected)) {
                return;
            }
            let result = mute(&mut state);
            if !state.mute_failed
                && let Err(error) = &result
            {
                tracing::warn!(%error, "could not mute the current speaker");
            }
            state.mute_failed = result.is_err();
            checked = Some(Instant::now());
        }
        if !matches!(
            stop.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

fn mute(_state: &mut State) -> Result<()> {
    let speaker = default_speaker()?.context("沒有可靜音的播放裝置")?;
    #[cfg(not(target_os = "macos"))]
    let (device, muted) = speaker;
    #[cfg(target_os = "macos")]
    let (device, muted) = match speaker {
        Speaker::Hardware { uid, muted } => {
            _state.output_taps.take();
            (uid, muted)
        }
        Speaker::Fixed { uid, streams } => {
            if _state.output_taps.as_ref().is_some_and(|(current, taps)| {
                current == &uid
                    && taps.len() == streams as usize
                    && taps.iter().all(OutputTap::active)
            }) {
                return Ok(());
            }
            _state.output_taps.take();
            // A failed stream drops every tap already created for this device.
            let taps = (0..streams)
                .map(|index| OutputTap::new(&uid, index))
                .collect::<Result<Vec<_>>>()?;
            _state.output_taps = Some((uid, taps));
            return Ok(());
        }
    };
    if muted {
        return Ok(());
    }
    // 只登记我们要改动的设备。断开或切换时保留尚未恢复的其他设备。
    update(|record| {
        record.restore.insert(device.clone());
    })?;
    set_speaker_mute(&device, true)
}

fn restore() -> Result<()> {
    let mut failure = None;
    for device in load()?.restore {
        match set_speaker_mute(&device, false) {
            Ok(()) => update(|record| {
                record.restore.remove(&device);
            })?,
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(all(test, target_os = "macos"))]
fn path() -> Result<PathBuf> {
    static TEST_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    Ok(TEST_FILE
        .get_or_init(|| {
            std::env::temp_dir().join(format!("OpenUUYC-privacy-{}.json", uuid::Uuid::new_v4()))
        })
        .clone())
}
#[cfg(not(all(test, target_os = "macos")))]
fn path() -> Result<PathBuf> {
    // 装成服务时和显示恢复记录一样，放在服务的受保护目录。
    if crate::platform::host_service::resident::is_owner()
        || crate::platform::host_service::vault::applies()?
    {
        return Ok(crate::platform::host_service::vault::root()?.join("privacy.json"));
    }
    Ok(crate::platform::paths::local_app_data()
        .context("本機設定資料夾不可用")?
        .join("OpenUUYC/privacy.json"))
}

fn load() -> Result<Record> {
    match std::fs::read(path()?) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("被控端隱私權設定記錄損壞"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(error) => Err(error.into()),
    }
}

/// 先写进磁盘再改名：静音前的恢复记录断电也留得住。
fn update(change: impl FnOnce(&mut Record)) -> Result<()> {
    let path = path()?;
    let mut record = load()?;
    change(&mut record);
    std::fs::create_dir_all(path.parent().context("被控端隱私權設定路徑無效")?)?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(&record)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, path)?;
    Ok(())
}

#[test]
fn speaker_recovery_accepts_old_records_and_retains_unavailable_endpoints() -> Result<()> {
    let empty: Record = serde_json::from_str(r#"{"restore":null}"#)?;
    assert!(empty.restore.is_empty());
    let mut record: Record = serde_json::from_str(r#"{"restore":"headset"}"#)?;
    record.restore.insert("speaker".into());
    let mut recovered: Record = serde_json::from_slice(&serde_json::to_vec(&record)?)?;
    assert!(recovered.restore.remove("speaker"));
    assert_eq!(recovered.restore, BTreeSet::from(["headset".to_owned()]));
    Ok(())
}

// Exercise the real policy, persistence and watcher without changing the
// developer's speakers or actually locking their login session.
#[cfg(all(test, target_os = "macos"))]
mod isolated {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    static LOCKS: AtomicUsize = AtomicUsize::new(0);
    static DEFAULT: AtomicUsize = AtomicUsize::new(0);
    static MUTED: Mutex<[bool; 3]> = Mutex::new([false, true, false]);

    pub(super) fn lock_screen() -> Result<()> {
        LOCKS.fetch_add(1, SeqCst);
        Ok(())
    }
    static TAPS: AtomicUsize = AtomicUsize::new(0);
    pub(super) struct OutputTap;
    impl OutputTap {
        pub(super) fn new(uid: &str, index: u32) -> Result<Self> {
            anyhow::ensure!(uid != "4" || index == 0, "simulated stream failure");
            TAPS.fetch_add(1, SeqCst);
            Ok(Self)
        }
        pub(super) fn active(&self) -> bool {
            true
        }
    }
    impl Drop for OutputTap {
        fn drop(&mut self) {
            TAPS.fetch_sub(1, SeqCst);
        }
    }
    pub(super) fn default_speaker() -> Result<Option<Speaker>> {
        let device = DEFAULT.load(SeqCst);
        let uid = device.to_string();
        Ok(Some(if device >= 3 {
            Speaker::Fixed { uid, streams: 2 }
        } else {
            Speaker::Hardware {
                uid,
                muted: lock(&MUTED)[device],
            }
        }))
    }
    pub(super) fn set_speaker_mute(uid: &str, muted: bool) -> Result<()> {
        lock(&MUTED)[uid.parse::<usize>()?] = muted;
        Ok(())
    }
    pub(super) fn speaker_changes() -> Option<impl Fn() -> bool> {
        let last = std::cell::Cell::new(DEFAULT.load(SeqCst));
        Some(move || {
            let now = DEFAULT.load(SeqCst);
            last.replace(now) != now
        })
    }

    #[test]
    fn last_connection_restores_speakers_and_locks_exactly_once() -> Result<()> {
        remember_auto_lock(true)?;
        remember_private_screen(true)?;
        remember_mute("one", true)?;
        assert!(settings("one").keep_mute);
        assert!(!settings("two").keep_mute);
        assert!(settings("two").private_screen);
        assert_eq!(LOCKS.load(SeqCst), 0);
        let sessions = (Controlled::new(), Controlled::new());
        let first = Hold::new()?;
        assert_eq!(*lock(&MUTED), [true, true, false]);
        DEFAULT.store(1, SeqCst);
        let second = Hold::new()?;
        DEFAULT.store(2, SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !lock(&MUTED)[2] {
            assert!(
                std::time::Instant::now() < deadline,
                "new default output was not muted"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop((first, sessions.0));
        assert_eq!(*lock(&MUTED), [true, true, true]);
        assert_eq!(LOCKS.load(SeqCst), 0);
        drop((second, sessions.1));
        assert_eq!(*lock(&MUTED), [false, true, false]);
        assert!(load()?.restore.is_empty());
        assert_eq!(LOCKS.load(SeqCst), 1);
        remember_auto_lock(false)?;
        drop(Controlled::new());
        assert_eq!(LOCKS.load(SeqCst), 1);
        // Simulate a crash after the restore record was flushed.
        mute(&mut lock(&STATE))?;
        recover()?;
        assert_eq!(*lock(&MUTED), [false, true, false]);
        // HDMI has no hardware mute. A partial failure must leave no tap
        // or hardware recovery record, and a second holder shares the taps.
        DEFAULT.store(4, SeqCst);
        assert!(Hold::new().is_err());
        assert_eq!(TAPS.load(SeqCst), 0);
        DEFAULT.store(3, SeqCst);
        let first = Hold::new()?;
        let second = Hold::new()?;
        assert_eq!(TAPS.load(SeqCst), 2);
        assert!(load()?.restore.is_empty());
        drop(first);
        assert_eq!(TAPS.load(SeqCst), 2);
        DEFAULT.store(0, SeqCst);
        mute(&mut lock(&STATE))?;
        assert_eq!(TAPS.load(SeqCst), 0);
        assert!(lock(&MUTED)[0]);
        DEFAULT.store(3, SeqCst);
        mute(&mut lock(&STATE))?;
        assert_eq!(TAPS.load(SeqCst), 2);
        drop(second);
        assert_eq!(TAPS.load(SeqCst), 0);
        assert_eq!(*lock(&MUTED), [false, true, false]);
        assert!(load()?.restore.is_empty());
        std::fs::remove_file(path()?)?;
        Ok(())
    }
}
