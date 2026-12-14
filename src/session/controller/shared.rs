//! One network owner per device; viewing and TCP mapping hold separate leases.
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, Weak};
use tokio::sync::watch;

#[derive(Clone)]
struct End {
    message: String,
    signal: Option<SignalFailure>,
}

pub(super) struct Session {
    account: String,
    pub peer: Arc<NativePeer>,
    forwarder: Mutex<Option<RtpForwarder>>,
    attachment: Mutex<Option<Attachment>>,
    closed: CancellationToken,
    failed: CancellationToken,
    ended: watch::Receiver<Option<Option<End>>>,
    viewing: AtomicBool,
    owner: Mutex<Option<CancellationToken>>,
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn pool() -> &'static Mutex<HashMap<String, Weak<Session>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Weak<Session>>>> = OnceLock::new();
    POOL.get_or_init(Mutex::default)
}
pub(super) fn key(controller: &str, target: &str) -> String {
    format!("{controller}:{target}")
}
pub(super) fn get(key: &str) -> Option<Arc<Session>> {
    let mut pool = lock(pool());
    pool.retain(|_, s| s.strong_count() > 0);
    pool.get(key).and_then(Weak::upgrade).filter(|s| {
        !s.closed.is_cancelled() && !s.failed.is_cancelled() && s.ended.borrow().is_none()
            && lock(&s.owner)
                .as_ref()
                .is_none_or(|owner| !owner.is_cancelled())
    })
}
pub(super) fn register(key: String, session: &Arc<Session>, owner: CancellationToken) {
    *lock(&session.owner) = Some(owner);
    lock(pool()).insert(key, Arc::downgrade(session));
}
pub(super) fn connection_gate(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut gates = lock(GATES.get_or_init(Mutex::default));
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key.into(), Arc::downgrade(&gate));
    gate
}
pub(super) async fn acquire_connection(
    key: &str,
    cancel: &CancellationToken,
) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    cancellable(cancel, async {
        Ok(connection_gate(key).lock_owned().await)
    })
    .await
}
/// 房间持有信令任务的结束通知。每一路会话都能收到同一个断开原因。
pub(super) struct Room {
    pub requests: tokio::sync::mpsc::UnboundedSender<crate::transport::signal::RoomRequest>,
    pub international_connect: bool,
    ended: watch::Receiver<Option<Option<End>>>,
    done: CancellationToken,
}
pub(super) struct Attachment {
    pub room: Arc<Room>,
    pub ice_id: String,
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let _ = self.room.requests.send(crate::transport::signal::RoomRequest::Detach {
            ice_id: std::mem::take(&mut self.ice_id),
        });
    }
}
fn rooms() -> &'static Mutex<HashMap<String, Weak<Room>>> {
    static ROOMS: OnceLock<Mutex<HashMap<String, Weak<Room>>>> = OnceLock::new();
    ROOMS.get_or_init(Mutex::default)
}
pub(super) fn room(key: &str) -> Option<Arc<Room>> {
    let mut rooms = lock(rooms());
    rooms.retain(|_, room| room.strong_count() > 0);
    rooms.get(key).and_then(Weak::upgrade).filter(|r| !r.requests.is_closed())
}
pub(super) fn publish_room(
    key: Option<&str>,
    requests: tokio::sync::mpsc::UnboundedSender<crate::transport::signal::RoomRequest>,
    international_connect: bool,
    task: tokio::task::JoinHandle<Result<()>>,
) -> Arc<Room> {
    let (tx, ended) = watch::channel(None);
    let done = CancellationToken::new();
    let finish = done.clone().drop_guard();
    tokio::spawn(async move {
        let _finish = finish;
        let result = flatten_signal_task(task.await);
        tx.send_replace(Some(result.err().map(|e| End {
            signal: e.downcast_ref::<SignalFailure>().cloned(),
            message: format!("{e:#}"),
        })));
    });
    let room = Arc::new(Room {
        ended,
        done,
        requests,
        international_connect,
    });
    if let Some(key) = key {
        lock(rooms()).insert(key.to_owned(), Arc::downgrade(&room));
    }
    room
}
fn jobs() -> &'static Mutex<Vec<(Weak<Session>, CancellationToken)>> {
    static JOBS: OnceLock<Mutex<Vec<(Weak<Session>, CancellationToken)>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}
pub(super) async fn shutdown_all() {
    let jobs = std::mem::take(&mut *lock(jobs()));
    for (session, _) in &jobs {
        if let Some(session) = session.upgrade() {
            session.request_close();
        }
    }
    for (_, done) in jobs {
        done.cancelled().await;
    }
}
impl Session {
    pub(super) fn activity(&self) -> super::LocalConnectionActivity {
        super::LocalConnectionActivity {
            viewing: self.viewing.load(Ordering::Acquire),
            controlling: self.peer.stream_control_handle().mouse().mode()
                != crate::features::remote_input::MouseMode::View,
        }
    }
    pub fn new(
        account: String,
        peer: Arc<NativePeer>,
        forwarder: RtpForwarder,
        attachment: Attachment,
        failed: CancellationToken,
    ) -> Arc<Self> {
        let done = attachment.room.done.clone();
        let session = Arc::new(Self {
            account,
            peer,
            forwarder: Mutex::new(Some(forwarder)),
            ended: attachment.room.ended.clone(),
            attachment: Mutex::new(Some(attachment)),
            closed: CancellationToken::new(),
            failed,
            viewing: AtomicBool::new(false),
            owner: Mutex::new(None),
        });
        {
            let mut jobs = lock(jobs());
            jobs.retain(|(_, done)| !done.is_cancelled());
            jobs.push((Arc::downgrade(&session), done));
        }
        session
    }
    pub fn lease(self: &Arc<Self>, viewing: bool) -> Result<ForwarderLease> {
        let forwarder = if viewing {
            anyhow::ensure!(
                self.viewing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                "該裝置的觀看視窗已開啟"
            );
            lock(&self.forwarder).take()
        } else {
            None
        };
        Ok(ForwarderLease {
            session: Arc::clone(self),
            forwarder,
            viewing,
        })
    }
    pub async fn ended(&self) -> Result<()> {
        self.end_waiter().await
    }
    pub fn end_waiter(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static + use<> {
        let mut rx = self.ended.clone();
        let closed = self.closed.clone();
        let failed = self.failed.clone();
        async move {
            loop {
                if let Some(end) = rx.borrow_and_update().clone() {
                    return match end {
                        None => Ok(()),
                        Some(e) => Err(e
                            .signal
                            .map(anyhow::Error::new)
                            .unwrap_or_else(|| anyhow!(e.message))),
                    };
                }
                tokio::select! {
                    _ = closed.cancelled() => return Ok(()),
                    _ = failed.cancelled() => return Err(SignalFailure::Peer(
                        "native WebRTC ICE connection failed (3021)".into(),
                    ).into()),
                    result = rx.changed() => if result.is_err() { bail!("裝置連線已結束"); },
                }
            }
        }
    }
    pub fn request_close(&self) {
        lock(&self.attachment).take();
        self.closed.cancel();
    }
}

pub(super) fn viewing_count(account: &str) -> usize {
    lock(jobs())
        .iter()
        .filter_map(|(s, _)| s.upgrade())
        .filter(|s| {
            s.account == account && s.viewing.load(Ordering::Acquire) && s.ended.borrow().is_none()
        })
        .count()
}
impl Drop for Session {
    fn drop(&mut self) {
        self.request_close();
    }
}
pub(super) struct ForwarderLease {
    pub session: Arc<Session>,
    forwarder: Option<RtpForwarder>,
    pub viewing: bool,
}
impl std::ops::Deref for ForwarderLease {
    type Target = RtpForwarder;
    fn deref(&self) -> &Self::Target {
        self.forwarder
            .as_ref()
            .expect("viewing lease owns media receiver")
    }
}
impl std::ops::DerefMut for ForwarderLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.forwarder
            .as_mut()
            .expect("viewing lease owns media receiver")
    }
}
impl Drop for ForwarderLease {
    fn drop(&mut self) {
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
    }
}

#[tokio::test]
async fn closing_one_attachment_leaves_the_other_in_the_room() {
    use crate::transport::signal::RoomRequest;
    let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let key = "test:shared-lifetime";
    let task = tokio::spawn(async { Ok(()) });
    let room = publish_room(Some(key), requests, false, task);
    let viewer = Arc::new(Attachment { room: room.clone(), ice_id: "viewer".into() });
    let files = viewer.clone();
    let terminal = Attachment { room, ice_id: "terminal".into() };
    drop(viewer);
    assert!(rx.try_recv().is_err());
    drop(files);
    assert!(matches!(rx.try_recv(), Ok(RoomRequest::Detach { ice_id }) if ice_id == "viewer"));
    assert!(self::room(key).is_some());
    drop(terminal);
    assert!(matches!(rx.try_recv(), Ok(RoomRequest::Detach { ice_id }) if ice_id == "terminal"));
    assert!(rx.is_closed());
}
