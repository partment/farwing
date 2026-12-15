use super::*;
use crate::account::api::Entitlements;
use crate::protocol::entitlements::Snapshot;
use std::time::Duration;
use tokio::sync::{oneshot, watch};

impl StreamControlHandle {
    pub(crate) fn bind_entitlements(&self, updates: watch::Receiver<Option<Arc<Entitlements>>>) {
        self.network.bind_entitlements(updates.clone());
        lock(&self.shared).entitlements = Some(updates);
    }
    /// `udp_lan` 决定局域网媒体设置；`direct` 是线路两端都不经过 UU 的中继服务器。
    pub(crate) fn set_media_route(&self, udp_lan: bool, direct: bool) {
        let mut state = lock(&self.shared);
        let was_local = local_media_settings(&state);
        state.udp_lan_route = udp_lan;
        state.direct_route = direct;
        self.update_media_entitlements(&mut state, was_local);
    }

    pub(super) fn update_media_entitlements(&self, state: &mut StreamControlState, was_local: bool) {
        let local = local_media_settings(state);
        if local == was_local {
            return;
        }
        tracing::info!(enabled = local, "OpenUUYC LAN media settings changed");
        match apply_media_limits(state) {
            Ok(changed) if changed || state.route_capture_sync.is_some() => {
                state.initial_capture_sync_sent = false;
                state.route_capture_sync = Some(RouteCaptureSync::new());
                self.maybe_send_initial_capture_sync(state);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "could not apply current media limits");
                state.last_error = Some(error.to_string());
            }
        }
    }
    pub(crate) fn require_entitlement(&self, feature: &str, label: &str) -> Result<()> {
        require(&lock(&self.shared), feature, None, label)
    }

    pub(crate) async fn synchronize_entitlements(&self) {
        let Some(mut updates) = lock(&self.shared).entitlements.clone() else {
            return;
        };
        let mut connection = self.entitlement_connection.subscribe();
        'updates: loop {
            let ready = {
                let state = lock(&self.shared);
                connection.borrow_and_update();
                state.pb_connected && state.text_channel_open
            };
            if !ready {
                tokio::select! {
                    changed=updates.changed()=>if changed.is_err(){return},
                    changed=connection.changed()=>if changed.is_err(){return},
                }
                continue;
            }
            let table = updates.borrow_and_update().clone();
            {
                let snapshot = match &table {
                    Some(table) => table.snapshot.clone(),
                    None => {
                        Snapshot::new(crate::protocol::entitlements::Schedule::builtin_free(), 0)
                            .expect("static rights")
                    }
                };
                for attempt in 0..4 {
                    let result = tokio::select! {
                        result=self.send_entitlements(&snapshot)=>result,
                        changed=updates.changed()=>{
                            if changed.is_err(){return}
                            continue 'updates;
                        }
                        changed=connection.changed()=>{if changed.is_err(){return}continue 'updates;}
                    };
                    match result {
                        Ok(()) => break,
                        Err(error) => {
                            tracing::warn!(%error,attempt,"entitlement synchronization failed")
                        }
                    }
                    if attempt < 3 {
                        tokio::select! {
                            _=tokio::time::sleep(Duration::from_secs([1,2,4][attempt]))=>{},
                            changed=updates.changed()=>{if changed.is_err(){return}continue 'updates},
                        }
                    }
                }
            }
            if updates.has_changed().unwrap_or(false) {
                continue;
            }
            if connection.has_changed().unwrap_or(false) {
                continue;
            }
            tokio::select! {
                changed=updates.changed()=>if changed.is_err(){return},
                changed=connection.changed()=>if changed.is_err(){return},
            }
        }
    }

    async fn send_entitlements(&self, snapshot: &Snapshot) -> Result<()> {
        let (sequence, response) = {
            let mut state = lock(&self.shared);
            anyhow::ensure!(
                state.pb_connected && state.text_channel_open,
                "會員權益同步通道尚未準備好"
            );
            if state.features.as_ref().is_some_and(|p| {
                !p.supports(crate::account::feature_ability::Feature::EntitlementSync)
            }) {
                return Ok(());
            }
            let sequence = state.next_sequence;
            state.next_sequence = state.next_sequence.wrapping_add(1);
            let (data, time) = snapshot.wire()?;
            let (tx, rx) = oneshot::channel();
            let request = wire::PbRpcRequest {
                request_header: Some(wire::PbRequestHeader {
                    request_id: sequence,
                }),
                payload: Some(wire::PbRpcRequestPayload::UserEntitlementSync(
                    wire::PbEntitlementSync {
                        entitlement_data: data,
                        current_server_time: time,
                    },
                )),
            };
            self.outgoing
                .send(OutgoingControlMessage {
                    annotation_generation: None,
                    sequence,
                    payload: wire::encode_envelope(
                        sequence,
                        wire::PbPayload::RpcRequest(request.encode_to_vec()),
                    ),
                    protocol: protocol(&state),
                    completion: None,
                })
                .map_err(|_| anyhow!("連線已關閉"))?;
            state.entitlement_sync = Some((sequence, tx));
            tracing::info!(
                request_id = sequence,
                features = snapshot.schedule.features.len(),
                "entitlement synchronization sent"
            );
            (sequence, rx)
        };
        let response = response.await;
        {
            let mut state = lock(&self.shared);
            if state
                .entitlement_sync
                .as_ref()
                .is_some_and(|(id, _)| *id == sequence)
            {
                state.entitlement_sync = None;
            }
        }
        let code = response.map_err(|_| anyhow!("會員權益同步已取消"))?;
        anyhow::ensure!(code == 0, "遠端拒絕會員權益同步（{code}）");
        tracing::info!(
            request_id = sequence,
            "entitlement synchronization acknowledged"
        );
        Ok(())
    }
}

pub(super) fn apply_media_limits(state: &mut StreamControlState) -> Result<bool> {
    let retained = state.entitlement_preferences.unwrap_or(state.confirmed_preferences);
    let requested = state
        .pending_capture_preferences
        .iter()
        .rev()
        .find(|pending| pending.explicit_settings)
        .map_or(retained, |pending| pending.preferences);
    let effective = media_settings(state, requested)?;
    if effective.saved() != requested.saved() {
        state.entitlement_preferences = Some(retained);
    }
    if effective.settings == state.settings
        && effective.auto_frame_quality == state.baseline.auto_frame_quality
    {
        return Ok(false);
    }
    super::settings::set_requested_settings(state, effective.settings)?;
    state.baseline.auto_frame_quality = effective.auto_frame_quality;
    Ok(true)
}

pub(super) fn local_media_settings(state: &StreamControlState) -> bool {
    state.udp_lan_route && state.capability.as_ref().is_some_and(|cap| cap.peer_lan_media)
}

pub(super) fn custom_bitrate_limit(state: &StreamControlState) -> u32 {
    if local_media_settings(state) {
        MAX_CUSTOM_BITRATE_MBPS
    } else {
        state.custom_bitrate_limit
    }
}

// Reflect the current account ceiling in the editor without changing the
// saved preference or the independent checks on both ends of a connection.
pub(super) fn custom_bitrate_menu_limit(state: &StreamControlState) -> u32 {
    if local_media_settings(state) {
        return MAX_CUSTOM_BITRATE_MBPS;
    }
    let limit = state.custom_bitrate_limit;
    let Some(table) = media_entitlements(state) else {
        return limit;
    };
    let feature = "screen_custom_bitrate";
    if table.allows(
        feature,
        Some(serde_json::json!(u64::from(limit) * 1_000_000)),
    ) {
        return limit;
    }
    match table
        .snapshot
        .current(feature)
        .map(|p| &p.limit["max_bitrate"])
    {
        Some(serde_json::Value::Number(n)) => {
            (n.as_u64().unwrap_or_default() / 1_000_000).min(u64::from(limit)) as u32
        }
        Some(serde_json::Value::Bool(false)) => 0,
        _ => limit,
    }
}
fn media_entitlements(state: &StreamControlState) -> Option<Arc<Entitlements>> {
    state
        .entitlements
        .as_ref()
        .and_then(|r| r.borrow().clone())
        .or_else(|| {
            state.capability.as_ref().filter(|cap| cap.peer_lan_media)?;
            static FREE: std::sync::LazyLock<Arc<Entitlements>> = std::sync::LazyLock::new(|| {
                Arc::new(Entitlements {
                    version: 0,
                    expired_at: i64::MAX,
                    checkpoint_at: Some(0),
                    snapshot: Snapshot::builtin_free().clone(),
                })
            });
            Some(Arc::clone(&FREE))
        })
}

pub(super) fn media_settings(
    state: &StreamControlState,
    requested: StreamControlPreferences,
) -> Result<StreamControlPreferences> {
    if local_media_settings(state) {
        return Ok(requested);
    }
    let mut effective = requested;
    if let Some(table) = media_entitlements(state) {
        let mut profile = crate::media::ConnectionMediaOptions {
            frame_rate: requested.settings.frame_rate,
            ..Default::default()
        }
        .resolve(state.local_display)?;
        let mut preferences = Some(requested);
        constrain_initial(&table, &mut profile, &mut preferences)?;
        effective = preferences.expect("media preferences");
        if state.capability.as_ref().is_some_and(|cap| cap.peer_lan_media) {
            effective.auto_frame_quality = effective
                .auto_frame_quality
                .min(table.snapshot.quality_limit());
        }
    }
    if effective.settings.quality == StreamQuality::Custom {
        effective.settings.custom_bitrate_mbps = effective
            .settings
            .custom_bitrate_mbps
            .min(custom_bitrate_limit(state));
    }
    Ok(effective)
}

pub(super) fn require(
    state: &StreamControlState,
    feature: &str,
    value: Option<serde_json::Value>,
    label: &str,
) -> Result<()> {
    // OpenUUYC 被控端自己实现这些显示功能。画面不经 UU 中继时不占用官方资源，
    // 就不按会员权益限制；官方被控端会自己检查权益，所以只对 OpenUUYC 放行。
    if matches!(feature, "screen_super" | "screen_virtual" | "multi_window")
        && state.direct_route
        && state
            .capability
            .as_ref()
            .is_some_and(|cap| cap.peer_lan_media)
    {
        return Ok(());
    }
    let table = match feature {
        "screen_refresh_rate"
        | "screen_quality"
        | "screen_custom_bitrate"
        | "screen_true_color"
        | "screen_hdr" => media_entitlements(state),
        _ => state.entitlements.as_ref().and_then(|rx| rx.borrow().clone()),
    };
    if let Some(table) = table {
        anyhow::ensure!(
            table.allows(feature, value),
            "目前帳號會員權益不支援{label}，可在 UU 遠端官方用戶端查看或開通會員"
        );
    }
    Ok(())
}

pub(super) fn settings(state: &StreamControlState, next: StreamControlSettings) -> Result<()> {
    if local_media_settings(state) {
        return Ok(());
    }
    use serde_json::json;
    let old = state.settings;
    if next.frame_rate != old.frame_rate {
        require(
            state,
            "screen_refresh_rate",
            Some(json!(next.frame_rate.value(state.local_display))),
            "所選影格率",
        )?;
    }
    if next.quality != old.quality {
        let quality = match next.quality {
            StreamQuality::Clear => Some("general"),
            StreamQuality::High => Some("hd"),
            StreamQuality::Original => Some("bluray"),
            _ => None,
        };
        if let Some(quality) = quality {
            require(state, "screen_quality", Some(json!(quality)), "所選畫質")?;
        }
    }
    if next.quality == StreamQuality::Custom
        && (old.quality != StreamQuality::Custom
            || next.custom_bitrate_mbps != old.custom_bitrate_mbps)
    {
        require(
            state,
            "screen_custom_bitrate",
            Some(json!(u64::from(next.custom_bitrate_mbps) * 1_000_000)),
            "所選位元率",
        )?;
    }
    if next.true_color && !old.true_color {
        require(state, "screen_true_color", None, "真彩")?;
    }
    if next.hdr && !old.hdr {
        require(state, "screen_hdr", None, "HDR")?;
    }
    Ok(())
}

pub(super) fn can_save_auto_quality(state: &StreamControlState, auto_quality: i32) -> bool {
    if state.entitlement_preferences.is_some() {
        return false;
    }
    if local_media_settings(state) {
        return true;
    }
    let Some(rights) = &state.entitlements else {
        return true;
    };
    let Some(table) = rights.borrow().clone() else {
        return false;
    };
    let saved = match auto_quality {
        4 => "bluray",
        3 => "hd",
        _ => "general",
    };
    table.allows("screen_quality", Some(serde_json::json!(saved)))
}

pub(crate) fn constrain_initial(
    table: &Entitlements,
    profile: &mut ConnectionMediaProfile,
    preferences: &mut Option<StreamControlPreferences>,
) -> Result<()> {
    use serde_json::json;
    let mut settings = preferences
        .map(|p| p.settings)
        .unwrap_or(StreamControlSettings {
            hdr: false,
            true_color: false,
            frame_rate: frame_rate_choice(profile.stream_fps),
            quality: StreamQuality::Auto,
            custom_bitrate_mbps: DEFAULT_CUSTOM_BITRATE_MBPS,
        });
    if !table.allows("screen_refresh_rate", Some(json!(profile.stream_fps))) {
        let fps = [144, 90, 60, 30]
            .into_iter()
            .filter(|fps| *fps <= profile.stream_fps)
            .find(|fps| table.allows("screen_refresh_rate", Some(json!(fps))))
            .ok_or_else(|| anyhow!("目前帳號未開放可用的影格率"))?;
        profile.stream_fps = fps;
        settings.frame_rate = frame_rate_choice(fps);
    }
    let quality = match settings.quality {
        StreamQuality::Original => Some("bluray"),
        StreamQuality::High => Some("hd"),
        StreamQuality::Clear => Some("general"),
        _ => None,
    };
    if quality.is_some_and(|q| !table.allows("screen_quality", Some(json!(q)))) {
        settings.quality = [
            (StreamQuality::Original, "bluray"),
            (StreamQuality::High, "hd"),
            (StreamQuality::Clear, "general"),
        ]
        .into_iter()
        .filter(|(q, _)| q.protobuf() <= settings.quality.protobuf())
        .find(|(_, name)| table.allows("screen_quality", Some(json!(name))))
        .map(|(q, _)| q)
        .ok_or_else(|| anyhow!("目前帳號未開放可用的畫質"))?;
    }
    if settings.quality == StreamQuality::Custom
        && !table.allows(
            "screen_custom_bitrate",
            Some(json!(u64::from(settings.custom_bitrate_mbps) * 1_000_000)),
        )
    {
        if let Some(limit) = table
            .snapshot
            .current("screen_custom_bitrate")
            .and_then(|p| p.limit["max_bitrate"].as_u64())
            .filter(|limit| *limit >= 1_000_000)
        {
            settings.custom_bitrate_mbps =
                (limit / 1_000_000).min(u64::from(MAX_CUSTOM_BITRATE_MBPS)) as u32;
        } else {
            settings.quality = StreamQuality::Auto;
        }
    }
    settings.true_color &= table.allows("screen_true_color", None);
    settings.hdr &= table.allows("screen_hdr", None);
    if let Some(p) = preferences {
        p.settings = settings;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, FrameRateChoice, LocalDisplayInfo};
    use crate::protocol::capability::FrameQualityCapability;
    use crate::protocol::entitlements::Schedule;
    use super::super::settings::finish_request;

    #[test]
    fn lan_media_restores_saved_settings_only_with_peer_support() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (handle, ..) = StreamControlHandle::new(profile, PerformanceMonitor::new("test"));
        let (_rights_tx, rights) = watch::channel(Some(Arc::new(Entitlements {
            version: 1,
            expired_at: i64::MAX,
            checkpoint_at: Some(0),
            snapshot: Snapshot::new(Schedule::builtin_free(), 0)?,
        })));
        handle.bind_entitlements(rights);

        let mut preferences = handle.preferences();
        preferences.settings.frame_rate = FrameRateChoice::Fps90;
        preferences.settings.quality = StreamQuality::Custom;
        preferences.settings.custom_bitrate_mbps = 100;
        preferences.custom_bitrate_limit = Some(4);
        handle.restore_preferences(preferences)?;
        let current = || lock(&handle.shared).settings;
        let allowed = |feature: &str| handle.require_entitlement(feature, "顯示功能").is_ok();
        assert_eq!(current().frame_rate, FrameRateChoice::Fps30);
        assert_eq!(current().custom_bitrate_mbps, 4);

        handle.set_media_route(true, true);
        assert!(!allowed("multi_window"));
        assert_eq!(current().frame_rate, FrameRateChoice::Fps30);
        handle.set_capability(DualCapability::negotiate(
            &Default::default(),
            crate::protocol::capability::DeviceCapability {
                openuuyc_lan_media: true,
                ..Default::default()
            },
        ));
        assert_eq!(current(), preferences.settings);
        assert_eq!(handle.snapshot().custom_bitrate_limit, MAX_CUSTOM_BITRATE_MBPS);
        assert_eq!(lock(&handle.shared).baseline.max_custom_bitrate, 100_000_000);
        let higher_bitrate = StreamControlSettings {
            custom_bitrate_mbps: 120,
            ..preferences.settings
        };
        assert!(settings(&lock(&handle.shared), higher_bitrate).is_ok());
        assert!(allowed("multi_window"));

        handle.set_media_route(false, false);
        assert!(!allowed("multi_window"));
        assert!(!allowed("screen_super"));
        // 公网 P2P：媒体设置回到账号权益，显示功能仍按 OpenUUYC 直连放行。
        handle.set_media_route(false, true);
        assert_eq!(current().frame_rate, FrameRateChoice::Fps30);
        assert!(allowed("screen_super"));
        assert!(allowed("screen_virtual"));
        handle.set_media_route(false, false);
        assert_eq!(current().frame_rate, FrameRateChoice::Fps30);
        assert_eq!(current().custom_bitrate_mbps, 4);
        assert_eq!(handle.snapshot().custom_bitrate_limit, 4);
        assert_eq!(lock(&handle.shared).baseline.max_custom_bitrate, 4_000_000);
        assert!(settings(&lock(&handle.shared), higher_bitrate).is_err());
        assert_eq!(handle.preferences().settings, preferences.settings);
        handle.set_media_route(true, true);
        assert_eq!(current(), preferences.settings);
        Ok(())
    }

    fn ready_lan_viewer() -> Result<(
        StreamControlHandle,
        tokio::sync::mpsc::UnboundedReceiver<OutgoingControlMessage>,
    )> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (handle, mut outgoing, _) =
            StreamControlHandle::new(profile, PerformanceMonitor::new("test"));
        let mut preferences = handle.preferences();
        preferences.settings.frame_rate = FrameRateChoice::Fps90;
        handle.restore_preferences(preferences)?;
        {
            let mut cap = DualCapability::default();
            cap.peer_lan_media = true;
            cap.frame_quality_capability.push(FrameQualityCapability {
                video_codec: 1,
                chroma_sampling: 1,
                bit_depth: 8,
                max_width: 1920,
                max_height: 1080,
                max_frame_quality: VIDEO_QUALITY_GENERAL,
                result: 0,
            });
            let mut state = lock(&handle.shared);
            state.capability = Some(cap);
            state.control_channel_open = true;
            state.text_channel_open = true;
            state.pb_connected = true;
            state.peer_capture_setting = 6;
            state.baseline.codec_type = 1;
            state.remote_display = Some(RemoteDisplayState {
                screen_id: 0,
                video_track_index: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 144,
            });
            state.udp_lan_route = true;
            handle.maybe_send_initial_capture_sync(&mut state);
            finish_request(
                &mut state, outgoing.try_recv()?.sequence, Vec::new(), Vec::new(),
            );
        }
        Ok((handle, outgoing))
    }

    #[test]
    fn custom_bitrate_on_openuuyc_mac_uses_negotiated_capture_settings() -> Result<()> {
        use super::super::wire::PbRpcRequestPayload;
        use prost::Message as _;

        let (handle, mut outgoing) = ready_lan_viewer()?;
        let catalog = crate::account::feature_ability::FeatureCatalog::default();
        handle.set_feature_policy(catalog.policy(4, "4.48.1.5606"));
        assert!(!handle.snapshot().custom_bitrate_supported);
        {
            let mut state = lock(&handle.shared);
            state.capability.as_mut().unwrap().openuuyc_host = true;
            state.peer_capture_setting = 3;
        }
        assert!(!handle.snapshot().custom_bitrate_supported);
        lock(&handle.shared).peer_capture_setting = 6;
        let snapshot = handle.snapshot();
        assert!(snapshot.ready && snapshot.custom_bitrate_supported);
        let setting = StreamControlSettings {
            quality: StreamQuality::Custom,
            custom_bitrate_mbps: 37,
            ..snapshot.settings
        };
        handle.apply(setting)?;
        let packet = outgoing.try_recv()?;
        let Some(PbPayload::RpcRequest(data)) =
            PbControlMessage::decode(packet.payload.as_slice())?.payload
        else {
            panic!("expected RPC")
        };
        let Some(PbRpcRequestPayload::CaptureSetting(request)) =
            PbRpcRequest::decode(data.as_slice())?.payload
        else {
            panic!("expected capture settings")
        };
        assert_eq!(
            (request.frame_quality, request.max_custom_bitrate),
            (6, 37_000_000)
        );
        finish_request(
            &mut lock(&handle.shared),
            packet.sequence,
            Vec::new(),
            Vec::new(),
        );
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let restored = StreamControlPreferences::from_saved(
            LoadedStreamControl {
                settings: Some(handle.preferences().settings),
                auto_frame_quality: VIDEO_QUALITY_GENERAL,
            },
            profile,
        );
        assert_eq!(restored.initial_capture_quality()?.2, 37_000_000);
        handle.set_media_route(false, false);
        assert!(handle.snapshot().custom_bitrate_supported);
        assert_eq!(handle.snapshot().custom_bitrate_limit, 8);
        assert!(handle.apply(setting).is_err());
        Ok(())
    }

    #[test]
    fn explicit_fps_ack_updates_retained_preference_with_cursor_pending() -> Result<()> {
        let (handle, mut outgoing) = ready_lan_viewer()?;
        let mut preferences = handle.preferences();
        lock(&handle.shared).entitlement_preferences = Some(preferences);
        preferences.settings.frame_rate = FrameRateChoice::Fps60;
        let fps = handle.apply(preferences.settings)?;
        assert_eq!(outgoing.try_recv()?.sequence, fps);
        let updates = handle.preference_updates();
        let mut state = lock(&handle.shared);
        let cursor = handle.request_cursor_locked(&mut state, false)?;
        assert_eq!(outgoing.try_recv()?.sequence, cursor);
        assert_eq!(state.latest_requested_sequence, Some(cursor));
        finish_request(&mut state, fps, Vec::new(), Vec::new());
        assert!(state.entitlement_preferences.is_none());
        assert!(matches!(*updates.borrow(), Some(ViewingPreferenceUpdate::Settings(saved))
            if saved.settings.frame_rate == FrameRateChoice::Fps60));
        drop(state);
        assert_eq!(handle.preferences().settings, preferences.settings);
        Ok(())
    }

    #[test]
    fn route_capture_retries_keep_public_limits_after_send_failure_and_rejection() -> Result<()> {
        let (handle, mut outgoing) = ready_lan_viewer()?;
        handle.set_media_route(false, false);
        let first = outgoing.try_recv()?.sequence;
        handle.mark_send_failed(first, "test send failure");
        assert_eq!(handle.snapshot().settings.frame_rate, FrameRateChoice::Fps30);
        assert_eq!(handle.preferences().settings.frame_rate, FrameRateChoice::Fps90);

        lock(&handle.shared).route_capture_sync.as_mut().unwrap().retry_at = Instant::now();
        handle.poll_timeouts();
        let second = outgoing.try_recv()?.sequence;
        finish_request(
            &mut lock(&handle.shared), second, vec!["test rejection".into()], Vec::new(),
        );
        assert_eq!(handle.snapshot().settings.frame_rate, FrameRateChoice::Fps30);

        lock(&handle.shared).route_capture_sync.as_mut().unwrap().retry_at = Instant::now();
        handle.poll_timeouts();
        let third = outgoing.try_recv()?.sequence;
        lock(&handle.shared).route_capture_sync.as_mut().unwrap().retry_at = Instant::now();
        handle.poll_timeouts();
        {
            let mut state = lock(&handle.shared);
            assert!(!state.pending_sequences.contains(&third));
            state.route_capture_sync.as_mut().unwrap().retry_at = Instant::now();
        }
        handle.poll_timeouts();
        assert!(outgoing.try_recv().is_err());
        assert_eq!(handle.snapshot().settings.frame_rate, FrameRateChoice::Fps30);

        handle.set_media_route(true, true);
        assert_eq!(handle.snapshot().settings.frame_rate, FrameRateChoice::Fps90);
        let restored = outgoing.try_recv()?.sequence;
        finish_request(
            &mut lock(&handle.shared), restored, Vec::new(), Vec::new(),
        );
        assert!(lock(&handle.shared).route_capture_sync.is_none());
        assert_eq!(handle.preferences().settings.frame_rate, FrameRateChoice::Fps90);
        Ok(())
    }
}
