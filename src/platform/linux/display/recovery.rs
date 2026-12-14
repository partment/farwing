//! Process-bound recovery guard primitives. No display policy lives here.
//!
//! A process is named by its PID and its start time from `/proc/<pid>/stat`,
//! so a recycled PID never passes for the owner that wrote a journal.
use anyhow::{Context, Result, bail, ensure};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A process the guard waits on.
pub(crate) struct Handle {
    pid: u32,
    birth: u64,
}

/// Serializes display mutations between processes of the same user.
pub(crate) struct Serial(std::fs::File);
impl Serial {
    pub fn acquire() -> Result<Self> {
        let path = runtime_dir()?.join("display.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("無法開啟顯示操作鎖 {}", path.display()))?;
        loop {
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self(file));
            }
            let error = std::io::Error::last_os_error();
            ensure!(
                error.kind() == std::io::ErrorKind::Interrupted,
                "無法取得顯示操作鎖：{error}"
            );
        }
    }
}
impl Drop for Serial {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Where the lock and readiness markers live: per user, cleared at logout.
fn runtime_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map_or_else(crate::platform::paths::require_local_app_data, Ok)?;
    let directory = base.join("openuuyc");
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

/// Start time in clock ticks since boot, or `None` once the process is gone.
#[cfg(target_os = "macos")]
fn birth(pid: u32) -> Result<Option<u64>> {
    unsafe extern "C" {
        fn fw_birth(pid: u32) -> u64;
    }
    let value = unsafe { fw_birth(pid) };
    Ok((value != 0).then_some(value))
}
#[cfg(target_os = "linux")]
fn birth(pid: u32) -> Result<Option<u64>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // The command name is parenthesised and may itself contain spaces or
    // parentheses; fields resume after the last ')'. starttime is field 22,
    // the 20th after the name.
    let rest = stat.rsplit_once(')').context("無法解析處理程序狀態")?.1;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next().context("無法解析處理程序狀態")?;
    if state == "Z" || state == "X" {
        return Ok(None);
    }
    let start = fields.nth(18).context("無法解析處理程序啟動時間")?;
    Ok(Some(start.parse()?))
}

pub(crate) fn current_birth() -> Result<u64> {
    birth(std::process::id())?.context("無法讀取本處理程序啟動時間")
}
pub(crate) fn owner_alive(pid: u32, created: u64) -> Result<bool> {
    Ok(birth(pid)? == Some(created))
}
pub(crate) fn parent(pid: u32, created: u64) -> Result<Handle> {
    ensure!(owner_alive(pid, created)?, "顯示擁有者處理程序已更換");
    Ok(Handle {
        pid,
        birth: created,
    })
}
/// Wait up to `timeout` ms for the process to end.
pub(crate) fn exited(handle: &Handle, timeout: u32) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout));
    loop {
        if !owner_alive(handle.pid, handle.birth)? {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

fn ready_marker(token: &str) -> Result<PathBuf> {
    Ok(runtime_dir()?.join(format!("display-recovery.{token}.ready")))
}
pub(crate) fn start_guard(token: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let marker = ready_marker(token)?;
    let _ = std::fs::remove_file(&marker);
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(["display-recovery", token])
        // Its own process group, so a Ctrl+C aimed at the owner in a
        // terminal does not also take down the guard meant to outlive it.
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if marker.exists() {
            let _ = std::fs::remove_file(&marker);
            // The guard outlives this call; reap it from a thread so it does
            // not linger as a zombie once it finishes.
            std::thread::spawn(move || child.wait());
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!("顯示恢復守護尚未準備好：{status}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("顯示恢復守護尚未準備好：逾時")
}
pub(crate) fn ready(token: &str) -> Result<()> {
    std::fs::write(ready_marker(token)?, [])?;
    Ok(())
}
