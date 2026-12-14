use super::*;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

#[derive(Clone, Copy, Default)]
pub(crate) enum Phase {
    #[default]
    Connecting,
    Preparing,
    Downloading,
    Saving,
}
#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub phase: Phase,
    pub supported: bool,
    pub allowed: bool,
    pub busy: bool,
    pub cancelled: bool,
    pub progress: bundle::Progress,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    pub warnings: usize,
}
#[derive(Default)]
struct State {
    generation: u64,
    view: Snapshot,
    commands: Option<mpsc::Sender<()>>,
    stop: CancellationToken,
    job: CancellationToken,
}
#[derive(Clone, Default)]
pub(crate) struct Controller(Arc<Mutex<State>>);
impl Controller {
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.0).view.clone()
    }
    pub fn is_closed(&self) -> bool {
        lock(&self.0).stop.is_cancelled()
    }
    pub fn start(&self) -> Result<()> {
        let mut s = lock(&self.0);
        ensure!(
            s.view.supported && s.view.allowed,
            "遠端不支援診斷檔取得，或未允許檔案存取"
        );
        ensure!(!s.view.busy, "正在取得診斷檔");
        s.commands
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("診斷通道已關閉"))?
            .try_send(())?;
        s.job = CancellationToken::new();
        s.view.busy = true;
        s.view.phase = Phase::Preparing;
        s.view.path = None;
        s.view.error = None;
        s.view.warnings = 0;
        s.view.progress = bundle::Progress {
            stage: "等待遠端產生診斷檔".into(),
            completed: 0,
            total: 0,
        };
        Ok(())
    }
    pub fn cancel(&self) {
        lock(&self.0).job.cancel();
    }
    pub fn close(&self) {
        lock(&self.0).stop.cancel();
    }
    fn update(&self, generation: u64, f: impl FnOnce(&mut Snapshot)) {
        let mut s = lock(&self.0);
        if s.generation == generation {
            f(&mut s.view)
        }
    }
    pub fn bind(&self, channel: &Arc<RTCDataChannel>) {
        let stop = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(8);
        let (commands, mut requests) = mpsc::channel(1);
        let generation = {
            let mut s = lock(&self.0);
            s.stop.cancel();
            s.generation = s.generation.wrapping_add(1);
            s.view = Snapshot::default();
            s.commands = Some(commands);
            s.stop = stop.clone();
            s.generation
        };
        let input_stop = stop.clone();
        channel.on_message(Box::new(move |message| {
            // BINARY is otherwise unused; ignore unrelated/official packets.
            if message.data.starts_with(MAGIC) {
                match decode(&message.data) {
                    Ok(packet) => {
                        if tx.try_send(packet).is_err() {
                            input_stop.cancel()
                        }
                    }
                    Err(_) => input_stop.cancel(),
                }
            }
            Box::pin(async {})
        }));
        let closing = stop.clone();
        channel.on_close(Box::new(move || {
            closing.cancel();
            Box::pin(async {})
        }));
        let weak = Arc::downgrade(channel);
        let owner = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=stop.cancelled()=>break,
                    packet=rx.recv()=>match packet {
                        Some(Packet::Control(_,Message::Hello{allowed}))=>owner.update(generation,|v|{v.supported=true;v.allowed=allowed}),
                        Some(_)=>{},None=>break,
                    },
                    request=requests.recv()=>{
                        if request.is_none(){break}
                        let Some(channel)=weak.upgrade() else{break};
                        let id=*uuid::Uuid::new_v4().as_bytes();
                        let job=lock(&owner.0).job.clone();
                        let result=tokio::select! {
                            _=stop.cancelled()=>Err(anyhow::anyhow!("診斷連線已關閉")),
                            _=job.cancelled()=>Err(anyhow::anyhow!("已取消取得遠端診斷檔")),
                            result=download(&owner,generation,&channel,id,&mut rx,&stop,&job)=>result,
                        };
                        if result.is_err() && !stop.is_cancelled() {let _=send(&channel,id,Message::Cancel).await;}
                        owner.update(generation,|v|{
                            v.busy=false;
                            match result {Ok((path,warnings))=>{v.path=Some(path);v.warnings=warnings;v.progress=bundle::Progress{stage:"已儲存遠端診斷檔".into(),completed:1,total:1}},Err(e)=>v.error=Some(format!("{e:#}"))}
                        });
                    }
                }
            }
            owner.update(generation, |v| {
                v.supported = false;
                v.allowed = false;
                if v.busy {
                    v.error = Some("連線已關閉，診斷檔未完成".into());
                    v.busy = false;
                }
            });
        });
    }
}
struct Partial(PathBuf);
impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
async fn receive(
    rx: &mut mpsc::Receiver<Packet>,
    stop: &CancellationToken,
    job: &CancellationToken,
) -> Result<Packet> {
    tokio::select! {_ = job.cancelled()=>anyhow::bail!("已取消取得遠端診斷檔"), p=next(rx,stop)=>p}
}
async fn download(
    owner: &Controller,
    generation: u64,
    channel: &RTCDataChannel,
    id: Id,
    rx: &mut mpsc::Receiver<Packet>,
    stop: &CancellationToken,
    job: &CancellationToken,
) -> Result<(PathBuf, usize)> {
    ensure!(
        !stop.is_cancelled() && !job.is_cancelled(),
        "已取消取得遠端診斷檔"
    );
    send(channel, id, Message::Request).await?;
    let (size, expected, warnings) = loop {
        match receive(rx, stop, job).await? {
            Packet::Control(other, Message::Progress(progress)) if other == id => {
                owner.update(generation, |v| {
                    v.phase = Phase::Preparing;
                    v.progress = progress;
                })
            }
            Packet::Control(
                other,
                Message::Begin {
                    size,
                    sha256,
                    warnings,
                    ..
                },
            ) if other == id => break (size, sha256, warnings),
            Packet::Control(other, Message::Error { message }) if other == id => {
                anyhow::bail!("{message}")
            }
            Packet::Control(other, _) | Packet::Data(other, _, _) if other != id => {}
            _ => anyhow::bail!("遠端診斷回應順序無效"),
        }
    };
    ensure!(
        size > 0
            && size <= bundle::ARCHIVE_LIMIT
            && expected.len() == 64
            && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "遠端診斷檔長度或驗證值無效"
    );
    let directory = bundle::output_directory()?;

    let path = directory.join(format!(
        "OpenUUYC-remote-diagnostics-{}-{}.zip",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        uuid::Uuid::from_bytes(id).simple()
    ));
    let temporary = path.with_extension("zip.partial");
    let (partial, file) = tokio::task::spawn_blocking(move || -> Result<_> {
        std::fs::create_dir_all(&directory)?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        // If the awaiting task is cancelled, the returned guard still cleans up.
        Ok((Partial(temporary), file))
    })
    .await??;
    let mut file = tokio::fs::File::from_std(file);
    let mut hash = Sha256::new();
    let mut offset = 0;
    owner.update(generation, |v| {
        v.phase = Phase::Downloading;
        v.progress = bundle::Progress {
            stage: "正在下載遠端診斷檔".into(),
            completed: 0,
            total: size,
        }
    });
    send(channel, id, Message::Ack { offset }).await?;
    while offset < size {
        match receive(rx, stop, job).await? {
            Packet::Data(other, begin, data) if other == id => {
                ensure!(
                    begin == offset && offset + data.len() as u64 <= size,
                    "診斷檔資料偏移或長度無效"
                );
                file.write_all(&data).await?;
                hash.update(&data);
                offset += data.len() as u64;
                owner.update(generation, |v| v.progress.completed = offset);
                send(channel, id, Message::Ack { offset }).await?;
            }
            Packet::Control(other, Message::Error { message }) if other == id => {
                anyhow::bail!("{message}")
            }
            Packet::Control(other, _) | Packet::Data(other, _, _) if other != id => {}
            _ => anyhow::bail!("遠端診斷傳輸中斷"),
        }
    }
    match receive(rx, stop, job).await? {
        Packet::Control(other, Message::Finish) if other == id => {}
        _ => anyhow::bail!("診斷傳輸未完整結束"),
    }
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "診斷檔驗證失敗"
    );
    owner.update(generation, |v| {
        v.phase = Phase::Saving;
        v.progress = bundle::Progress {
            stage: "正在儲存並驗證診斷檔".into(),
            completed: 0,
            total: 0,
        }
    });
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    ensure!(
        !stop.is_cancelled() && !job.is_cancelled(),
        "診斷取得已取消"
    );
    // No suspension at publication: cancellation cannot leave a renamed result
    // whose completion was discarded by the caller.
    std::fs::rename(&partial.0, &path)?;
    Ok((path, warnings))
}
