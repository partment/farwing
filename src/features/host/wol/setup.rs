//! On-demand local setup. Cloud permission and relay permission are independent.
use crate::{platform::wol as network, session::host_client::HostClient};
use anyhow::{Context, Result, ensure};
pub(crate) use network::setup::{Adapter, AdapterKey};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Status {
    pub busy: bool,
    pub checked: bool,
    pub enabled: Option<bool>,
    pub adapters: Vec<Adapter>,
    pub default_index: Option<u32>,
    pub unattended: bool,
    pub message: String,
    pub error: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Action {
    Check,
    Configure(AdapterKey),
    Enable {
        adapter: AdapterKey,
        confirmed: bool,
    },
    Disable,
}
#[derive(Default)]
struct Control {
    sender: Mutex<Option<tokio::sync::mpsc::Sender<Action>>>,
    busy: AtomicBool,
    enabled: AtomicBool,
}
#[derive(Clone, Default)]
pub(crate) struct Handle(Arc<Control>);
impl Handle {
    pub fn enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Acquire)
    }
    pub fn act(&self, action: Action) -> Result<()> {
        if let Action::Configure(key) | Action::Enable { adapter: key, .. } = &action {
            key.validate()?;
        }
        ensure!(
            !self.0.busy.swap(true, Ordering::AcqRel),
            "遠端開機設定正在處理，請等待完成"
        );
        let result = super::super::lock(&self.0.sender)
            .as_ref()
            .context("本機帳號背景尚未準備好")
            .and_then(|tx| {
                tx.try_send(action)
                    .map_err(|_| anyhow::anyhow!("遠端開機設定工作不可用"))
            });
        if result.is_err() {
            self.0.busy.store(false, Ordering::Release);
        }
        result
    }
}
pub(crate) struct Running {
    task: tokio::task::JoinHandle<()>,
    stop: CancellationToken,
    handle: Handle,
}
impl Running {
    pub fn start(client: HostClient) -> Option<Self> {
        if client.is_guest() {
            return None;
        }
        let handle = client.host.wol_setup.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        *super::super::lock(&handle.0.sender) = Some(tx);
        let stop = client.ended().child_token();
        let token = stop.clone();
        let worker = handle.clone();
        let task = tokio::spawn(async move {
            let mut status = Status::default();
            match client.wol_enabled().await {
                Ok(enabled) => {
                    status.enabled = Some(enabled);
                    worker.0.enabled.store(enabled, Ordering::Release);
                    client.host.wol.change();
                }
                Err(e) => {
                    status.error = Some(format!("讀取遠端開機狀態失敗：{e}"));
                }
            }
            client.host.wol_setup_status(status.clone());
            loop {
                let action = tokio::select! {biased;_=token.cancelled()=>break,v=rx.recv()=>match v {Some(v)=>v,None=>break}};
                status.busy = true;
                status.error = None;
                status.message = "正在處理遠端開機設定…".into();
                client.host.wol_setup_status(status.clone());
                let result = perform(&client, action, &mut status, &token).await;
                let enabled = status.enabled == Some(true);
                if worker.0.enabled.swap(enabled, Ordering::AcqRel) != enabled {
                    client.host.wol.change();
                }
                status.busy = false;
                if let Err(e) = result {
                    status.error = Some(format!("{e:#}"));
                    status.message = "操作未完成，請檢查目前狀態".into();
                }
                client.host.wol_setup_status(status.clone());
                worker.0.busy.store(false, Ordering::Release);
            }
        });
        Some(Self { task, stop, handle })
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
        super::super::lock(&self.handle.0.sender).take();
        self.handle.0.busy.store(false, Ordering::Release);
        self.handle.0.enabled.store(false, Ordering::Release);
    }
}
async fn hardware(
    key: Option<AdapterKey>,
    configure: bool,
    token: CancellationToken,
) -> Result<Vec<Adapter>> {
    tokio::task::spawn_blocking(move || {
        if configure {
            network::setup::configure(key.as_ref().context("未選擇網路卡")?, &token)
        } else {
            network::setup::inspect(key.as_ref(), false, &token)
        }
    })
    .await
    .context("網路卡設定工作中斷")?
}
async fn inventory() -> Result<Vec<network::Interface>> {
    tokio::task::spawn_blocking(network::inventory).await?
}
fn active(client: &HostClient, stop: &CancellationToken) -> Result<()> {
    ensure!(
        !stop.is_cancelled() && client.is_active() && !client.is_guest(),
        "帳號已結束"
    );
    Ok(())
}
async fn perform(
    client: &HostClient,
    action: Action,
    status: &mut Status,
    stop: &CancellationToken,
) -> Result<()> {
    active(client, stop)?;
    match action {
        Action::Check => {
            // Independent results: a cloud error must not hide usable hardware diagnostics.
            let (hardware, cloud, network) = tokio::join!(
                hardware(None, false, stop.clone()),
                client.wol_enabled(),
                inventory()
            );
            active(client, stop)?;
            status.adapters = hardware?;
            status.default_index = network.ok().and_then(|rows| {
                rows.into_iter()
                    .find(|r| r.default_metric.is_some())
                    .map(|r| r.index)
            });
            #[cfg(windows)]
            {
                use crate::platform::windows::components;
                status.unattended =
                    components::status(components::Kind::HostService).is_ok_and(|s| s.ready);
            }
            status.checked = true;
            status.enabled = None;
            status.enabled = Some(cloud?);
            status.message = "檢查完成".into();
        }
        Action::Configure(key) => {
            ensure!(
                status.checked && status.adapters.iter().any(|a| a.key == key),
                "請先檢查並選擇網路卡"
            );
            let rows = hardware(Some(key.clone()), true, stop.clone()).await?;
            active(client, stop)?;
            let adapter = rows.into_iter().next().context("目標網路卡已移除")?;
            let partial = !adapter.errors.is_empty();
            status.adapters.retain(|a| a.key != key);
            status.adapters.push(adapter);
            status.message = if partial {
                "部分網路卡設定未完成。請查看各項結果"
            } else {
                "已設定並複查。部分驅動程式設定需下次重新啟動生效，未重新啟動網路卡"
            }
            .into();
        }
        Action::Enable {
            adapter: key,
            confirmed,
        } => {
            ensure!(confirmed, "請先確認網路卡與 BIOS 已設定");
            ensure!(client.host.remotely_controllable(), "請先允許遠端控制");
            ensure!(
                status.checked && status.adapters.iter().any(|a| a.key == key),
                "請先檢查並選擇網路卡"
            );
            // Revalidate physical identity and current network just before any cloud write.
            let rows = hardware(Some(key.clone()), false, stop.clone()).await?;
            let adapter = rows.into_iter().next().context("目標網路卡已移除")?;
            ensure!(adapter.connected, "選取的有線網路卡尚未連線");
            let info = inventory()
                .await?
                .into_iter()
                .find(|i| {
                    i.index == adapter.index
                        && i.mac
                            .iter()
                            .map(|v| format!("{v:02X}"))
                            .collect::<String>()
                            .eq_ignore_ascii_case(&key.mac)
                })
                .context("網路卡沒有可登記的IPv4網路")?;
            // Relay registration also uses the primary route; avoid two independent owners
            // repeatedly replacing a device's LAN identity with different adapters.
            ensure!(
                info.default_metric.is_some(),
                "請選擇目前預設網路的有線網路卡"
            );
            ensure!(
                inventory()
                    .await?
                    .first()
                    .is_some_and(|i| i.index == info.index),
                "預設網路已變化，請重新檢查"
            );
            active(client, stop)?;
            client
                .wol_info(info.registration())
                .await
                .context("網路登記失敗，未開啟遠端開機")?;
            active(client, stop)?;
            ensure!(client.host.remotely_controllable(), "允許遠端控制已關閉");
            status.enabled = None;
            let saved = client.set_wol_enabled(true).await;
            let readback = client.wol_enabled().await;
            status.enabled = readback.as_ref().ok().copied();
            saved.context("開啟請求未確認。不會自動重發，請重新檢查雲端狀態")?;
            ensure!(
                readback.context("伺服器已接受設定，但狀態回讀失敗。請重新檢查")?,
                "伺服器已接受設定，但回讀仍為關閉。未確認生效"
            );
            active(client, stop)?;
            // Only the validated portable account owner installs login startup,
            // after cloud confirmation. A rejected/stale GUI request has no side effects.
            if !crate::platform::host_service::resident::is_owner() {
                crate::platform::host_service::startup::set_image(true, &std::env::current_exe()?)
                    .context("雲端開機授權已開啟，但登入自動啟動設定失敗")?;
            }
            client.host.wol.refresh();
            status.message = "已開啟這台裝置遠端開機。硬體實際喚醒仍取決於網路卡和 BIOS".into();
        }
        Action::Disable => {
            status.enabled = None;
            let saved = client.set_wol_enabled(false).await;
            let readback = client.wol_enabled().await;
            status.enabled = readback.as_ref().ok().copied();
            saved.context("關閉請求未確認。不會自動重發，請重新檢查雲端狀態")?;
            ensure!(
                !readback.context("伺服器已接受設定，但狀態回讀失敗。請重新檢查")?,
                "伺服器已接受設定，但回讀仍為開啟。未確認生效"
            );
            client.host.wol.refresh();
            status.message = "已關閉這台裝置遠端開機。網路卡設定保持不變".into();
        }
    }
    Ok(())
}
