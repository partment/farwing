//! 主控端开关被控端记住的隐私设置（官方 SimpleAction）：被控端静音 14 开、16 关，按这台主控
//! 记住；远程结束后锁屏 19，value 2 开、1 关，被控端全局记住。被控时黑屏走 RPC，见 privacy.rs。
//!
//! SimpleAction 没有回执。发送后回读 SettingMetric，确认前保留上一次实际状态。
use super::*;
use std::time::Duration;

struct Change {
    sequence: i64,
    action: i32,
    enable: bool,
    started: Instant,
}

const ACTION_MUTE_SYSTEM: i32 = 14;
const ACTION_MUTE_RESTORE: i32 = 16;
const ACTION_SET_AUTO_LOCK: i32 = 19;
const METRIC_SETTING: i32 = 2;
/// 对端握手时报的 FF_SIMPLE_ACTION 等级。
pub(super) const MUTING: i32 = 1;
pub(super) const AUTO_LOCK: i32 = 2;

#[derive(Default)]
pub(super) struct HostSettings {
    queried: bool,
    pending: Option<Change>,
    last_query: Option<Instant>,
    failed: bool,
    pub(super) error: Option<String>,
    pub(super) mute: bool,
    pub(super) auto_lock: bool,
}

impl HostSettings {
    pub(super) fn disconnect(&mut self) {
        *self = Self::default();
    }
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn send_failed(&mut self, sequence: i64) -> bool {
        if !self.pending.as_ref().is_some_and(|p| p.sequence == sequence) {
            return false;
        }
        self.pending = None;
        self.error = Some("隱私權設定傳送失敗，請再試一次".into());
        true
    }
}

/// 带设置项的 SystemMetrics 才是 METRIC_SETTING 的回复。
pub(super) fn metrics(state: &mut StreamControlState, bytes: &[u8]) -> Result<()> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct Metrics {
        #[prost(message, optional, tag = "4")]
        setting: Option<Setting>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct Setting {
        #[prost(bool, tag = "1")]
        keep_mute: bool,
        #[prost(bool, tag = "3")]
        auto_lock: bool,
        #[prost(bool, tag = "4")]
        private_screen: bool,
        #[prost(bool, tag = "100")]
        privacy_failed: bool,
    }
    if let Some(setting) = Metrics::decode(bytes)?.setting {
        let settings = &mut state.host_settings;
        if settings.pending.as_ref().is_some_and(|p| {
            p.enable == if p.action == ACTION_SET_AUTO_LOCK { setting.auto_lock } else { setting.keep_mute }
        }) {
            settings.pending = None;
            settings.error = None;
        }
        if setting.privacy_failed {
            settings.error = Some("被控端未能套用或恢復隱私權設定，請檢查黑畫面、靜音和鎖定螢幕狀態".into());
        } else if settings.failed && settings.pending.is_none() {
            settings.error = None;
        }
        settings.failed = setting.privacy_failed;
        settings.queried = true;
        state.host_settings.mute = setting.keep_mute;
        state.host_settings.auto_lock = setting.auto_lock;
        state.privacy.remembered(setting.private_screen);
    }
    Ok(())
}

pub(super) fn supports(state: &StreamControlState, level: i32) -> bool {
    !state.assistance && state.peer_simple_action >= level && ensure_business_ready(state).is_ok()
}

impl StreamControlHandle {
    pub(super) fn poll_privacy(&self, state: &mut StreamControlState) {
        state.privacy.expire();
        let settings = &mut state.host_settings;
        if settings.pending.as_ref().is_some_and(|p| p.started.elapsed() >= Duration::from_secs(8)) {
            settings.pending = None;
            settings.error = Some("未能確認隱私權設定生效，請檢查被控端後再試一次".into());
        }
        let interval = if settings.pending.is_some() {
            Duration::from_millis(750)
        } else if settings.mute || settings.failed {
            // 播放设备切换时，静音可能暂时失效，也可能已自动恢复。
            Duration::from_secs(3)
        } else {
            return;
        };
        if settings.last_query.is_none_or(|t| t.elapsed() >= interval) {
            settings.queried = false;
            self.query_host_settings(state);
        }
    }
    pub(super) fn query_host_settings(&self, state: &mut StreamControlState) {
        if state.host_settings.queried || !supports(state, MUTING) {
            return;
        }
        #[derive(Clone, PartialEq, prost::Message)]
        struct Request {
            #[prost(int32, repeated, tag = "1")]
            metrics: Vec<i32>,
        }
        let request = Request {
            metrics: vec![METRIC_SETTING],
        };
        state.host_settings.last_query = Some(Instant::now());
        state.host_settings.queried = self
            .send_unanswered(state, PbPayload::SystemMetrics(request.encode_to_vec()))
            .is_ok();
    }

    pub(crate) fn set_host_mute(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        anyhow::ensure!(supports(&state, MUTING), "遠端電腦不支援靜音");
        let action = PbSimpleAction {
            action: if enable {
                ACTION_MUTE_SYSTEM
            } else {
                ACTION_MUTE_RESTORE
            },
            args: String::new(),
            params: None,
        };
        self.change_host_setting(&mut state, action, enable)?;
        tracing::info!(enable, "host speaker mute requested");
        Ok(())
    }

    pub(crate) fn set_host_auto_lock(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        anyhow::ensure!(supports(&state, AUTO_LOCK), "遠端裝置不支援在連線結束後鎖定螢幕");
        let action = PbSimpleAction {
            action: ACTION_SET_AUTO_LOCK,
            args: String::new(),
            params: Some(PbSimpleActionParams::Value(if enable { 2 } else { 1 })),
        };
        self.change_host_setting(&mut state, action, enable)?;
        tracing::info!(enable, "host auto lock requested");
        Ok(())
    }

    fn change_host_setting(&self, state: &mut StreamControlState, action: PbSimpleAction, enable: bool) -> Result<()> {
        anyhow::ensure!(!state.host_settings.pending(), "正在等待被控端確認隱私權設定");
        let pending = Change { sequence: state.next_sequence, action: action.action, enable, started: Instant::now() };
        self.send_unanswered(state, PbPayload::SimpleAction(action))?;
        state.host_settings.pending = Some(pending);
        state.host_settings.error = None;
        state.host_settings.last_query = None;
        Ok(())
    }
    fn send_unanswered(&self, state: &mut StreamControlState, payload: PbPayload) -> Result<()> {
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        self.outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload: encode_envelope(sequence, payload),
                protocol: StreamControlProtocol::CaptureSetting,
                completion: None,
            })
            .map_err(|_| anyhow!("工作階段已結束"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};

    fn sent_action(
        outgoing: &mut mpsc::UnboundedReceiver<OutgoingControlMessage>,
    ) -> Result<PbSimpleAction> {
        let sent = outgoing.try_recv()?;
        let Some(PbPayload::SimpleAction(action)) =
            PbControlMessage::decode(sent.payload.as_slice())?.payload
        else {
            bail!("expected a simple action");
        };
        Ok(action)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_host_echo_enables_privacy_controls_on_the_viewer() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (handle, _outgoing, _) =
            StreamControlHandle::new(profile, PerformanceMonitor::new("mac-host"));
        handle.set_data_channel_open("CONTROL_DATA_CHANNEL", true);
        handle.set_data_channel_open("TEXT_DATA_CHANNEL", true);
        let echo = super::super::publisher::echo(1, 0, false);
        let Some(PbPayload::SimpleAction(action)) =
            PbControlMessage::decode(echo.as_slice())?.payload
        else {
            bail!("missing echo")
        };
        let Some(PbSimpleActionParams::FeatureFlag(flags)) = action.params else {
            bail!("missing flags")
        };
        assert_eq!(
            (
                flags.private_screen,
                flags.simple_action,
                flags.system_metrics
            ),
            (1, 2, 3)
        );
        handle.handle_protocol_message(&echo, PbMessageSource::Control)?;
        let snapshot = handle.snapshot();
        assert!(snapshot.privacy.supported);
        assert_eq!(snapshot.host_mute, Some(false));
        assert_eq!(snapshot.host_auto_lock, Some(false));
        lock(&handle.shared).assistance = true;
        assert!(handle.set_host_mute(true).is_err());
        assert!(handle.set_host_auto_lock(true).is_err());
        assert!(handle.set_privacy_screen(true).is_err());
        Ok(())
    }

    #[test]
    fn host_settings_start_from_the_setting_metric() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (handle, mut outgoing, _) =
            StreamControlHandle::new(profile, PerformanceMonitor::new("test"));
        {
            let mut state = lock(&handle.shared);
            state.control_channel_open = true;
            state.text_channel_open = true;
            state.pb_connected = true;
            state.peer_capture_setting = 6;
        }
        assert!(handle.set_host_mute(true).is_err());
        assert_eq!(handle.snapshot().host_mute, None);
        {
            let mut state = lock(&handle.shared);
            state.peer_simple_action = MUTING;
            handle.query_host_settings(&mut state);
            handle.query_host_settings(&mut state);
        }
        assert!(handle.set_host_auto_lock(true).is_err());
        assert_eq!(handle.snapshot().host_auto_lock, None);
        let sent = outgoing.try_recv()?;
        let Some(PbPayload::SystemMetrics(request)) =
            PbControlMessage::decode(sent.payload.as_slice())?.payload
        else {
            bail!("expected a metrics request");
        };
        assert!(outgoing.try_recv().is_err(), "每條連線只問一次");
        // 本项目的被控端认得这个请求。
        assert!(crate::features::file_transfer::host::settings_requested(
            &encode_envelope(1, PbPayload::SystemMetrics(request))
        )?);

        #[derive(Clone, PartialEq, prost::Message)]
        struct Setting {
            #[prost(bool, tag = "1")]
            keep_mute: bool,
            #[prost(bool, tag = "3")]
            auto_lock: bool,
            #[prost(bool, tag = "4")]
            private_screen: bool,
            #[prost(bool, tag = "100")]
            privacy_failed: bool,
        }
        #[derive(Clone, PartialEq, prost::Message)]
        struct Metrics {
            #[prost(int32, repeated, tag = "1")]
            requested: Vec<i32>,
            #[prost(message, optional, tag = "4")]
            setting: Option<Setting>,
        }
        let reply = Metrics {
            requested: vec![METRIC_SETTING],
            setting: Some(Setting {
                keep_mute: true,
                auto_lock: true,
                private_screen: true,
                privacy_failed: false,
            }),
        };
        lock(&handle.shared).peer_simple_action = AUTO_LOCK;
        handle.handle_protocol_message(
            &encode_envelope(2, PbPayload::SystemMetrics(reply.encode_to_vec())),
            PbMessageSource::Text,
        )?;
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.host_mute, Some(true));
        assert_eq!(snapshot.host_auto_lock, Some(true));
        assert!(snapshot.privacy.enabled);

        let mut reply = reply;
        let mut failed = reply.clone();
        failed.setting.as_mut().unwrap().keep_mute = false;
        failed.setting.as_mut().unwrap().privacy_failed = true;
        metrics(&mut lock(&handle.shared), &failed.encode_to_vec())?;
        assert_eq!(handle.snapshot().host_mute, Some(false));
        assert!(handle.snapshot().host_setting_error.is_some());
        lock(&handle.shared).host_settings.last_query = Some(Instant::now() - Duration::from_secs(4));
        handle.poll_timeouts();
        outgoing.try_recv()?;
        metrics(&mut lock(&handle.shared), &reply.encode_to_vec())?;
        assert_eq!(handle.snapshot().host_mute, Some(true));
        assert!(handle.snapshot().host_setting_error.is_none());
        handle.set_host_mute(false)?;
        let action = sent_action(&mut outgoing)?;
        assert_eq!(action.action, ACTION_MUTE_RESTORE);
        assert!(handle.snapshot().host_setting_pending);
        assert_eq!(handle.snapshot().host_mute, Some(true));
        handle.poll_timeouts();
        outgoing.try_recv()?;
        reply.setting.as_mut().unwrap().keep_mute = false;
        metrics(&mut lock(&handle.shared), &reply.encode_to_vec())?;
        assert!(!handle.snapshot().host_setting_pending);
        assert_eq!(handle.snapshot().host_mute, Some(false));
        // iOS 从 CONTROL 发这类动作，被控端要当成会话请求交给连接处理。
        assert_eq!(
            crate::features::stream_control::publisher::session_request(&encode_envelope(
                3,
                PbPayload::SimpleAction(action)
            ))?,
            Some("MuteRestore")
        );

        handle.set_host_auto_lock(false)?;
        let action = sent_action(&mut outgoing)?;
        assert_eq!(action.action, ACTION_SET_AUTO_LOCK);
        assert_eq!(action.params, Some(PbSimpleActionParams::Value(1)));
        assert_eq!(handle.snapshot().host_auto_lock, Some(true));
        lock(&handle.shared).host_settings.pending.as_mut().unwrap().started -= Duration::from_secs(9);
        handle.poll_timeouts();
        assert!(handle.snapshot().host_setting_error.is_some());
        assert!(!handle.snapshot().host_setting_pending);
        lock(&handle.shared).assistance = true;
        assert!(handle.set_host_mute(false).is_err());
        assert!(handle.set_host_auto_lock(false).is_err());
        assert_eq!(
            crate::features::stream_control::publisher::session_request(&encode_envelope(
                4,
                PbPayload::SimpleAction(action)
            ))?,
            Some("SetAutoLock")
        );
        Ok(())
    }
}
