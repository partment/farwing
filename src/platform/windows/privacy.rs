//! Windows 工作列預覽位於一般置頂視窗上方。隱私模式確認只剩指定的虛擬輸出後才生效。
//! 排除擷取的黑色視窗負責遮住切換過程，並在顯示裝置變動時重新檢查輸出。
use anyhow::{Context, Result, bail, ensure};
use std::{
    mem::size_of_val,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::{
            Dwm::{
                DWMWA_CLOAKED, DWMWA_EXCLUDED_FROM_PEEK, DwmGetWindowAttribute,
                DwmSetWindowAttribute,
            },
            Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH},
        },
        System::{
            LibraryLoader::GetModuleHandleW, Registry::HKEY_LOCAL_MACHINE,
            Threading::GetCurrentThreadId,
        },
        UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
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

// 除了目前的解析度，還要核對每一條實際輸出路徑，避免漏掉鏡像螢幕。
fn exclusive_output(
    identity: &str,
    path_count: usize,
    targets: &[super::display::topology::Target],
) -> bool {
    matches!(targets, [target] if path_count == 1
        && !identity.is_empty()
        && target.active && target.available
        && target.identity == identity
        && target.adapter_path.contains("#openuuycdisplay#"))
}

pub(crate) fn isolated(identity: &str) -> Result<bool> {
    let topology = super::display::topology::Topology::query(true)?;
    Ok(exclusive_output(
        identity,
        topology.paths.len(),
        &topology.metadata()?,
    ))
}

struct Output {
    identity: String,
    cancel: CancellationToken,
}

type Watch = Arc<Mutex<Option<Output>>>;

fn verify_output(watch: &Watch) {
    let current = watch.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(output) = current.as_ref()
        && !output.cancel.is_cancelled()
        && !matches!(isolated(&output.identity), Ok(true))
    {
        tracing::error!("private display isolation lost, ending remote session");
        output.cancel.cancel();
    }
}

pub(crate) struct Blackout {
    thread: u32,
    worker: Option<std::thread::JoinHandle<()>>,
    watch: Watch,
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
        Self::start(|hwnd| {
            ensure!(
                // WinEvent handles ordinary popups. The timer also covers missed notifications.
                unsafe { SetTimer(Some(hwnd), 1, 100, None) } != 0,
                "無法啟動螢幕隱私保護置頂計時器"
            );
            ensure!(
                unsafe { SetTimer(Some(hwnd), 2, 1000, None) } != 0,
                "無法啟動隱私顯示器檢查"
            );
            cover(hwnd)?;
            Ok(())
        })
    }

    pub(crate) fn watch(&self, identity: String, cancel: CancellationToken) -> Result<()> {
        let mut current = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(isolated(&identity)?, "無法確認實體螢幕已停止輸出");
        *current = Some(Output { identity, cancel });
        Ok(())
    }

    pub(crate) fn disarm(&self) {
        self.watch.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn start(show: impl FnOnce(HWND) -> Result<()> + Send + 'static) -> Result<Self> {
        let (ready, started) = std::sync::mpsc::channel();
        let watch = Watch::default();
        let output = watch.clone();
        let worker = std::thread::Builder::new()
            .name("privacy-blackout".into())
            .spawn(move || {
                let (hwnd, hooks) = match open(show) {
                    Ok(opened) => opened,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                let mut message = MSG::default();
                // 0 是 WM_QUIT，-1 是出错；两者都结束黑屏。
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                    if message.hwnd.is_invalid() && message.message == CHECK_Z_ORDER {
                        restore_topmost(hwnd);
                    } else if message.message == CHECK_OUTPUT
                        || (message.message == WM_TIMER && message.wParam.0 == 2)
                    {
                        verify_output(&output);
                    } else {
                        unsafe { DispatchMessageW(&message) };
                    }
                }
                if let Some(output) = output.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    output.cancel.cancel();
                }
                drop(hooks);
                let _ = unsafe { DestroyWindow(hwnd) };
            })?;
        match started.recv() {
            Ok(Ok(thread)) => Ok(Self {
                thread,
                worker: Some(worker),
                watch,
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
        self.disarm();
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

const CLASS: windows::core::PCWSTR = w!("OpenUUYC.Privacy.Blackout");
const CHECK_OUTPUT: u32 = WM_APP + 2;

fn open(show: impl FnOnce(HWND) -> Result<()>) -> Result<(HWND, [EventHook; 2])> {
    let hooks = [
        EventHook::install(EVENT_OBJECT_SHOW, EVENT_OBJECT_REORDER)?,
        EventHook::install(EVENT_OBJECT_UNCLOAKED, EVENT_OBJECT_UNCLOAKED)?,
    ];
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
            // Taskbar Peek otherwise fades unrelated windows, even topmost ones.
            let enabled = 1i32;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_EXCLUDED_FROM_PEEK,
                (&raw const enabled).cast(),
                size_of_val(&enabled) as u32,
            )
            .context("無法讓隱私保護視窗在工作列預覽時保持顯示")?;
        }
        ensure!(
            affinity == WDA_EXCLUDEFROMCAPTURE.0,
            "被控端無法把黑畫面視窗排除在畫面擷取之外"
        );
        show(hwnd)
    })();
    if let Err(error) = shown {
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    Ok((hwnd, hooks))
}

/// Resize only when the virtual desktop or its DPI changes.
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

// WinEvent is delivered on the installing thread. Queue the check there so
// SetWindowPos cannot re-enter a callback while the shell changes its Z order.
const CHECK_Z_ORDER: u32 = WM_APP + 1;

struct EventHook(HWINEVENTHOOK);

impl EventHook {
    fn install(first: u32, last: u32) -> Result<Self> {
        let hook = unsafe {
            SetWinEventHook(
                first,
                last,
                None,
                Some(window_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNTHREAD,
            )
        };
        ensure!(!hook.is_invalid(), "無法監看隱私保護視窗的顯示順序");
        Ok(Self(hook))
    }
}

impl Drop for EventHook {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

unsafe extern "system" fn window_event(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    // Raising an existing topmost window reports OBJID_CLIENT on the desktop,
    // not OBJID_WINDOW on the window being raised.
    let check = match event {
        EVENT_OBJECT_REORDER => window == unsafe { GetDesktopWindow() },
        EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => {
            object == 0 && !window.is_invalid() && unsafe { GetAncestor(window, GA_ROOT) } == window
        }
        _ => false,
    };
    if check {
        let _ = unsafe {
            PostThreadMessageW(GetCurrentThreadId(), CHECK_Z_ORDER, WPARAM(0), LPARAM(0))
        };
    }
}

// Bound the walk in case the order changes while it is being read.
fn windows_above(hwnd: HWND) -> impl Iterator<Item = HWND> {
    std::iter::successors(Some(hwnd), |&window| unsafe {
        GetWindow(window, GW_HWNDPREV).ok()
    })
    .skip(1)
    .take(256)
}

fn restore_topmost(hwnd: HWND) {
    // Hidden shell windows normally precede the first visible window. Avoid
    // changing Z order on every timer tick or fighting a second blackout.
    let obscured = windows_above(hwnd).any(|other| unsafe {
        if !IsWindowVisible(other).as_bool()
            || IsIconic(other).as_bool()
            || GetClassLongPtrW(other, GCW_ATOM) == GetClassLongPtrW(hwnd, GCW_ATOM)
        {
            return false;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            other,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of_val(&cloaked) as u32,
        );
        cloaked == 0
    });
    if !obscured && unsafe { IsWindowVisible(hwnd).as_bool() } {
        return;
    }
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
    if let Err(error) = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) } {
        tracing::debug!(%error, "privacy blackout raise failed");
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TIMER => {
            restore_topmost(hwnd);
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if let Err(error) = cover(hwnd) {
                tracing::debug!(%error, "privacy blackout refresh failed");
            }
            if message == WM_DISPLAYCHANGE {
                let _ = unsafe {
                    PostThreadMessageW(GetCurrentThreadId(), CHECK_OUTPUT, WPARAM(0), LPARAM(0))
                };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Result, ensure};

    #[test]
    fn privacy_requires_one_verified_virtual_output() {
        use super::exclusive_output;
        use crate::platform::display::topology::Target;

        let mut target = Target {
            identity: "private".into(),
            name: "OpenUUYC".into(),
            source: "DISPLAY1".into(),
            adapter: 0,
            adapter_path: r"\\?\root#openuuycdisplay#0000#{test}".into(),
            target: 1,
            source_adapter: 0,
            source_id: 0,
            active: true,
            available: true,
            virtual_provider: None,
            modes: vec![],
            preferred_mode: None,
            dpi: None,
        };
        let valid = |t: &Target| exclusive_output("private", 1, std::slice::from_ref(t));
        assert!(valid(&target));
        assert!(!exclusive_output("other", 1, &[target.clone()]));
        assert!(!exclusive_output("private", 0, &[]));
        // 同一個來源可鏡像到兩個輸出。即使只取得其中一個身分，也不能放行。
        assert!(!exclusive_output("private", 2, &[target.clone()]));
        let mut physical = target.clone();
        physical.adapter_path = r"\\?\pci#display#0001".into();
        assert!(!valid(&physical));
        assert!(!exclusive_output("private", 2, &[target.clone(), physical]));
        target.active = false;
        assert!(!valid(&target));
        target.active = true;
        target.available = false;
        assert!(!valid(&target));
    }

    #[test]
    fn privacy_output_loss_cancels_only_the_armed_session() {
        use super::*;
        let cancel = CancellationToken::new();
        let watch = Watch::default();
        let output = || Output {
            identity: String::new(),
            cancel: cancel.clone(),
        };
        *watch.lock().unwrap() = Some(output());
        watch.lock().unwrap().take();
        verify_output(&watch);
        assert!(!cancel.is_cancelled());
        *watch.lock().unwrap() = Some(output());
        verify_output(&watch);
        assert!(cancel.is_cancelled());
    }

    #[test]
    #[ignore = "read-only check on a Windows host with the OpenUUYC display driver"]
    fn privacy_driver_and_output_inventory() -> Result<()> {
        use crate::platform::display::{topology::Topology, virtual_driver::Driver};
        let _driver = Driver::open()?;
        let topology = Topology::query(true)?;
        let targets = topology.metadata()?;
        ensure!(!targets.is_empty(), "沒有活動顯示器");
        for target in &targets {
            let private = super::isolated(&target.identity)?;
            if topology.paths.len() != 1 || !target.adapter_path.contains("#openuuycdisplay#") {
                ensure!(!private, "實體或鏡像輸出被誤判為隱私顯示器");
            }
            eprintln!("active paths={}, isolated={private}", topology.paths.len());
        }
        Ok(())
    }

    // Use the real blackout thread but only put tiny windows outside the desktop.
    // No fallback timer: a missed WinEvent must fail this test.
    #[test]
    #[ignore = "requires an interactive Windows desktop with DWM"]
    fn topmost_popups_are_covered_without_polling() -> Result<()> {
        use super::*;
        use std::time::{Duration, Instant};

        let (send, receive) = std::sync::mpsc::channel();
        let blackout = Blackout::start(move |hwnd| {
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    -32000,
                    -32000,
                    2,
                    2,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE,
                )?;
            }
            send.send(hwnd.0 as usize)?;
            Ok(())
        })?;
        let shield = HWND(receive.recv()? as _);
        let popup = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("Static"),
                None,
                WS_POPUP,
                -32000,
                -32000,
                2,
                2,
                None,
                None,
                None,
                None,
            )?
        };
        let mut worst = Duration::ZERO;
        let result = (|| -> Result<()> {
            for i in 0..32 {
                let start = Instant::now();
                let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                if i == 0 {
                    flags |= SWP_SHOWWINDOW;
                }
                unsafe { SetWindowPos(popup, Some(HWND_TOPMOST), 0, 0, 0, 0, flags)? };
                while !windows_above(popup).any(|window| window == shield) {
                    ensure!(
                        start.elapsed() < Duration::from_millis(500),
                        "popup {i} was not covered"
                    );
                    std::thread::yield_now();
                }
                worst = worst.max(start.elapsed());
                ensure!(
                    unsafe { GetForegroundWindow() } != shield,
                    "blackout took focus"
                );
            }
            let mut affinity = 0;
            unsafe { GetWindowDisplayAffinity(shield, &mut affinity)? };
            ensure!(
                affinity == WDA_EXCLUDEFROMCAPTURE.0,
                "capture exclusion lost"
            );
            Ok(())
        })();
        let _ = unsafe { DestroyWindow(popup) };
        drop(blackout);
        eprintln!("32 topmost changes, max time to restore order: {worst:?}");
        result
    }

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
