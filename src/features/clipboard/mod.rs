//! Device-scoped clipboard RPC with a process-wide platform adapter.
pub(crate) mod drag;
mod formats;
#[cfg(target_os = "linux")]
#[path = "fuse_linux.rs"]
mod fuse;
#[cfg(windows)]
mod native;
#[cfg(not(windows))]
#[path = "native_linux.rs"]
mod native;
mod protocol;
#[cfg(target_os = "linux")]
#[path = "watch_linux.rs"]
mod watch;
#[cfg(target_os = "linux")]
#[path = "x11_offer_linux.rs"]
mod x11_offer;
#[cfg(target_os = "linux")]
#[path = "x11_read_linux.rs"]
mod x11_read;
use anyhow::{Result, anyhow, bail, ensure};
pub(crate) use native::{FileOffer, FileSummary};
use prost::Message;
use protocol::*;
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use webrtc::data_channel::RTCDataChannel;

const BLOCK: usize = 128 * 1024;
const FILE_BLOCK: usize = 512000;
const MAX_DATA: usize = 128 * 1024 * 1024;
const MAX_FILES: usize = 100_000;
const MAX_PENDING: usize = 64;
const REQUEST_IDLE: Duration = Duration::from_secs(15);
const REQUEST_LIMIT: Duration = Duration::from_secs(120);
/// 发数据块时，OpenUUYC 对端还没确认的块最多攒这么多就先停手等它。它一路上的队列都是
/// 32 格，8 块（1 MiB）挤不满哪一格；别的对端一次只放一块在路上。
const WINDOW: u32 = 8;
/// OpenUUYC 对端每一块都回确认，所以只照确认放行；连着这么多个节拍（一秒）没有一块是靠
/// 确认放行的，才每个节拍硬发一块——那是它卡住了，或者中途停用、不再回了。别的对端回不回
/// 确认不知道，一个节拍没放行就硬发，和以前每个节拍一块一样快。
const PATIENCE: u32 = 50;
pub(crate) fn shutdown() {
    native::shutdown();
}
/// 程序一起来就开始记本机剪贴板是哪一刻变的（只记时刻，不读内容）。等会话接通才开始
/// 记就晚了：接通之前复制的东西分不出和对面那份谁新。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn track() {
    if let Err(error) = native::start() {
        tracing::warn!(%error, "剪貼簿變化記錄沒有啟動");
    }
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, PartialEq, Message)]
struct Header {
    #[prost(int64, tag = "1")]
    id: i64,
}
#[derive(Clone, PartialEq, Message)]
struct Request {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "9")]
    clip: Option<ClipboardRequest>,
    #[prost(message, optional, tag = "10")]
    text: Option<ClipboardTextChangeRequest>,
}
#[derive(Clone, PartialEq, Message)]
struct Response {
    #[prost(message, optional, tag = "1")]
    header: Option<Header>,
    #[prost(message, optional, tag = "5")]
    clip: Option<ClipboardResponse>,
    #[prost(message, optional, tag = "6")]
    text: Option<ClipboardTextChangeResponse>,
}
#[derive(Clone, PartialEq, Message)]
struct Envelope {
    #[prost(message, optional, tag = "21")]
    request: Option<Request>,
    #[prost(message, optional, tag = "22")]
    response: Option<Response>,
}
#[derive(Clone)]
pub(crate) struct Clipboard(Arc<Inner>);
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(crate) enum FileCopy {
    Receiving { bytes: u64, total: u64 },
    Ready(Instant),
    Failed(Instant),
}

pub(crate) struct Snapshot {
    pub enabled: bool,
    pub files: bool,
    pub active: bool,
    #[cfg(target_os = "macos")]
    pub files_allowed: bool,
    #[cfg(target_os = "macos")]
    pub file_copy: Option<FileCopy>,
    pub error: Option<String>,
}
struct Inner {
    id: u64,
    permitted: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    enabled: AtomicBool,
    files: AtomicBool,
    active: AtomicBool,
    allowed_files: AtomicBool,
    #[cfg(target_os = "macos")]
    file_copy: Mutex<Option<FileCopy>>,
    epoch: AtomicU64,
    platform: AtomicI32,
    serial: AtomicU32,
    sender: Mutex<Option<mpsc::Sender<Queued>>>,
    pending: Mutex<HashMap<i64, Pending>>,
    error: Mutex<Option<String>>,
    file_offers: Option<mpsc::Sender<FileOffer>>,
    explicit_drop: AtomicU64,
    auto_save: Mutex<Option<Arc<drag::Submission>>>,
    incoming_drops: AtomicU32,
    drop_pointer: AtomicU32,
    host_role: AtomicBool,
    openuuyc_peer: AtomicBool,
    /// 对面新确认了几块我们发出去的数据，发送循环取走后清零；`acked` 负责叫醒它。
    acks: AtomicU32,
    acked: tokio::sync::Notify,
}
static SEND_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct SendBudget(usize);
impl Drop for SendBudget {
    fn drop(&mut self) {
        SEND_BYTES.fetch_sub(self.0, Ordering::AcqRel);
    }
}
struct Queued {
    item: Outbound,
    budget: SendBudget,
}
enum Outbound {
    Packets(u64, std::collections::VecDeque<Envelope>),
    Cleanup(Envelope),
    Message(u64, Envelope),
    Blocks(u64, i64, Stream),
}
/// 一份要分块发出去的剪贴板内容。
struct Stream {
    key: String,
    data: Vec<u8>,
    /// 不为 0：`data` 是压过的，解开后这么长。
    inflated: u64,
    /// 问的是 OpenUUYC：发送循环对它用 `WINDOW` 和 `PATIENCE`。
    openuuyc: bool,
    offset: usize,
}
impl Outbound {
    /// 回答一次取数据的请求。问的是 OpenUUYC（只有它带 `openuuyc_deflate`）就可以多攒
    /// 几块在路上；内容不止一块、压了又确实变小，就压了再发——位图一压常常只剩几分之一。
    fn blocks(epoch: u64, id: i64, ask: ClipboardFormatDataAsk, data: Vec<u8>) -> Self {
        let mut stream = Stream {
            key: ask.block_key,
            data,
            inflated: 0,
            openuuyc: ask.openuuyc_deflate,
            offset: 0,
        };
        if ask.openuuyc_deflate && stream.data.len() > BLOCK {
            use std::io::Write as _;
            let mut packed =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            if packed.write_all(&stream.data).is_ok()
                && let Ok(packed) = packed.finish()
                && packed.len() < stream.data.len()
            {
                stream.inflated = stream.data.len() as u64;
                stream.data = packed;
            }
        }
        Self::Blocks(epoch, id, stream)
    }
}
/// 解开对面压过的剪贴板内容。长度必须正好是对面事先报的那么多，多了少了都当坏数据。
fn inflate(packed: &[u8], size: usize) -> Result<Value, String> {
    use std::io::Read as _;
    let mut data = Vec::new();
    let read = flate2::read::DeflateDecoder::new(packed)
        .take(size as u64 + 1)
        .read_to_end(&mut data);
    if read.is_ok() && data.len() == size {
        Ok(Value::Data(data))
    } else {
        Err("剪貼簿壓縮資料無效".into())
    }
}
enum Value {
    Data(Vec<u8>),
    Files(Vec<ClipboardFileDescriptor>),
}
struct Waiter {
    value: Mutex<Option<Result<Value, String>>>,
    changed: Condvar,
    progress: Mutex<Instant>,
}
impl Waiter {
    fn finish(&self, value: Result<Value, String>) {
        let mut slot = lock(&self.value);
        if slot.is_none() {
            *slot = Some(value);
        }
        self.changed.notify_all();
    }
}
enum Collect {
    Data {
        key: String,
        count: Option<usize>,
        next: i32,
        bytes: Vec<u8>,
        /// 不为 0：对面把内容压过了，收齐后要解开成这么长。
        inflated: usize,
    },
    Files {
        task: u32,
        count: Option<usize>,
        next: u32,
        items: Vec<ClipboardFileDescriptor>,
    },
    Read {
        task: u32,
        maximum: usize,
    },
}
struct Pending {
    waiter: Arc<Waiter>,
    collect: Collect,
}

pub(crate) fn is_message(bytes: &[u8]) -> Result<bool> {
    if bytes.first() == Some(&b'{') {
        return Ok(false);
    }
    let e = Envelope::decode(bytes)?;
    Ok(e.request
        .is_some_and(|r| r.clip.is_some() || r.text.is_some())
        || e.response
            .is_some_and(|r| r.clip.is_some() || r.text.is_some()))
}

pub(crate) fn reject_request(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    Ok(Envelope::decode(bytes)?
        .request
        .and_then(unavailable)
        .map(|e| e.encode_to_vec()))
}
pub(crate) fn carries_file_bytes(bytes: &[u8]) -> Result<bool> {
    Ok(matches!(
        Envelope::decode(bytes)?
            .response
            .and_then(|r| r.clip)
            .and_then(|c| c.which),
        Some(ClipboardResponseKind::FileContentsResponse(_))
    ))
}

impl Clipboard {
    pub(crate) fn host_role(&self) {
        self.0.host_role.store(true, Ordering::Release);
    }
    /// 对端是不是 OpenUUYC。只有它认得我们加的请求，官方客户端一条也不会收到。
    pub(crate) fn openuuyc_peer(&self, known: bool) {
        self.0.openuuyc_peer.store(known, Ordering::Release);
    }
    pub fn new() -> Self {
        Self::guarded(None)
    }
    pub(crate) fn guarded(permitted: Option<Arc<dyn Fn() -> bool + Send + Sync>>) -> Self {
        Self::create(permitted, None)
    }
    /// File-only OLE exchange with its own lifetime and wire owner. Never reads
    /// or writes the system clipboard and never observes ordinary copy events.
    pub(crate) fn isolated_files(
        permitted: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> (Self, mpsc::Receiver<FileOffer>) {
        let (sender, receiver) = mpsc::channel(1);
        (Self::create(Some(permitted), Some(sender)), receiver)
    }
    fn create(
        permitted: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        file_offers: Option<mpsc::Sender<FileOffer>>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(Inner {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            permitted,
            enabled: AtomicBool::new(false),
            files: AtomicBool::new(true),
            active: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            file_copy: Mutex::new(None),
            allowed_files: AtomicBool::new(true),
            epoch: AtomicU64::new(1),
            platform: AtomicI32::new(1),
            serial: AtomicU32::new(0x4000_0000),
            sender: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            error: Mutex::new(None),
            file_offers,
            explicit_drop: AtomicU64::new(0),
            auto_save: Mutex::new(None),
            incoming_drops: AtomicU32::new(0),
            drop_pointer: AtomicU32::new(0),
            host_role: AtomicBool::new(false),
            openuuyc_peer: AtomicBool::new(false),
            acks: AtomicU32::new(0),
            acked: tokio::sync::Notify::new(),
        }))
    }
    pub(crate) async fn publish_files(
        &self,
        paths: Vec<std::path::PathBuf>,
    ) -> Result<FileSummary> {
        ensure!(self.0.file_offers.is_some(), "檔案發布需要獨立工作階段");
        let epoch = self.epoch();
        ensure!(
            self.0.valid(epoch) && self.0.file_allowed(),
            "拖放檔案工作階段不可用"
        );
        let source = self.0.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            native::prepare_files(paths, || source.valid(epoch))
        })
        .await??;
        let summary = prepared.summary();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        native::post(native::Command::PublishFiles(
            Arc::downgrade(&self.0),
            epoch,
            prepared,
            sender,
        ))?;
        receiver
            .await
            .map_err(|_| anyhow!("檔案發布已結束"))?
            .map_err(anyhow::Error::msg)?;
        Ok(summary)
    }
    pub(crate) fn epoch(&self) -> u64 {
        self.0.epoch.load(Ordering::Acquire)
    }
    pub(crate) fn dragging(&self) -> bool {
        self.0.active.load(Ordering::Acquire) && self.0.drop_pointer.load(Ordering::Acquire) != 0
    }
    pub(crate) fn delivery_allowed(&self, epoch: u64, bytes: &[u8]) -> bool {
        if epoch != self.epoch() {
            return false;
        }
        if self.0.valid(epoch) {
            return true;
        }
        let Ok(e) = Envelope::decode(bytes) else {
            return false;
        };
        let Some(r) = e.response else {
            return false;
        };
        r.text.is_some_and(|r| r.err == 2)
            || matches!(
                r.clip.and_then(|c| c.which),
                Some(ClipboardResponseKind::FormatDataConfirm(
                    ClipboardFormatDataConfirm { err: 2, .. }
                )) | Some(ClipboardResponseKind::FileDescListResponse(
                    ClipboardFileDescriptorListResponse { err: 2, .. }
                )) | Some(ClipboardResponseKind::FileContentsResponse(
                    ClipboardFileContentsResponse { err: 2, .. }
                ))
            )
    }
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            enabled: self.0.enabled.load(Ordering::Acquire),
            files: self.0.files.load(Ordering::Acquire),
            active: self.0.active.load(Ordering::Acquire),
            #[cfg(target_os = "macos")]
            files_allowed: self.0.file_allowed(),
            #[cfg(target_os = "macos")]
            file_copy: *lock(&self.0.file_copy),
            error: lock(&self.0.error).clone(),
        }
    }
    pub fn protocol_error(&self, error: String) {
        self.0.fail(error);
        self.0.cancel_pending();
    }
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        if enabled {
            native::start()?;
        }
        self.0.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.suspend();
        }
        Ok(())
    }
    pub fn set_files(&self, enabled: bool) {
        if self.0.files.swap(enabled, Ordering::AcqRel) != enabled {
            self.suspend();
        }
    }
    pub fn platform(&self, platform: i32) {
        // Windows 與 Mac 連線時，兩端都使用 Mac 的剪貼簿格式名稱。
        let format_platform = if cfg!(target_os = "macos") && platform == 1 {
            4
        } else {
            platform
        };
        self.0.platform.store(format_platform, Ordering::Release);
    }
    pub fn policy(&self, ready: bool, files: bool) {
        let files = files && self.0.files.load(Ordering::Acquire);
        if self.0.allowed_files.swap(files, Ordering::AcqRel) != files {
            self.suspend();
        }
        let active = ready && self.0.enabled.load(Ordering::Acquire);
        if active && !self.0.active.swap(true, Ordering::AcqRel) {
            if let Err(e) = native::post(native::Command::Activate(Arc::downgrade(&self.0))) {
                self.0.active.store(false, Ordering::Release);
                self.0.fail(e.to_string());
            }
        } else if !active {
            self.suspend();
        }
    }
    pub fn suspend(&self) {
        if self.0.active.swap(false, Ordering::AcqRel) {
            self.0.epoch.fetch_add(1, Ordering::AcqRel);
            self.0.explicit_drop.store(0, Ordering::Release);
            lock(&self.0.auto_save).take();
            self.0.cancel_pending();
            #[cfg(target_os = "macos")]
            lock(&self.0.file_copy).take();
            let _ = native::post(native::Command::Remove(self.0.id));
        }
    }
    pub(crate) async fn run_sender(&self, channel: Arc<RTCDataChannel>) {
        self.sender(move |_, data| {
            let channel = channel.clone();
            async move {
                channel.send_text_bytes(&bytes::Bytes::from(data)).await?;
                Ok(())
            }
        })
        .await;
    }
    pub(crate) fn sender<F, Fut>(
        &self,
        mut send: F,
    ) -> impl std::future::Future<Output = ()> + Send + 'static
    where
        F: FnMut(u64, Vec<u8>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send,
    {
        let (tx, mut rx) = mpsc::channel(32);
        *lock(&self.0.sender) = Some(tx);
        let owner = self.clone();
        async move {
            let this = &owner;
            let mut streams = std::collections::VecDeque::<(u64, Stream, SendBudget)>::new();
            let mut packets = std::collections::VecDeque::<(
                u64,
                std::collections::VecDeque<Envelope>,
                SendBudget,
            )>::new();
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // 发出去、对面还没确认的数据块数；连着几个节拍没有哪一块是靠对面的确认放行的。
            let mut unconfirmed = 0u32;
            let mut quiet = 0u32;
            loop {
                let mut ticked = false;
                let mut result = tokio::select! {
                    biased;
                    queued=rx.recv()=> {
                        let Some(Queued{item,budget})=queued else{break;};
                        match item {
                            Outbound::Message(epoch,_)|Outbound::Blocks(epoch,_,_)|Outbound::Packets(epoch,_) if !this.0.valid(epoch)=>Ok(()),
                            Outbound::Cleanup(msg)=>send(this.0.epoch.load(Ordering::Acquire), msg.encode_to_vec()).await,
                            Outbound::Message(epoch,msg)=>this.0.send(&mut send,epoch,msg).await,
                            Outbound::Blocks(epoch,id,stream)=> {
                                let count=stream.data.len().div_ceil(BLOCK) as i32;
                                let result=this.0.send(&mut send,epoch,response(id,ClipboardResponseKind::FormatDataConfirm(ClipboardFormatDataConfirm{err:1,block_key:stream.key.clone(),block_count:count,openuuyc_inflated:stream.inflated}))).await;
                                if result.is_ok(){streams.push_back((epoch,stream,budget));}
                                result
                            },
                            Outbound::Packets(epoch,messages)=>{packets.push_back((epoch,messages,budget));Ok(())},
                        }
                    },
                    _=tick.tick(),if !streams.is_empty() || !packets.is_empty()=> {
                        if let Some((epoch,mut messages,budget))=packets.pop_front() {
                            if !this.0.valid(epoch){continue;}
                            let msg=messages.pop_front().expect("nonempty packet series");
                            let result=this.0.send(&mut send,epoch,msg).await;
                            if result.is_ok() && !messages.is_empty(){packets.push_back((epoch,messages,budget));}
                            result
                        }else{
                            quiet=quiet.saturating_add(1);
                            ticked=true;
                            Ok(())
                        }
                    },
                    _=this.0.acked.notified(),if !streams.is_empty()=>Ok(()),
                };
                // 对面每确认一块就放行下一块，不等节拍。以前固定每 20 毫秒发一块，一张大图
                // 要好几秒，粘贴它的程序就卡那么久。
                unconfirmed = unconfirmed.saturating_sub(this.0.acks.swap(0, Ordering::AcqRel));
                while result.is_ok() {
                    let Some((epoch, mut stream, budget)) = streams.pop_front() else {
                        break;
                    };
                    if !this.0.valid(epoch) {
                        continue;
                    }
                    // 对面还没确认的块攒够了就停手，等它确认。硬发只在节拍上：OpenUUYC 对端
                    // 慢多半是网络慢，硬塞只会把被控端一路上的队列塞满、整次粘贴作废，所以
                    // 干等满 `PATIENCE` 个节拍；别的对端照旧每个节拍一块。
                    let (window, patience) = if stream.openuuyc {
                        (WINDOW, PATIENCE)
                    } else {
                        (1, 1)
                    };
                    if unconfirmed < window {
                        quiet = 0;
                    } else if !(std::mem::take(&mut ticked) && quiet > patience) {
                        streams.push_front((epoch, stream, budget));
                        break;
                    }
                    let end = (stream.offset + BLOCK).min(stream.data.len());
                    let msg = request(
                        this.0.next(),
                        ClipboardRequestKind::DataBlock(ClipboardDataBlock {
                            block_key: stream.key.clone(),
                            block_id: (stream.offset / BLOCK + 1) as i32,
                            data: stream.data[stream.offset..end].to_vec(),
                        }),
                    );
                    result = this.0.send(&mut send, epoch, msg).await;
                    unconfirmed += 1;
                    stream.offset = end;
                    if result.is_ok() && end < stream.data.len() {
                        streams.push_back((epoch, stream, budget));
                    }
                }
                // 没有内容在发了：还没等到的确认不再算数（对面中途停用时根本不回）。
                if streams.is_empty() {
                    unconfirmed = 0;
                }
                if let Err(error) = result {
                    if this.0.active.load(Ordering::Acquire) {
                        this.0.fail(error.to_string());
                        this.0.cancel_pending();
                    }
                }
            }
        }
    }
    /// Called before general RPC dispatch; never treats ordinary video replies as clipboard data.
    pub fn receive(&self, bytes: &[u8]) -> Result<bool> {
        let e = Envelope::decode(bytes)?;
        if let Some(req) = e.request {
            if req.clip.is_none() && req.text.is_none() {
                return Ok(false);
            }
            ensure!(bytes.len() < 524288, "clipboard message too large");
            if !self.0.valid(self.0.epoch.load(Ordering::Acquire)) {
                if let Some(reply) = unavailable(req) {
                    self.0.enqueue(Outbound::Cleanup(reply))?;
                }
                return Ok(true);
            }
            let id = req.header.map_or(0, |h| h.id);
            if let Some(kind) = req.clip.and_then(|v| v.which) {
                if self.0.file_offers.is_some() {
                    ensure!(
                        matches!(
                            &kind,
                            ClipboardRequestKind::FormatList(_)
                                | ClipboardRequestKind::FileDescListRequest(_)
                                | ClipboardRequestKind::FileContentsRequest(_)
                                | ClipboardRequestKind::CancelRequest(_)
                                | ClipboardRequestKind::DescSegment(_)
                        ),
                        "獨立檔案工作階段收到其他剪貼簿操作"
                    );
                }
                match kind {
                    ClipboardRequestKind::AutoSaveComplete(report) => {
                        self.auto_save_complete(&report);
                        self.0.emit(
                            self.epoch(),
                            response(
                                id,
                                ClipboardResponseKind::AutoSaveCompleteResponse(
                                    DragDropAutoSaveCompleteResponse { err: 1 },
                                ),
                            ),
                        )?;
                    }
                    ClipboardRequestKind::DataBlock(block) => self.0.block(id, block)?,
                    ClipboardRequestKind::DescSegment(segment) => self.0.segment(id, segment)?,
                    ClipboardRequestKind::FormatList(list) => {
                        ensure!(
                            matches!(
                                (list.has_action, &list.drag_drop_action),
                                (0, None) | (1, Some(_))
                            ),
                            "invalid file drop action"
                        );
                        if list.has_action != 0 {
                            ensure!(!cfg!(target_os = "macos"), "macOS 不支援原生檔案拖放");
                            ensure!(
                                self.0.file_offers.is_none() && self.0.file_allowed(),
                                "file drop is not permitted"
                            );
                            let host = self.0.host_role.load(Ordering::Acquire);
                            ensure!(
                                matches!(
                                    (&list.drag_drop_action, host),
                                    (Some(ClipboardFormatListRequestKind::OleDrop(_)), true)
                                        | (
                                            Some(ClipboardFormatListRequestKind::AutoSave(_)),
                                            false
                                        )
                                ),
                                "file drop action is invalid for this role"
                            );
                        }
                        ensure!(
                            list.formats.len() <= 256
                                && list.formats.iter().all(|f| f.name.len() <= 1024),
                            "invalid clipboard format list"
                        );
                        native::post(native::Command::Offer(
                            Arc::downgrade(&self.0),
                            self.0.epoch.load(Ordering::Acquire),
                            list.formats,
                            list.drag_drop_action,
                            list.openuuyc_age_ms,
                        ))?;
                    }
                    kind => native::post(native::Command::Request(
                        Arc::downgrade(&self.0),
                        self.0.epoch.load(Ordering::Acquire),
                        id,
                        kind,
                    ))?,
                }
            } else if let Some(text) = req.text {
                ensure!(self.0.file_offers.is_none(), "獨立檔案工作階段不接收文字");
                ensure!(text.data.len() <= MAX_DATA, "clipboard text too large");
                native::post(native::Command::Text(
                    Arc::downgrade(&self.0),
                    self.0.epoch.load(Ordering::Acquire),
                    id,
                    text.data,
                ))?;
            }
            return Ok(true);
        }
        if let Some(res) = e.response {
            if res.clip.is_none() && res.text.is_none() {
                return Ok(false);
            }
            ensure!(bytes.len() < 524288, "clipboard response too large");
            if let Some(kind) = res.clip.and_then(|v| v.which) {
                self.0.response(res.header.map_or(0, |h| h.id), kind)?;
            }
            return Ok(true);
        }
        Ok(false)
    }
}
impl Inner {
    fn next(&self) -> i64 {
        self.serial.fetch_add(1, Ordering::Relaxed) as i64
    }
    fn valid(&self, epoch: u64) -> bool {
        self.active.load(Ordering::Acquire)
            && self.epoch.load(Ordering::Acquire) == epoch
            && self.permitted.as_ref().is_none_or(|p| p())
    }
    fn file_allowed(&self) -> bool {
        self.allowed_files.load(Ordering::Acquire)
    }
    fn fail(&self, text: String) {
        *lock(&self.error) = Some(text);
    }
    fn cancel_pending(&self) {
        for (_, p) in lock(&self.pending).drain() {
            p.waiter.finish(Err("剪貼簿操作已取消".into()));
        }
    }
    fn enqueue(&self, item: Outbound) -> Result<()> {
        let size = match &item {
            Outbound::Cleanup(m) | Outbound::Message(_, m) => m.encoded_len(),
            Outbound::Blocks(_, _, stream) => stream.data.len(),
            Outbound::Packets(_, v) => v.iter().map(Message::encoded_len).sum(),
        };
        SEND_BYTES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(size)
                    .filter(|n| *n <= MAX_DATA + 4 * 1024 * 1024)
            })
            .map_err(|_| anyhow!("剪貼簿傳送超過記憶體預算"))?;
        let queued = Queued {
            item,
            budget: SendBudget(size),
        };
        lock(&self.sender)
            .as_ref()
            .ok_or_else(|| anyhow!("剪貼簿通道尚未準備好"))?
            .try_send(queued)
            .map_err(|_| anyhow!("剪貼簿傳送佇列已滿或關閉"))
    }
    fn emit(&self, epoch: u64, msg: Envelope) -> Result<()> {
        ensure!(self.valid(epoch), "剪貼簿同步已暫停");
        self.enqueue(Outbound::Message(epoch, msg))
    }
    async fn send<F, Fut>(&self, send: &mut F, epoch: u64, msg: Envelope) -> Result<()>
    where
        F: FnMut(u64, Vec<u8>) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        ensure!(self.valid(epoch), "剪貼簿同步已暫停");
        let data = msg.encode_to_vec();
        ensure!(data.len() < 524288, "剪貼簿訊息過大");
        // A bounded producer plus the SCTP queue provides backpressure; no retry of an uncertain send.
        send(epoch, data).await?;
        Ok(())
    }
    fn begin(
        &self,
        epoch: u64,
        kind: ClipboardRequestKind,
        collect: Collect,
    ) -> Result<(i64, Arc<Waiter>)> {
        let id = self.next();
        let waiter = Arc::new(Waiter {
            value: Mutex::new(None),
            changed: Condvar::new(),
            progress: Mutex::new(Instant::now()),
        });
        {
            let mut p = lock(&self.pending);
            ensure!(p.len() < MAX_PENDING, "剪貼簿請求過多");
            p.insert(
                id,
                Pending {
                    waiter: waiter.clone(),
                    collect,
                },
            );
        }
        if let Err(e) = self.emit(epoch, request(id, kind)) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        Ok((id, waiter))
    }
    fn wait(&self, epoch: u64, id: i64, waiter: Arc<Waiter>) -> Result<Value> {
        let started = Instant::now();
        loop {
            let completed = { lock(&waiter.value).take() };
            if let Some(value) = completed {
                lock(&self.pending).remove(&id);
                return value.map_err(anyhow::Error::msg);
            }
            if !self.valid(epoch) {
                lock(&self.pending).remove(&id);
                bail!("剪貼簿操作已取消");
            }
            // 每个有效数据块都续期。不能只靠通道关闭来唤醒正在粘贴的程序。
            if started.elapsed() >= REQUEST_LIMIT || lock(&waiter.progress).elapsed() >= REQUEST_IDLE {
                lock(&self.pending).remove(&id);
                self.fail("讀取遠端剪貼簿逾時，請重新複製後再貼上".into());
                bail!("讀取遠端剪貼簿逾時");
            }
            native::pump();
            let guard = lock(&waiter.value);
            if guard.is_none() {
                drop(waiter.changed.wait_timeout(guard, Duration::from_millis(5)));
            }
        }
    }
    fn data(&self, epoch: u64, format: &ClipboardFormat) -> Result<Vec<u8>> {
        let started = Instant::now();
        let key = format!("openuuyc-{}-{}", self.id, self.next());
        let result = self
            .begin(
                epoch,
                ClipboardRequestKind::FormatDataAsk(ClipboardFormatDataAsk {
                    format_id: format.id,
                    format_name: format.name.clone(),
                    block_key: key.clone(),
                    openuuyc_deflate: true,
                }),
                Collect::Data {
                    key,
                    count: None,
                    next: 1,
                    bytes: Vec::new(),
                    inflated: 0,
                },
            )
            .and_then(|(id, w)| self.wait(epoch, id, w))
            .and_then(|value| match value {
                Value::Data(v) => Ok(v),
                _ => bail!("剪貼簿回應類型錯誤"),
            });
        // 粘贴失败时调用方只把错误转成 COM 错误码，不留日志。取哪个格式、多大、等了多久、
        // 为什么失败，只有这里看得到。
        tracing::info!(
            format = format.id,
            name = %format.name,
            bytes = result.as_ref().map_or(0, Vec::len),
            elapsed_ms = started.elapsed().as_millis() as u64,
            error = result.as_ref().err().map(tracing::field::display),
            "向對面取剪貼簿內容"
        );
        result
    }
    fn descriptors(&self, epoch: u64, task: u32) -> Result<Vec<ClipboardFileDescriptor>> {
        ensure!(self.file_allowed(), "檔案剪貼簿已關閉");
        let (id, w) = self.begin(
            epoch,
            ClipboardRequestKind::FileDescListRequest(ClipboardFileDescriptorListRequest {
                task_id: task,
            }),
            Collect::Files {
                task,
                count: None,
                next: 1,
                items: Vec::new(),
            },
        )?;
        match self.wait(epoch, id, w)? {
            Value::Files(v) => Ok(v),
            _ => bail!("檔案清單回應類型錯誤"),
        }
    }
    fn read_file(
        &self,
        epoch: u64,
        task: u32,
        index: u32,
        offset: u64,
        length: usize,
        flags: u32,
    ) -> Result<Vec<u8>> {
        ensure!(self.file_allowed(), "檔案剪貼簿已關閉");
        ensure!(length <= FILE_BLOCK, "檔案讀取過大");
        // The official producer correlates by task_id. Serialize reads for each remote OLE object.
        let (id, w) = self.begin(
            epoch,
            ClipboardRequestKind::FileContentsRequest(ClipboardFileContentsRequest {
                task_id: task,
                list_index: index,
                flags,
                pos_offset: offset,
                requested_len: length as u32,
            }),
            Collect::Read {
                task,
                maximum: length,
            },
        )?;
        match self.wait(epoch, id, w)? {
            Value::Data(v) => Ok(v),
            _ => bail!("檔案內容回應類型錯誤"),
        }
    }
    fn response(&self, id: i64, r: ClipboardResponseKind) -> Result<()> {
        let mut pending = lock(&self.pending);
        match r {
            ClipboardResponseKind::FormatDataConfirm(v) => {
                if let Some(p) = pending.get_mut(&id) {
                    if let Collect::Data {
                        key,
                        count,
                        inflated,
                        ..
                    } = &mut p.collect
                    {
                        if v.err != 1
                            || v.block_key != *key
                            || v.block_count <= 0
                            || v.block_count as usize > MAX_DATA / BLOCK
                            || v.openuuyc_inflated > MAX_DATA as u64
                        {
                            p.waiter.finish(Err("遠端無法提供剪貼簿內容".into()));
                        } else {
                            *count = Some(v.block_count as usize);
                            *inflated = v.openuuyc_inflated as usize;
                        }
                    }
                }
            }
            ClipboardResponseKind::FileDescListResponse(v) => {
                for p in pending.values_mut() {
                    if let Collect::Files { task, count, .. } = &mut p.collect {
                        if *task == v.task_id {
                            if v.err != 1
                                || v.segment_count == 0
                                || v.segment_count as usize > MAX_FILES
                            {
                                p.waiter.finish(Err("遠端無法提供檔案清單".into()));
                            } else {
                                *count = Some(v.segment_count as usize);
                            }
                        }
                    }
                }
            }
            ClipboardResponseKind::FileContentsResponse(v) => {
                if let Some(p) = pending
                    .values_mut()
                    .find(|p| matches!(p.collect,Collect::Read{task,..} if task==v.task_id))
                {
                    if let Collect::Read { maximum, .. } = p.collect {
                        p.waiter.finish(if v.err == 1 && v.data.len() <= maximum {
                            Ok(Value::Data(v.data))
                        } else {
                            Err("遠端檔案讀取失敗".into())
                        });
                    }
                }
            }
            // 对面收下了我们发的一块：发送循环照这个节奏放行下一块。
            ClipboardResponseKind::DataBlockConfirm(_) => {
                self.acks.fetch_add(1, Ordering::AcqRel);
                self.acked.notify_one();
            }
            _ => {}
        }
        Ok(())
    }
    fn block(&self, id: i64, b: ClipboardDataBlock) -> Result<()> {
        let epoch = self.epoch.load(Ordering::Acquire);
        let mut ok = false;
        let mut done = None;
        {
            let mut pending = lock(&self.pending);
            let used = pending
                .values()
                .map(|p| match &p.collect {
                    Collect::Data { bytes, .. } => bytes.len(),
                    _ => 0,
                })
                .sum::<usize>();
            for p in pending.values_mut() {
                if let Collect::Data {
                    key,
                    count,
                    next,
                    bytes,
                    inflated,
                } = &mut p.collect
                {
                    if *key == b.block_key {
                        if used.saturating_add(b.data.len()) > MAX_DATA
                            || count.is_none()
                            || b.block_id != *next
                            || b.data.len() > BLOCK
                            || bytes.len() + b.data.len() > MAX_DATA
                            || b.data.is_empty()
                        {
                            p.waiter.finish(Err("無效的剪貼簿資料塊".into()));
                            break;
                        }
                        *lock(&p.waiter.progress) = Instant::now();
                        bytes.extend_from_slice(&b.data);
                        *next += 1;
                        ok = true;
                        if (*next - 1) as usize == count.unwrap() {
                            done = Some((p.waiter.clone(), std::mem::take(bytes), *inflated));
                        }
                        break;
                    }
                }
            }
        }
        // 解压放在锁外面做：一张大图要几十毫秒，别的请求不该等它。
        if let Some((waiter, bytes, inflated)) = done {
            waiter.finish(if inflated == 0 {
                Ok(Value::Data(bytes))
            } else {
                inflate(&bytes, inflated)
            });
        }
        self.emit(
            epoch,
            response(
                id,
                ClipboardResponseKind::DataBlockConfirm(ClipboardDataBlockConfirm {
                    block_key: b.block_key,
                    block_id: b.block_id,
                    err: if ok { 1 } else { 2 },
                }),
            ),
        )
    }
    fn segment(&self, id: i64, s: ClipboardFileDescriptorSegment) -> Result<()> {
        let mut ok = false;
        {
            let mut p = lock(&self.pending);
            for p in p.values_mut() {
                if let Collect::Files {
                    task,
                    count,
                    next,
                    items,
                } = &mut p.collect
                {
                    if *task == s.task_id {
                        if count.is_none()
                            || s.segment_id != *next
                            || items.len() + s.file_descs.len() > MAX_FILES
                            || s.file_descs
                                .iter()
                                .any(|f| !native::safe_name(&f.file_name))
                        {
                            p.waiter.finish(Err("無效的剪貼簿檔案清單".into()));
                            break;
                        }
                        // 线上的时间戳两套量纲（见 `protocol::wire_filetime`），进来就
                        // 统一成 ticks:剪贴板挂载、拖放导入、写回本地剪贴板三个消费者
                        // 就都不必各自判一次。
                        *lock(&p.waiter.progress) = Instant::now();
                        items.extend(s.file_descs.into_iter().map(|mut f| {
                            f.last_write_time = wire_filetime(f.last_write_time);
                            f
                        }));
                        *next += 1;
                        ok = true;
                        if (*next - 1) as usize == count.unwrap() {
                            p.waiter.finish(Ok(Value::Files(std::mem::take(items))));
                        }
                        break;
                    }
                }
            }
        }
        self.emit(
            self.epoch.load(Ordering::Acquire),
            response(
                id,
                ClipboardResponseKind::DescSegmentConfirm(ClipboardFileDescriptorSegmentConfirm {
                    task_id: s.task_id,
                    segment_id: s.segment_id,
                    err: if ok { 1 } else { 2 },
                }),
            ),
        )
    }
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.cancel_pending();
        let _ = native::post(native::Command::Remove(self.id));
    }
}
fn request(id: i64, kind: ClipboardRequestKind) -> Envelope {
    Envelope {
        request: Some(Request {
            header: Some(Header { id }),
            clip: Some(ClipboardRequest { which: Some(kind) }),
            text: None,
        }),
        response: None,
    }
}
fn response(id: i64, kind: ClipboardResponseKind) -> Envelope {
    Envelope {
        request: None,
        response: Some(Response {
            header: Some(Header { id }),
            clip: Some(ClipboardResponse { which: Some(kind) }),
            text: None,
        }),
    }
}

fn unavailable(req: Request) -> Option<Envelope> {
    let id = req.header.map_or(0, |h| h.id);
    if req.text.is_some() {
        return Some(Envelope {
            request: None,
            response: Some(Response {
                header: Some(Header { id }),
                clip: None,
                text: Some(ClipboardTextChangeResponse { err: 2 }),
            }),
        });
    }
    let kind = match req.clip?.which? {
        ClipboardRequestKind::FormatDataAsk(v) => {
            ClipboardResponseKind::FormatDataConfirm(ClipboardFormatDataConfirm {
                err: 2,
                block_key: v.block_key,
                block_count: 0,
                openuuyc_inflated: 0,
            })
        }
        ClipboardRequestKind::FileDescListRequest(v) => {
            ClipboardResponseKind::FileDescListResponse(ClipboardFileDescriptorListResponse {
                task_id: v.task_id,
                segment_count: 0,
                err: 2,
            })
        }
        ClipboardRequestKind::FileContentsRequest(v) => {
            ClipboardResponseKind::FileContentsResponse(ClipboardFileContentsResponse {
                task_id: v.task_id,
                err: 2,
                ..Default::default()
            })
        }
        _ => return None,
    };
    Some(response(id, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_and_windows_agree_on_text_format_in_both_directions() -> Result<()> {
        let mac = Clipboard::new();
        mac.platform(1);
        let local = mac.0.platform.load(Ordering::Acquire);
        let text = formats::unicode("測試\r\n文字");
        for (from, to) in [(local, 4), (4, local)] {
            let sent = formats::outgoing(&[(13, String::new())], from, false);
            let wire = formats::convert(text.clone(), &sent[0], from, true)?;
            let received = formats::incoming(sent[0].wire.clone(), to, false).unwrap();
            assert_eq!(received.local, 13);
            assert_eq!(formats::convert(wire, &received, to, false)?, text);
        }
        Ok(())
    }

    #[test]
    fn stalled_request_releases_its_pending_slot() {
        let clipboard = Clipboard::new();
        let inner = &clipboard.0;
        inner.active.store(true, Ordering::Release);
        let waiter = Arc::new(Waiter {
            value: Mutex::new(None),
            changed: Condvar::new(),
            progress: Mutex::new(Instant::now() - REQUEST_IDLE),
        });
        lock(&inner.pending).insert(1, Pending {
            waiter: waiter.clone(),
            collect: Collect::Read { task: 1, maximum: 1 },
        });
        assert!(inner.wait(clipboard.epoch(), 1, waiter).is_err());
        assert!(lock(&inner.pending).is_empty());
        assert!(clipboard.snapshot().error.unwrap().contains("逾時"));
    }
    fn stream(deflate: bool, data: Vec<u8>) -> Stream {
        let ask = ClipboardFormatDataAsk {
            format_id: 8,
            block_key: "key".into(),
            format_name: String::new(),
            openuuyc_deflate: deflate,
        };
        match Outbound::blocks(1, 1, ask, data) {
            Outbound::Blocks(_, _, stream) => stream,
            _ => unreachable!(),
        }
    }

    /// 一张单色位图：压了只剩零头，解开要和原来一字节不差。
    #[test]
    fn large_content_is_deflated_for_a_peer_that_asked_for_it() {
        let bitmap = vec![0x7f; 3 * BLOCK + 5];
        let stream = stream(true, bitmap.clone());
        assert_eq!(stream.inflated, bitmap.len() as u64);
        assert!(stream.data.len() < BLOCK);
        assert!(stream.openuuyc);
        let restored = inflate(&stream.data, bitmap.len());
        assert!(matches!(restored, Ok(Value::Data(data)) if data == bitmap));
    }

    /// 官方客户端不会解压，也不该被一次塞好几块。
    #[test]
    fn a_peer_that_did_not_ask_gets_the_content_as_is() {
        let bitmap = vec![0x7f; 3 * BLOCK + 5];
        let stream = stream(false, bitmap.clone());
        assert_eq!((stream.inflated, stream.openuuyc), (0, false));
        assert_eq!(stream.data, bitmap);
    }

    /// 压了不变小的（本来就压过的图片）和不满一块的，原样发。
    #[test]
    fn content_that_would_not_shrink_is_sent_as_is() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let noise: Vec<u8> = (0..2 * BLOCK)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        assert_eq!(stream(true, noise).inflated, 0);
        assert_eq!(stream(true, vec![0; BLOCK]).inflated, 0);
    }

    /// 解出来的长度和对面事先报的对不上就是坏数据，多一个字节少一个字节都不收。
    #[test]
    fn inflated_size_must_match_what_the_peer_declared() {
        let packed = stream(true, vec![1; 2 * BLOCK]).data;
        assert!(inflate(&packed, 2 * BLOCK).is_ok());
        assert!(inflate(&packed, 2 * BLOCK - 1).is_err());
        assert!(inflate(&packed, 2 * BLOCK + 1).is_err());
        assert!(inflate(b"not deflate", 16).is_err());
    }
}
