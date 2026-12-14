//! 黑屏防护：用不会被采集的黑色窗口盖住被控端的所有显示器。
//!
//! 桌面复制、WGC 和屏幕 DC 都会跳过 `WDA_EXCLUDEFROMCAPTURE` 窗口，所以主控端照常
//! 看到桌面，被控端本机只看到黑色。窗口不接收鼠标，远端注入的点击直接落到下面的程序。
use anyhow::{Context, Result, bail, ensure};
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH},
        System::{
            LibraryLoader::GetModuleHandleW, Registry::HKEY_LOCAL_MACHINE,
            Threading::GetCurrentThreadId,
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::w,
};

/// 2004（19041）之前的 Windows 把 `WDA_EXCLUDEFROMCAPTURE` 当成 `WDA_MONITOR`，
/// 主控端会跟着看到黑色，所以旧系统不开放。
pub(crate) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        super::device_profile::registry_string(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "CurrentBuildNumber",
        )
        .ok()
        .and_then(|build| build.parse::<u32>().ok())
        .is_some_and(|build| build >= 19041)
    })
}

/// 黑屏窗口和它的消息线程；drop 时关闭窗口，显示器恢复原样。
pub(crate) struct Blackout {
    thread: u32,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Blackout {
    pub(crate) fn new() -> Result<Self> {
        ensure!(
            supported(),
            "被控端需要 Windows 10 2004 或更新版本才能使用螢幕隱私保護"
        );
        use super::host_service::process;
        let session = process::session(std::process::id())?;
        ensure!(
            session != 0 && session == process::active_session(),
            "被控端程式不在目前顯示的桌面工作階段中"
        );
        let (ready, started) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("privacy-blackout".into())
            .spawn(move || {
                let hwnd = match open() {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                let mut message = MSG::default();
                // 0 是 WM_QUIT，-1 是出错；两者都结束黑屏。
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                    unsafe { DispatchMessageW(&message) };
                }
                let _ = unsafe { DestroyWindow(hwnd) };
            })?;
        match started.recv() {
            Ok(Ok(thread)) => Ok(Self {
                thread,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                bail!("螢幕隱私保護執行緒意外結束")
            }
        }
    }
}

impl Drop for Blackout {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

const CLASS: windows::core::PCWSTR = w!("OpenUUYC.Privacy.Blackout");

fn open() -> Result<HWND> {
    // 物理像素坐标：一个窗口铺满整个虚拟桌面，混合缩放的多显示器也不留缝。
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let instance = unsafe { GetModuleHandleW(None)? };
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    ensure!(
        *REGISTERED.get_or_init(|| unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: CLASS,
                ..Default::default()
            }) != 0
        }),
        "無法註冊螢幕隱私保護視窗"
    );
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS,
            w!("OpenUUYC 螢幕隱私保護"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .context("建立黑畫面視窗")?
    };
    // 先确认排除采集再显示，否则主控端也会看到黑色。
    let shown = (|| -> Result<()> {
        let mut affinity = 0;
        unsafe {
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)
                .context("設定黑畫面視窗不透明")?;
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
                .context("把黑畫面視窗排除在畫面擷取之外")?;
            GetWindowDisplayAffinity(hwnd, &mut affinity).context("讀取黑畫面視窗擷取屬性")?;
        }
        ensure!(
            affinity == WDA_EXCLUDEFROMCAPTURE.0,
            "被控端無法把黑畫面視窗排除在畫面擷取之外"
        );
        ensure!(
            unsafe { SetTimer(Some(hwnd), 1, 500, None) } != 0,
            "無法啟動螢幕隱私保護置頂計時器"
        );
        cover(hwnd)?;
        Ok(())
    })();
    if let Err(error) = shown {
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    Ok(hwnd)
}

/// 铺满虚拟桌面并放到最上层。开始菜单、通知等置顶窗口弹出后，计时器会把它压回去。
fn cover(hwnd: HWND) -> windows::core::Result<()> {
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TIMER | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if let Err(error) = cover(hwnd) {
                tracing::debug!(%error, "privacy blackout refresh failed");
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Result, ensure};

    /// 本机屏幕会黑约半秒；只在真实桌面手动跑。采集到的画面不能跟着变黑。
    #[test]
    #[ignore = "blacks out the local screen for about half a second"]
    fn capture_still_sees_the_desktop() -> Result<()> {
        let before = sample()?;
        ensure!(
            before.iter().any(|value| *value > 16),
            "桌面本身接近全黑，無法判斷"
        );
        let blackout = super::Blackout::new()?;
        std::thread::sleep(std::time::Duration::from_millis(500));
        let during = sample();
        drop(blackout);
        let during = during?;
        let changed = before
            .iter()
            .zip(&during)
            .filter(|(a, b)| a.abs_diff(**b) > 48)
            .count();
        ensure!(
            changed * 10 < before.len(),
            "擷取畫面被黑畫面視窗遮住：{changed}/{} 個通道變化",
            before.len()
        );
        Ok(())
    }

    /// 整个虚拟桌面缩成 64×36 的 BGRA。WDA_EXCLUDEFROMCAPTURE 对屏幕 DC 和桌面复制一样生效。
    fn sample() -> Result<Vec<u8>> {
        use windows::Win32::{Graphics::Gdi::*, UI::HiDpi::*, UI::WindowsAndMessaging::*};
        const WIDTH: i32 = 64;
        const HEIGHT: i32 = 36;
        let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, WIDTH, HEIGHT);
            let old = SelectObject(memory, bitmap.into());
            SetStretchBltMode(memory, HALFTONE);
            let copied = StretchBlt(
                memory,
                0,
                0,
                WIDTH,
                HEIGHT,
                Some(screen),
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
                SRCCOPY,
            );
            // GetDIBits 要求位图不在任何 DC 里。
            SelectObject(memory, old);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: WIDTH,
                    biHeight: -HEIGHT,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                HEIGHT as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            ensure!(copied.as_bool() && lines == HEIGHT, "讀取螢幕畫面失敗");
        }
        Ok(pixels)
    }
}
