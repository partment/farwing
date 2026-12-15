//! Startup and handoff for the optional Windows launcher.
use anyhow::Result;
#[cfg(windows)]
use openuuyc_bootstrap::{Ready, Runtime};
#[cfg(windows)]
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
#[cfg(windows)]
static RUNTIME: OnceLock<Runtime> = OnceLock::new();
#[cfg(windows)]
static READY: Mutex<Option<Ready>> = Mutex::new(None);
#[cfg(windows)]
static STARTED: AtomicBool = AtomicBool::new(false);

/// Called before argument parsing, logging or application worker creation.
#[cfg(windows)]
pub fn initialize() -> Result<()> {
    *READY.lock().unwrap_or_else(|e| e.into_inner()) = Ready::from_environment()?;
    if let Some(runtime) = Runtime::enter()? {
        let _ = RUNTIME.set(runtime);
    }
    Ok(())
}
#[cfg(windows)]
pub(crate) fn cached() -> bool {
    RUNTIME.get().is_some()
}
#[cfg(windows)]
pub fn ready() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(runtime) = RUNTIME.get() {
        if let Err(error) = runtime.ready() {
            tracing::warn!(%error,"runtime launch record unavailable");
        }
    }
    handoff();
    let _ = std::thread::Builder::new()
        .name("runtime-cleanup".into())
        .spawn(|| {
            if let Err(error) = RUNTIME
                .get()
                .map_or_else(openuuyc_bootstrap::collect, Runtime::collect)
            {
                tracing::debug!(%error,"runtime cleanup deferred");
            }
        });
}
#[cfg(windows)]
pub fn handoff() {
    if let Some(ready) = READY.lock().unwrap_or_else(|e| e.into_inner()).take() {
        if let Err(error) = ready.signal() {
            tracing::warn!(%error,"launcher handoff unavailable");
        }
    }
}

// Non-Windows builds have no cached runtime or launcher to signal.
#[cfg(not(windows))]
pub fn initialize() -> Result<()> {
    // 必须在解析参数、开线程之前跑：它改写的是本进程的环境变量，子进程
    //（终端里的 shell、打开的文件）都会继承。
    #[cfg(target_os = "linux")]
    crate::platform::linux::gamescope::initialize_environment();
    Ok(())
}
#[cfg(not(windows))]
pub fn ready() {}
#[cfg(not(windows))]
pub fn handoff() {}
