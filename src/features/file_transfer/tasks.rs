use super::{
    service::{Direction, PartialFile, Record, Repository, TaskState},
    storage, *,
};
use std::{collections::HashSet, path::PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub(super) struct Rpc {
    pub id: i32,
    reply: Correlation,
    pub wire: Arc<Transport>,
    rx: mpsc::Receiver<Incoming>,
    _route: RouteGuard,
    pub stop: CancellationToken,
    fault: Arc<Mutex<Option<String>>>,
}
impl Rpc {
    pub fn new(wire: Arc<Transport>, stop: CancellationToken, owner: Owner) -> Result<Self> {
        let fault = Arc::new(Mutex::new(None));
        let (id, rx, route) = wire.register(stop.clone(), Arc::clone(&fault), owner)?;
        Ok(Self {
            id,
            reply: Correlation::new(id.into()),
            wire,
            rx,
            _route: route,
            stop,
            fault,
        })
    }
    pub fn task(&self, index: i32) -> Option<TaskId> {
        Some(TaskId {
            task_id: self.id,
            file_index: index,
        })
    }
    pub fn check(&self, id: &Option<TaskId>, index: Option<i32>) -> Result<i32> {
        contract::file_id(id, self.id, index, false)
    }
    fn check_confirmation(&self, id: &Option<TaskId>, index: i32) -> Result<()> {
        contract::file_id(id, self.id, Some(index), true).map(|_| ())
    }
    pub async fn req(&self, v: Req, file: bool) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "{}", self.failure());
        // SCTP reserves capacity before packetization and commits a whole
        // message without suspension. Cancelling a pending send leaves no SSN gap.
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => anyhow::bail!(self.failure()),
            result = self.wire.request(self.id, v, file) => result,
        }
    }
    pub async fn res(&self, v: Res) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "{}", self.failure());
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => anyhow::bail!(self.failure()),
            result = self.wire.response(self.reply, v) => result,
        }
    }
    fn failure(&self) -> String {
        lock(&self.fault)
            .clone()
            .unwrap_or_else(|| "工作已暫停".into())
    }
    pub async fn next(&mut self) -> Result<Incoming> {
        let incoming = tokio::select! {biased;_=self.stop.cancelled()=>anyhow::bail!(self.failure()),r=tokio::time::timeout(Duration::from_secs(60),self.rx.recv())=>r.context("遠端未回應，操作結果未確認")?.context("檔案連線已結束")}?;
        if matches!(&incoming.payload, Payload::Request(_)) {
            self.reply = incoming.header;
        }
        if let Payload::Response(Res::Result(result)) = &incoming.payload
            && result
                .id
                .as_ref()
                .is_some_and(|id| id.task_id == self.id && id.file_index == -1)
            && result.file_error != 1
        {
            success(result.file_error)?;
        }
        Ok(incoming)
    }
    async fn complete(&self, index: i32, error: i32) -> Result<()> {
        self.req(
            Req::Complete(FileTransferComplete {
                id: self.task(index),
                error,
            }),
            false,
        )
        .await
    }
    async fn result(&mut self, index: i32) -> Result<()> {
        match self.next().await?.payload {
            Payload::Response(Res::Result(v)) => {
                self.check_confirmation(&v.id, index)?;
                success(v.file_error)
            }
            _ => anyhow::bail!("檔案完成回應類型不相符"),
        }
    }
}
pub(super) async fn directory(
    wire: Arc<Transport>,
    path: String,
    stop: CancellationToken,
) -> Result<Vec<FileEntry>> {
    let mut rpc = Rpc::new(wire, stop, Owner::Operation)?;
    rpc.req(
        Req::ReadDir(ReadDir {
            id: rpc.task(-1),
            path,
        }),
        false,
    )
    .await?;
    match rpc.next().await?.payload {
        Payload::Response(Res::FileDirectory(v)) => {
            rpc.check(&v.id, None)?;
            success(v.file_error)?;
            let mut entries = if v.dir_data.is_empty() {
                v.entries
            } else {
                storage::decompress::<DirectoryData>(&v.dir_data)?.entries
            };
            ensure!(entries.len() <= storage::MAX_FILES, "遠端資料夾項目過多");
            ensure!(
                entries.iter().all(|e| e.name.len() < 65536
                    && e.full_path.len() < 65536
                    && !e.full_path.contains('\0')),
                "遠端資料夾路徑無效"
            );
            entries.sort_by(|a, b| {
                (a.entry_type >= 4, a.name.to_lowercase())
                    .cmp(&(b.entry_type >= 4, b.name.to_lowercase()))
            });
            Ok(entries)
        }
        _ => anyhow::bail!("資料夾回應類型不相符"),
    }
}
pub(super) async fn operation(
    wire: Arc<Transport>,
    req: Req,
    stop: CancellationToken,
) -> Result<String> {
    let mut rpc = Rpc::new(wire, stop, Owner::Operation)?;
    let req = match req {
        Req::RemoveDir(mut v) => {
            v.id = rpc.task(-1);
            Req::RemoveDir(v)
        }
        v => v,
    };
    rpc.req(req, false).await?;
    match rpc.next().await?.payload {
        Payload::Response(Res::OperationResult(v)) => {
            success(v.file_error).with_context(|| format!("檔案操作失敗：{}", v.err_msg))?;
            Ok(v.path)
        }
        Payload::Response(Res::Result(v)) => {
            rpc.check(&v.id, None)?;
            success(v.file_error)?;
            Ok(String::new())
        }
        _ => anyhow::bail!("檔案操作回應類型不相符"),
    }
}
async fn exists(
    wire: Arc<Transport>,
    path: String,
    name: String,
    stop: CancellationToken,
) -> Result<(bool, bool)> {
    let mut rpc = Rpc::new(wire, stop, Owner::Operation)?;
    rpc.req(
        Req::FileExist(FileExist {
            path,
            names: vec![name.clone()],
        }),
        false,
    )
    .await?;
    match rpc.next().await?.payload {
        Payload::Response(Res::FileExistResponse(v)) => {
            let r = v
                .results
                .iter()
                .find(|r| r.name == name)
                .context("遠端未返回同名檢查結果")?;
            Ok((r.has_same, r.has_transfering))
        }
        _ => anyhow::bail!("同名檢查回應類型不符"),
    }
}
pub(super) async fn create_directory(
    wire: Arc<Transport>,
    parent: String,
    name: String,
    stop: CancellationToken,
) -> Result<String> {
    ensure!(
        storage::safe_relative(&name)?.components().count() == 1,
        "資料夾名稱無效"
    );
    // The official request takes a parent. The host allocates a unique new-folder name.
    let created = operation(
        wire.clone(),
        Req::DirCreate(FileDirCreate {
            path: parent.clone(),
        }),
        stop.clone(),
    )
    .await?;
    let normalized = created.replace('\\', "/");
    let (actual_parent, actual_name) = normalized
        .rsplit_once('/')
        .context("被控端未返回新資料夾路徑")?;
    ensure!(
        actual_parent
            .trim_end_matches('/')
            .eq_ignore_ascii_case(&parent.replace('\\', "/").trim_end_matches('/')),
        "被控端返回的新資料夾不在指定位置"
    );
    ensure!(
        storage::safe_relative(actual_name)?.components().count() == 1,
        "被控端返回的新資料夾名稱無效"
    );
    let target = super::service::join_remote(&parent, &name);
    if actual_name != name {
        operation(
            wire,
            Req::Rename(FileRename {
                path: created.clone(),
                new_name: target.clone(),
            }),
            stop,
        )
        .await
        .with_context(|| format!("已建立 {created}，但重新命名未確認成功"))?;
    }
    Ok(target)
}
pub(super) async fn run(
    wire: Arc<Transport>,
    mut record: Record,
    repo: Arc<Repository>,
    stop: CancellationToken,
) {
    let outcome = async {
        let mut rpc = Rpc::new(wire.clone(), stop.clone(), Owner::Transfer)?;
        record.state = TaskState::Running;
        record.error = None;
        repo.save(&record)?;
        let result = match record.direction {
            Direction::Upload => upload(&mut rpc, &mut record, &repo).await,
            Direction::Download => download(&mut rpc, &mut record, &repo).await,
        };
        if result.is_err() {
            let code = if stop.is_cancelled() { 10 } else { 6 };
            // One stop notification. Failure/timeout is not permission to replay a command.
            let sent = wire
                .request(
                    rpc.id,
                    Req::Complete(FileTransferComplete {
                        id: rpc.task(-1),
                        error: code,
                    }),
                    false,
                )
                .await;
            if stop.is_cancelled() && sent.is_ok() && wire.supported() {
                // Drain in-flight block acknowledgements until the host acknowledges
                // pause; do not reopen the same persisted task while it is stopping.
                let _ = tokio::time::timeout(Duration::from_secs(3), async {
                    while let Some(message) = rpc.rx.recv().await {
                        if matches!(
                            message.payload,
                            Payload::Response(Res::Result(FileTransferResult {
                                file_error: 10,
                                ..
                            }))
                        ) {
                            break;
                        }
                    }
                })
                .await;
            }
        }
        result
    }
    .await;
    record.state = if outcome.is_ok() {
        if record.state == TaskState::Skipped {
            TaskState::Skipped
        } else {
            TaskState::Done
        }
    } else if stop.is_cancelled() {
        TaskState::Paused
    } else {
        TaskState::Failed
    };
    record.error = if stop.is_cancelled() && wire.supported() && wire.allowed() {
        None
    } else {
        outcome.err().map(|e| format!("{e:#}"))
    };
    record.confirmed = record
        .confirmed
        .max(repo.transferred(&record.key))
        .max(record.completed_bytes());
    if let Err(e) = repo.save(&record) {
        repo.report(format!("無法儲存續傳記錄：{e:#}"));
    }
    repo.progress(&record.key, record.confirmed, true);
}
async fn upload(rpc: &mut Rpc, r: &mut Record, repo: &Repository) -> Result<()> {
    if !r.initialized {
        let source = PathBuf::from(&r.source);
        let stop = rpc.stop.clone();
        let (root, folder, mut files) =
            tokio::task::spawn_blocking(move || storage::scan(&source, &stop)).await??;
        // A scan reports Unix seconds; the push manifest and every FileAsk that
        // follows it carry the 1601-epoch ticks the peer writes into the file.
        for f in &mut files {
            f.modified_time = storage::wire_time(f.modified_time);
        }
        r.local_root = Some(root);
        r.folder = folder;
        r.files = files;
        r.initialized = true;
        r.total = storage::validate_manifest(&r.files)?;
        repo.save(r)?;
    }
    let root = r.local_root.clone().context("本機源資料夾無效")?;
    if !r.started {
        let name = if r.folder.is_empty() {
            r.files
                .first()
                .context("沒有要傳送的檔案")?
                .rel_path
                .clone()
        } else {
            r.folder.clone()
        };
        let (same, transferring) = exists(
            rpc.wire.clone(),
            r.destination.clone(),
            name,
            rpc.stop.clone(),
        )
        .await?;
        ensure!(!transferring, "另一個工作正在寫入同名檔案，請等待完成");
        if same && r.policy == 3 {
            r.state = TaskState::Skipped;
            return Ok(());
        }
    }
    let files = r
        .files
        .iter()
        .filter(|f| {
            !r.partial
                .iter()
                .any(|p| p.info.rel_path == f.rel_path && (p.done || p.skipped))
        })
        .cloned()
        .collect::<Vec<_>>();
    if r.started && files.is_empty() {
        return Ok(());
    }
    let list = storage::compress(&FileList {
        files: files.clone(),
    })?;
    rpc.req(
        Req::ReceiveRequest(FileTransferReceiveRequest {
            id: rpc.task(-1),
            path: r.destination.clone(),
            files: vec![],
            file_op_strategy: if r.started { 4 } else { r.policy },
            folder_name: r.folder.clone(),
            list_data: list,
            task_unique_id: r.key.clone(),
        }),
        false,
    )
    .await?;
    r.started = true;
    repo.save(r)?;
    let skipped = match rpc.next().await.context("等待上傳清單回應")?.payload {
        Payload::Response(Res::ReceiveResponse(v)) => {
            rpc.check(&v.id, None)?;
            if matches!(v.err, 4 | 8 | 12) {
                r.started = false;
            }
            success(v.err).context("遠端拒絕接收檔案清單")?;
            v.files
                .into_iter()
                .map(|f| f.rel_path.replace('\\', "/"))
                .collect::<HashSet<_>>()
        }
        _ => anyhow::bail!("上傳初始化回應類型不相符"),
    };
    let mut done = r.completed_bytes();
    for index in 0..files.len() {
        ensure!(!rpc.stop.is_cancelled(), "工作已暫停");
        let info = files[index].clone();
        if r.policy == 3 && skipped.contains(&info.rel_path.replace('\\', "/")) {
            done += info.size;
            upsert(
                r,
                PartialFile {
                    target: info.rel_path.clone(),
                    info: info.clone(),
                    done: false,
                    skipped: true,
                },
            );
            repo.save(r)?;
            repo.progress(&r.key, done, false);
            continue;
        }
        rpc.req(
            Req::FileAsk(FileTransferAsk {
                id: rpc.task(index as i32 + 1),
                last_modified: info.modified_time,
                file_size: info.size,
            }),
            false,
        )
        .await?;
        let confirm = match rpc.next().await.context("等待檔案續傳位置")?.payload {
            Payload::Response(Res::FileConfirm(v)) => v,
            _ => anyhow::bail!("檔案準備回應類型不相符"),
        };
        rpc.check_confirmation(&confirm.id, index as i32 + 1)?;
        if confirm.skip {
            success(confirm.err)?;
            done += info.size;
            upsert(
                r,
                PartialFile {
                    target: info.rel_path.clone(),
                    info: info.clone(),
                    done: false,
                    skipped: true,
                },
            );
            repo.save(r)?;
            repo.progress(&r.key, done, false);
            continue;
        }
        success(confirm.err).with_context(|| format!("遠端無法準備檔案 {}", info.rel_path))?;
        ensure!(confirm.resume_point <= info.size, "遠端續傳位置超過源檔案");
        let source_root = root.clone();
        let item = info.clone();
        let file = tokio::task::spawn_blocking(move || storage::open_source(&source_root, &item))
            .await??;
        let mut file = tokio::fs::File::from_std(file);
        file.seek(std::io::SeekFrom::Start(confirm.resume_point))
            .await?;
        let mut pos = confirm.resume_point;
        let mut accepted = confirm.resume_point;
        let mut block = 0i32;
        let mut pending = contract::PendingBlocks::default();
        while pos < info.size || !pending.is_empty() {
            if pos < info.size && pending.len() < 16 {
                let size = BLOCK.min((info.size - pos) as usize);
                let mut data = vec![0; size];
                tokio::select! {biased;_=rpc.stop.cancelled()=>anyhow::bail!("工作已暫停"),v=file.read_exact(&mut data)=>{v.context("源檔案讀取失敗")?;}}
                block = block.checked_add(1).context("檔案塊編號超出範圍")?;
                rpc.req(
                    Req::FileBlock(FileTransferBlock {
                        id: rpc.task(index as i32 + 1),
                        block_id: block,
                        data,
                    }),
                    true,
                )
                .await?;
                pending.insert(block, size)?;
                pos += size as u64;
                if pending.len() < 16 && pos < info.size {
                    continue;
                }
            }
            match rpc.next().await.context("等待檔案塊確認")?.payload {
                Payload::Response(Res::BlockConfirm(v)) => {
                    rpc.check_confirmation(&v.id, index as i32 + 1)?;
                    let len = pending.confirm(&v)?;
                    accepted += len as u64;
                    repo.progress(&r.key, done + accepted, false);
                }
                _ => anyhow::bail!("上傳檔案塊回應類型不相符"),
            }
        }
        drop(file);
        rpc.complete(index as i32 + 1, 1).await?;
        rpc.result(index as i32 + 1)
            .await
            .context("遠端未確認單檔案儲存成功")?;
        upsert(
            r,
            PartialFile {
                target: info.rel_path.clone(),
                info: info.clone(),
                done: true,
                skipped: false,
            },
        );
        repo.save(r)?;
        done += info.size;
        repo.progress(&r.key, done, false);
    }
    rpc.complete(-1, 1).await?;
    // The host retires the receiver after the last per-file result. The final
    // whole-task notification has no additional reply on that path.
    Ok(())
}
async fn download(rpc: &mut Rpc, r: &mut Record, repo: &Repository) -> Result<()> {
    if !r.started {
        let name = r
            .source
            .trim_end_matches(['\\', '/'])
            .rsplit(['\\', '/'])
            .next()
            .context("遠端源檔案無效")?;
        let relative = storage::safe_relative(name)?;
        if r.policy == 3 && PathBuf::from(&r.destination).join(relative).exists() {
            r.state = TaskState::Skipped;
            return Ok(());
        }
    }
    let remaining = r
        .files
        .iter()
        .filter(|f| {
            !r.partial
                .iter()
                .any(|p| p.info.rel_path == f.rel_path && (p.done || p.skipped))
        })
        .cloned()
        .collect::<Vec<_>>();
    if r.started && remaining.is_empty() {
        return Ok(());
    }
    let list_data = if r.initialized {
        storage::compress(&FileList {
            files: remaining.clone(),
        })?
    } else {
        vec![]
    };
    rpc.req(
        Req::SendRequest(FileTransferSendRequest {
            id: rpc.task(-1),
            path: r.source.clone(),
            list_data,
        }),
        false,
    )
    .await?;
    let response = loop {
        match rpc.next().await?.payload {
            Payload::Response(Res::SendResponse(v)) => break v,
            Payload::Request(Req::DirSizeRead(v)) => {
                rpc.check(&v.id, None)?;
                r.total = v.size;
            }
            _ => anyhow::bail!("下載初始化回應類型不相符"),
        }
    };
    rpc.check(&response.id, None)?;
    success(response.err)?;
    let files = if response.list_data.is_empty() {
        response.files
    } else {
        storage::decompress::<FileList>(&response.list_data)?.files
    };
    r.total = storage::validate_manifest(&files)?
        .checked_add(r.completed_bytes())
        .context("工作大小溢出")?;
    if r.initialized {
        ensure!(
            remaining == files && r.folder == response.folder_name,
            "源檔案清單已變化，不能續傳原工作"
        );
    }
    r.files = files;
    r.folder = response.folder_name;
    r.initialized = true;
    if r.local_root.is_none() {
        let dest = PathBuf::from(&r.destination);
        let folder = r.folder.clone();
        let policy = r.policy;
        r.local_root = Some(
            tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let root = storage::canonical_dir(&dest)?;
                if folder.is_empty() {
                    return Ok(root);
                }
                let relative = storage::safe_relative(&folder)?;
                ensure!(relative.components().count() == 1, "遠端資料夾名包含路徑");
                let mut target = root.join(&relative);
                if target.exists() && policy == 2 {
                    for i in 1..10000 {
                        target = root.join(format!("{folder} ({i})"));
                        if !target.exists() {
                            break;
                        }
                    }
                    ensure!(!target.exists(), "無法設定目標資料夾");
                }
                if !target.exists() {
                    std::fs::create_dir(&target)?;
                }
                storage::canonical_dir(&target)
            })
            .await??,
        );
    }
    let root = r.local_root.clone().context("下載資料夾無效")?;
    r.started = true;
    repo.save(r)?;
    // A zero-file directory is created locally; the server still completes its task.
    let mut open: Option<(i32, storage::Receiving)> = None;
    let mut completed = HashSet::<i32>::new();
    loop {
        let incoming = rpc.next().await?;
        match incoming.payload {
            Payload::Request(Req::FileAsk(v)) => {
                ensure!(open.is_none(), "遠端尚未完成目前檔案");
                let index = rpc.check(&v.id, None)?;
                ensure!(
                    index > 0 && !completed.contains(&index),
                    "遠端重複或無效檔案序號"
                );
                let info = r
                    .files
                    .get((index - 1) as usize)
                    .context("遠端檔案序號越界")?
                    .clone();
                contract::metadata(&info, &v)?;
                let old = r
                    .partial
                    .iter()
                    .find(|p| p.info.rel_path == info.rel_path)
                    .cloned();
                let dir = root.clone();
                let key = r.key.clone();
                let policy = r.policy;
                let item = info.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    storage::prepare(&dir, &key, &item, policy, old.as_ref())
                })
                .await??;
                let skip = prepared.is_none();
                let offset = prepared.as_ref().map_or(0, |p| p.position);
                if let Some(p) = &prepared {
                    upsert(r, p.partial.clone());
                } else if !r.partial.iter().any(|p| p.info.rel_path == info.rel_path) {
                    upsert(
                        r,
                        PartialFile {
                            target: info.rel_path.clone(),
                            info,
                            done: false,
                            skipped: true,
                        },
                    );
                }
                repo.save(r)?;
                if let Some(mut p) = prepared {
                    p.file.seek(std::io::SeekFrom::Start(offset)).await?;
                    open = Some((index, p));
                }
                if skip {
                    completed.insert(index);
                }
                rpc.res(Res::FileConfirm(FileTransferConfirm {
                    id: rpc.task(index),
                    skip,
                    err: 1,
                    resume_point: offset,
                }))
                .await?;
            }
            Payload::Request(Req::FileBlock(v)) => {
                let (index, p) = open.as_mut().context("尚未準備接收檔案")?;
                rpc.check(&v.id, Some(*index))?;
                let end = contract::received_bytes(p.position, v.data.len(), p.partial.info.size)?;
                p.file.write_all(&v.data).await?;
                p.position = end;
                repo.progress(&r.key, r.completed_bytes() + p.position, false);
                rpc.res(Res::BlockConfirm(FileTransferBlockConfirm {
                    id: rpc.task(*index),
                    block_id: v.block_id,
                    err: 1,
                    block_len: v.data.len() as i32,
                }))
                .await?;
            }
            Payload::Request(Req::Complete(v)) => {
                let index = rpc.check(&v.id, None)?;
                if v.error != 1 {
                    success(v.error)?;
                }
                if index == -1 {
                    ensure!(
                        open.is_none() && (r.files.is_empty() || completed.len() == r.files.len()),
                        "遠端提前結束檔案工作"
                    );
                    rpc.res(Res::Result(FileTransferResult {
                        id: rpc.task(-1),
                        file_error: 1,
                        err_msg: String::new(),
                    }))
                    .await?;
                    return Ok(());
                }
                let (active, file) = open.take().context("遠端完成了未開啟的檔案")?;
                ensure!(index == active, "完成檔案序號不符");
                let partial = storage::finish(file, &root, &r.key, r.policy).await?;
                upsert(r, partial);
                repo.save(r)?;
                completed.insert(index);
                rpc.res(Res::Result(FileTransferResult {
                    id: rpc.task(index),
                    file_error: 1,
                    err_msg: String::new(),
                }))
                .await?;
                repo.progress(&r.key, r.completed_bytes(), false);
            }
            Payload::Request(Req::DirSizeRead(v)) => {
                rpc.check(&v.id, None)?;
            }
            _ => anyhow::bail!("下載訊息與目前工作狀態不相符"),
        }
    }
}
fn upsert(r: &mut Record, p: PartialFile) {
    if let Some(old) = r
        .partial
        .iter_mut()
        .find(|o| o.info.rel_path == p.info.rel_path)
    {
        *old = p;
    } else {
        r.partial.push(p);
    }
}
