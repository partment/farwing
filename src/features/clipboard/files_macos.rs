//! Finder expects readable file URLs. Fetch the current offer in a private
//! directory, then replace the pasteboard only if nothing newer took its place.
use super::*;
use crate::features::file_transfer::{import, protocol::FileInfo};
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
use std::sync::mpsc::{Sender, channel};

unsafe extern "C" {
    fn fw_pasteboard_generation(name: *const c_char) -> u64;
    fn fw_pasteboard_files(
        name: *const c_char,
        context: *mut c_void,
        append: extern "C" fn(*mut c_void, *const c_char),
    ) -> bool;
    fn fw_pasteboard_put_files(
        name: *const c_char,
        expected: u64,
        paths: *const *const c_char,
        count: usize,
        stamp: *mut u64,
    ) -> bool;
    #[cfg(test)]
    fn fw_release_test_pasteboard(name: *const c_char);
}

fn board() -> *const c_char {
    #[cfg(not(test))]
    {
        std::ptr::null()
    }
    #[cfg(test)]
    {
        static NAME: OnceLock<CString> = OnceLock::new();
        NAME.get_or_init(|| {
            CString::new(format!("OpenUUYC-test-{}", uuid::Uuid::new_v4())).unwrap()
        })
        .as_ptr()
    }
}

pub(super) fn generation() -> u64 {
    unsafe { fw_pasteboard_generation(board()) }
}

fn file_urls() -> Result<Vec<PathBuf>> {
    extern "C" fn append(context: *mut c_void, path: *const c_char) {
        // Synchronous callback. The NSURL's buffer is borrowed only for this call.
        let paths = unsafe { &mut *context.cast::<Vec<PathBuf>>() };
        let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
        paths.push(PathBuf::from(OsStr::from_bytes(bytes)));
    }
    let mut paths = Vec::new();
    ensure!(
        unsafe { fw_pasteboard_files(board(), (&raw mut paths).cast(), append) },
        "無法讀取 Finder 的檔案清單"
    );
    Ok(paths)
}

fn publish_urls(paths: &[PathBuf], expected: u64) -> Result<u64> {
    let names = paths
        .iter()
        .map(|p| CString::new(p.as_os_str().as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let ptrs: Vec<_> = names.iter().map(|name| name.as_ptr()).collect();
    let mut stamp = 0;
    ensure!(
        unsafe {
            fw_pasteboard_put_files(board(), expected, ptrs.as_ptr(), ptrs.len(), &mut stamp)
        },
        "剪貼簿已變更或無法寫入 Finder 檔案清單"
    );
    Ok(stamp)
}

pub(super) fn poll_local(state: &mut State) -> Result<()> {
    let stamp = generation();
    // clearContents advances changeCount before the producer supplies the
    // URLs. writeObjects can finish later without another generation change.
    let changed = stamp != state.own_generation;
    if !changed
        && !state
            .mac_files
            .read_started
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
    {
        // Retry only failed enqueues, never a message already handed to a channel.
        if !state.mac_files.retry.is_empty() {
            let retry = std::mem::take(&mut state.mac_files.retry);
            for (id, (epoch, since, age)) in retry {
                if since.elapsed() < Duration::from_secs(2)
                    && let Some(session) = state.sessions.get(&id).and_then(Weak::upgrade)
                    && session.valid(epoch)
                    && let Err(error) = announce(state, &session, age)
                {
                    state.mac_files.retry.insert(id, (epoch, since, age));
                    session.fail(error.to_string());
                }
            }
        }
        return Ok(());
    }
    if changed {
        // Never serve the previous list while a new one is being written.
        state.retire();
        state.local = LocalSnapshot::default();
        state.copied_at = None;
        state.remote = false;
        state.own_generation = stamp;
        state.mac_files.read_started = Some(Instant::now());
    }
    let files = file_urls()?;
    let snapshot = if files.is_empty() {
        read_local(state)?
    } else {
        LocalSnapshot {
            sources: files,
            ..Default::default()
        }
    };
    if stamp != generation() || snapshot.is_empty() {
        return Ok(());
    }
    if !changed {
        // The delayed write has now completed. It supersedes any remote
        // receive which started while this pasteboard still looked empty.
        state.retire();
    }
    state.mac_files.read_started = None;
    state.remote = own_copy(&snapshot.sources);
    state.local = snapshot;
    state.copied_at = Some(state.mac_files.observe(stamp));
    if state.remote {
        return Ok(());
    }
    for session in sessions(state) {
        if let Err(error) = announce(state, &session, None) {
            session.fail(error.to_string());
        }
    }
    Ok(())
}

// Copies are fetched before paste, unlike an explicit file transfer. Bound both
// disk use and the number of filesystem objects a single offer can create.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ITEMS: usize = 4096;
const PREFIX: &str = ".OpenUUYC-clipboard-";

fn temporary_root() -> Result<PathBuf> {
    Ok(std::env::temp_dir().canonicalize()?)
}

pub(super) fn own_copy(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let Ok(temp) = temporary_root() else {
        return false;
    };
    paths.iter().all(|path| {
        path.strip_prefix(&temp)
            .ok()
            .and_then(|rel| rel.iter().next())
            .and_then(|part| part.to_str())
            .is_some_and(|part| part.starts_with(PREFIX))
    })
}

struct Batch {
    root: PathBuf,
    paths: Vec<PathBuf>,
}

impl Batch {
    fn create() -> Result<Self> {
        let root = temporary_root()?.join(format!("{PREFIX}{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        Ok(Self {
            root,
            paths: Vec::new(),
        })
    }

    async fn receive(
        descriptors: Vec<ClipboardFileDescriptor>,
        permitted: impl Fn() -> bool,
        read: impl FnMut(usize, u64, usize) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        ensure!(!descriptors.is_empty(), "遠端剪貼簿沒有檔案");
        ensure!(
            descriptors.len() <= MAX_ITEMS,
            "剪貼簿最多接收 4096 個項目，請改用檔案傳輸"
        );
        let mut total = 0u64;
        let mut items = Vec::with_capacity(descriptors.len());
        let mut roots = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in descriptors {
            ensure!(
                safe_name(&entry.file_name) && entry.file_attributes & 0x400 == 0,
                "檔案路徑無效或包含連結"
            );
            total = total.checked_add(entry.file_size).context("檔案大小溢位")?;
            ensure!(
                total <= MAX_BYTES,
                "剪貼簿單次最多接收 512 MiB，請改用檔案傳輸"
            );
            let root = entry.file_name.split(['/', '\\']).next().unwrap();
            if seen.insert(root.to_owned()) {
                roots.push(root.to_owned());
            }
            items.push(import::Item {
                directory: entry.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                info: FileInfo {
                    rel_path: entry.file_name,
                    size: entry.file_size,
                    modified_time: entry.last_write_time,
                },
            });
        }
        ensure!(permitted(), "檔案複製已取消");
        let mut batch = Self::create()?;
        // Stop fetching on the first bad response. The whole selection
        // will be discarded if any file is incomplete.
        let failed = std::cell::Cell::new(false);
        let mut read = read;
        let report = import::receive(
            batch.root.clone(),
            items,
            || permitted() && !failed.get(),
            |index, offset, len| {
                let block = read(index, offset, len);
                if !matches!(&block, Ok(bytes) if !bytes.is_empty() && bytes.len() <= len) {
                    failed.set(true);
                }
                block
            },
        )
        .await?;
        ensure!(
            permitted() && report.saved == report.total,
            "遠端檔案未完整接收，請重新複製"
        );
        for name in roots {
            let path = batch.root.join(name);
            ensure!(path.exists(), "找不到接收的檔案");
            batch.paths.push(path);
        }
        Ok(batch)
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Ticket {
    session: Weak<Inner>,
    epoch: u64,
    generation: u64,
}

impl Ticket {
    fn active(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|s| s.valid(self.epoch) && s.file_allowed())
    }
}

#[derive(Default)]
pub(super) struct Copies {
    // While disconnected, track only the change count and time. Reading
    // contents requires a live, permitted ordinary clipboard session.
    observed: Option<(u64, Instant)>,
    pub(super) read_started: Option<Instant>,
    sender: Option<Sender<Weak<Ticket>>>,
    pub(super) retry: HashMap<u64, (u64, Instant, Option<u64>)>,
    pending: Option<Arc<Ticket>>,
    published: Option<(u64, Weak<Inner>, Batch)>,
    // Give Finder time to finish a paste after another copy replaces the URLs.
    previous: Option<(Instant, Batch)>,
}

impl Copies {
    fn observe(&mut self, stamp: u64) -> Instant {
        if let Some((last, at)) = self.observed
            && last == stamp
        {
            return at;
        }
        let now = Instant::now();
        self.observed = Some((stamp, now));
        now
    }

    pub(super) fn cancel(&mut self) {
        if let Some(ticket) = self.pending.take()
            && let Some(session) = ticket.session.upgrade()
        {
            lock(&session.file_copy).take();
        }
    }

    pub(super) fn remove_session(&mut self, id: u64) {
        self.retry.remove(&id);
        if self
            .pending
            .as_ref()
            .is_some_and(|t| t.session.upgrade().is_none_or(|s| s.id == id))
        {
            self.cancel();
        }
    }

    pub(super) fn maintain(&mut self) {
        let now = generation();
        self.observe(now);
        if self
            .pending
            .as_ref()
            .is_some_and(|job| job.generation != now || !job.active())
        {
            self.cancel();
        }
        if self
            .published
            .as_ref()
            .is_some_and(|(stamp, _, _)| *stamp != now)
            && let Some((_, owner, batch)) = self.published.take()
        {
            if let Some(session) = owner.upgrade() {
                let mut status = lock(&session.file_copy);
                if matches!(*status, Some(FileCopy::Ready(_))) {
                    *status = None;
                }
            }
            self.previous = Some((Instant::now(), batch));
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() > MOUNT_GRACE)
        {
            self.previous = None;
        }
    }

    pub(super) fn start(&mut self, session: &Arc<Inner>, epoch: u64) -> Result<()> {
        self.cancel();
        if self.sender.is_none() {
            let (tx, rx) = channel();
            std::thread::Builder::new()
                .name("UU clipboard files".into())
                .spawn(move || pull(rx))?;
            self.sender = Some(tx);
        }
        let ticket = Arc::new(Ticket {
            session: Arc::downgrade(session),
            epoch,
            generation: generation(),
        });
        *lock(&session.error) = None;
        self.sender
            .as_ref()
            .unwrap()
            .send(Arc::downgrade(&ticket))
            .map_err(|_| anyhow!("檔案接收執行緒已停止"))?;
        *lock(&session.file_copy) = Some(FileCopy::Receiving { bytes: 0, total: 0 });
        self.pending = Some(ticket);
        Ok(())
    }
}

pub(in crate::features::clipboard) struct Ready {
    ticket: Weak<Ticket>,
    result: Result<Batch>,
}

impl Ready {
    pub(super) fn publish(self, state: &mut State) {
        let Some(ticket) = self.ticket.upgrade() else {
            return;
        };
        state.mac_files.cancel();
        let Some(session) = ticket.session.upgrade() else {
            return;
        };
        if !session.valid(ticket.epoch)
            || !session.file_allowed()
            || ticket.generation != generation()
        {
            return;
        }
        let result = self.result.and_then(|batch| {
            let stamp = publish_urls(&batch.paths, ticket.generation)?;
            state.retire();
            state.remote = true;
            state.local = LocalSnapshot {
                sources: batch.paths.clone(),
                ..Default::default()
            };
            state.own_generation = stamp;
            state.mac_files.maintain();
            state.mac_files.published = Some((stamp, Arc::downgrade(&session), batch));
            *lock(&session.file_copy) = Some(FileCopy::Ready(Instant::now()));
            Ok(())
        });
        if let Err(error) = result {
            *lock(&session.file_copy) = Some(FileCopy::Failed(Instant::now()));
            session.fail(error.to_string());
        }
    }
}

// Protocol task zero is shared by successive copies. Serialize requests, but
// keep the clipboard worker free to serve the other direction or cancel us.
fn pull(rx: Receiver<Weak<Ticket>>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    for ticket in rx {
        let Some(job) = ticket.upgrade() else {
            continue;
        };
        let Some(session) = job.session.upgrade() else {
            continue;
        };
        let epoch = job.epoch;
        drop(job);
        let permitted =
            || ticket.strong_count() > 0 && session.valid(epoch) && session.file_allowed();
        if !permitted() {
            continue;
        }
        let result = (|| -> Result<Batch> {
            let runtime = runtime.as_ref().map_err(|_| anyhow!("無法啟動檔案接收"))?;
            let list = session.descriptors(epoch, CLIPBOARD_TASK)?;
            let total = list
                .iter()
                .fold(0u64, |n, item| n.saturating_add(item.file_size));
            let mut bytes = 0;
            runtime.block_on(Batch::receive(list, permitted, |index, offset, len| {
                let data =
                    session.read_file(epoch, CLIPBOARD_TASK, index.try_into()?, offset, len, 2)?;
                bytes += data.len() as u64;
                let mut status = lock(&session.file_copy);
                if ticket.strong_count() > 0 && matches!(*status, Some(FileCopy::Receiving { .. }))
                {
                    *status = Some(FileCopy::Receiving { bytes, total });
                }
                Ok(data)
            }))
        })();
        if ticket.strong_count() > 0
            && let Some(Ok(worker)) = WORKER.get()
            && worker
                .sender
                .send(Command::FilesReady(Ready { ticket, result }))
                .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
#[path = "macos_tests.rs"]
mod tests;
