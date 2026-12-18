//! Host role of the authenticated online room; no second login or parallel room.
use super::*;
use crate::features::host::desktop;
use crate::features::host::input::wire::Motion;
use crate::features::host::peer::{MediaExtensions, Peer};
use prost::Message as _;
use std::sync::Arc;

fn stream_extensions(streamer: &Value, with_input: bool) -> (MediaExtensions, Option<Motion>) {
    let supports = |name: &str| streamer.get(name).and_then(Value::as_u64) == Some(1);
    let media = MediaExtensions {
        sparse_repeats: supports("openuuyc_sparse_repeats"),
        interleaved_fec: supports("openuuyc_interleaved_fec"),
        adaptive_playout: supports("openuuyc_adaptive_playout"),
        video_headroom: supports("openuuyc_video_headroom"),
        audio_red: supports("openuuyc_audio_red"),
    };
    let motion = if !with_input || !supports("openuuyc_input_sync") {
        None
    } else if !supports("openuuyc_compact_input") {
        Some(Motion::Original)
    } else if supports("openuuyc_positioned_press") {
        Some(Motion::PositionedPress)
    } else {
        Some(Motion::Compact)
    };
    (media, motion)
}

fn controller_encoding(
    mut settings: crate::features::host::EncodingSettings,
    streamer: &Value,
) -> crate::features::host::EncodingSettings {
    // Older OpenUUYC versions can advertise extensions without LAN media support.
    if [streamer, &streamer["device_capability"]]
        .into_iter()
        .filter_map(Value::as_object)
        .any(|fields| fields.keys().any(|key| key.starts_with("openuuyc_")))
    {
        settings.official_bitrate_mbps = None;
        settings.official_fps = None;
    }
    settings
}

pub(crate) enum Event {
    Change,
    Candidate(i32, RTCIceCandidateInit),
    Poll,
    Prepared(i32, Result<PreparedPeer>),
    Power(crate::features::host::power::Event),
}
pub(crate) struct PreparedPeer {
    preferred_codec: Option<i32>,
    peer: Peer,
    capabilities: Vec<crate::features::host::format::Capability>,
}
struct PendingPeer {
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<Result<PreparedPeer>>,
}
impl Drop for PendingPeer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
pub(crate) struct Session {
    channels: std::collections::BTreeMap<i32, Channel>,
    power: crate::features::host::power::Inbox,
    client: crate::session::host_client::HostClient,
    desired: tokio::sync::watch::Receiver<Option<crate::features::host::AccessRequest>>,
    authorization: Option<crate::features::host::Lease>,
    initialized: bool,
}

#[derive(Default)]
struct Channel {
    device_id: String,
    assistance: bool,
    preferred_codec: Option<i32>,
    active_displays: Option<Vec<crate::protocol::capability::DisplayCapability>>,
    peer: Option<Peer>,
    preparing: Option<PendingPeer>,
    early_soac: std::collections::VecDeque<Value>,
    client_id: String,
    ice_id: String,
    app_control_id: String,
    capabilities: Vec<crate::features::host::format::Capability>,
    active_encoder: Option<Vec<(usize, i32, (u32, u32), String)>>,
}
impl Session {
    pub(crate) fn new(client: crate::session::host_client::HostClient) -> Self {
        Self {
            channels: Default::default(),
            power: client.host.power.bind(),
            desired: client.host.subscribe(),
            client,
            authorization: None,
            initialized: false,
        }
    }
    pub(crate) async fn next(&mut self) -> Event {
        if !self.initialized {
            self.initialized = true;
            return Event::Change;
        }
        tokio::select! {
            event=self.power.next()=>Event::Power(event),
            _=self.desired.changed()=>Event::Change,
            event = std::future::poll_fn(|cx| {
                use std::{pin::Pin, task::Poll};
                for (&kind, channel) in &mut self.channels {
                    if let Some(p) = &mut channel.preparing
                        && let Poll::Ready(result) = Pin::new(&mut p.task).poll(cx)
                    {
                        return Poll::Ready(Event::Prepared(kind, result.context("被控準備工作中斷").and_then(|r| r)));
                    }
                    if let Some(peer) = &mut channel.peer
                        && let Poll::Ready(Some(candidate)) = peer.candidates.poll_recv(cx)
                    {
                        return Poll::Ready(Event::Candidate(kind, candidate));
                    }
                }
                Poll::Pending
            }) => event,
            _=tokio::time::sleep(Duration::from_millis(250))=>Event::Poll,
        }
    }
    pub(crate) async fn apply(&mut self, event: Event, signal: &mut SignalSession) -> Result<()> {
        match event {
            Event::Power(crate::features::host::power::Event::Prepare(request)) => {
                self.power.prepare(request, self.client.clone());
            }
            Event::Power(crate::features::host::power::Event::Ready(result)) => {
                let operation = async {
                    let request = result?;
                    anyhow::ensure!(request.valid() && self.client.is_active(), "電源請求已取消");
                    self.client.host.begin_power()?;
                    self.end_control(signal).await;
                    // Keep the room's access lease: Windows may cancel shutdown for
                    // unsaved applications, and the owner must still be reconnectable.
                    let client = self.client.clone();
                    let action = request.action();
                    let (completed, result) = tokio::sync::oneshot::channel();
                    // Thread-scoped privileges cannot leak into a reused runtime worker.
                    std::thread::Builder::new()
                        .name("host-power".into())
                        .spawn(move || {
                            let _ = completed.send(request.execute(&client));
                        })
                        .context("無法啟動電源執行緒")?;
                    result.await.context("電源執行工作中斷")??;
                    tracing::info!(?action, "Windows accepted remote power request");
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(error) = &operation {
                    tracing::warn!(%error,"host power request was not completed");
                }
                self.client
                    .host
                    .power_result(operation.map_err(|e| e.to_string()));
            }
            Event::Prepared(kind, result) => {
                let channel = self.channels.get_mut(&kind).context("被控連線已結束")?;
                if let Some(mut pending) = channel.preparing.take() {
                    pending.cancel = tokio_util::sync::CancellationToken::new();
                }
                match result {
                    Ok(prepared)
                        if self.client.is_active()
                            && self.client.host.requested()
                            && !prepared.peer.access_revoked() =>
                    {
                        channel.capabilities = prepared.capabilities;
                        channel.preferred_codec = prepared.preferred_codec;
                        channel.peer = Some(prepared.peer);
                        channel.active_displays = None;
                        channel.active_encoder = None;
                        channel.send_capability(signal).await?;
                        while let Some(data) = channel.early_soac.pop_front() {
                            channel.soac(&data, signal).await?;
                        }
                    }
                    Ok(prepared) => {
                        self.channels.remove(&kind);
                        prepared.peer.close().await;
                    }
                    Err(error) => {
                        self.channels.remove(&kind);
                        tracing::warn!(kind, error=%format!("{error:#}"),"host connection preparation failed");
                        if self.channels.is_empty() {
                            Self::notify_termination(signal).await;
                            if let Some(lease) = &self.authorization {
                                lease.fail(format!("無法建立被控連線：{error:#}"));
                            }
                        }
                    }
                }
            }
            Event::Change => {
                let started = std::time::Instant::now();
                let request = self.desired.borrow_and_update().clone();
                self.authorization = None;
                self.end_control(signal).await;
                if let Some(request) = request {
                    let lease = self.client.host.lease(&request);
                    if !lease.permitted() {
                        return Ok(());
                    }
                    lease.update(false, false, "正在啟用被控…");
                    match self.client.set_controllable(true).await {
                        Ok(()) if lease.permitted() && self.client.is_active() => {
                            lease.update(true, false, "等待連線");
                            self.authorization = Some(lease);
                            tracing::info!(
                                elapsed_ms = started.elapsed().as_millis(),
                                "host access enabled"
                            );
                        }
                        Ok(()) => {
                            let _ = self.client.set_controllable(false).await;
                        }
                        Err(error) => {
                            let _ = self.client.set_controllable(false).await;
                            lease.update(false, false, "被控服務暫時不可用");
                            lease.fail(format!("無法啟用被控：{error:#}"));
                        }
                    }
                } else {
                    self.client.host.update(false, false, "已禁止被控");
                    if let Err(error) = self.client.set_controllable(false).await {
                        if !self.client.host.requested() {
                            self.client.host.update(
                                false,
                                false,
                                format!("已禁止被控，上線狀態更新失敗：{error:#}"),
                            );
                        }
                    }
                    tracing::info!(
                        elapsed_ms = started.elapsed().as_millis(),
                        "host access disabled"
                    );
                }
            }
            Event::Candidate(kind, candidate) => {
                let Some(channel) = self.channels.get(&kind) else { return Ok(()) };
                let Some(peer) = channel.peer.as_ref() else {
                    return Ok(());
                };
                let Some(candidate) = peer.local_candidate(candidate).await else {
                    return Ok(());
                };
                let payload = serde_json::json!({"client_id":channel.client_id,"data":{
                    "app_control_id":channel.app_control_id,"ice_id":channel.ice_id,"ice_network_type":0,"type":"candidate","candidate":candidate}});
                signal
                    .send_text(encode_event("soac", &[payload], None)?)
                    .await?;
            }
            Event::Poll => {
                if !self.client.host.requested() || self.channels.values().any(|c| {
                    c.peer.as_ref().is_some_and(Peer::access_revoked)
                }) {
                    self.end_control(signal).await;
                    return Ok(());
                }
                let mut ended = Vec::new();
                for (&kind, channel) in &mut self.channels {
                    if channel.peer.as_ref().is_some_and(Peer::ended) {
                        ended.push(kind);
                        continue;
                    }
                    if let Some(capabilities) = channel
                        .peer
                        .as_ref()
                        .and_then(Peer::take_prepared_capabilities)
                    {
                        channel.capabilities = capabilities;
                        channel.send_capability(signal).await?;
                    }
                    if let Some(attempt) = channel.peer.as_ref().and_then(Peer::network_change) {
                        let payload = serde_json::json!({"client_id":channel.client_id,"data":{"type":"switch_network_notify","switch_network_notify":{
                            "transport_type":1,"ice_id":channel.ice_id,"attempt_switch_type":attempt}}});
                        signal
                            .send_text(encode_event("forward_setting", &[payload], None)?)
                            .await?;
                    }
                    if kind == 1 && channel.peer.is_some() {
                        let status = self.client.host.status();
                        let metadata: Vec<_> = status
                            .streams
                            .iter()
                            .filter(|(_, s)| s.video.is_some())
                            .filter_map(|(&index, s)| {
                                s.encoder.map(|(implementation, maximum)| {
                                    (
                                        index,
                                        implementation,
                                        maximum,
                                        s.capture.clone().unwrap_or_else(|| "DXGI".into()),
                                    )
                                })
                            })
                            .collect();
                        if metadata.is_empty() {
                            channel.active_encoder = None;
                        } else if channel.active_encoder.as_ref() != Some(&metadata) {
                            use crate::features::host::format::Backend;
                            let infos: Vec<_> = metadata.iter().map(|(index,implementation,_,capture)| {
                                let encoder = Backend::from_implementation(*implementation).name();
                                serde_json::json!({"video_track_index":index,"capture_impl":capture,"encoder_impl":encoder})
                            }).collect();
                            let first = &infos[0];
                            let payload = serde_json::json!({"client_id":channel.client_id,"data":{"type":"sender_para_info","sender_para_info":{
                                "ice_id":channel.ice_id,"video_track_index":first["video_track_index"],"capture_impl":first["capture_impl"],"encoder_impl":first["encoder_impl"],"sender_media_infos":infos}}});
                            signal
                                .send_text(encode_event("forward_setting", &[payload], None)?)
                                .await?;
                            tracing::info!(tracks = metadata.len(), "host sender media info published");
                            channel.active_encoder = Some(metadata);
                        }
                        if channel
                            .peer
                            .as_ref()
                            .is_some_and(|peer| channel.active_displays.as_ref() != Some(&peer.displays()))
                        {
                            channel.send_capability(signal).await?;
                        }
                    }
                }
                for kind in ended {
                    if kind == 1 && self.client.host.status().error.is_some() {
                        self.client.host.invalidate_media().await;
                    }
                    self.close_channel(kind).await;
                }
            }
        }
        Ok(())
    }
    pub(crate) async fn event(
        &mut self,
        event: &str,
        args: &[Value],
        binary: &[Vec<u8>],
        signal: &mut SignalSession,
    ) -> Result<()> {
        if !self.client.is_active() {
            return Ok(());
        }
        if !self.client.host.requested() {
            if event == "be-controlled" {
                // A controller can still submit a request while the cloud
                // device list is stale (the official CLI can do this too).
                // Clear only our disabled host room; do not construct a peer.
                Self::notify_termination(signal).await;
                self.close_channels().await;
                tracing::info!("host incoming connection refused by local access policy");
            }
            return Ok(());
        }
        match event {
            "be-controlled" => {
                let authorization = self.authorization.clone().context("遠端存取尚未準備好")?;
                anyhow::ensure!(authorization.permitted(), "這次被控授權已失效");
                tracing::info!("host received authenticated be-controlled event");
                let encoding_settings = self.client.host.encoding_settings();
                let value = args.first().context("缺少被控工作階段參數")?;
                let required = |key: &str| {
                    value
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty() && v.len() <= 256)
                        .map(str::to_owned)
                        .context("被控工作階段識別碼遺失或無效")
                };
                let client_id = required("client_id")?;
                let ice_id = required("ice_id")?;
                let app_control_id = required("app_control_id")?;
                let index = value
                    .get("app_data")
                    .filter(|v| v.get("_placeholder").and_then(Value::as_bool) == Some(true))
                    .and_then(|v| v.get("num"))
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .context("缺少ConnectOptions二進位引用")?;
                let options = crate::features::stream_control::publisher::ConnectOptions::decode(
                    binary
                        .get(index)
                        .context("缺少ConnectOptions二進位內容")?
                        .as_slice(),
                )?;
                let file_only = options.kind == 5;
                let ports_only = options.kind == 9;
                // UU's `CT_TERMINAL`: a shell on this machine, with no video or
                // audio of its own. The Android client opens it as kind 8.
                let terminal_only = options.kind == 8;
                let data_only = file_only || ports_only || terminal_only;
                let default_streamer = serde_json::json!({});
                let streamer = value
                    .get("streamer_data")
                    .or_else(|| data_only.then_some(&default_streamer))
                    .context("缺少主控能力參數")?;
                let streamer = if let Some(text) = streamer.as_str() {
                    serde_json::from_str::<Value>(text)?
                } else {
                    streamer.clone()
                };
                let remote: crate::protocol::capability::DeviceCapability = serde_json::from_value(
                    streamer
                        .get("device_capability")
                        .cloned()
                        .or_else(|| data_only.then(|| serde_json::json!({})))
                        .context("缺少主控解碼能力")?,
                )?;
                let encoding_settings = controller_encoding(encoding_settings, &streamer);
                let public_bitrate_limit_mbps = streamer
                    .get("openuuyc_public_bitrate_limit_mbps")
                    .and_then(Value::as_u64)
                    .and_then(|limit| u32::try_from(limit).ok())
                    .filter(|limit| (1..=crate::features::stream_control::MAX_CUSTOM_BITRATE_MBPS).contains(limit));
                // OpenUUYC extension; the ordinary UU connection type stays desktop.
                let audio_control = streamer
                    .get("openuuyc_audio_control")
                    .and_then(Value::as_u64)
                    == Some(1);
                let diagnostics_extension =
                    streamer.get("openuuyc_diagnostics").and_then(Value::as_u64) == Some(1);
                let display_geometry = streamer
                    .get("openuuyc_display_geometry")
                    .and_then(Value::as_u64)
                    == Some(1);
                let drag_extension =
                    streamer.get("openuuyc_drag_drop").and_then(Value::as_u64) == Some(1);
                let audio_only = streamer
                    .get("openuuyc_audio_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (media_extensions, motion) =
                    stream_extensions(&streamer, !data_only && !audio_only);
                tracing::info!(client_type=options.client_type,kind=options.kind,connect_type=options.connect_type,
                    decoders=?options.decoders,formats=?remote.video_codec_capability,
                    "host incoming media capabilities");
                anyhow::ensure!(
                    matches!(options.kind, 1 | 5 | 8 | 9)
                        && matches!(options.connect_type, 1 | 2)
                        && (!data_only || options.connect_type == 1),
                    "不支援的被控連線類型"
                );
                anyhow::ensure!(
                    data_only
                        || (!remote.video_codec_capability.is_empty()
                            && !options.decoders.is_empty()),
                    "主控解碼能力為空"
                );
                let servers: Vec<ControlIceServer> = serde_json::from_value(
                    value
                        .get("iceServers")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([])),
                )?;
                let servers = servers
                    .into_iter()
                    .map(|s| webrtc::ice_transport::ice_server::RTCIceServer {
                        urls: vec![s.urls],
                        username: s.username,
                        credential: s.credential,
                        ..Default::default()
                    })
                    .collect();
                anyhow::ensure!(
                    !self.client.is_guest() || options.connect_type == 2,
                    "訪客身分僅接受遠端協助"
                );
                let authorization = if options.connect_type == 2 {
                    authorization.for_assistance()?
                } else {
                    // 同账号远程控制先过一遍按设备的许可，协助走自己的授权码。
                    match authorization.admit(&options.device_id) {
                        Ok(admitted) => admitted,
                        Err(error) => {
                            // 不说一声的话，对端只会一路等到自己超时。
                            tracing::info!(
                                %error,
                                "host incoming connection refused by device policy"
                            );
                            if self.channels.is_empty() {
                                Self::notify_termination(signal).await;
                            }
                            return Ok(());
                        }
                    }
                };
                anyhow::ensure!(
                    !file_only || authorization.file_access(),
                    "本機未允許檔案傳輸"
                );
                anyhow::ensure!(
                    !ports_only || authorization.port_policy().0,
                    "本機未允許連接埠轉送"
                );
                // 这台机器不能提供终端时先用自己的原因拒绝，再考虑授权。
                if let Some(reason) =
                    crate::features::host::terminal::unavailable().filter(|_| terminal_only)
                {
                    anyhow::bail!(reason);
                }
                anyhow::ensure!(
                    !terminal_only || authorization.terminal_allowed(),
                    "本機未允許終端機"
                );
                // 仅同一信令客户端、同一主控设备的普通连接可以并存。协助始终独占。
                let kind = options.kind;
                if self.channels.values().any(|c| {
                    c.assistance || authorization.is_assistance() || c.client_id != client_id
                        || c.device_id != options.device_id
                }) {
                    self.close_channels().await;
                } else {
                    self.close_channel(kind).await;
                }
                let owner = authorization.peer_lease(&options.device_id, &client_id, kind)?;
                let device_id = options.device_id.clone();
                let cancel = tokio_util::sync::CancellationToken::new();
                let lease = owner.with_cancellation(cancel.clone());
                let update_resume = (!audio_only && !data_only)
                    .then(|| {
                        crate::features::host::update_resume::Context::new(
                            lease.display_scope(),
                            &options,
                        )
                    })
                    .flatten();
                let displays = crate::features::host::displays::Session::new(
                    lease.clone(),
                    &options.device_id,
                )?;
                let task_cancel = cancel.clone();
                let relay = value
                    .get("force_relay")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let network = crate::features::host::network::Policy::from_signal(value);
                let configuration_client = self.client.clone();
                let bulk = signal.bulk.clone();
                let task = tokio::spawn(async move {
                    let preparation_started = std::time::Instant::now();
                    let result = async {
                        let mut display_ms = 0;
                        let mut media_ms = 0;
                        let controller_lan_media = remote.openuuyc_lan_media;
                        let (screen, config, negotiated, capabilities, deferred) = if audio_only
                            || data_only
                        {
                            (
                                None,
                                crate::features::host::VideoConfig {
                                    capturing: false,
                                    sending: false,
                                    ..Default::default()
                                },
                                Arc::new(crate::features::host::format::Negotiated::deferred()),
                                Vec::new(),
                                Some(crate::features::host::peer::screens::Deferred {
                                    options: {
                                        let mut media = options.clone();
                                        media.kind = 1;
                                        media
                                    },
                                    remote,
                                    encoding: encoding_settings,
                                }),
                            )
                        } else {
                            let screen = displays.prepare(options.clone()).await?;
                            display_ms = preparation_started.elapsed().as_millis();
                            let media_started = std::time::Instant::now();
                            let media = lease.prepare_media(screen.clone(), encoding_settings.gpu_compatibility).await?;
                            media_ms = media_started.elapsed().as_millis();
                            anyhow::ensure!(lease.requested(), "這次被控授權已失效");
                            let capabilities = encoding_settings.select(&media.codecs)?;
                            let restored = if let Some(context) = update_resume.clone() {
                                let original = options.clone();
                                match tokio::task::spawn_blocking(move || context.take(&original)).await? {
                                    Ok(value) => value,
                                    Err(error) => {
                                        tracing::warn!(%error, "update media handoff unavailable");
                                        None
                                    }
                                }
                            } else { None };
                            let prepared = if let Some(restored) = restored {
                                match desktop::Prepared::new(&restored, screen.clone(), &capabilities, &remote, encoding_settings) {
                                    Ok(prepared) => prepared,
                                    Err(error) => {
                                        tracing::warn!(%error, "update media intent no longer supported by current capabilities");
                                        desktop::Prepared::new(&options, screen, &capabilities, &remote, encoding_settings)?
                                    }
                                }
                            } else {
                                desktop::Prepared::new(&options, screen, &capabilities, &remote, encoding_settings)?
                            };
                            (
                                Some(prepared.screen),
                                prepared.config,
                                prepared.negotiated,
                                capabilities,
                                None,
                            )
                        };
                        let peer_started = std::time::Instant::now();
                        let mut peer = Peer::new(
                            screen,
                            owner,
                            task_cancel,
                            displays.clone(),
                            servers,
                            relay,
                            config,
                            options.control_screen_reports(),
                            negotiated,
                            network,
                            crate::features::host::input::wire::Policy::from_client_type(
                                options.client_type,
                            ),
                            deferred,
                            audio_control,
                            display_geometry,
                            diagnostics_extension,
                            drag_extension,
                            media_extensions,
                            motion,
                            bulk,
                            configuration_client.controlling_features(),
                            crate::protocol::peer_platform::PeerPlatform::from_connect_client_type(
                                options.client_type,
                            ),
                            options.clipboard_level(),
                            options.file_capabilities(),
                            data_only,
                            terminal_only,
                            update_resume,
                            crate::protocol::entitlements::Schedule::parse(&options.entitlement_data)
                                .and_then(|data|crate::protocol::entitlements::Snapshot::new(data,options.current_server_time))
                                .ok(),
                            controller_lan_media,
                            public_bitrate_limit_mbps,
                        )
                        .await?;
                        tracing::info!(display_ms, media_ms,
                            peer_ms=peer_started.elapsed().as_millis(),
                            total_ms=preparation_started.elapsed().as_millis(),
                            "host connection preparation completed");
                        peer.load_input_configuration(configuration_client);
                        Ok(PreparedPeer { peer, capabilities, preferred_codec: encoding_settings.preferred_codec.preferred() })
                    }
                    .await;
                    if result.is_err() {
                        if let Err(error) = displays.close().await {
                            tracing::error!(%error, "initial display preparation rollback failed");
                        }
                    }
                    result
                });
                self.channels.insert(kind, Channel {
                    device_id,
                    assistance: authorization.is_assistance(),
                    client_id,
                    ice_id,
                    app_control_id,
                    preparing: Some(PendingPeer { cancel, task }),
                    ..Default::default()
                });
                authorization.update(true, false, "正在準備被控連線…");
            }
            "soac" | "left" | "released" => {
                let value = args.first().context("缺少被控信令參數")?;
                let data = if event == "soac" { value.get("data").context("缺少SOAC data")? } else { value };
                let Some((&kind, channel)) = self.channels.iter_mut().find(|(_, c)| c.matches(value, data)) else {
                    return Ok(());
                };
                if event != "soac" {
                    tracing::info!(event, kind, "host matching signaling release received");
                    self.close_channel(kind).await;
                } else if channel.preparing.is_some() {
                    let bytes: usize = channel.early_soac.iter().map(|v| v.to_string().len()).sum();
                    anyhow::ensure!(
                        channel.early_soac.len() < 256
                            && bytes + data.to_string().len() <= 8 * 1024 * 1024,
                        "提前協商資料過多"
                    );
                    channel.early_soac.push_back(data.clone());
                } else {
                    channel.soac(data, signal).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    async fn close_channel(&mut self, kind: i32) {
        if let Some(channel) = self.channels.remove(&kind) {
            channel.close().await;
        }
    }
    async fn close_channels(&mut self) {
        for channel in std::mem::take(&mut self.channels).into_values() {
            channel.close().await;
        }
    }
    pub(crate) async fn signaling_restored(&mut self, signal: &mut SignalSession) -> Result<()> {
        if self.authorization.as_ref().is_some_and(|lease| lease.permitted()) {
            for channel in self.channels.values_mut() {
                if channel.peer.as_ref().is_some_and(|peer| !peer.ended()) {
                    channel.active_encoder = None;
                    channel.send_capability(signal).await?;
                }
            }
        }
        Ok(())
    }
    async fn end_control(&mut self, signal: &mut SignalSession) {
        if !self.channels.is_empty() {
            Self::notify_termination(signal).await;
            self.close_channels().await;
        }
    }
    async fn notify_termination(signal: &mut SignalSession) {
        // S 2F97E0 -> 313FC0 -> ControlledInterface[13], T AFCAB0 ->
        // AFC830: clear_out (no arguments) precedes local peer destruction.
        // This only clears viewers of our own controlled-device room.
        let submitted = async {
            let packet = encode_event("clear_out", &[], None)?;
            signal
                .transport
                .send_connected(vec![Message::Text(packet.into())])
                .await
        }
        .await;
        match submitted {
            Ok(()) => tracing::info!("host active control termination submitted"),
            Err(error) => {
                tracing::warn!(%error, "host termination notice unavailable; stopping locally without replay")
            }
        }
    }

    pub(crate) async fn close(mut self) {
        self.close_channels().await;
        self.client.host.room_closed();
    }
}

impl Channel {
    fn matches(&self, value: &Value, data: &Value) -> bool {
        !self.ice_id.is_empty()
            && data.get("ice_id").and_then(Value::as_str) == Some(self.ice_id.as_str())
            && value
                .get("client_id")
                .and_then(Value::as_str)
                .is_none_or(|id| id == self.client_id)
            && data
                .get("app_control_id")
                .and_then(Value::as_str)
                .is_none_or(|id| id == self.app_control_id)
    }
    async fn soac(&self, data: &Value, signal: &mut SignalSession) -> Result<()> {
        let peer = self.peer.as_ref().context("沒有活動被控工作階段")?;
        match data.get("type").and_then(Value::as_str) {
            Some("offer" | "restart_ice") => {
                let sdp = data
                    .get("sdp")
                    .and_then(Value::as_str)
                    .context("缺少offer SDP")?;
                let restart = data.get("type").and_then(Value::as_str) == Some("restart_ice");
                let network_type = data
                    .get("ice_network_type")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(0);
                let answer = peer.answer(sdp.to_owned(), restart, network_type).await?;
                let attachment = gzip_sdp(&answer)?;
                let payload = serde_json::json!({"client_id":self.client_id,"data":{"app_control_id":self.app_control_id,
                            "ice_id":self.ice_id,"type":if restart {"restart_ice"} else {"answer"},"ice_network_type":network_type,
                            "sdp":"","gzip_sdp":{"_placeholder":true,"num":0}}});
                signal.send_binary_packet(
                    encode_binary_event("soac", &[payload], None, 1)?,
                    attachment,
                )?;
            }
            Some("candidate") => {
                peer.add_candidate(serde_json::from_value(
                    data.get("candidate").cloned().context("缺少candidate")?,
                )?)
                .await?
            }
            _ => {}
        }
        Ok(())
    }
    async fn close(mut self) {
        if let Some(mut pending) = self.preparing.take() {
            pending.cancel.cancel();
            if let Ok(Ok(prepared)) = (&mut pending.task).await {
                prepared.peer.close().await;
            }
        }
        if let Some(peer) = self.peer.take() {
            peer.close().await;
        }
    }
    async fn send_capability(&mut self, signal: &mut SignalSession) -> Result<()> {
        let capability = crate::protocol::capability::DeviceCapability {
            preferred_codec: self.preferred_codec,
            openuuyc_sdr_10bit: true,
            openuuyc_av1_visible_size: true,
            openuuyc_lan_media: true,
            ice_id: self.ice_id.clone(),
            display_info: self.peer.as_ref().context("缺少被控工作階段")?.displays(),
            video_codec_capability: self.capabilities.iter().map(|c| c.wire()).collect(),
        };
        let displays = capability.display_info.clone();
        let payload = serde_json::json!({"client_id":self.client_id,"data":{"type":"device_capability","device_capability":capability}});
        signal
            .send_text(encode_event("forward_setting", &[payload], None)?)
            .await?;
        self.active_displays = Some(displays);
        Ok(())
    }
}

#[test]
fn stream_extensions_do_not_upgrade_legacy_or_audio_only_input() {
    let (media, motion) = stream_extensions(&Value::Null, true);
    assert!(!media.adaptive_playout && motion.is_none());
    let mut offer = serde_json::json!({"openuuyc_input_sync": 1});
    let (media, motion) = stream_extensions(&offer, true);
    assert!(!media.adaptive_playout && motion == Some(Motion::Original));
    offer["openuuyc_compact_input"] = serde_json::json!(1);
    offer["openuuyc_adaptive_playout"] = serde_json::json!(1);
    let (media, motion) = stream_extensions(&offer, true);
    assert!(media.adaptive_playout && motion == Some(Motion::Compact));
    assert!(!media.video_headroom && !media.audio_red);
    offer["openuuyc_audio_red"] = serde_json::json!(1);
    assert!(stream_extensions(&offer, false).0.audio_red);
    offer["openuuyc_positioned_press"] = serde_json::json!(1);
    assert_eq!(
        stream_extensions(&offer, true).1,
        Some(Motion::PositionedPress)
    );
    offer["openuuyc_compact_input"] = Value::Null;
    assert_eq!(stream_extensions(&offer, true).1, Some(Motion::Original));
    offer["openuuyc_video_headroom"] = serde_json::json!(1);
    assert!(stream_extensions(&offer, true).0.video_headroom);
    assert!(stream_extensions(&offer, false).1.is_none());
    offer["openuuyc_input_sync"] = Value::Null;
    assert!(stream_extensions(&offer, true).1.is_none());
}

#[test]
fn official_media_overrides_exclude_openuuyc_controllers() {
    let settings = crate::features::host::EncodingSettings {
        official_bitrate_mbps: Some(50),
        official_fps: Some(crate::features::host::FrameRateOverride::Fixed(120)),
        ..Default::default()
    };
    let official = serde_json::json!({"device_capability": {"video_codec_capability": []}});
    assert_eq!(controller_encoding(settings, &official), settings);
    for peer in [
        serde_json::json!({"device_capability": {"openuuyc_lan_media": true}}),
        serde_json::json!({"openuuyc_audio_control": 1}),
        serde_json::json!({"openuuyc_public_bitrate_limit_mbps": 4}),
    ] {
        let effective = controller_encoding(settings, &peer);
        assert_eq!(effective.official_bitrate_mbps, None);
        assert_eq!(effective.official_fps, None);
    }
}

#[test]
fn release_and_soac_only_match_the_addressed_peer() {
    let channel = Channel {
        client_id: "controller".into(),
        app_control_id: "app".into(),
        ice_id: "desktop".into(),
        ..Default::default()
    };
    let payload = serde_json::json!({"ice_id":"desktop", "app_control_id":"app"});
    assert!(channel.matches(&payload, &payload));
    assert!(!channel.matches(&payload, &serde_json::json!({"ice_id":"terminal"})));
    assert!(!channel.matches(&serde_json::json!({"client_id":"other"}), &payload));
    assert!(!channel.matches(&payload, &serde_json::json!({"ice_id":"desktop", "app_control_id":"other"})));
    assert!(!channel.matches(&payload, &Value::Null));
}
