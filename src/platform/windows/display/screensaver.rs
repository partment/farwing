//! Windows 在螢幕保護程式佔用桌面時可能拒絕 SetDisplayConfig。
//! 只在建立已授權的遠端顯示器前喚醒，不改動鎖定、密碼或電源設定。
use super::super::{host_service::process, input::system};
use super::topology;
use anyhow::{Context, Result, ensure};
use std::{thread, time::Duration};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::MOUSEEVENTF_MOVE,
    WindowsAndMessaging::{
        GetCursorPos, SPI_GETBLOCKSENDINPUTRESETS, SPI_GETSCREENSAVERRUNNING,
        SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    },
};

fn flag(action: SYSTEM_PARAMETERS_INFO_ACTION) -> Result<bool> {
    let mut value = 0i32;
    unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some((&raw mut value).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
    }
    Ok(value != 0)
}

fn running() -> Result<bool> {
    flag(SPI_GETSCREENSAVERRUNNING).context("無法查詢 Windows 螢幕保護程式狀態")
}

fn cursor() -> Option<(i32, i32)> {
    let mut point = windows::Win32::Foundation::POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

// 零位移可能被 Windows 忽略。兩次移動要隔開，才不會被合併成一次零位移。
fn move_to_wake(
    active: impl Fn() -> bool,
    position: impl Fn() -> Option<(i32, i32)>,
    mut send: impl FnMut(i32, i32) -> Result<()>,
    sleep: impl FnOnce(Duration),
) -> Result<()> {
    let before = position();
    let (x, y) = before.unwrap_or_default();
    // 避免游標停在主螢幕左上角時，第一次移動就被邊界擋住。
    let dx = if x < 12 { 6 } else { -6 };
    let dy = if y < 12 { 6 } else { -6 };
    ensure!(active(), "顯示操作已取消");
    send(dx, dy)?;
    let moved = position();
    sleep(Duration::from_millis(30));
    ensure!(active(), "顯示操作已取消");
    // 切回登入桌面後，原桌面的 GetCursorPos 會失敗。此時或有人移動
    // 滑鼠時，都不要再把游標拉回去。
    let after = position();
    let cursor_moved = before.zip(after).map(|(start, end)| start != end);
    let reverse = moved.is_some() && after == moved;
    if reverse {
        send(-dx, -dy)?;
    }
    tracing::info!(?cursor_moved, reverse, "screen saver wake motion submitted");
    Ok(())
}

fn wake(active: &impl Fn() -> bool) -> Result<()> {
    // 僅在發出喚醒事件時持有桌面，讓 Windows 能立即收回螢幕保護程式的桌面。
    let mut desktop = system::Desktop::new()?;
    let (handle, name) = desktop.changed()?.context("找不到輸入桌面")?;
    desktop.switch(handle, name)?;
    ensure!(active(), "顯示工作階段已結束");
    if !running()? {
        return Ok(());
    }
    move_to_wake(
        active,
        cursor,
        |dx, dy| {
            ensure!(
                !flag(SPI_GETBLOCKSENDINPUTRESETS)?,
                "Windows 不允許以遠端輸入喚醒螢幕保護程式"
            );
            system::mouse(dx, dy, 0, MOUSEEVENTF_MOVE)
        },
        thread::sleep,
    )
}

pub(crate) fn prepare(requested: impl Fn() -> bool + Send + 'static) -> Result<()> {
    if !running()? {
        return Ok(());
    }
    // SetThreadDesktop 不能在可能已建立視窗的共用工作執行緒上操作。
    thread::Builder::new()
        .name("display-wake".into())
        .spawn(move || {
            let session = process::session(std::process::id())?;
            let active = || session != 0 && session == process::active_session() && requested();
            tracing::info!("waking screen saver before virtual display creation");
            wait_for_exit(&active, running, || wake(&active), thread::sleep)?;
            wait_for_access(active, topology::access_denied, thread::sleep)
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("喚醒顯示器的工作執行緒中斷"))?
}

fn wait_for_exit(
    active: impl Fn() -> bool,
    mut running: impl FnMut() -> Result<bool>,
    mut wake: impl FnMut() -> Result<()>,
    sleep: impl Fn(Duration),
) -> Result<()> {
    for tick in 0..=60 {
        ensure!(active(), "顯示操作已取消");
        if !running()? {
            tracing::info!(poll_ms = tick * 50, "screen saver no longer active");
            return Ok(());
        }
        if tick == 0 {
            wake()?;
        }
        if tick < 60 {
            sleep(Duration::from_millis(50));
        }
    }
    anyhow::bail!("Windows 螢幕保護程式仍在執行，無法切換顯示器")
}

fn wait_for_access(
    active: impl Fn() -> bool,
    mut denied: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> Result<()> {
    // Winlogon 切回登入桌面時仍可能短暫拒絕存取。只重試 SDC_VALIDATE，
    // 不重播新增螢幕或 SDC_APPLY。
    for tick in 0..=20 {
        ensure!(active(), "顯示操作已取消");
        if !denied() {
            return Ok(());
        }
        if tick < 20 {
            sleep(Duration::from_millis(50));
        }
    }
    anyhow::bail!("螢幕保護程式已結束，但 Windows 仍拒絕存取顯示桌面（錯誤碼 5）")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_moves_twice_with_a_gap_even_at_screen_edges() -> Result<()> {
        for (start, delta) in [
            ((0, 0), (6, 6)),
            ((900, 600), (-6, -6)),
            ((0, 400), (6, -6)),
        ] {
            let pos = std::cell::Cell::new(start);
            let mut events = Vec::new();
            let time = std::cell::Cell::new(Duration::ZERO);
            move_to_wake(
                || true,
                || Some(pos.get()),
                |dx, dy| {
                    events.push((time.get().as_millis(), dx, dy));
                    let (x, y) = pos.get();
                    pos.set((x + dx, y + dy));
                    Ok(())
                },
                |delay| time.set(delay),
            )?;
            let (dx, dy) = delta;
            assert_eq!(events, [(0, dx, dy), (30, -dx, -dy)]);
            assert_eq!(pos.get(), start);
        }
        Ok(())
    }

    #[test]
    fn never_pull_pointer_back_after_desktop_change_user_motion_or_cancellation() {
        for (active, after) in [
            (true, None),
            (true, Some((900, 900))),
            (false, Some((6, 6))),
        ] {
            let pos = std::cell::Cell::new(Some((0, 0)));
            let requested = std::cell::Cell::new(true);
            let mut events = Vec::new();
            let result = move_to_wake(
                || requested.get(),
                || pos.get(),
                |dx, dy| {
                    events.push((dx, dy));
                    pos.set(Some((dx, dy)));
                    Ok(())
                },
                |_| {
                    requested.set(active);
                    pos.set(after);
                },
            );
            assert_eq!(result.is_ok(), active);
            assert_eq!(events, [(6, 6)]);
        }
    }

    #[test]
    fn no_wake_when_locked_without_screen_saver() -> Result<()> {
        wait_for_exit(|| true, || Ok(false), || panic!(), |_| panic!())
    }

    #[test]
    fn wait_for_both_saver_exit_and_winlogon_transition() -> Result<()> {
        let mut ticks = 0;
        let mut events = 0;
        wait_for_exit(
            || true,
            || {
                ticks += 1;
                Ok(ticks <= 2)
            },
            || {
                events += 1;
                Ok(())
            },
            |_| {},
        )?;
        assert_eq!(events, 1);
        let mut checks = 0;
        wait_for_access(
            || true,
            || {
                checks += 1;
                checks <= 3
            },
            |_| {},
        )?;
        assert_eq!(checks, 4);
        Ok(())
    }

    #[test]
    fn stuck_saver_gets_one_wake_and_never_proceeds() {
        let mut events = 0;
        let result = wait_for_exit(
            || true,
            || Ok(true),
            || {
                events += 1;
                Ok(())
            },
            |_| {},
        );
        assert!(result.is_err());
        assert_eq!(events, 1);
    }

    #[test]
    fn persistent_denial_stops_before_virtual_display_creation() {
        let mut waited = Duration::ZERO;
        let result = wait_for_access(|| true, || true, |delay| waited += delay);
        assert!(result.is_err());
        assert_eq!(waited, Duration::from_secs(1));
    }

    #[test]
    fn cancellation_prevents_further_input_and_validation() {
        let active = std::cell::Cell::new(true);
        let mut events = 0;
        let result = wait_for_exit(
            || active.get(),
            || Ok(true),
            || {
                events += 1;
                Ok(())
            },
            |_| active.set(false),
        );
        assert!(result.is_err());
        assert_eq!(events, 1);
        assert!(wait_for_access(|| false, || panic!(), |_| panic!()).is_err());
        let active = std::cell::Cell::new(true);
        let result = wait_for_access(|| active.get(), || true, |_| active.set(false));
        assert!(result.unwrap_err().to_string().contains("取消"));
    }

    #[test]
    fn rejected_wake_does_not_retry() {
        let result = wait_for_exit(
            || true,
            || Ok(true),
            || anyhow::bail!("拒絕喚醒"),
            |_| panic!(),
        );
        assert_eq!(result.unwrap_err().to_string(), "拒絕喚醒");
    }

    #[test]
    #[ignore = "read-only check of the current Windows desktop, never sends input"]
    fn current_saver_and_display_access() -> Result<()> {
        let saver = running()?;
        let blocked = flag(SPI_GETBLOCKSENDINPUTRESETS)?;
        let denied = topology::access_denied();
        eprintln!("screen saver running={saver}, wake blocked={blocked}, access denied={denied}");
        Ok(())
    }
}
