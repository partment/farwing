//! Source OLE objects stay on one STA; remote providers are thread-safe COM objects.
//! COM callbacks may pump the calling thread's messages;
//! no RefCell borrow or application mutex is held across a call into OLE/network.
use super::formats::{self, Format};
use super::*;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Seek, SeekFrom},
    mem::ManuallyDrop,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HRESULT, Interface, Ref, implement},
};
#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "OleIsCurrentClipboard"]
    fn ole_is_current(object: *mut std::ffi::c_void) -> HRESULT;
}
fn is_current(object: &IDataObject) -> bool {
    unsafe { ole_is_current(object.as_raw()) == S_OK }
}
fn clipboard_retry<T>(
    mut action: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for attempt in 0..10 {
        match action() {
            Err(error) if error.code() == HRESULT(0x800401D0u32 as i32) && attempt < 9 => {
                std::thread::sleep(Duration::from_millis(10))
            }
            result => return result,
        }
    }
    unreachable!()
}

const REMOTE_MARKER: &str = "OpenUUYC.Clipboard.Remote";
const WAKE: u32 = WM_APP + 73;
const RETRY: usize = 1;
/// 剪贴板被别的程序占着时，隔这么久再试一次，最多试这么多次（合起来几秒）。
const RETRY_MS: u32 = 50;
const RETRY_LIMIT: u32 = 40;
/// 剪贴板被占用时没做成的那件事，定时器到点重做。只留最新的一件：后来的本地复制让
/// 还没挂上来的远端清单作废，后来的远端清单也让还没读成的本地复制作废。
enum Deferred {
    // 序号去重只用于新的通知。重试这一次复制时，继续完成尚未入队的会话。
    Announce(u32, Vec<(Weak<Inner>, u64)>),
    Offer(IDataObject, Arc<RemoteOffer>),
    /// 会话刚接通，要把接通之前就在的内容报给它，见 `greet`。
    Greet(Weak<Inner>, u64),
}
pub(super) enum Command {
    Activate(Weak<Inner>),
    DropFiles(
        Arc<super::drag::Submission>,
        PreparedFiles,
        ClipboardFormatListRequestKind,
    ),
    Remove(u64),
    Offer(
        Weak<Inner>,
        u64,
        Vec<ClipboardFormat>,
        Option<ClipboardFormatListRequestKind>,
        Option<u64>,
    ),
    Request(Weak<Inner>, u64, i64, ClipboardRequestKind),
    Text(Weak<Inner>, u64, i64, String),
    PublishFiles(
        Weak<Inner>,
        u64,
        PreparedFiles,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
}
struct Worker {
    sender: SyncSender<Command>,
    hwnd: isize,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
static WORKER: OnceLock<std::result::Result<Worker, String>> = OnceLock::new();
thread_local! {static STATE:RefCell<Option<State>>=const{RefCell::new(None)};static WRITING:Cell<bool>=const{Cell::new(false)};}
// OLE 等远端数据时必须继续派发消息。禁止同一线程在取数途中又回到远端取数。
thread_local! { static FETCHING: Cell<bool> = const { Cell::new(false) }; }
struct FetchGuard;
impl FetchGuard {
    fn enter() -> windows::core::Result<Self> {
        if FETCHING.with(|busy| busy.replace(true)) {
            return Err(DV_E_FORMATETC.into());
        }
        Ok(Self)
    }
}
impl Drop for FetchGuard {
    fn drop(&mut self) {
        FETCHING.with(|busy| busy.set(false));
    }
}
struct Writing(bool);
impl Writing {
    fn new() -> Self {
        Self(WRITING.with(|w| w.replace(true)))
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        WRITING.with(|w| w.set(self.0));
    }
}
/// 这张表里那份清单是哪条路发出去的，决定本地剪贴板变了之后它还能不能用。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Clipboard,
    Drag,
}
struct State {
    receiver: Receiver<Command>,
    sessions: HashMap<u64, Weak<Inner>>,
    published: HashMap<u64, (Arc<LocalSource>, Vec<Format>)>,
    /// 每个会话、每个任务号发出去的那份文件清单。
    ///
    /// 剪贴板和拖放共用这张表，但换的是两种东西：剪贴板那条是**缓存**，本地剪贴板
    /// 一换就必须作废——剪贴板这条路上对方用的任务号是固定一个（官方客户端写死的
    /// 0），缓存不清的话，第二次复制再来问还是第一份清单，粘出来就是上一次复制的
    /// 东西。拖放那条是某一次拖放的凭据，只能等那次拖放自己结束，所以两种要分开记。
    tasks: HashMap<(u64, u32), (Origin, Arc<LocalFiles>)>,
    drag_sources: HashMap<u64, (Arc<LocalFiles>, Arc<super::drag::Submission>)>,
    owner: Option<(IDataObject, Arc<RemoteOffer>)>,
    sequence: u32,
    deferred: Option<(Deferred, u32)>,
    /// 剪贴板上这份内容（按序号认）是哪一刻复制的。线程起来之前就在的内容没法知道，
    /// 当作线程起来那一刻：宁可把它估新，也别让「先复制、再开程序」的那份输给对面的旧内容。
    copied: (u32, Instant),
}
pub(super) fn start() -> Result<()> {
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = sync_channel(64);
            let (ready, wait) = sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("UU clipboard STA".into())
                .spawn(move || unsafe {
                    let result = (|| -> windows::core::Result<HWND> {
                        OleInitialize(None)?;
                        let module = GetModuleHandleW(None)?;
                        let class = windows::core::w!("OpenUUYC.Clipboard.STA");
                        let wc = WNDCLASSW {
                            lpfnWndProc: Some(window_proc),
                            hInstance: module.into(),
                            lpszClassName: class,
                            ..Default::default()
                        };
                        if RegisterClassW(&wc) == 0 {
                            return Err(windows::core::Error::from_thread());
                        }
                        STATE.with(|s| {
                            *s.borrow_mut() = Some(State {
                                receiver,
                                sessions: HashMap::new(),
                                published: HashMap::new(),
                                tasks: HashMap::new(),
                                drag_sources: HashMap::new(),
                                owner: None,
                                sequence: 0,
                                deferred: None,
                                copied: (GetClipboardSequenceNumber(), Instant::now()),
                            })
                        });
                        let hwnd = CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            class,
                            windows::core::w!(""),
                            WINDOW_STYLE(0),
                            0,
                            0,
                            0,
                            0,
                            Some(HWND_MESSAGE),
                            None,
                            Some(module.into()),
                            None,
                        )?;
                        AddClipboardFormatListener(hwnd)?;
                        Ok(hwnd)
                    })();
                    match result {
                        Ok(hwnd) => {
                            let _ = ready.send(Ok(hwnd.0 as isize));
                            let mut msg = MSG::default();
                            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            let _ = RemoveClipboardFormatListener(hwnd);
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e.to_string()));
                        }
                    }
                    STATE.with(|s| {
                        s.borrow_mut().take();
                    });
                    OleUninitialize();
                })
                .map_err(|e| e.to_string())?;
            let hwnd = wait.recv().map_err(|e| e.to_string())??;
            Ok(Worker {
                sender,
                hwnd,
                thread: Mutex::new(Some(thread)),
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow!(e.clone()))
}
pub(super) fn post(command: Command) -> Result<()> {
    let Some(worker) = WORKER.get() else {
        return if matches!(command, Command::Remove(_)) {
            Ok(())
        } else {
            Err(anyhow!("剪貼簿服務尚未啟動"))
        };
    };
    let worker = worker.as_ref().map_err(|e| anyhow!(e.clone()))?;
    worker
        .sender
        .try_send(command)
        .map_err(|_| anyhow!("剪貼簿工作佇列繁忙"))?;
    unsafe {
        PostMessageW(Some(HWND(worker.hwnd as _)), WAKE, WPARAM(0), LPARAM(0))?;
    }
    Ok(())
}
pub(super) fn pump() {
    unsafe {
        let mut msg = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
pub(super) fn shutdown() {
    if let Some(Ok(worker)) = WORKER.get() {
        let _ =
            unsafe { PostMessageW(Some(HWND(worker.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = lock(&worker.thread).take() {
            let _ = thread.join();
        }
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_CLOSE => {
            for s in sessions() {
                s.active.store(false, Ordering::Release);
                s.cancel_pending();
            }
            retire_owner(true);
            unsafe { PostQuitMessage(0) };
            true
        }
        WM_CLIPBOARDUPDATE => {
            if let Some(work) = local_change() {
                attempt(work, RETRY_LIMIT);
            }
            true
        }
        WM_TIMER if w.0 == RETRY => {
            let waiting = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.deferred.take()));
            match waiting {
                Some((work, left)) => attempt(work, left),
                None => {
                    let _ = unsafe { KillTimer(Some(hwnd), RETRY) };
                }
            }
            true
        }
        WAKE => {
            for _ in 0..64 {
                let command =
                    STATE.with(|s| s.borrow().as_ref().and_then(|s| s.receiver.try_recv().ok()));
                let Some(command) = command else {
                    break;
                };
                process(command);
            }
            true
        }
        _ => false,
    }));
    if matches!(result, Ok(true)) {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }
}
fn sessions() -> Vec<Arc<Inner>> {
    STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| {
                s.sessions
                    .values()
                    .filter_map(Weak::upgrade)
                    .filter(|s| s.valid(s.epoch.load(Ordering::Acquire)))
                    .collect()
            })
            .unwrap_or_default()
    })
}
fn forget_deferred() {
    // 先取出来再放掉：数据对象的释放不能发生在 STATE 借用期间。
    let waiting = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.deferred.take()));
    drop(waiting);
}
/// 做一件要打开系统剪贴板的事；剪贴板正被别的程序占着，就交给定时器隔一会儿再试。
///
/// 实机量到的两种占用：复制图片的那一刻，别的监听者（剪贴板历史、几个 Qt 程序）会
/// 轮流占上百毫秒，比 `clipboard_retry` 等得久；而正在粘贴大块内容的程序会一直占到
/// 我们把数据交出去为止——那时新来的远端清单是在取数据的等待里处理的，不先退出去
/// 就永远挂不上。以前这两种都是试一轮就丢，对面于是粘不到刚复制的东西。
fn attempt(mut work: Deferred, mut left: u32) {
    if let Deferred::Announce(sequence, _) = &work
        && unsafe { GetClipboardSequenceNumber() } != *sequence
    {
        let Some(latest) = local_change() else { return };
        work = latest;
        left = RETRY_LIMIT;
    }
    let result = match &mut work {
        Deferred::Announce(sequence, sessions) => announce(sessions, *sequence, None).map(|_| ()),
        Deferred::Offer(object, offer) => publish(object, offer),
        Deferred::Greet(session, epoch) => greet(session, *epoch),
    };
    let Err(error) = result else {
        return;
    };
    match &work {
        Deferred::Announce(_, sessions) => {
            for (weak, epoch) in sessions {
                if let Some(session) = weak.upgrade().filter(|s| s.valid(*epoch)) {
                    session.fail(error.to_string());
                }
            }
        }
        Deferred::Offer(_, offer) => offer.session.fail(error.to_string()),
        // 接通之前的内容报不出去不算会话出错：对面只是暂时粘不到那一份。
        Deferred::Greet(..) => {}
    }
    if left == 0 {
        tracing::warn!(%error, "剪貼簿一直用不了，放棄這一次同步");
        return;
    }
    if left == RETRY_LIMIT {
        tracing::info!(%error, "剪貼簿暫時用不了，稍後再試一次");
    }
    // 等的这一会儿来了更新的一件事，这一件就不用再做了。
    let superseded = STATE.with(|s| match s.borrow_mut().as_mut() {
        Some(s) if s.deferred.is_none() => {
            s.deferred = Some((work, left - 1));
            None
        }
        _ => Some(work),
    });
    if superseded.is_none()
        && let Some(Ok(worker)) = WORKER.get()
    {
        let _ = unsafe { SetTimer(Some(HWND(worker.hwnd as _)), RETRY, RETRY_MS, None) };
    }
}
fn retire_owner(clear: bool) {
    let owner = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.owner.take()));
    if let Some((object, offer)) = owner {
        offer.cancel();
        offer.session.cancel_pending();
        if clear && is_current(&object) {
            let _writing = Writing::new();
            if let Err(error) = retain_rendered(&offer) {
                offer.session.fail(error.to_string());
            }
        }
    }
}
fn retain_rendered(offer: &RemoteOffer) -> Result<()> {
    let hwnd = WORKER
        .get()
        .and_then(|w| w.as_ref().ok())
        .map(|w| HWND(w.hwnd as _))
        .ok_or_else(|| anyhow!("剪貼簿視窗已關閉"))?;
    let cache = lock(&offer.cached).clone();
    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    ensure!(opened, "剪貼簿正在被其他程式占用");
    let result = (|| -> Result<()> {
        unsafe {
            EmptyClipboard()?;
        }
        // Preserve the local-only origin marker while retaining rendered data.
        // Another OpenUUYC process must not rebroadcast this cleanup as a new local copy.
        let marker = memory_medium(&[1])?;
        if unsafe {
            SetClipboardData(
                formats::register(REMOTE_MARKER),
                Some(HANDLE(marker.u.hGlobal.0)),
            )
        }
        .is_err()
        {
            let mut marker = marker;
            unsafe {
                ReleaseStgMedium(&mut marker);
            }
        }
        for (id, bytes) in cache {
            if matches!(id, 14 | 0x8e) {
                unsafe {
                    let h = SetEnhMetaFileBits(&bytes);
                    if !h.is_invalid() && SetClipboardData(id, Some(HANDLE(h.0))).is_err() {
                        let _ = DeleteEnhMetaFile(Some(h));
                    }
                }
            } else {
                let mut medium = memory_medium(&bytes)?;
                if unsafe { SetClipboardData(id, Some(HANDLE(medium.u.hGlobal.0))) }.is_err() {
                    unsafe {
                        ReleaseStgMedium(&mut medium);
                    }
                }
            }
        }
        Ok(())
    })();
    let _ = unsafe { CloseClipboard() };
    result
}
fn process(command: Command) {
    STATE.with(|v| {
        if let Some(v) = v.borrow_mut().as_mut() {
            for (files, ticket) in v.drag_sources.values_mut() {
                if !ticket.valid() && !files.items.is_empty() {
                    ticket.fail("拖放等待逾時或權限已撤銷".into());
                    // Keep the rejected publication until its descriptor
                    // request arrives; never substitute ordinary copied files.
                    *files = Arc::new(LocalFiles {
                        items: Vec::new(),
                        object: None,
                    });
                }
            }
        }
    });
    match command {
        Command::DropFiles(ticket, files, action) => {
            let result = (|| -> Result<()> {
                ensure!(ticket.valid(), "檔案拖放已過期");
                let s = ticket
                    .session
                    .upgrade()
                    .ok_or_else(|| anyhow!("連線已結束"))?;
                let ids = vec![
                    (
                        formats::register("FileGroupDescriptorW"),
                        "FileGroupDescriptorW".into(),
                    ),
                    (formats::register("FileContents"), "FileContents".into()),
                ];
                let links = formats::outgoing(&ids, s.platform.load(Ordering::Acquire), true);
                STATE.with(|v| {
                    if let Some(v) = v.borrow_mut().as_mut() {
                        v.drag_sources.insert(
                            s.id,
                            (
                                Arc::new(LocalFiles {
                                    items: files.items,
                                    object: None,
                                }),
                                ticket.clone(),
                            ),
                        );
                    }
                });
                let sent = s.emit(
                    ticket.epoch,
                    request(
                        s.next(),
                        ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                            formats: links.into_iter().map(|f| f.wire).collect(),
                            has_action: 1,
                            drag_drop_action: Some(action),
                            openuuyc_age_ms: None,
                        }),
                    ),
                );
                if sent.is_ok() {
                    ticket.published.store(true, Ordering::Release);
                }
                sent
            })();
            if let Err(error) = result {
                ticket.fail(error.to_string());
            }
        }
        Command::PublishFiles(weak, epoch, files, reply) => {
            if reply.is_closed() {
                return;
            }
            let result = (|| -> Result<()> {
                let s = weak
                    .upgrade()
                    .filter(|s| s.valid(epoch) && s.file_allowed())
                    .ok_or_else(|| anyhow!("檔案發布已取消"))?;
                let ids = vec![
                    (
                        formats::register("FileGroupDescriptorW"),
                        "FileGroupDescriptorW".into(),
                    ),
                    (formats::register("FileContents"), "FileContents".into()),
                ];
                let links = formats::outgoing(&ids, s.platform.load(Ordering::Acquire), true);
                let source = Arc::new(LocalSource {
                    object: None,
                    files: true,
                    prepared: Some(Arc::new(LocalFiles {
                        items: files.items,
                        object: None,
                    })),
                });
                STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.published.insert(s.id, (source, links.clone()));
                    }
                });
                s.emit(
                    epoch,
                    request(
                        s.next(),
                        ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                            formats: links.into_iter().map(|v| v.wire).collect(),
                            has_action: 0,
                            drag_drop_action: None,
                            openuuyc_age_ms: None,
                        }),
                    ),
                )
            })();
            let _ = reply.send(result.map_err(|e| e.to_string()));
        }
        Command::Activate(weak) => {
            if let Some(s) = weak.upgrade() {
                STATE.with(|v| {
                    if let Some(v) = v.borrow_mut().as_mut() {
                        v.sessions.insert(s.id, Arc::downgrade(&s));
                    }
                });
                // 主控端一接通就把现有的内容报过去；被控端等对面先开口，见 `greet`。
                if s.file_offers.is_none() && !s.host_role.load(Ordering::Acquire) {
                    attempt(
                        Deferred::Greet(weak, s.epoch.load(Ordering::Acquire)),
                        RETRY_LIMIT,
                    );
                }
            }
        }
        Command::Remove(id) => {
            let clear = STATE.with(|v| {
                let mut v = v.borrow_mut();
                let Some(v) = v.as_mut() else {
                    return false;
                };
                v.sessions.remove(&id);
                v.published.remove(&id);
                v.drag_sources.remove(&id);
                v.tasks.retain(|(s, _), _| *s != id);
                v.owner.as_ref().is_some_and(|(_, o)| o.session.id == id)
            });
            if clear {
                retire_owner(true);
            }
        }
        Command::Offer(weak, epoch, formats, action, age) => {
            if let Some(s) = weak.upgrade().filter(|s| s.valid(epoch)) {
                // 主控端刚接通时报来它那边早就有的内容。本机这份复制得更晚就不收，把本机的
                // 报回去；一样新旧、或者本机这份本来就是对面传来的，听主控端的。
                if let Some(theirs) = age
                    && action.is_none()
                    && s.file_offers.is_none()
                    && s.host_role.load(Ordering::Acquire)
                    && let Some((_, ours)) = local_age()
                    && ours < theirs
                {
                    tracing::info!(ours, theirs, "本機剪貼簿內容更新，不收對面接通前的那份");
                    attempt(Deferred::Greet(weak, epoch), RETRY_LIMIT);
                    return;
                }
                if let Err(e) = set_offer(s.clone(), epoch, formats, None, action) {
                    s.fail(e.to_string());
                }
            }
        }
        Command::Text(weak, epoch, id, text) => {
            if let Some(s) = weak.upgrade() {
                if !s.valid(epoch) {
                    let _ = s.enqueue(Outbound::Cleanup(Envelope {
                        request: None,
                        response: Some(Response {
                            header: Some(Header { id }),
                            clip: None,
                            text: Some(ClipboardTextChangeResponse { err: 2 }),
                        }),
                    }));
                    return;
                }
                let result = if text.is_empty() {
                    Err(anyhow!("空文字"))
                } else {
                    set_offer(
                        s.clone(),
                        epoch,
                        vec![ClipboardFormat {
                            id: 13,
                            name: String::new(),
                        }],
                        Some(formats::unicode(&text)),
                        None,
                    )
                };
                let _ = s.emit(
                    epoch,
                    Envelope {
                        request: None,
                        response: Some(Response {
                            header: Some(Header { id }),
                            clip: None,
                            text: Some(ClipboardTextChangeResponse {
                                err: if result.is_ok() { 1 } else { 2 },
                            }),
                        }),
                    },
                );
            }
        }
        Command::Request(weak, epoch, id, kind) => {
            if let Some(s) = weak.upgrade() {
                let refused = unavailable(Request {
                    header: Some(Header { id }),
                    clip: Some(ClipboardRequest {
                        which: Some(kind.clone()),
                    }),
                    text: None,
                });
                if !s.valid(epoch) {
                    if let Some(reply) = refused {
                        let _ = s.enqueue(Outbound::Cleanup(reply));
                    }
                } else if let Err(e) = serve(&s, epoch, id, kind) {
                    if !s.valid(epoch) {
                        if let Some(reply) = refused {
                            let _ = s.enqueue(Outbound::Cleanup(reply));
                        }
                    } else {
                        s.fail(e.to_string());
                    }
                }
            }
        }
    }
}
fn set_offer(
    s: Arc<Inner>,
    epoch: u64,
    formats: Vec<ClipboardFormat>,
    text: Option<Vec<u8>>,
    action: Option<ClipboardFormatListRequestKind>,
) -> Result<()> {
    ensure!(
        s.file_offers.is_none() || !formats.is_empty(),
        "獨立檔案提議為空"
    );
    if formats.is_empty() {
        forget_deferred();
        retire_owner(false);
        let _writing = Writing::new();
        clipboard_retry(|| unsafe { OleSetClipboard(None::<&IDataObject>) })?;
        *lock(&s.error) = None;
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = unsafe { GetClipboardSequenceNumber() };
            }
        });
        return Ok(());
    }
    let platform = s.platform.load(Ordering::Acquire);
    let offered: Vec<String> = formats.iter().map(|f| f.name.clone()).collect();
    let mut links: Vec<Format> = formats
        .into_iter()
        .filter_map(|f| formats::incoming(f, platform, s.file_allowed()))
        .collect();
    // 「对面复制了文件，这边剪贴板却不动」时先分清是哪一侧的毛病：这条把对端报上来的
    // 格式名、我们这一侧的文件权限、以及过滤后剩下几条一起记下来——`links` 是 0 就是
    // 上面那个直接返回，本地剪贴板根本不会动。
    tracing::info!(
        platform,
        files_allowed = s.file_allowed(),
        offered = %offered.join(","),
        links = links.len(),
        "遠端剪貼簿格式已收到"
    );
    let descriptor = formats::register("FileGroupDescriptorW");
    let is_files = links.iter().any(|f| f.local == descriptor);
    if is_files && s.file_allowed() {
        let contents = formats::register("FileContents");
        if !links.iter().any(|f| f.local == contents) {
            links.push(Format {
                wire: ClipboardFormat {
                    id: contents,
                    name: "FileContents".into(),
                },
                local: contents,
            });
        }
    }
    if links.is_empty() {
        ensure!(s.file_offers.is_none(), "未提供可接收的檔案格式");
        return Ok(());
    }
    if s.file_offers.is_some() || action.is_some() {
        ensure!(
            is_files
                && s.file_allowed()
                && links
                    .iter()
                    .all(|f| f.local == descriptor || f.local == formats::register("FileContents")),
            "獨立工作階段只接受檔案格式"
        );
    } else {
        forget_deferred();
        retire_owner(false);
    }
    let offer = Arc::new(RemoteOffer {
        file_operation: s.file_offers.is_some() || action.is_some(),
        failure: Mutex::new(None),
        session: s,
        epoch,
        alive: AtomicBool::new(true),
        formats: links,
        task: AtomicU32::new(0),
        descriptors: Mutex::new(None),
        reading: Mutex::new(()),
        cached: Mutex::new(HashMap::new()),
        dragging: AtomicBool::new(false),
        objects: AtomicU32::new(0),
        streams: AtomicU32::new(0),
        had_object: AtomicBool::new(false),
        async_started: AtomicBool::new(false),
        async_done: AtomicBool::new(false),
        async_result: AtomicI32::new(0),
        bytes_read: AtomicU64::new(0),
        diagnostics: AtomicU32::new(0),
    });
    if let Some(text) = text {
        lock(&offer.cached).insert(13, text);
    }
    if let Some(action) = action {
        return super::drag::receive(FileOffer(offer), action);
    }
    if let Some(sender) = &offer.session.file_offers {
        sender
            .try_send(FileOffer(offer.clone()))
            .map_err(|_| anyhow!("檔案提議接收方已關閉或繁忙"))?;
        return Ok(());
    }
    attempt(Deferred::Offer(data_object(offer.clone()), offer), RETRY_LIMIT);
    Ok(())
}
/// 把远端清单挂到本地剪贴板上；内容等真有人粘贴时才去取。
fn publish(object: &IDataObject, offer: &Arc<RemoteOffer>) -> Result<()> {
    if offer.valid().is_err() {
        // 等的这一会儿连接已经换了或断了，没有东西可挂。
        return Ok(());
    }
    let _writing = Writing::new();
    clipboard_retry(|| unsafe { OleSetClipboard(object) })?;
    *lock(&offer.session.error) = None;
    // 系统剪贴板已经换成远端对象。旧 OLE 代理不能再拿来回答对方。
    // 独立的文件发布不使用系统剪贴板。释放 COM 对象前先结束 STATE 借用。
    let retired = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let s = state.as_mut()?;
        s.owner = Some((object.clone(), offer.clone()));
        s.sequence = unsafe { GetClipboardSequenceNumber() };
        Some(s.published.extract_if(|_, (source, _)| source.prepared.is_none()).collect::<Vec<_>>())
    });
    drop(retired);
    Ok(())
}
/// 记下剪贴板上这份内容（按序号认）是哪一刻复制的，返回它已经复制了多少毫秒。
/// 记过的序号不动；没见过的就是刚变的，从现在算起。
fn copied_ago(now: u32) -> u64 {
    STATE.with(|s| {
        s.borrow_mut().as_mut().map_or(0, |s| {
            if s.copied.0 != now {
                s.copied = (now, Instant::now());
            }
            s.copied.1.elapsed().as_millis() as u64
        })
    })
}
/// 剪贴板上现在这份是不是本机自己复制的；是的话返回它的序号和已经复制了多少毫秒。
/// 只问系统几个状态，不打开剪贴板。
fn local_age() -> Option<(u32, u64)> {
    let owner = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.owner.as_ref().map(|(o, _)| o.clone()))
    });
    if owner.as_ref().is_some_and(is_current)
        || unsafe { CountClipboardFormats() } == 0
        || unsafe { IsClipboardFormatAvailable(formats::register(REMOTE_MARKER)) }.is_ok()
    {
        return None;
    }
    let now = unsafe { GetClipboardSequenceNumber() };
    Some((now, copied_ago(now)))
}
/// 会话刚接通：把接通之前就在剪贴板上的本地内容报给对面。以前只在剪贴板变化时才报，
/// 接通之前复制的东西对面永远粘不到。
///
/// 主控端一接通就报，自己没有可报的就请被控端报。被控端不主动报，等主控端先开口
/// （见 `Command::Offer`）：只有从那条消息才看得出对面认不认得「复制了多久」，官方
/// 主控端不认得，贸然报过去会盖掉它的剪贴板。
fn greet(session: &Weak<Inner>, epoch: u64) -> Result<()> {
    let Some(session) = session.upgrade().filter(|s| s.valid(epoch)) else {
        return Ok(());
    };
    let sent = match local_age() {
        Some((now, age)) => announce(&mut vec![(Arc::downgrade(&session), epoch)], now, Some(age))?,
        None => false,
    };
    if !sent
        && !session.host_role.load(Ordering::Acquire)
        && session.openuuyc_peer.load(Ordering::Acquire)
    {
        session.emit(
            epoch,
            request(
                session.next(),
                ClipboardRequestKind::OpenuuycFormatListAsk(ClipboardFormatListAsk {}),
            ),
        )?;
    }
    Ok(())
}
fn local_change() -> Option<Deferred> {
    if WRITING.with(Cell::get) {
        return None;
    }
    if WORKER
        .get()
        .and_then(|w| w.as_ref().ok())
        .is_some_and(|w| unsafe { GetClipboardOwner() }.is_ok_and(|h| h.0 as isize == w.hwnd))
    {
        return None;
    }
    let (owner, sequence) = STATE.with(|s| {
        let s = s.borrow();
        let s = s.as_ref().unwrap();
        (s.owner.as_ref().map(|(o, _)| o.clone()), s.sequence)
    });
    let now = unsafe { GetClipboardSequenceNumber() };
    if now == sequence || owner.as_ref().is_some_and(is_current) {
        return None;
    }
    // 到这里就是别的程序换了剪贴板。没有会话也要记下这一刻：下次接通时靠它比谁的新。
    copied_ago(now);
    let sessions = sessions()
        .into_iter()
        .filter(|s| s.file_offers.is_none())
        .map(|s| (Arc::downgrade(&s), s.epoch.load(Ordering::Acquire)))
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return None;
    }
    // 之前还在等的那件事比它旧。记住这条通知的序号，重试则沿用当时的会话和 epoch。
    STATE.with(|s| s.borrow_mut().as_mut().unwrap().sequence = now);
    forget_deferred();
    Some(Deferred::Announce(now, sessions))
}
/// 把剪贴板上现有的内容读成格式清单，发给 `sessions`；返回有没有发出去。
///
/// `age` 只在会话刚接通时带：这份内容接通之前就在了，已经复制了这么多毫秒。那时没有
/// 可发的格式就不发——空清单的意思是「我这边清空了」，对面会跟着清。
fn announce(sessions: &mut Vec<(Weak<Inner>, u64)>, now: u32, age: Option<u64>) -> Result<bool> {
    sessions.retain(|(weak, epoch)| weak.upgrade().is_some_and(|s| s.valid(*epoch)));
    if sessions.is_empty() {
        return Ok(false);
    }
    let object = clipboard_retry(|| unsafe { OleGetClipboard() })?;
    let marker = format_etc(formats::register(REMOTE_MARKER), -1, TYMED_HGLOBAL.0 as u32);
    if unsafe { object.QueryGetData(&marker) } == S_OK {
        return Ok(false);
    }
    let enumeration = clipboard_retry(|| unsafe { object.EnumFormatEtc(DATADIR_GET.0 as u32) })?;
    let mut ids = Vec::new();
    let mut has_files = false;
    for _ in 0..256 {
        let mut f = [FORMATETC::default()];
        let mut got = 0;
        if unsafe { enumeration.Next(&mut f, Some(&mut got)) } != S_OK || got != 1 {
            break;
        }
        if !f[0].ptd.is_null() {
            unsafe { CoTaskMemFree(Some(f[0].ptd.cast())) };
        }
        // CF_BITMAP 是 GDI 句柄，带不到对面。ShareX 这类 .NET 程序复制图片时只放它和
        // 「System.Drawing.Bitmap」，而枚举只列来源放上去的格式，不列 Windows 能从它转出
        // 的 CF_DIB。改报 CF_DIB：对面来取时 Windows 当场转，对面的一般程序才贴得出来。
        let (id, tymed) = match f[0].cfFormat {
            2 => (8, TYMED_HGLOBAL.0 as u32),
            id => (u32::from(id), f[0].tymed),
        };
        let name = formats::name(id);
        if id == 15 || name == "FileGroupDescriptorW" {
            has_files = true;
        }
        if tymed & (TYMED_HGLOBAL.0 | TYMED_ENHMF.0) as u32 != 0
            && formats::supported(id, &name, false)
            && !ids.iter().any(|(i, _)| *i == id)
        {
            ids.push((id, name));
        }
    }
    if has_files {
        ids = vec![
            (
                formats::register("FileGroupDescriptorW"),
                "FileGroupDescriptorW".into(),
            ),
            (formats::register("FileContents"), "FileContents".into()),
        ];
    }
    let source = Arc::new(LocalSource {
        object: Some(object),
        files: has_files,
        prepared: None,
    });
    // 读的这一会儿剪贴板又变了：不指望一定还有下一条通知，交给重试去读最新的那份。
    ensure!(
        unsafe { GetClipboardSequenceNumber() } == now,
        "剪貼簿內容仍在變化"
    );
    if age.is_none() {
        retire_owner(false);
    }
    let mut sent = false;
    let mut failed = None;
    sessions.retain(|(weak, epoch)| {
        let Some(session) = weak.upgrade().filter(|s| s.valid(*epoch)) else {
            return false;
        };
        // 本地剪贴板换了，之前按剪贴板发出去的那份文件清单就此作废（见 `tasks` 上的
        // 说明：不清的话对方第二次来问还是第一份，粘出来就是上一次复制的东西）。
        // 作废了几条要记下来：下一次「粘出来还是旧的」时才分得清是这里没作废，
        // 还是作废了但对方仍拿着旧的那份。
        let dropped = STATE.with(|v| {
            let mut v = v.borrow_mut();
            let Some(v) = v.as_mut() else {
                return 0;
            };
            let before = v.tasks.len();
            v.tasks.retain(|(owner, _), (origin, _)| {
                *owner != session.id || *origin != Origin::Clipboard
            });
            before - v.tasks.len()
        });
        if dropped != 0 {
            tracing::info!(
                session = session.id,
                dropped,
                "本機剪貼簿已換，作廢發出去的檔案清單"
            );
        }
        let links = formats::outgoing(
            &ids,
            session.platform.load(Ordering::Acquire),
            session.file_allowed(),
        );
        if links.is_empty() && (!ids.is_empty() || age.is_some()) {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.published.remove(&session.id);
                }
            });
            return false;
        }
        let message = request(
            session.next(),
            ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                formats: links.iter().map(|f| f.wire.clone()).collect(),
                has_action: 0,
                drag_drop_action: None,
                openuuyc_age_ms: age,
            }),
        );
        if let Err(error) = session.emit(*epoch, message) {
            if !session.valid(*epoch) {
                return false;
            }
            failed.get_or_insert(error);
            return true;
        }
        tracing::info!(
            session = session.id,
            announced = %links.iter().map(|f| f.wire.name.as_str()).collect::<Vec<_>>().join(","),
            links = links.len(),
            age_ms = ?age,
            "本機剪貼簿格式已入隊"
        );
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                if v.drag_sources
                    .get(&session.id)
                    .is_some_and(|(_, ticket)| !ticket.valid())
                {
                    v.drag_sources.remove(&session.id);
                }
                v.published.insert(session.id, (source.clone(), links));
            }
        });
        *lock(&session.error) = None;
        sent = true;
        false
    });
    if let Some(error) = failed {
        return Err(error);
    }
    Ok(sent)
}
struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}
fn format_etc(id: u32, index: i32, tymed: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: id as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed,
    }
}
fn get_medium(o: &IDataObject, id: u32, index: i32, tymed: u32) -> Result<Medium> {
    Ok(Medium(clipboard_retry(|| unsafe {
        o.GetData(&format_etc(id, index, tymed))
    })?))
}
fn global_bytes(h: HGLOBAL) -> Result<Vec<u8>> {
    unsafe {
        let size = GlobalSize(h);
        ensure!(size <= MAX_DATA, "剪貼簿內容超過記憶體預算");
        if size == 0 {
            return Ok(Vec::new());
        }
        let ptr = GlobalLock(h);
        ensure!(!ptr.is_null(), "無法鎖定剪貼簿內容");
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(h);
        Ok(bytes)
    }
}
fn memory_medium(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        let _ = GlobalUnlock(h);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}
struct LocalSource {
    object: Option<IDataObject>,
    files: bool,
    prepared: Option<Arc<LocalFiles>>,
}
impl LocalSource {
    fn data(&self, format: &Format, platform: i32) -> Result<Vec<u8>> {
        ensure!(!self.files, "檔案資料必須透過檔案請求取得");
        let kind = if matches!(format.local, 14 | 0x8e) {
            TYMED_ENHMF
        } else {
            TYMED_HGLOBAL
        };
        let medium = get_medium(
            self.object
                .as_ref()
                .ok_or_else(|| anyhow!("檔案來源不含文字"))?,
            format.local,
            -1,
            kind.0 as u32,
        )?;
        let data = if kind == TYMED_ENHMF {
            unsafe {
                let h = medium.0.u.hEnhMetaFile;
                let n = GetEnhMetaFileBits(h, None);
                ensure!(n as usize <= MAX_DATA, "圖元檔案過大");
                let mut data = vec![0; n as usize];
                ensure!(
                    GetEnhMetaFileBits(h, Some(&mut data)) == n,
                    "無法讀取圖元檔案"
                );
                data
            }
        } else {
            global_bytes(unsafe { medium.0.u.hGlobal })?
        };
        formats::convert(data, format, platform, true)
    }
    fn files(&self) -> Result<Arc<LocalFiles>> {
        ensure!(self.files, "這次剪貼簿不含檔案");
        if let Some(prepared) = &self.prepared {
            return Ok(prepared.clone());
        }
        let object = self
            .object
            .as_ref()
            .ok_or_else(|| anyhow!("檔案來源不可用"))?;
        if let Ok(m) = get_medium(object, 15, -1, TYMED_HGLOBAL.0 as u32) {
            let drop = HDROP(unsafe { m.0.u.hGlobal.0 });
            let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
            ensure!(count as usize <= MAX_FILES, "檔案數量過多");
            let mut items = Vec::new();
            for i in 0..count {
                let size = unsafe { DragQueryFileW(drop, i, None) };
                ensure!(size > 0 && size < 32768, "無效的檔案路徑");
                let mut buf = vec![0u16; size as usize + 1];
                unsafe {
                    DragQueryFileW(drop, i, Some(&mut buf));
                }
                let path = PathBuf::from(String::from_utf16(&buf[..size as usize])?);
                ensure!(
                    std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
                    "不傳輸重解析點或連結"
                );
                let root = dunce::canonicalize(&path)?;
                let name = path
                    .file_name()
                    .ok_or_else(|| anyhow!("不能複製磁碟根資料夾"))?
                    .to_string_lossy()
                    .into_owned();
                collect_file(&root, &root, &name, &mut items)?;
            }
            return Ok(Arc::new(LocalFiles {
                items,
                object: None,
            }));
        }
        let medium = get_medium(
            object,
            formats::register("FileGroupDescriptorW"),
            -1,
            TYMED_HGLOBAL.0 as u32,
        )?;
        let data = global_bytes(unsafe { medium.0.u.hGlobal })?;
        let mut desc = parse_descriptors(&data)?;
        for (index, desc) in desc.iter_mut().enumerate() {
            let start = 4 + index * 592;
            let flags = u32::from_le_bytes(data[start..start + 4].try_into().unwrap());
            if flags & 0x40 == 0 && desc.file_attributes & 0x10 == 0 {
                let content = get_medium(
                    object,
                    formats::register("FileContents"),
                    index as i32,
                    (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
                )?;
                desc.file_size = if content.0.tymed == TYMED_HGLOBAL.0 as u32 {
                    unsafe { GlobalSize(content.0.u.hGlobal) as u64 }
                } else {
                    let stream = unsafe { content.0.u.pstm.as_ref().cloned() }
                        .ok_or_else(|| anyhow!("檔案流不可用"))?;
                    let mut stat = STATSTG::default();
                    unsafe {
                        stream.Stat(&mut stat, STATFLAG_NONAME)?;
                    }
                    stat.cbSize
                };
            }
        }
        Ok(Arc::new(LocalFiles {
            items: desc
                .into_iter()
                .map(|desc| LocalFile {
                    desc,
                    path: None,
                    root: None,
                })
                .collect(),
            object: Some(object.clone()),
        }))
    }
}
struct LocalFile {
    desc: ClipboardFileDescriptor,
    path: Option<PathBuf>,
    root: Option<PathBuf>,
}
pub(super) struct PreparedFiles {
    items: Vec<LocalFile>,
    summary: FileSummary,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSummary {
    pub count: u32,
    pub bytes: u64,
    pub first_name: String,
}
impl PreparedFiles {
    pub fn summary(&self) -> FileSummary {
        self.summary.clone()
    }
}
pub(super) fn prepare_files(
    paths: Vec<PathBuf>,
    allowed: impl Fn() -> bool,
) -> Result<PreparedFiles> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_FILES,
        "拖放檔案數量無效"
    );
    let mut items = Vec::new();
    for path in paths {
        ensure!(allowed(), "檔案準備已取消");
        ensure!(
            std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
            "不傳輸重解析點或連結"
        );
        let root = dunce::canonicalize(&path)?;
        let name = path
            .file_name()
            .ok_or_else(|| anyhow!("不能拖放磁碟根資料夾"))?
            .to_string_lossy();
        collect_file_guarded(&root, &root, &name, &mut items, &allowed)?;
    }
    let summary = file_summary(items.iter().map(|v| &v.desc))?;
    Ok(PreparedFiles { items, summary })
}
fn file_summary<'a>(
    items: impl Iterator<Item = &'a ClipboardFileDescriptor>,
) -> Result<FileSummary> {
    let mut summary = FileSummary {
        count: 0,
        bytes: 0,
        first_name: String::new(),
    };
    for item in items {
        if summary.first_name.is_empty() {
            summary.first_name = item.file_name.clone();
        }
        ensure!(safe_name(&item.file_name), "檔名不安全");
        summary.count += 1;
        summary.bytes = summary
            .bytes
            .checked_add(item.file_size)
            .ok_or_else(|| anyhow!("檔案總大小溢出"))?;
    }
    ensure!(
        summary.count > 0 && summary.count as usize <= MAX_FILES,
        "檔案清單為空或過大"
    );
    Ok(summary)
}
struct LocalFiles {
    items: Vec<LocalFile>,
    object: Option<IDataObject>,
}
pub(super) use super::formats::safe_name;

fn collect_file(path: &Path, root: &Path, name: &str, items: &mut Vec<LocalFile>) -> Result<()> {
    collect_file_guarded(path, root, name, items, &|| true)
}
fn collect_file_guarded(
    path: &Path,
    root: &Path,
    name: &str,
    items: &mut Vec<LocalFile>,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    ensure!(allowed(), "檔案準備已取消");
    ensure!(
        items.len() < MAX_FILES && safe_name(name),
        "檔案數量或名稱不支援"
    );
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(meta.file_attributes() & 0x400 == 0, "不傳輸重解析點或連結");
    let canonical = dunce::canonicalize(path)?;
    ensure!(canonical.starts_with(root), "檔案超出複製範圍");
    items.push(LocalFile {
        desc: ClipboardFileDescriptor {
            file_name: name.replace('/', "\\"),
            file_attributes: meta.file_attributes(),
            last_write_time: meta.last_write_time(),
            file_size: if meta.is_dir() { 0 } else { meta.file_size() },
        },
        path: Some(canonical.clone()),
        root: Some(root.into()),
    });
    if meta.is_dir() {
        for entry in std::fs::read_dir(canonical)? {
            let e = entry?;
            collect_file_guarded(
                &e.path(),
                root,
                &format!("{}\\{}", name, e.file_name().to_string_lossy()),
                items,
                allowed,
            )?;
        }
    }
    Ok(())
}
impl LocalFiles {
    fn read(&self, r: &ClipboardFileContentsRequest) -> Result<Vec<u8>> {
        let f = self
            .items
            .get(r.list_index as usize)
            .ok_or_else(|| anyhow!("無效的檔案索引"))?;
        ensure!(r.requested_len as usize <= FILE_BLOCK, "檔案讀取請求過大");
        if r.flags == 1 {
            return Ok(f.desc.file_size.to_le_bytes().to_vec());
        }
        ensure!(
            r.flags == 2 && f.desc.file_attributes & 0x10 == 0,
            "無效的檔案讀取類型"
        );
        let n =
            (r.requested_len as u64).min(f.desc.file_size.saturating_sub(r.pos_offset)) as usize;
        if let Some(path) = &f.path {
            ensure!(
                dunce::canonicalize(path)?.starts_with(f.root.as_ref().unwrap()),
                "檔案超出原始複製範圍"
            );
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(7)
                .custom_flags(0x00200000)
                .open(path)?;
            ensure!(
                file.metadata()?.file_attributes() & 0x400 == 0,
                "檔案已變為連結"
            );
            // Validate the opened handle, not just the path before opening (junction races).
            let mut final_name = vec![0u16; 32768];
            let size = unsafe {
                windows::Win32::Storage::FileSystem::GetFinalPathNameByHandleW(
                    HANDLE(file.as_raw_handle()),
                    &mut final_name,
                    windows::Win32::Storage::FileSystem::FILE_NAME_NORMALIZED,
                )
            } as usize;
            ensure!(
                size > 0 && size < final_name.len(),
                "無法確認複製檔案的實際路徑"
            );
            let final_path =
                dunce::simplified(Path::new(&String::from_utf16(&final_name[..size])?))
                    .to_path_buf();
            ensure!(
                final_path.starts_with(f.root.as_ref().unwrap()),
                "開啟的檔案超出原始複製範圍"
            );
            file.seek(SeekFrom::Start(r.pos_offset))?;
            let mut data = vec![0; n];
            let mut done = 0;
            while done < n {
                let got = file.read(&mut data[done..])?;
                if got == 0 {
                    break;
                }
                done += got;
            }
            data.truncate(done);
            return Ok(data);
        }
        let source = self
            .object
            .as_ref()
            .ok_or_else(|| anyhow!("檔案來源已關閉"))?;
        let medium = get_medium(
            source,
            formats::register("FileContents"),
            r.list_index as i32,
            (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
        )?;
        if medium.0.tymed == TYMED_HGLOBAL.0 as u32 {
            let bytes = global_bytes(unsafe { medium.0.u.hGlobal })?;
            let start = usize::try_from(r.pos_offset)?.min(bytes.len());
            return Ok(bytes[start..(start + n).min(bytes.len())].to_vec());
        }
        let stream =
            unsafe { medium.0.u.pstm.as_ref().cloned() }.ok_or_else(|| anyhow!("沒有檔案流"))?;
        unsafe {
            stream.Seek(i64::try_from(r.pos_offset)?, STREAM_SEEK_SET, None)?;
            let mut bytes = vec![0; n];
            let mut got = 0;
            stream
                .Read(bytes.as_mut_ptr().cast(), n as u32, Some(&mut got))
                .ok()?;
            bytes.truncate(got as usize);
            Ok(bytes)
        }
    }
}
fn serve(s: &Arc<Inner>, epoch: u64, id: i64, kind: ClipboardRequestKind) -> Result<()> {
    match kind {
        ClipboardRequestKind::FormatDataAsk(ask) => {
            let started = Instant::now();
            let published = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.published.get(&s.id).cloned())
            });
            let result = (|| -> Result<Vec<u8>> {
                let (source, formats) = published.ok_or_else(|| anyhow!("原剪貼簿已失效"))?;
                let format = formats
                    .iter()
                    .find(|f| {
                        f.wire.id == ask.format_id
                            && (ask.format_name.is_empty() || ask.format_name == f.wire.name)
                    })
                    .ok_or_else(|| anyhow!("未發布該剪貼簿格式"))?;
                source.data(format, s.platform.load(Ordering::Acquire))
            })();
            // 和取的那一侧的「向对面取剪贴板内容」成对：
            // 这里记的是读本机剪贴板花的时间和原始大小。
            tracing::info!(
                format = ask.format_id,
                name = %ask.format_name,
                bytes = result.as_ref().map_or(0, Vec::len),
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = result.as_ref().err().map(tracing::field::display),
                "對面來取剪貼簿內容"
            );
            match result {
                Ok(data) if !data.is_empty() => {
                    s.enqueue(Outbound::blocks(epoch, id, ask, data))
                }
                _ => s.emit(
                    epoch,
                    response(
                        id,
                        ClipboardResponseKind::FormatDataConfirm(ClipboardFormatDataConfirm {
                            err: 2,
                            block_key: ask.block_key,
                            block_count: 0,
                            openuuyc_inflated: 0,
                        }),
                    ),
                ),
            }
        }
        ClipboardRequestKind::FileDescListRequest(r) => {
            let source = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.published.get(&s.id).map(|p| p.0.clone()))
            });
            let result = (|| -> Result<(Origin, Arc<LocalFiles>)> {
                ensure!(s.file_allowed(), "檔案剪貼簿已關閉");
                let explicit = STATE.with(|v| {
                    let mut v = v.borrow_mut();
                    let v = v.as_mut().unwrap();
                    if let Some((origin, files)) = v.tasks.get(&(s.id, r.task_id)) {
                        return Some(Ok((*origin, files.clone())));
                    }
                    v.drag_sources.remove(&s.id).map(|(files, ticket)| {
                        if !ticket.valid() {
                            if v.tasks.len() < 32 {
                                v.tasks.insert(
                                    (s.id, r.task_id),
                                    (
                                        Origin::Drag,
                                        Arc::new(LocalFiles {
                                            items: Vec::new(),
                                            object: None,
                                        }),
                                    ),
                                );
                            } else {
                                v.drag_sources.insert(s.id, (files, ticket));
                            }
                            bail!("拖放檔案提議已失效");
                        }
                        ticket.handed_off();
                        Ok((Origin::Drag, files))
                    })
                });
                let (origin, files) = match explicit {
                    Some(files) => files?,
                    None => (
                        Origin::Clipboard,
                        source
                            .ok_or_else(|| anyhow!("原檔案剪貼簿已失效"))?
                            .files()?,
                    ),
                };
                ensure!(!files.items.is_empty(), "檔案清單為空");
                Ok((origin, files))
            })();
            match result {
                Ok((origin, files)) => {
                    let inserted = STATE.with(|v| {
                        let mut v = v.borrow_mut();
                        let v = v.as_mut().unwrap();
                        if v.tasks.len() >= 32 {
                            return false;
                        }
                        v.tasks.insert((s.id, r.task_id), (origin, files.clone()));
                        true
                    });
                    if !inserted {
                        return s.emit(
                            epoch,
                            response(
                                id,
                                ClipboardResponseKind::FileDescListResponse(
                                    ClipboardFileDescriptorListResponse {
                                        task_id: r.task_id,
                                        segment_count: 0,
                                        err: 2,
                                    },
                                ),
                            ),
                        );
                    }
                    // Stay below the SDK's 512 KiB message ceiling even with long UTF-8 names.
                    let mut segments = Vec::<Vec<ClipboardFileDescriptor>>::new();
                    let mut current = Vec::new();
                    let mut bytes = 0;
                    for item in &files.items {
                        let size = item.desc.encoded_len() + 8;
                        if current.len() == 1500 || bytes + size > 450000 {
                            segments.push(std::mem::take(&mut current));
                            bytes = 0;
                        }
                        // 线上发 Unix 秒（见 `wire_seconds`）：官方客户端按秒读，
                        // 而我们内部、以及给 Windows 的 FILEDESCRIPTORW 里都是 ticks。
                        let mut wire = item.desc.clone();
                        wire.last_write_time = wire_seconds(wire.last_write_time);
                        current.push(wire);
                        bytes += size;
                    }
                    if !current.is_empty() {
                        segments.push(current);
                    }
                    let mut messages = std::collections::VecDeque::new();
                    messages.push_back(response(
                        id,
                        ClipboardResponseKind::FileDescListResponse(
                            ClipboardFileDescriptorListResponse {
                                task_id: r.task_id,
                                segment_count: segments.len() as u32,
                                err: 1,
                            },
                        ),
                    ));
                    for (i, items) in segments.into_iter().enumerate() {
                        messages.push_back(request(
                            s.next(),
                            ClipboardRequestKind::DescSegment(ClipboardFileDescriptorSegment {
                                task_id: r.task_id,
                                segment_id: i as u32 + 1,
                                file_descs: items,
                            }),
                        ));
                    }
                    s.enqueue(Outbound::Packets(epoch, messages))?;
                    Ok(())
                }
                Err(_) => s.emit(
                    epoch,
                    response(
                        id,
                        ClipboardResponseKind::FileDescListResponse(
                            ClipboardFileDescriptorListResponse {
                                task_id: r.task_id,
                                segment_count: 0,
                                err: 2,
                            },
                        ),
                    ),
                ),
            }
        }
        ClipboardRequestKind::FileContentsRequest(r) => {
            let files = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.tasks.get(&(s.id, r.task_id)).map(|(_, f)| f.clone()))
            });
            let result = if s.file_allowed() {
                files
                    .ok_or_else(|| anyhow!("檔案工作已失效"))
                    .and_then(|f| f.read(&r))
            } else {
                Err(anyhow!("檔案剪貼簿已關閉"))
            };
            let (err, data) = match result {
                Ok(data) => (1, data),
                Err(error) => {
                    tracing::debug!(%error, "clipboard file read rejected");
                    (2, Vec::new())
                }
            };
            s.emit(
                epoch,
                response(
                    id,
                    ClipboardResponseKind::FileContentsResponse(ClipboardFileContentsResponse {
                        task_id: r.task_id,
                        err,
                        data,
                        pos_offset: r.pos_offset,
                        list_index: r.list_index,
                    }),
                ),
            )
        }
        ClipboardRequestKind::CancelRequest(r) => {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.tasks.remove(&(s.id, r.task_id));
                }
            });
            s.emit(
                epoch,
                response(
                    id,
                    ClipboardResponseKind::CancelResponse(ClipboardFileCancelResponse {
                        task_id: r.task_id,
                        err: 1,
                    }),
                ),
            )
        }
        // 主控端刚接通、它那边没有可同步的内容：把本机现有的报过去。
        ClipboardRequestKind::OpenuuycFormatListAsk(_) => {
            if s.host_role.load(Ordering::Acquire) && s.file_offers.is_none() {
                attempt(Deferred::Greet(Arc::downgrade(s), epoch), RETRY_LIMIT);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
fn parse_descriptors(bytes: &[u8]) -> Result<Vec<ClipboardFileDescriptor>> {
    ensure!(bytes.len() >= 4, "無效檔案描述");
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    ensure!(
        count <= MAX_FILES && 4 + count * 592 <= bytes.len(),
        "無效檔案描述長度"
    );
    let mut out = Vec::with_capacity(count);
    for b in bytes[4..4 + count * 592].chunks_exact(592) {
        let u32at = |i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let name: Vec<u16> = b[72..592]
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .take_while(|c| *c != 0)
            .collect();
        let name = String::from_utf16(&name)?;
        ensure!(safe_name(&name), "不支援的檔名");
        out.push(ClipboardFileDescriptor {
            file_name: name,
            file_attributes: u32at(36),
            // FD_WRITESTIME 没置位就是这个槽里没有时间，别当成 1601 年用。
            last_write_time: if u32at(0) & 0x20 != 0 {
                u32at(56) as u64 | ((u32at(60) as u64) << 32)
            } else {
                0
            },
            file_size: u32at(68) as u64 | ((u32at(64) as u64) << 32),
        });
    }
    Ok(out)
}
pub(super) struct RemoteOffer {
    file_operation: bool,
    failure: Mutex<Option<String>>,
    pub(super) session: Arc<Inner>,
    pub(super) epoch: u64,
    alive: AtomicBool,
    formats: Vec<Format>,
    task: AtomicU32,
    descriptors: Mutex<Option<Vec<ClipboardFileDescriptor>>>,
    reading: Mutex<()>,
    cached: Mutex<HashMap<u32, Vec<u8>>>,
    dragging: AtomicBool,
    objects: AtomicU32,
    streams: AtomicU32,
    had_object: AtomicBool,
    async_started: AtomicBool,
    async_done: AtomicBool,
    async_result: AtomicI32,
    bytes_read: AtomicU64,
    /// 「对面读完没有」的判断卡住时留下的计数行数，最多十条，见 `status`。
    diagnostics: AtomicU32,
}
#[derive(Clone)]
pub(crate) struct FileOffer(pub(super) Arc<RemoteOffer>);
pub(crate) struct FileOfferStatus {
    pub bytes_read: u64,
    pub completed: Option<Result<(), String>>,
}
impl FileOffer {
    pub fn prepare(&self) -> Result<FileSummary> {
        file_summary(self.0.list()?.iter())
    }
    pub fn object(&self) -> Result<IDataObject> {
        self.0.valid()?;
        Ok(data_object(self.0.clone()))
    }
    pub fn dragging(&self, value: bool) {
        self.0.dragging.store(value, Ordering::Release);
    }
    pub fn cancel(&self) {
        self.0.cancel();
        self.0.session.cancel_pending();
    }
    pub(super) fn valid(&self) -> bool {
        self.0.valid().is_ok()
    }
    pub(super) fn manifest(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        self.0.list()
    }
    pub(super) fn read(&self, index: usize, offset: u64, length: usize) -> Result<Vec<u8>> {
        self.0.valid()?;
        let _busy = self.0.enter_read()?;
        self.0.session.read_file(
            self.0.epoch,
            self.0.task(),
            index.try_into()?,
            offset,
            length,
            2,
        )
    }
    pub fn status(&self) -> FileOfferStatus {
        let error = if self.0.file_operation {
            lock(&self.0.failure).clone()
        } else {
            lock(&self.0.session.error).clone()
        };
        // 对面把数据对象和流都放掉了，它这一轮就读不下去了：要么它自己说了
        // 「做完了」（`EndOperation`，上一支），要么它压根不吭声。以前这里还
        // 要求「没进异步模式」——Shell 的文件复制会先进异步模式，收尾却不总是
        // 调 `EndOperation`，于是主控那边的「正在复制文件」永远挂着不走（数据
        // 其实早就拷完了）。
        let released = self.0.had_object.load(Ordering::Acquire)
            && self.0.objects.load(Ordering::Acquire) == 0
            && self.0.streams.load(Ordering::Acquire) == 0;
        let completed = if let Some(error) = error {
            Some(Err(error))
        } else if self.0.async_done.load(Ordering::Acquire) {
            let result = HRESULT(self.0.async_result.load(Ordering::Acquire));
            Some(result.ok().map_err(|e| e.to_string()))
        } else if released {
            Some(Ok(()))
        } else {
            None
        };
        // 拖放已经收场却还停在「没读完」上：把那一刻的计数留下来（最多十条），
        // 现象再复现时看一眼就知道是哪个数没归零——这条路径没法在本机复现。
        if self.0.file_operation
            && !self.0.dragging.load(Ordering::Acquire)
            && completed.is_none()
            && self.0.diagnostics.fetch_add(1, Ordering::AcqRel) < 10
        {
            tracing::info!(
                objects = self.0.objects.load(Ordering::Acquire),
                streams = self.0.streams.load(Ordering::Acquire),
                had_object = self.0.had_object.load(Ordering::Acquire),
                async_started = self.0.async_started.load(Ordering::Acquire),
                async_done = self.0.async_done.load(Ordering::Acquire),
                bytes_read = self.0.bytes_read.load(Ordering::Acquire),
                "拖放檔案複製還在等對面收尾"
            );
        }
        FileOfferStatus {
            bytes_read: self.0.bytes_read.load(Ordering::Acquire),
            completed,
        }
    }
}
fn data_object(offer: Arc<RemoteOffer>) -> IDataObject {
    offer.objects.fetch_add(1, Ordering::AcqRel);
    offer.had_object.store(true, Ordering::Release);
    RemoteData {
        offer,
        async_mode: AtomicBool::new(true),
        in_operation: AtomicBool::new(false),
        shell: Mutex::new(HashMap::new()),
    }
    .into()
}
impl RemoteOffer {
    fn cancel(&self) {
        self.alive.store(false, Ordering::Release);
        let task = self.task.swap(0, Ordering::AcqRel);
        if task != 0 {
            let _ = self.session.enqueue(Outbound::Cleanup(request(
                self.session.next(),
                ClipboardRequestKind::CancelRequest(ClipboardFileCancelRequest { task_id: task }),
            )));
        }
    }
    fn valid(&self) -> Result<()> {
        ensure!(
            self.alive.load(Ordering::Acquire) && self.session.valid(self.epoch),
            "剪貼簿來源已失效"
        );
        Ok(())
    }
    fn task(&self) -> u32 {
        let existing = self.task.load(Ordering::Acquire);
        if existing != 0 {
            return existing;
        }
        let task = self.session.next() as u32;
        let _ = self
            .task
            .compare_exchange(0, task, Ordering::AcqRel, Ordering::Acquire);
        self.task.load(Ordering::Acquire)
    }
    fn list(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        self.valid()?;
        let existing = lock(&self.descriptors).clone();
        if let Some(v) = existing {
            return Ok(v);
        }
        let _busy = self.enter_read()?;
        let list = self.session.descriptors(self.epoch, self.task())?;
        self.valid()?;
        *lock(&self.descriptors) = Some(list.clone());
        Ok(list)
    }
    fn enter_read(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        let guard = lock(&self.reading);
        self.valid()?;
        Ok(guard)
    }
}
impl Drop for RemoteOffer {
    fn drop(&mut self) {
        self.cancel();
    }
}
fn com_error(e: anyhow::Error) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, e.to_string())
}
enum ShellMedium {
    Memory(Vec<u8>),
    Stream(windows::core::AgileReference<IStream>, usize),
}
impl ShellMedium {
    fn kind(&self) -> TYMED {
        match self {
            Self::Memory(_) => TYMED_HGLOBAL,
            Self::Stream(_, _) => TYMED_ISTREAM,
        }
    }
    fn size(&self) -> usize {
        match self {
            Self::Memory(v) => v.len(),
            Self::Stream(_, n) => *n,
        }
    }
}
#[implement(IDataObject, IDataObjectAsyncCapability)]
struct RemoteData {
    offer: Arc<RemoteOffer>,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    shell: Mutex<HashMap<u32, Arc<ShellMedium>>>,
}
impl Drop for RemoteData {
    fn drop(&mut self) {
        self.offer.objects.fetch_sub(1, Ordering::AcqRel);
    }
}
impl IDataObjectAsyncCapability_Impl for RemoteData_Impl {
    fn SetAsyncMode(&self, value: BOOL) -> windows::core::Result<()> {
        self.async_mode.store(value.as_bool(), Ordering::Release);
        Ok(())
    }
    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(self.async_mode.load(Ordering::Acquire).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.offer.valid().map_err(com_error)?;
        self.in_operation.store(true, Ordering::Release);
        self.offer.async_started.store(true, Ordering::Release);
        Ok(())
    }
    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.in_operation.load(Ordering::Acquire).into())
    }
    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.in_operation.store(false, Ordering::Release);
        self.offer.async_result.store(result.0, Ordering::Release);
        self.offer.async_done.store(true, Ordering::Release);
        if result.is_err() {
            self.offer.session.cancel_pending();
            let task = self.offer.task.swap(0, Ordering::AcqRel);
            *lock(&self.offer.descriptors) = None;
            if task != 0 {
                let _ = self.offer.session.enqueue(Outbound::Cleanup(request(
                    self.offer.session.next(),
                    ClipboardRequestKind::CancelRequest(ClipboardFileCancelRequest {
                        task_id: task,
                    }),
                )));
            }
        }
        Ok(())
    }
}
impl IDataObject_Impl for RemoteData_Impl {
    fn GetData(&self, p: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        self.QueryGetData(p).ok()?;
        let f = unsafe { &*p };
        self.offer.valid().map_err(com_error)?;
        let id = f.cfFormat as u32;
        let private = lock(&self.shell).get(&id).cloned();
        if let Some(private) = private {
            return match private.as_ref() {
                ShellMedium::Memory(bytes) => memory_medium(&bytes),
                ShellMedium::Stream(reference, _) => {
                    // Resolve in the caller's apartment and give every consumer
                    // its own cursor. Never hold our mutex across COM calls.
                    let stream = unsafe { reference.resolve()?.Clone()? };
                    unsafe {
                        stream.Seek(0, STREAM_SEEK_SET, None)?;
                    }
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 {
                            pstm: ManuallyDrop::new(Some(stream)),
                        },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
            };
        }
        if id == formats::register(REMOTE_MARKER) {
            return memory_medium(&[1]);
        }
        if self.offer.file_operation {
            if id == formats::register("InShellDragLoop") {
                return memory_medium(
                    &u32::from(self.offer.dragging.load(Ordering::Acquire)).to_le_bytes(),
                );
            }
            if id == formats::register("Preferred DropEffect") {
                return memory_medium(&1u32.to_le_bytes());
            }
        }
        if id == formats::register("FileContents") {
            let list = self.offer.list().map_err(com_error)?;
            let d = list
                .get(f.lindex as usize)
                .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
            self.offer.streams.fetch_add(1, Ordering::AcqRel);
            let stream: IStream = RemoteStream {
                offer: self.offer.clone(),
                index: f.lindex as u32,
                size: d.file_size,
                position: Mutex::new(0),
                cache: Mutex::new(None),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let data = if id == formats::register("FileGroupDescriptorW") {
            formats::descriptor_bytes(
                &self.offer.list().map_err(com_error)?,
                "不安全的遠端檔名",
            )
            .map_err(com_error)?
        } else {
            let cache = lock(&self.offer.cached).get(&id).cloned();
            if let Some(v) = cache {
                v
            } else {
                let _fetch = FetchGuard::enter()?;
                let f = self
                    .offer
                    .formats
                    .iter()
                    .find(|f| f.local == id)
                    .ok_or_else(|| windows::core::Error::from(DV_E_FORMATETC))?;
                let data = self
                    .offer
                    .session
                    .data(self.offer.epoch, &f.wire)
                    .and_then(|d| {
                        formats::convert(
                            d,
                            f,
                            self.offer.session.platform.load(Ordering::Acquire),
                            false,
                        )
                    })
                    .map_err(com_error)?;
                self.offer.valid().map_err(com_error)?;
                {
                    let mut cache = lock(&self.offer.cached);
                    if cache.values().map(Vec::len).sum::<usize>() + data.len() <= MAX_DATA {
                        cache.insert(id, data.clone());
                    }
                }
                data
            }
        };
        if matches!(id, 14 | 0x8e) {
            let metafile = unsafe { SetEnhMetaFileBits(&data) };
            if metafile.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }
            return Ok(STGMEDIUM {
                tymed: TYMED_ENHMF.0 as u32,
                u: STGMEDIUM_0 {
                    hEnhMetaFile: metafile,
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        memory_medium(&data)
    }
    fn QueryGetData(&self, p: *const FORMATETC) -> HRESULT {
        if p.is_null() {
            return E_POINTER;
        }
        let f = unsafe { &*p };
        if self.offer.valid().is_err() {
            return E_FAIL;
        }
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }
        let id = f.cfFormat as u32;
        let private = self.offer.file_operation
            && (id == formats::register("InShellDragLoop")
                || id == formats::register("Preferred DropEffect")
                || lock(&self.shell).contains_key(&id));
        if id != formats::register(REMOTE_MARKER)
            && !self.offer.formats.iter().any(|v| v.local == id)
            && !private
        {
            return DV_E_FORMATETC;
        }
        let private_kind = lock(&self.shell).get(&id).map(|v| v.kind());
        let kind = if let Some(kind) = private_kind {
            kind
        } else if id == formats::register("FileContents") {
            if f.lindex < 0 {
                return DV_E_LINDEX;
            }
            TYMED_ISTREAM
        } else if matches!(id, 14 | 0x8e) {
            TYMED_ENHMF
        } else {
            TYMED_HGLOBAL
        };
        if f.tymed & kind.0 as u32 == 0 {
            return DV_E_TYMED;
        }
        S_OK
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe {
                (*out).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> windows::core::Result<()> {
        if !self.offer.file_operation {
            return Err(E_NOTIMPL.into());
        }
        if format.is_null() || medium.is_null() {
            return Err(E_POINTER.into());
        }
        let (format, medium) = unsafe { (&*format, &*medium) };

        // Shell's drag-image helper uses registered private formats through
        // SetData/GetData. Never let them replace the read-only file provider.
        if format.cfFormat < 0xc000
            || format.dwAspect != DVASPECT_CONTENT.0
            || format.lindex != -1
            || !format.ptd.is_null()
            || format.cfFormat as u32 == formats::register(REMOTE_MARKER)
            || self
                .offer
                .formats
                .iter()
                .any(|f| f.local == format.cfFormat as u32)
        {
            return Err(E_NOTIMPL.into());
        }
        if format.tymed & medium.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        let data = if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let size = unsafe { GlobalSize(medium.u.hGlobal) };
            if !(1..=1024 * 1024).contains(&size) {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Memory(global_bytes(unsafe { medium.u.hGlobal }).map_err(com_error)?)
        } else if medium.tymed == TYMED_ISTREAM.0 as u32 {
            // The Shell helper supplies an owning IStream. Keep an agile COM
            // reference, not an apartment-bound pointer in our thread-safe object.
            if medium.pUnkForRelease.is_some() {
                return Err(E_NOTIMPL.into());
            }
            let stream = unsafe { medium.u.pstm.as_ref() }
                .ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let mut stat = STATSTG::default();
            unsafe {
                stream.Stat(&mut stat, STATFLAG_NONAME)?;
            }
            if stat.cbSize > 1024 * 1024 {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Stream(
                windows::core::AgileReference::new(stream)?,
                stat.cbSize as usize,
            )
        } else {
            return Err(DV_E_TYMED.into());
        };
        let retired = {
            let mut cache = lock(&self.shell);
            let old = cache.get(&(format.cfFormat as u32)).map_or(0, |v| v.size());
            if (!cache.contains_key(&(format.cfFormat as u32)) && cache.len() >= 32)
                || cache.values().map(|v| v.size()).sum::<usize>() - old + data.size()
                    > 4 * 1024 * 1024
            {
                return Err(E_OUTOFMEMORY.into());
            }
            cache.insert(format.cfFormat as u32, Arc::new(data))
        };
        drop(retired); // COM references may release outside our application mutex.
        if release.as_bool() {
            unsafe {
                let mut owned = std::ptr::read(medium);
                ReleaseStgMedium(&mut owned);
            }
        }
        Ok(())
    }
    fn EnumFormatEtc(&self, dir: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut formats: Vec<_> = self
            .offer
            .formats
            .iter()
            .map(|f| {
                format_etc(
                    f.local,
                    -1,
                    if f.local == formats::register("FileContents") {
                        TYMED_ISTREAM.0
                    } else if matches!(f.local, 14 | 0x8e) {
                        TYMED_ENHMF.0
                    } else {
                        TYMED_HGLOBAL.0
                    } as u32,
                )
            })
            .collect();
        formats.push(format_etc(
            formats::register(REMOTE_MARKER),
            -1,
            TYMED_HGLOBAL.0 as u32,
        ));
        if self.offer.file_operation {
            for name in ["InShellDragLoop", "Preferred DropEffect"] {
                formats.push(format_etc(
                    formats::register(name),
                    -1,
                    TYMED_HGLOBAL.0 as u32,
                ));
            }
            for (id, medium) in lock(&self.shell).iter() {
                if !formats.iter().any(|f| f.cfFormat as u32 == *id) {
                    formats.push(format_etc(*id, -1, medium.kind().0 as u32));
                }
            }
        }
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
#[implement(IStream)]
struct RemoteStream {
    offer: Arc<RemoteOffer>,
    index: u32,
    size: u64,
    position: Mutex<u64>,
    cache: Mutex<Option<ReadCache>>,
}
static READ_CACHE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct ReadCache {
    offset: u64,
    bytes: Vec<u8>,
}
impl ReadCache {
    fn reserve(offset: u64) -> Option<Self> {
        READ_CACHE_BYTES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(FILE_BLOCK).filter(|n| *n <= 16 * 1024 * 1024)
            })
            .ok()?;
        Some(Self {
            offset,
            bytes: Vec::new(),
        })
    }
    fn contains(&self, offset: u64) -> bool {
        offset >= self.offset && offset - self.offset < self.bytes.len() as u64
    }
}
impl Drop for ReadCache {
    fn drop(&mut self) {
        READ_CACHE_BYTES.fetch_sub(FILE_BLOCK, Ordering::AcqRel);
    }
}
impl Drop for RemoteStream {
    fn drop(&mut self) {
        self.offer.streams.fetch_sub(1, Ordering::AcqRel);
    }
}
impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, p: *mut std::ffi::c_void, length: u32, read: *mut u32) -> HRESULT {
        if !read.is_null() {
            unsafe {
                *read = 0;
            }
        }
        if p.is_null() && length != 0 {
            return E_POINTER;
        }
        let result = (|| -> Result<u32> {
            self.offer.valid()?;
            // Serialize before taking the cursor: another Read may have moved
            // it while this caller waited for the task's current RPC to finish.
            let _busy = self.offer.enter_read()?;
            let pos = *lock(&self.position);
            if pos >= self.size || length == 0 {
                return Ok(0);
            }
            // GetData(FileContents) already established this stream's descriptor.
            // Do not clone the entire directory manifest for every small read.
            let wanted = (length as u64).min(self.size - pos);
            // Shell commonly asks for small reads. Reuse one ordinary protocol
            // block locally, preserving task-only response correlation.
            let mut cache = lock(&self.cache).take();
            let mut done = 0u64;
            while done < wanted {
                let mut uncached = Vec::new();
                let offset = pos + done;
                if !cache.as_ref().is_some_and(|c| c.contains(offset)) {
                    drop(cache.take());
                    cache = ReadCache::reserve(offset);
                    let length = (if cache.is_some() {
                        FILE_BLOCK as u64
                    } else {
                        wanted - done
                    })
                    .min(FILE_BLOCK as u64)
                    .min(self.size - offset) as usize;
                    let data = self.offer.session.read_file(
                        self.offer.epoch,
                        self.offer.task(),
                        self.index,
                        offset,
                        length,
                        2,
                    )?;
                    self.offer.valid()?;
                    if data.is_empty() {
                        break;
                    }
                    if let Some(c) = cache.as_mut() {
                        c.bytes = data;
                    } else {
                        uncached = data;
                    }
                }
                let data = if let Some(cached) = cache.as_ref() {
                    let start = (offset - cached.offset) as usize;
                    &cached.bytes
                        [start..start + ((wanted - done) as usize).min(cached.bytes.len() - start)]
                } else {
                    &uncached[..]
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        p.cast::<u8>().add(done as usize),
                        data.len(),
                    );
                }
                done += data.len() as u64;
                self.offer
                    .bytes_read
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                *lock(&self.position) = pos + done;
                if !read.is_null() {
                    unsafe {
                        *read = done as u32;
                    }
                }
            }
            *lock(&self.cache) = cache;
            Ok(done as u32)
        })();
        match result {
            Ok(done) => {
                if !read.is_null() {
                    unsafe {
                        *read = done;
                    }
                }
                if done == length { S_OK } else { S_FALSE }
            }
            Err(e) => {
                *lock(&self.offer.failure) = Some(e.to_string());
                self.offer.session.fail(e.to_string());
                E_FAIL
            }
        }
    }
    fn Write(&self, _: *const std::ffi::c_void, _: u32, w: *mut u32) -> HRESULT {
        if !w.is_null() {
            unsafe {
                *w = 0;
            }
        }
        STG_E_ACCESSDENIED
    }
}
impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, delta: i64, origin: STREAM_SEEK, out: *mut u64) -> windows::core::Result<()> {
        let mut pos = lock(&self.position);
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos,
            STREAM_SEEK_END => self.size,
            _ => return Err(E_INVALIDARG.into()),
        };
        let new = base
            .checked_add_signed(delta)
            .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
        *pos = new;
        // Keep an adjacent seek inside the cached block, but do not retain an
        // unrelated block when a consumer jumps to another part of the file.
        let mut cache = lock(&self.cache);
        if !cache.as_ref().is_some_and(|c| c.contains(new)) {
            *cache = None;
        }
        if !out.is_null() {
            unsafe {
                *out = new;
            }
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(
        &self,
        target: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> windows::core::Result<()> {
        let target = target.ok()?;
        let mut total = 0;
        let mut bytes = vec![0; FILE_BLOCK];
        while total < count {
            let n = (count - total).min(FILE_BLOCK as u64) as u32;
            let mut got = 0;
            self.Read(bytes.as_mut_ptr().cast(), n, &mut got).ok()?;
            if got == 0 {
                break;
            }
            let mut sent = 0;
            unsafe {
                target
                    .Write(bytes.as_ptr().cast(), got, Some(&mut sent))
                    .ok()?;
            }
            if sent != got {
                return Err(STG_E_WRITEFAULT.into());
            }
            total += got as u64;
        }
        if !read.is_null() {
            unsafe {
                *read = total;
            }
        }
        if !written.is_null() {
            unsafe {
                *written = total;
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, p: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *p = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                grfMode: STGM_READ,
                ..Default::default()
            };
        }
        Ok(())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        self.offer.streams.fetch_add(1, Ordering::AcqRel);
        Ok(RemoteStream {
            offer: self.offer.clone(),
            index: self.index,
            size: self.size,
            position: Mutex::new(*lock(&self.position)),
            cache: Mutex::new(None),
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些测试真的读写剪贴板。剪贴板按窗口站分，所以只在私有窗口站里跑：用
    /// `STARTUPINFO.lpDesktop` 把整个测试进程起在一个新建的窗口站上。落在交互窗口站
    /// 上就直接失败，免得动到用户正在用的剪贴板。
    /// 返回的锁让这几个测试一个一个跑：它们共用同一块剪贴板和同一条 STA 线程。
    fn isolated() -> std::sync::MutexGuard<'static, ()> {
        use windows::Win32::System::StationsAndDesktops::*;
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = lock(&SERIAL);
        let mut name = [0u16; 128];
        unsafe {
            GetUserObjectInformationW(
                HANDLE(GetProcessWindowStation().unwrap().0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                256,
                None,
            )
            .unwrap();
        }
        let name = String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap()]);
        assert!(
            !name.eq_ignore_ascii_case("WinSta0"),
            "只能在私有視窗站裡跑，目前是 {name}"
        );
        serial
    }

    /// 等 STA 线程把排在前面的事都做完：借一条必定被拒绝、但一定回话的命令。
    fn settled() {
        let (reply, done) = tokio::sync::oneshot::channel();
        let nothing = PreparedFiles {
            items: Vec::new(),
            summary: FileSummary {
                count: 0,
                bytes: 0,
                first_name: String::new(),
            },
        };
        // STA 已经停了就没有什么可等的。
        if post(Command::PublishFiles(Weak::new(), 0, nothing, reply)).is_ok() {
            let _ = done.blocking_recv();
        }
    }

    /// 测试里的会话。结束时像真实会话那样停用，并等 STA 收拾完：不停用的话，挂在剪贴板上
    /// 的远端内容会一直拽着它，下一个测试里它还算在线，本地一复制还会往它那儿发。
    struct Session(Clipboard);
    impl Drop for Session {
        fn drop(&mut self) {
            self.0.suspend();
            settled();
        }
    }
    impl std::ops::Deref for Session {
        type Target = Clipboard;
        fn deref(&self) -> &Clipboard {
            &self.0
        }
    }

    /// 一个已经激活的会话；它发出去的包都收进通道里，没有人回答。`prepare` 在激活前
    /// 定下它是哪一端、对面是谁。
    fn session(
        runtime: &tokio::runtime::Runtime,
        prepare: impl FnOnce(&Clipboard),
    ) -> (Session, std::sync::mpsc::Receiver<Envelope>) {
        let clipboard = Clipboard::new();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.spawn(clipboard.sender(move |_, data| {
            let _ = tx.send(Envelope::decode(data.as_slice()).unwrap());
            async { Ok(()) }
        }));
        clipboard.set_enabled(true).unwrap();
        prepare(&clipboard);
        clipboard.policy(true, false);
        (Session(clipboard), rx)
    }

    /// 等到一份格式清单。`existing` 分开两种：接通时报的「早就在的内容」（带复制了多久），
    /// 和剪贴板变化时报的。
    fn list(
        rx: &std::sync::mpsc::Receiver<Envelope>,
        existing: bool,
    ) -> ClipboardFormatListRequest {
        let wanted = |kind: &ClipboardRequestKind| {
            matches!(kind, ClipboardRequestKind::FormatList(list)
                if list.openuuyc_age_ms.is_some() == existing)
        };
        match sent(rx, wanted) {
            ClipboardRequestKind::FormatList(list) => list,
            _ => unreachable!(),
        }
    }

    fn sent(
        rx: &std::sync::mpsc::Receiver<Envelope>,
        wanted: impl Fn(&ClipboardRequestKind) -> bool,
    ) -> ClipboardRequestKind {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let envelope = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("沒等到預期的剪貼簿訊息");
            if let Some(kind) = envelope.request.and_then(|r| r.clip).and_then(|c| c.which)
                && wanted(&kind)
            {
                return kind;
            }
        }
    }

    /// 对面发来一份格式清单；`age` 是「接通之前就在了，复制了这么久」。
    fn offer(clipboard: &Clipboard, id: i64, format: u32, age: Option<u64>) {
        let list = ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
            formats: vec![ClipboardFormat {
                id: format,
                name: formats::name(format),
            }],
            has_action: 0,
            drag_drop_action: None,
            openuuyc_age_ms: age,
        });
        clipboard
            .receive(&request(id, list).encode_to_vec())
            .unwrap();
    }

    fn available(id: u32) -> bool {
        unsafe { IsClipboardFormatAvailable(id) }.is_ok()
    }

    /// 剪贴板上的另一个程序。打开剪贴板要有个窗口当主人：同一进程里不带窗口的两次
    /// 打开互相不排斥，占不住。
    struct Program(HWND);
    impl Program {
        fn new() -> Self {
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::w!("STATIC"),
                    windows::core::w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            };
            Self(window.unwrap())
        }
        /// 像真实程序那样打开：别人（比如刚挂完清单的 OLE）占着就等它放手。
        fn open(&self) {
            while unsafe { OpenClipboard(Some(self.0)) }.is_err() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    impl Drop for Program {
        fn drop(&mut self) {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    /// 本机的另一个程序复制了一段文本；`None` 是把剪贴板清空。
    fn copy(text: Option<&str>) {
        let program = Program::new();
        program.open();
        unsafe {
            EmptyClipboard().unwrap();
            if let Some(text) = text {
                let text = memory_medium(&formats::unicode(text)).unwrap();
                SetClipboardData(13, Some(HANDLE(text.u.hGlobal.0))).unwrap();
            }
            CloseClipboard().unwrap();
        }
    }

    fn until(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// 复制的那一刻剪贴板被别的程序连着占住（实机上是剪贴板历史和几个 Qt 程序，
    /// 复制图片时合起来上百毫秒），比 `clipboard_retry` 等得久。清单要在它放手后补发。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn copy_made_while_the_clipboard_is_busy_is_still_announced() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_clipboard, rx) = session(&runtime, |_| {});
        let hold = Duration::from_millis(400);
        let copier = Program::new();
        copier.open();
        unsafe {
            EmptyClipboard().unwrap();
            let text = memory_medium(&formats::unicode("busy")).unwrap();
            SetClipboardData(13, Some(HANDLE(text.u.hGlobal.0))).unwrap();
        }
        // 复制的人一关，这个线程立刻再打开：抢在我们的监听者前面。
        let hog = std::thread::spawn(move || unsafe {
            let hog = Program::new();
            while OpenClipboard(Some(hog.0)).is_err() {}
            std::thread::sleep(hold);
            CloseClipboard().unwrap();
        });
        std::thread::sleep(Duration::from_millis(50));
        let closed = Instant::now();
        unsafe { CloseClipboard().unwrap() };
        let list = list(&rx, false);
        hog.join().unwrap();
        assert!(closed.elapsed() >= hold, "無法取得使用權，已略過這次驗證");
        assert!(list.formats.iter().any(|f| f.id == 13), "補發的清單裡沒有文字");
    }

    /// 只放 CF_BITMAP 的来源，像 ShareX（.NET 的 `DataFormats.Bitmap`）复制图片那样。
    #[implement(IDataObject)]
    struct BitmapSource;
    impl IDataObject_Impl for BitmapSource_Impl {
        fn GetData(&self, p: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
            self.QueryGetData(p).ok()?;
            Ok(STGMEDIUM {
                tymed: TYMED_GDI.0 as u32,
                u: STGMEDIUM_0 {
                    hBitmap: unsafe { CreateBitmap(4, 4, 1, 32, None) },
                },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }
        fn QueryGetData(&self, p: *const FORMATETC) -> HRESULT {
            let f = unsafe { &*p };
            if f.cfFormat == 2 && f.tymed & TYMED_GDI.0 as u32 != 0 {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }
        fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
            E_NOTIMPL
        }
        fn SetData(
            &self,
            _: *const FORMATETC,
            _: *const STGMEDIUM,
            _: BOOL,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn EnumFormatEtc(&self, _: u32) -> windows::core::Result<IEnumFORMATETC> {
            unsafe { SHCreateStdEnumFmtEtc(&[format_etc(2, -1, TYMED_GDI.0 as u32)]) }
        }
        fn DAdvise(
            &self,
            _: *const FORMATETC,
            _: u32,
            _: Ref<IAdviseSink>,
        ) -> windows::core::Result<u32> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }
        fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }
        fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
            Err(OLE_E_ADVISENOTSUPPORTED.into())
        }
    }

    /// OLE 的清单里只有 CF_BITMAP（ShareX 复制图片就是这样）：要改报 CF_DIB，对端来取
    /// 也要真取得到，那份是 Windows 从 CF_BITMAP 转出来的。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn bitmap_only_copy_is_offered_as_a_dib() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (clipboard, rx) = session(&runtime, |_| {});
        std::thread::spawn(|| unsafe {
            OleInitialize(None).unwrap();
            let source: IDataObject = BitmapSource.into();
            while OleSetClipboard(&source).is_err() {
                std::thread::sleep(Duration::from_millis(1));
            }
            OleFlushClipboard().unwrap();
            OleUninitialize();
        })
        .join()
        .unwrap();
        let list = list(&rx, false);
        assert!(list.formats.iter().any(|f| f.id == 8), "清單裡沒有 CF_DIB");
        assert!(
            list.formats.iter().all(|f| f.id != 2),
            "清單裡有帶不過去的 CF_BITMAP"
        );
        let ask = ClipboardRequestKind::FormatDataAsk(ClipboardFormatDataAsk {
            format_id: 8,
            block_key: "dib".into(),
            format_name: String::new(),
            openuuyc_deflate: false,
        });
        clipboard.receive(&request(1, ask).encode_to_vec()).unwrap();
        receive_blocks(&rx, "dib", Some(&clipboard));
    }

    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn copy_retries_the_full_send_queue_without_announcing_twice() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_working, working) = session(&runtime, Clipboard::host_role);
        let (tx, mut queued) = mpsc::channel(1);
        let clipboard = Clipboard::new();
        clipboard.host_role();
        *lock(&clipboard.0.sender) = Some(tx);
        clipboard.set_enabled(true).unwrap();
        clipboard.policy(true, false);
        clipboard
            .0
            .emit(clipboard.epoch(), Envelope::default())
            .unwrap();
        let stalled = Session(clipboard);
        settled();

        copy(Some("copy once"));
        assert!(until(|| stalled.snapshot().error.is_some()));
        queued.try_recv().unwrap();
        let mut announcement = None;
        assert!(
            until(|| {
                announcement = queued.try_recv().ok();
                announcement.is_some()
            }),
            "傳送佇列空了，原來那次複製卻沒補發"
        );
        let Outbound::Message(_, envelope) = announcement.unwrap().item else {
            panic!("再試一次沒有發出剪貼簿訊息");
        };
        assert!(matches!(
            envelope.request.and_then(|r| r.clip).and_then(|c| c.which),
            Some(ClipboardRequestKind::FormatList(list)) if list.formats.iter().any(|f| f.id == 13)
        ));
        assert!(list(&working, false).formats.iter().any(|f| f.id == 13));
        assert!(working.recv_timeout(Duration::from_millis(250)).is_err());
    }

    /// 本地程序正在粘贴上一份远端内容（它开着剪贴板等我们取数据）时，对面又复制了
    /// 新的。新清单是在那次取数据的等待里处理的，当场挂不上；要等粘贴的程序放手后
    /// 挂上去，而不是丢掉。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn offer_arriving_during_a_paste_is_applied_afterwards() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (clipboard, rx) = session(&runtime, |_| {});
        let html = formats::register("HTML Format");
        offer(&clipboard, 1, 13, None);
        assert!(until(|| available(13)), "第一份清單沒掛上");
        let paste = std::thread::spawn(|| unsafe {
            let program = Program::new();
            program.open();
            let pasted = GetClipboardData(13).is_ok();
            CloseClipboard().unwrap();
            pasted
        });
        // 取数据的请求发出来了，说明粘贴的线程正开着剪贴板等我们。
        sent(&rx, |kind| matches!(kind, ClipboardRequestKind::FormatDataAsk(_)));
        offer(&clipboard, 2, html, None);
        assert!(!paste.join().unwrap(), "被換掉的那份內容不該再粘得出來");
        assert!(
            until(|| available(html) && !available(13)),
            "貼上結束後新清單沒有掛上"
        );
    }

    /// 接通之前复制的东西，接通时主控端要报给对面，并且说明它复制了多久。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn copy_made_before_the_session_is_announced_when_it_connects() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(Some("before"));
        let (_clipboard, rx) = session(&runtime, |_| {});
        let list = list(&rx, true);
        assert!(list.formats.iter().any(|f| f.id == 13), "清單裡沒有文字");
    }

    /// 主控端接通时自己没有可报的（剪贴板是空的）：请 OpenUUYC 被控端报它的。
    /// 对官方被控端什么也不发——它不认识这个请求。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn controller_with_nothing_to_offer_asks_an_openuuyc_host() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(None);
        let asked = |kind: &ClipboardRequestKind| {
            matches!(kind, ClipboardRequestKind::OpenuuycFormatListAsk(_))
        };
        let (_official, rx) = session(&runtime, |_| {});
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "對官方被控端不該發任何東西"
        );
        let (_ours, rx) = session(&runtime, |clipboard| clipboard.openuuyc_peer(true));
        sent(&rx, asked);
    }

    /// 被控端被问到时，把本机现有的内容报回去。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn host_answers_the_ask_with_what_it_has() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(Some("host"));
        let (clipboard, rx) = session(&runtime, Clipboard::host_role);
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "被控端不該在主控端開口之前報"
        );
        let ask = ClipboardRequestKind::OpenuuycFormatListAsk(ClipboardFormatListAsk {});
        clipboard
            .receive(&request(1, ask).encode_to_vec())
            .unwrap();
        let list = list(&rx, true);
        assert!(list.formats.iter().any(|f| f.id == 13), "清單裡沒有文字");
    }

    /// 两边接通前都有内容：被控端这份复制得更晚，就留着自己的，并把它报回去。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn host_keeps_its_newer_copy_and_reports_it_back() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(Some("host"));
        let (clipboard, rx) = session(&runtime, Clipboard::host_role);
        let html = formats::register("HTML Format");
        offer(&clipboard, 1, html, Some(3_600_000));
        let list = list(&rx, true);
        assert!(list.formats.iter().any(|f| f.id == 13), "報回去的清單裡沒有文字");
        assert!(
            available(13) && !available(html),
            "本機更新的那份被對面的舊內容蓋掉了"
        );
    }

    /// 两边接通前都有内容：主控端那份更新（或者一样新旧），被控端收下它。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn host_takes_the_controllers_newer_copy() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(Some("host"));
        let (clipboard, _rx) = session(&runtime, Clipboard::host_role);
        let html = formats::register("HTML Format");
        offer(&clipboard, 1, html, Some(0));
        assert!(
            until(|| available(html) && !available(13)),
            "主控端更新的那份沒有掛上"
        );
    }

    #[test]
    fn nested_ole_fetch_cannot_request_the_same_remote_copy() {
        let outer = FetchGuard::enter().unwrap();
        assert!(FetchGuard::enter().is_err());
        drop(outer);
        assert!(FetchGuard::enter().is_ok());
    }
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑"]
    fn remote_offer_invalidates_the_local_ole_source() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        copy(Some("local"));
        let (clipboard, rx) = session(&runtime, |_| {});
        list(&rx, true);
        let html = formats::register("HTML Format");
        offer(&clipboard, 2, html, None);
        assert!(until(|| available(html)));
        ask(&clipboard, "old", true);
        let reply = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(reply.response.and_then(|r| r.clip).and_then(|c| c.which),
            Some(ClipboardResponseKind::FormatDataConfirm(c)) if c.err != 1));
    }

    /// 杂乱的汉字：压不掉多少，几兆的内容压完仍然是好几十块。
    fn noise(chars: usize) -> String {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        (0..chars)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                char::from_u32(0x4e00 + (seed % 0x5000) as u32).unwrap()
            })
            .collect()
    }

    /// 对端来要会话刚报出去的文本；`deflate` 是它说自己会解压（只有 OpenUUYC 会说）。
    fn ask(clipboard: &Clipboard, key: &str, deflate: bool) {
        let ask = ClipboardRequestKind::FormatDataAsk(ClipboardFormatDataAsk {
            format_id: 13,
            block_key: key.into(),
            format_name: String::new(),
            openuuyc_deflate: deflate,
        });
        clipboard
            .receive(&request(1, ask).encode_to_vec())
            .unwrap();
    }

    /// 等对端收到下一块数据；等了 `wait` 还没有就是 `None`。
    fn block(
        rx: &std::sync::mpsc::Receiver<Envelope>,
        wait: Duration,
    ) -> Option<ClipboardDataBlock> {
        let deadline = Instant::now() + wait;
        loop {
            let envelope = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()?;
            if let Some(ClipboardRequestKind::DataBlock(block)) =
                envelope.request.and_then(|r| r.clip).and_then(|c| c.which)
            {
                return Some(block);
            }
        }
    }

    /// 像对端那样回一条「这一块收下了」。
    fn acknowledge(clipboard: &Clipboard, block: &ClipboardDataBlock) {
        let confirm = ClipboardResponseKind::DataBlockConfirm(ClipboardDataBlockConfirm {
            block_key: block.block_key.clone(),
            block_id: block.block_id,
            err: 1,
        });
        clipboard
            .receive(&response(0, confirm).encode_to_vec())
            .unwrap();
    }

    /// 像对端那样收一份分块发来的内容，收齐为止；返回块数、从第一块到最后一块用了多久。
    /// 给了 `confirm` 就每收一块立刻回确认，不给就是一个从不回确认的对端。
    fn receive_blocks(
        rx: &std::sync::mpsc::Receiver<Envelope>,
        key: &str,
        confirm: Option<&Clipboard>,
    ) -> (usize, Duration) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut count, mut got, mut first) = (None, 0, None);
        loop {
            let envelope = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("資料塊沒收齊");
            if let Some(ClipboardResponseKind::FormatDataConfirm(v)) =
                envelope.response.and_then(|r| r.clip).and_then(|c| c.which)
                && v.block_key == key
            {
                assert_eq!(
                    (v.err, v.openuuyc_inflated),
                    (1, 0),
                    "沒說會解壓縮的遠端收到了壓過的資料"
                );
                count = Some(v.block_count as usize);
            }
            let Some(request) = envelope.request else {
                continue;
            };
            if let Some(ClipboardRequestKind::DataBlock(block)) =
                request.clip.and_then(|c| c.which)
                && block.block_key == key
            {
                got += 1;
                let first = *first.get_or_insert_with(Instant::now);
                if let Some(clipboard) = confirm {
                    acknowledge(clipboard, &block);
                }
                if Some(got) == count {
                    return (got, first.elapsed());
                }
            }
        }
    }

    /// 给不是 OpenUUYC 的对端发数据块：不压缩，也不一次塞好几块。它不回确认，就按以前
    /// 每 20 毫秒一块的节奏来；回确认，就收一块放一块，不等节拍。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn blocks_follow_the_confirms_and_keep_the_old_pace_without_them() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (clipboard, rx) = session(&runtime, |_| {});
        let text = "a".repeat(1_500_000);
        copy(Some(&text));
        list(&rx, false);
        ask(&clipboard, "quiet", false);
        let (blocks, quiet) = receive_blocks(&rx, "quiet", None);
        assert_eq!(blocks, formats::unicode(&text).len().div_ceil(BLOCK));
        ask(&clipboard, "prompt", false);
        let (_, prompt) = receive_blocks(&rx, "prompt", Some(&*clipboard));
        assert!(
            quiet >= Duration::from_millis(200),
            "不回確認時發得比以前的節奏快：{quiet:?}"
        );
        assert!(prompt * 3 < quiet, "回了確認也沒變快：{prompt:?} 對 {quiet:?}");
    }

    /// OpenUUYC 对端：一次放好几块在路上，然后只照它的确认放行。它慢下来（多半是网络慢）
    /// 就等它，不像以前那样每个节拍硬塞一块——被控端一路上的队列就是这样被塞满、整次粘贴
    /// 作废的。整整一秒没动静才退回以前的节奏，免得卡死。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn an_openuuyc_peer_that_falls_behind_is_waited_for() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (clipboard, rx) = session(&runtime, |_| {});
        copy(Some(&noise(1_500_000)));
        list(&rx, false);
        ask(&clipboard, "slow", true);
        let wait = Duration::from_secs(5);
        let burst: Vec<_> = (0..WINDOW)
            .map(|_| block(&rx, wait).expect("開頭那幾塊沒有一起發出來"))
            .collect();
        let pause = Duration::from_millis(500);
        assert!(block(&rx, pause).is_none(), "對面一塊沒確認就接著發了");
        acknowledge(&clipboard, &burst[0]);
        assert!(block(&rx, wait).is_some(), "確認了一塊也沒放行下一塊");
        assert!(block(&rx, pause).is_none(), "確認一塊卻放行了不止一塊");
        assert!(
            block(&rx, Duration::from_secs(2)).is_some(),
            "對面一直沒動靜時沒有退回原來的節奏"
        );
    }

    /// 两个 OpenUUYC 会话背靠背接起来，把一份好几兆的内容从头传到尾：压缩、一次放好几块
    /// 在路上、对面解压，粘出来要一字节不差。
    #[test]
    #[ignore = "讀寫剪貼簿，只能在私有視窗站裡跑（見 isolated）"]
    fn large_content_survives_the_trip_between_two_openuuyc_peers() {
        let _serial = isolated();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (asker, source) = (Clipboard::new(), Clipboard::new());
        let _sessions = (Session(asker.clone()), Session(source.clone()));
        let blocks = Arc::new(AtomicU32::new(0));
        for (from, to) in [(&asker, &source), (&source, &asker)] {
            let (to, blocks) = (to.clone(), blocks.clone());
            runtime.spawn(from.sender(move |_, data| {
                let kind = Envelope::decode(data.as_slice())
                    .unwrap()
                    .request
                    .and_then(|r| r.clip)
                    .and_then(|c| c.which);
                match kind {
                    // 两个会话其实共用同一块剪贴板：收了清单就会把刚复制的内容换成
                    // 「对面的」。所以清单不转发，下面直接去要数据。
                    Some(ClipboardRequestKind::FormatList(_)) => {}
                    kind => {
                        if matches!(kind, Some(ClipboardRequestKind::DataBlock(_))) {
                            blocks.fetch_add(1, Ordering::AcqRel);
                        }
                        to.receive(&data).unwrap();
                    }
                }
                async { Ok(()) }
            }));
            from.set_enabled(true).unwrap();
            from.policy(true, false);
        }
        let text_format = ClipboardFormat {
            id: 13,
            name: String::new(),
        };
        let paste = |text: &str| {
            copy(Some(text));
            let expected = formats::unicode(text);
            let mut pasted = Vec::new();
            // 清单还没发出去时对面答不上，再问就是了。
            assert!(
                until(|| {
                    blocks.store(0, Ordering::Release);
                    pasted = asker.0.data(asker.epoch(), &text_format).unwrap_or_default();
                    pasted.starts_with(&expected)
                }),
                "粘出來的和複製的不一樣"
            );
            blocks.load(Ordering::Acquire) as usize
        };
        // 全是同一个字：压完不满一块。
        assert_eq!(paste(&"a".repeat(1_500_000)), 1);
        // 杂乱的内容：仍然是好几十块，比一次能放在路上的多。
        let noise = noise(1_500_000);
        let sent = paste(&noise);
        assert!(
            sent > WINDOW as usize && sent < formats::unicode(&noise).len().div_ceil(BLOCK),
            "雜亂內容應該壓小一點、但仍然分很多塊：{sent}"
        );
    }
}
