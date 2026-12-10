//! 主控端开关被控端记住的隐私设置（官方 SimpleAction）：被控端静音 14 开、16 关，按这台主控
//! 记住；远程结束后锁屏 19，value 2 开、1 关，被控端全局记住。被控时黑屏走 RPC，见 privacy.rs。
//!
//! SimpleAction 没有回复。连上后用 SystemMetrics 读一次 SettingMetric 当初始状态（黑屏也一起），
//! 之后照自己发出的开关更新。
use super::*;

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
    pub(super) mute: bool,
    pub(super) auto_lock: bool,
}

impl HostSettings {
    pub(super) fn disconnect(&mut self) {
        self.queried = false;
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
    }
    if let Some(setting) = Metrics::decode(bytes)?.setting {
        state.host_settings.mute = setting.keep_mute;
        state.host_settings.auto_lock = setting.auto_lock;
        state.privacy.remembered(setting.private_screen);
    }
    Ok(())
}

pub(super) fn supports(state: &StreamControlState, level: i32) -> bool {
    state.peer_simple_action >= level && ensure_business_ready(state).is_ok()
}

impl StreamControlHandle {
    /// 每条连接问一次被控端记住的设置。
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
        state.host_settings.queried = self
            .send_unanswered(state, PbPayload::SystemMetrics(request.encode_to_vec()))
            .is_ok();
    }

    pub(crate) fn set_host_mute(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        anyhow::ensure!(supports(&state, MUTING), "对端不支持被控端静音");
        let action = PbSimpleAction {
            action: if enable {
                ACTION_MUTE_SYSTEM
            } else {
                ACTION_MUTE_RESTORE
            },
            args: String::new(),
            params: None,
        };
        self.send_unanswered(&mut state, PbPayload::SimpleAction(action))?;
        state.host_settings.mute = enable;
        tracing::info!(enable, "host speaker mute requested");
        Ok(())
    }

    pub(crate) fn set_host_auto_lock(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        anyhow::ensure!(supports(&state, AUTO_LOCK), "对端不支持远程结束后锁屏");
        let action = PbSimpleAction {
            action: ACTION_SET_AUTO_LOCK,
            args: String::new(),
            params: Some(PbSimpleActionParams::Value(if enable { 2 } else { 1 })),
        };
        self.send_unanswered(&mut state, PbPayload::SimpleAction(action))?;
        state.host_settings.auto_lock = enable;
        tracing::info!(enable, "host auto lock requested");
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
            .map_err(|_| anyhow!("会话已结束"))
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
        assert!(outgoing.try_recv().is_err(), "每条连接只问一次");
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

        handle.set_host_mute(false)?;
        let action = sent_action(&mut outgoing)?;
        assert_eq!(action.action, ACTION_MUTE_RESTORE);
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
        assert_eq!(handle.snapshot().host_auto_lock, Some(false));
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
